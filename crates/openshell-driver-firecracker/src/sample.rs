// SPDX-License-Identifier: Apache-2.0

//! One reading of every sandbox's resource use.
//!
//! Built from what the driver knows about its sandboxes, the host's processes
//! and each sandbox's state directory.
//!
//! All figures are measured from the host; nothing is asked of the guest:
//!
//! - CPU and memory are the VM launcher's process tree (launcher, jail shim,
//!   Firecracker). CPU is a percentage of one host core, as `docker stats`
//!   reports it, over the time since the previous reading. Memory is resident
//!   memory, which for a VM is mostly the guest memory it has touched.
//! - Disk is the sandbox's writable overlay: the bytes allocated on the host
//!   against the file's size.
//! - Network is what the launcher's vsock bridge has relayed, from the
//!   launcher's stats file. The guest has no network device, so every byte
//!   between it and the outside world crosses that bridge (including
//!   `OpenShell`'s own control traffic).

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Instant;

use openshell_driver_vm::SandboxView;
use serde::{Deserialize, Serialize};

use crate::procfs::ProcessTable;

/// The overlay disk's name in a sandbox's state directory.
///
/// The vendored driver's `SANDBOX_OVERLAY_IMAGE`.
pub const OVERLAY_FILE: &str = "overlay.ext4";

/// The launcher's stats file in a sandbox's state directory.
///
/// The launcher's `stats::STATS_FILE`; the two crates share no code.
pub const LAUNCHER_STATS_FILE: &str = "firecracker-stats.json";

const MIB: u64 = 1024 * 1024;

/// Every sandbox's figures at one moment: the body of one metrics event.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub sampled_at_ms: u64,
    pub sandboxes: Vec<SandboxMetrics>,
}

/// One sandbox's figures.
///
/// A figure that cannot be measured right now (the VM is not running, or
/// this is its first reading) is left out.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SandboxMetrics {
    pub id: String,
    pub name: String,
    pub workspace: String,
    /// `running`, `stopped`, `deleting`, or the reason the VM is not running.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u32>,
    /// Percent of one host core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_used_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_size_bytes: Option<u64>,
    /// Bytes to the guest since the VM started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_rx_bytes: Option<u64>,
    /// Bytes from the guest since the VM started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_tx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
}

/// The launcher's stats file. Unknown fields are ignored so the launcher can
/// add more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LauncherStats {
    pub pid: u32,
    pub started_at_ms: u64,
    pub vcpus: u32,
    pub mem_mib: u64,
    pub from_guest_bytes: u64,
    pub to_guest_bytes: u64,
}

impl LauncherStats {
    /// The stats in `state_dir`, if the launcher with `launcher_pid` wrote them.
    ///
    /// A file from an earlier launch carries another pid and is ignored.
    pub fn read(state_dir: &Path, launcher_pid: u32) -> Option<Self> {
        let text = std::fs::read_to_string(state_dir.join(LAUNCHER_STATS_FILE)).ok()?;
        let stats: Self = serde_json::from_str(&text).ok()?;
        (stats.pid == launcher_pid).then_some(stats)
    }
}

/// The CPU time a launcher tree had used at a reading.
#[derive(Debug, Clone, Copy)]
struct CpuMark {
    launcher_pid: u32,
    cpu_ticks: u64,
    at: Instant,
}

/// Builds snapshots, remembering each sandbox's CPU time between readings.
#[derive(Debug)]
pub struct Sampler {
    ticks_per_second: u64,
    previous: HashMap<String, CpuMark>,
}

impl Sampler {
    pub fn new(ticks_per_second: u64) -> Self {
        Self {
            ticks_per_second: ticks_per_second.max(1),
            previous: HashMap::new(),
        }
    }

    /// Read every sandbox in `views`, with processes from `processes`.
    pub fn sample(
        &mut self,
        views: &[SandboxView],
        processes: &ProcessTable,
        now: Instant,
        now_ms: u64,
    ) -> Snapshot {
        let mut previous = std::mem::take(&mut self.previous);
        let mut sandboxes: Vec<SandboxMetrics> = views
            .iter()
            .map(|view| {
                let mut metrics = SandboxMetrics {
                    id: view.id.clone(),
                    name: view.name.clone(),
                    workspace: view.workspace.clone(),
                    state: view.state.clone(),
                    ..SandboxMetrics::default()
                };
                if let Ok(overlay) = std::fs::metadata(view.state_dir.join(OVERLAY_FILE)) {
                    metrics.disk_size_bytes = Some(overlay.len());
                    metrics.disk_used_bytes = Some(overlay.blocks().saturating_mul(512));
                }
                let Some(pid) = view.launcher_pid else {
                    return metrics;
                };
                if let Some(stats) = LauncherStats::read(&view.state_dir, pid) {
                    metrics.vcpus = Some(stats.vcpus);
                    metrics.memory_limit_bytes = Some(stats.mem_mib.saturating_mul(MIB));
                    metrics.network_rx_bytes = Some(stats.to_guest_bytes);
                    metrics.network_tx_bytes = Some(stats.from_guest_bytes);
                    metrics.uptime_secs = Some(now_ms.saturating_sub(stats.started_at_ms) / 1000);
                }
                if let Some(usage) = processes.tree_usage(pid) {
                    metrics.memory_bytes = Some(usage.rss_bytes);
                    let mark = CpuMark {
                        launcher_pid: pid,
                        cpu_ticks: usage.cpu_ticks,
                        at: now,
                    };
                    metrics.cpu_percent = previous
                        .remove(&view.id)
                        .filter(|earlier| earlier.launcher_pid == pid)
                        .and_then(|earlier| cpu_percent(earlier, mark, self.ticks_per_second));
                    self.previous.insert(view.id.clone(), mark);
                }
                metrics
            })
            .collect();
        sandboxes
            .sort_by(|a, b| (&a.workspace, &a.name, &a.id).cmp(&(&b.workspace, &b.name, &b.id)));
        Snapshot {
            sampled_at_ms: now_ms,
            sandboxes,
        }
    }
}

/// CPU use between two readings of the same launcher tree.
///
/// A percentage of one core; `None` when no time has passed.
#[allow(
    clippy::cast_precision_loss,
    reason = "tick counts and durations are far below 2^52"
)]
fn cpu_percent(earlier: CpuMark, later: CpuMark, ticks_per_second: u64) -> Option<f64> {
    let elapsed = later.at.checked_duration_since(earlier.at)?.as_secs_f64();
    if elapsed <= 0.0 {
        return None;
    }
    let ticks = later.cpu_ticks.saturating_sub(earlier.cpu_ticks) as f64;
    let percent = ticks / ticks_per_second as f64 / elapsed * 100.0;
    Some((percent * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procfs::Process;
    use std::path::PathBuf;
    use std::time::Duration;

    fn view(dir: &Path, id: &str, launcher_pid: Option<u32>) -> SandboxView {
        SandboxView {
            id: id.to_string(),
            name: format!("{id}-name"),
            workspace: "team".to_string(),
            state: if launcher_pid.is_some() {
                "running"
            } else {
                "stopped"
            }
            .to_string(),
            state_dir: dir.join(id),
            launcher_pid,
        }
    }

    fn table(entries: &[(u32, u32, u64, u64)]) -> ProcessTable {
        entries
            .iter()
            .map(|&(pid, parent, cpu_ticks, rss_kib)| {
                (
                    pid,
                    Process {
                        parent,
                        cpu_ticks,
                        rss_bytes: Some(rss_kib * 1024),
                    },
                )
            })
            .collect()
    }

    fn write_stats(dir: &Path, pid: u32) {
        std::fs::write(
            dir.join(LAUNCHER_STATS_FILE),
            serde_json::json!({
                "pid": pid,
                "started_at_ms": 10_000,
                "updated_at_ms": 70_000,
                "vcpus": 2,
                "mem_mib": 1024,
                "from_guest_bytes": 300,
                "to_guest_bytes": 4000,
                "added_later": true,
            })
            .to_string(),
        )
        .unwrap();
    }

    fn sandbox_dir(root: &Path, id: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_running_sandbox_reports_every_figure_and_cpu_from_its_second_reading() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-1");
        std::fs::write(dir.join(OVERLAY_FILE), vec![1_u8; 8192]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join(OVERLAY_FILE))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        write_stats(&dir, 100);
        let views = [view(root.path(), "sb-1", Some(100))];
        let mut sampler = Sampler::new(100);
        let start = Instant::now();

        let first = sampler.sample(
            &views,
            &table(&[(100, 1, 10, 100), (101, 100, 90, 900)]),
            start,
            70_000,
        );
        let sandbox = &first.sandboxes[0];
        assert_eq!(sandbox.state, "running");
        assert_eq!(sandbox.cpu_percent, None, "no earlier reading yet");
        assert_eq!(sandbox.memory_bytes, Some(1000 * 1024));
        assert_eq!(sandbox.memory_limit_bytes, Some(1024 * MIB));
        assert_eq!(sandbox.vcpus, Some(2));
        assert_eq!(sandbox.network_rx_bytes, Some(4000));
        assert_eq!(sandbox.network_tx_bytes, Some(300));
        assert_eq!(sandbox.uptime_secs, Some(60));
        assert_eq!(sandbox.disk_size_bytes, Some(1 << 30));
        let used = sandbox.disk_used_bytes.unwrap();
        assert!((8192..1 << 20).contains(&used), "sparse: {used}");

        // 150 more ticks at 100 ticks/s over 2 s is 75% of a core.
        let second = sampler.sample(
            &views,
            &table(&[(100, 1, 20, 100), (101, 100, 230, 900)]),
            start + Duration::from_secs(2),
            72_000,
        );
        assert_eq!(second.sandboxes[0].cpu_percent, Some(75.0));
    }

    #[test]
    fn a_stopped_sandbox_reports_only_its_disk() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-2");
        std::fs::write(dir.join(OVERLAY_FILE), b"disk").unwrap();
        // Left by a launcher that is gone.
        write_stats(&dir, 100);
        let snapshot = Sampler::new(100).sample(
            &[view(root.path(), "sb-2", None)],
            &table(&[(100, 1, 10, 100)]),
            Instant::now(),
            70_000,
        );
        let sandbox = &snapshot.sandboxes[0];
        assert_eq!(sandbox.state, "stopped");
        assert_eq!(sandbox.disk_size_bytes, Some(4));
        assert_eq!(
            (
                sandbox.cpu_percent,
                sandbox.memory_bytes,
                sandbox.network_rx_bytes
            ),
            (None, None, None)
        );
        let json = serde_json::to_value(sandbox).unwrap();
        assert!(
            json.get("cpu_percent").is_none(),
            "unknown figures are left out"
        );
    }

    #[test]
    fn stats_and_cpu_from_an_earlier_launcher_are_not_used() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-3");
        write_stats(&dir, 100);
        let mut sampler = Sampler::new(100);
        let start = Instant::now();
        sampler.sample(
            &[view(root.path(), "sb-3", Some(100))],
            &table(&[(100, 1, 10, 100)]),
            start,
            70_000,
        );

        // Restarted: a new launcher, whose file has not been written yet.
        let restarted = sampler.sample(
            &[view(root.path(), "sb-3", Some(200))],
            &table(&[(200, 1, 5, 100)]),
            start + Duration::from_secs(2),
            72_000,
        );
        let sandbox = &restarted.sandboxes[0];
        assert_eq!(sandbox.cpu_percent, None, "no CPU delta across launchers");
        assert_eq!(
            sandbox.network_rx_bytes, None,
            "the old launcher's file is ignored"
        );
        assert_eq!(sandbox.memory_bytes, Some(100 * 1024));
    }

    #[test]
    fn sandboxes_are_ordered_by_workspace_then_name() {
        let root = tempfile::tempdir().unwrap();
        let mut b = view(root.path(), "b", None);
        b.workspace = "alpha".to_string();
        let a = view(root.path(), "a", None);
        let snapshot =
            Sampler::new(100).sample(&[a, b], &ProcessTable::default(), Instant::now(), 0);
        let ids: Vec<_> = snapshot.sandboxes.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
    }
}
