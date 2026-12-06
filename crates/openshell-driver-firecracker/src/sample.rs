// SPDX-License-Identifier: Apache-2.0

//! One reading of every sandbox's resource use.
//!
//! Built from what the driver knows about its sandboxes, each VM's cgroup (or
//! the host's processes) and each sandbox's state directory. All figures are
//! measured on the host; nothing is asked of the guest:
//!
//! - CPU, memory and block I/O come from the VM's own cgroup (see
//!   [`crate::cgroup`]), or with VM cgroups off from its launcher's process
//!   tree in `/proc` (no block I/O then). There is no fallback between the
//!   two: a VM that cannot be measured the configured way has no such figures. CPU is a percentage of one host core, as `docker
//!   stats` reports it, over the time since the previous reading. Memory is
//!   the VM's anonymous memory (cgroup) or resident memory (`/proc`): mostly
//!   the guest memory it has touched.
//! - Disk is the writable overlay: the bytes the host has allocated for it,
//!   against its size. Space the guest frees stays allocated until it is
//!   discarded, so this is the host's cost, not how full the guest disk is.
//! - `vsock_*` bytes are what the launcher's vsock bridge has relayed. The
//!   guest has no network device, so this is all traffic between it and the
//!   host: the workload's connections and `OpenShell`'s own (supervisor
//!   session, exec), with TLS overhead.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use openshell_driver_vm::SandboxView;
use serde::{Deserialize, Serialize};

use crate::cgroup::{self, Tree};
use crate::procfs::ProcessTable;

/// The overlay disk's name in a sandbox's state directory.
///
/// The vendored driver's `SANDBOX_OVERLAY_IMAGE`.
pub const OVERLAY_FILE: &str = "overlay.ext4";

/// The launcher's stats file in a sandbox's state directory.
///
/// The launcher's `stats::STATS_FILE`; the two crates share no code.
pub const LAUNCHER_STATS_FILE: &str = "firecracker-stats.json";

/// A stats file not rewritten for this long is from a stuck launcher.
///
/// It is ignored. The launcher rewrites it every 2 seconds.
pub const STATS_STALE_AFTER: Duration = Duration::from_secs(10);

const MIB: u64 = 1024 * 1024;

/// Every sandbox's figures at one moment: the body of one metrics event.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub sampled_at_ms: u64,
    pub sandboxes: Vec<SandboxMetrics>,
}

/// How a sandbox's CPU and memory were measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Accounting {
    /// The VM's own cgroup.
    Cgroup,
    /// Its launcher's process tree in `/proc`.
    Processes,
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
    pub accounting: Option<Accounting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u32>,
    /// Percent of one host core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<u64>,
    /// Host disk space allocated to the overlay (not how full the guest's
    /// file system is).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_allocated_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_size_bytes: Option<u64>,
    /// Bytes the VM read from host block devices since its cgroup was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_read_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_write_bytes: Option<u64>,
    /// Bytes from the host to the guest over vsock since the VM started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock_rx_bytes: Option<u64>,
    /// Bytes from the guest to the host over vsock since the VM started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock_tx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
}

/// The launcher's stats file. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LauncherStats {
    pub pid: u32,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub vcpus: u32,
    pub mem_mib: u64,
    pub from_guest_bytes: u64,
    pub to_guest_bytes: u64,
    #[serde(default)]
    pub cgroup: Option<PathBuf>,
}

impl LauncherStats {
    /// The stats in `state_dir`, if the running launcher wrote them recently.
    ///
    /// A file from an earlier launch carries another pid, and one older than
    /// [`STATS_STALE_AFTER`] is from a launcher that has stopped updating it.
    pub fn read(state_dir: &Path, launcher_pid: u32, now_ms: u64) -> Option<Self> {
        let text = std::fs::read_to_string(state_dir.join(LAUNCHER_STATS_FILE)).ok()?;
        let stats: Self = serde_json::from_str(&text).ok()?;
        let age_ms = now_ms.saturating_sub(stats.updated_at_ms);
        let fresh = u128::from(age_ms) <= STATS_STALE_AFTER.as_millis();
        (stats.pid == launcher_pid && fresh).then_some(stats)
    }
}

/// CPU time a VM had used at a reading.
#[derive(Debug, Clone, Copy)]
struct CpuMark {
    launcher_pid: u32,
    accounting: Accounting,
    cpu_usec: u64,
    at: Instant,
}

/// CPU time and memory, however measured.
struct Usage {
    accounting: Accounting,
    cpu_usec: Option<u64>,
    memory_bytes: Option<u64>,
    block: Option<(u64, u64)>,
}

/// Where CPU, memory and block I/O come from. There is no fallback between
/// them: a VM that cannot be measured this way has no such figures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Measure {
    /// Each VM's own cgroup under this tree.
    Cgroups(Tree),
    /// Each VM's launcher process tree in `/proc` (no block I/O).
    Processes,
    /// Neither: VM cgroups were wanted but could not be set up.
    Nothing,
}

/// Builds snapshots, remembering each sandbox's CPU time between readings.
#[derive(Debug)]
pub struct Sampler {
    ticks_per_second: u64,
    /// Readings further apart than this give no CPU figure: a percentage
    /// over a long gap (sampling paused while nobody watched) misleads.
    max_gap: Duration,
    measure: Measure,
    previous: HashMap<String, CpuMark>,
}

impl Sampler {
    pub fn new(ticks_per_second: u64, max_gap: Duration, measure: Measure) -> Self {
        Self {
            ticks_per_second: ticks_per_second.max(1),
            max_gap,
            measure,
            previous: HashMap::new(),
        }
    }

    /// Whether a reading needs the process table, which scans `/proc`.
    ///
    /// Only when measuring processes, and some VM is running.
    pub fn needs_processes(&self, views: &[SandboxView]) -> bool {
        self.measure == Measure::Processes && views.iter().any(|view| view.launcher_pid.is_some())
    }

    /// Read every sandbox in `views`.
    ///
    /// `processes` is consulted only when measuring processes.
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
            .map(|view| self.sample_one(view, processes, &mut previous, now, now_ms))
            .collect();
        sandboxes
            .sort_by(|a, b| (&a.workspace, &a.name, &a.id).cmp(&(&b.workspace, &b.name, &b.id)));
        if let Measure::Cgroups(tree) = &self.measure {
            let keep = views.iter().map(|view| view.id.as_str()).collect();
            tree.remove_empty(&keep);
        }
        Snapshot {
            sampled_at_ms: now_ms,
            sandboxes,
        }
    }

    fn sample_one(
        &mut self,
        view: &SandboxView,
        processes: &ProcessTable,
        previous: &mut HashMap<String, CpuMark>,
        now: Instant,
        now_ms: u64,
    ) -> SandboxMetrics {
        let mut metrics = SandboxMetrics {
            id: view.id.clone(),
            name: view.name.clone(),
            workspace: view.workspace.clone(),
            state: view.state.clone(),
            ..SandboxMetrics::default()
        };
        if let Ok(overlay) = std::fs::metadata(view.state_dir.join(OVERLAY_FILE)) {
            metrics.disk_size_bytes = Some(overlay.len());
            metrics.disk_allocated_bytes = Some(overlay.blocks().saturating_mul(512));
        }
        let Some(pid) = view.launcher_pid else {
            return metrics;
        };
        let stats = LauncherStats::read(&view.state_dir, pid, now_ms);
        if let Some(stats) = &stats {
            metrics.vcpus = Some(stats.vcpus);
            metrics.memory_limit_bytes = Some(stats.mem_mib.saturating_mul(MIB));
            metrics.vsock_rx_bytes = Some(stats.to_guest_bytes);
            metrics.vsock_tx_bytes = Some(stats.from_guest_bytes);
            metrics.uptime_secs = Some(now_ms.saturating_sub(stats.started_at_ms) / 1000);
        }
        let Some(usage) = self.usage(stats.as_ref(), pid, processes) else {
            return metrics;
        };
        metrics.accounting = Some(usage.accounting);
        metrics.memory_bytes = usage.memory_bytes;
        if let Some((read, write)) = usage.block {
            metrics.block_read_bytes = Some(read);
            metrics.block_write_bytes = Some(write);
        }
        if let Some(cpu_usec) = usage.cpu_usec {
            let mark = CpuMark {
                launcher_pid: pid,
                accounting: usage.accounting,
                cpu_usec,
                at: now,
            };
            metrics.cpu_percent = previous
                .remove(&view.id)
                .filter(|earlier| {
                    earlier.launcher_pid == pid && earlier.accounting == usage.accounting
                })
                .and_then(|earlier| cpu_percent(earlier, mark, self.max_gap));
            self.previous.insert(view.id.clone(), mark);
        }
        metrics
    }

    /// A VM's usage, measured the configured way. `None` when that way has
    /// nothing for it (its launcher did not join a cgroup, say): no figures,
    /// rather than figures measured some other way.
    fn usage(
        &self,
        stats: Option<&LauncherStats>,
        pid: u32,
        processes: &ProcessTable,
    ) -> Option<Usage> {
        match &self.measure {
            Measure::Cgroups(tree) => {
                let cgroup = stats?.cgroup.as_ref().filter(|path| tree.contains(path))?;
                let usage = cgroup::usage(cgroup)?;
                Some(Usage {
                    accounting: Accounting::Cgroup,
                    cpu_usec: usage.cpu_usec,
                    memory_bytes: usage.memory_bytes,
                    block: usage.block_read_bytes.zip(usage.block_write_bytes),
                })
            }
            Measure::Processes => {
                let tree = processes.tree_usage(pid)?;
                Some(Usage {
                    accounting: Accounting::Processes,
                    cpu_usec: Some(
                        tree.cpu_ticks
                            .saturating_mul(1_000_000)
                            .checked_div(self.ticks_per_second)
                            .unwrap_or(0),
                    ),
                    memory_bytes: Some(tree.rss_bytes),
                    block: None,
                })
            }
            Measure::Nothing => None,
        }
    }
}

/// CPU use between two readings of the same VM.
///
/// A percentage of one core; `None` when no time has passed or the readings
/// are more than `max_gap` apart.
#[allow(
    clippy::cast_precision_loss,
    reason = "microsecond counts and durations are far below 2^52"
)]
fn cpu_percent(earlier: CpuMark, later: CpuMark, max_gap: Duration) -> Option<f64> {
    let elapsed = later.at.checked_duration_since(earlier.at)?;
    if elapsed.is_zero() || elapsed > max_gap {
        return None;
    }
    let used = later.cpu_usec.saturating_sub(earlier.cpu_usec) as f64;
    let percent = used / (elapsed.as_secs_f64() * 1_000_000.0) * 100.0;
    Some((percent * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procfs::Process;

    const GAP: Duration = Duration::from_secs(10);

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

    fn write_stats(dir: &Path, pid: u32, updated_at_ms: u64, cgroup: Option<&Path>) {
        std::fs::write(
            dir.join(LAUNCHER_STATS_FILE),
            serde_json::json!({
                "pid": pid,
                "started_at_ms": 10_000,
                "updated_at_ms": updated_at_ms,
                "vcpus": 2,
                "mem_mib": 1024,
                "from_guest_bytes": 300,
                "to_guest_bytes": 4000,
                "cgroup": cgroup,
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

    fn write_cgroup(dir: &Path, cpu_usec: u64, anon: u64) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("cpu.stat"), format!("usage_usec {cpu_usec}\n")).unwrap();
        std::fs::write(dir.join("memory.stat"), format!("anon {anon}\nfile 5\n")).unwrap();
        std::fs::write(
            dir.join("io.stat"),
            "8:0 rbytes=10 wbytes=20 rios=1 wios=1\n",
        )
        .unwrap();
    }

    #[test]
    fn a_vm_without_a_cgroup_is_measured_from_its_processes() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-1");
        std::fs::write(dir.join(OVERLAY_FILE), vec![1_u8; 8192]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join(OVERLAY_FILE))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        write_stats(&dir, 100, 70_000, None);
        let views = [view(root.path(), "sb-1", Some(100))];
        let mut sampler = Sampler::new(100, GAP, Measure::Processes);
        let start = Instant::now();
        assert!(sampler.needs_processes(&views));

        let first = sampler.sample(
            &views,
            &table(&[(100, 1, 10, 100), (101, 100, 90, 900)]),
            start,
            70_000,
        );
        let sandbox = &first.sandboxes[0];
        assert_eq!(sandbox.accounting, Some(Accounting::Processes));
        assert_eq!(sandbox.cpu_percent, None, "no earlier reading yet");
        assert_eq!(sandbox.memory_bytes, Some(1000 * 1024));
        assert_eq!(sandbox.memory_limit_bytes, Some(1024 * MIB));
        assert_eq!(sandbox.vcpus, Some(2));
        assert_eq!(sandbox.vsock_rx_bytes, Some(4000));
        assert_eq!(sandbox.vsock_tx_bytes, Some(300));
        assert_eq!(sandbox.uptime_secs, Some(60));
        assert_eq!(
            sandbox.block_read_bytes, None,
            "no block I/O without a cgroup"
        );
        assert_eq!(sandbox.disk_size_bytes, Some(1 << 30));
        let allocated = sandbox.disk_allocated_bytes.unwrap();
        assert!((8192..1 << 20).contains(&allocated), "sparse: {allocated}");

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
    fn a_vm_with_a_cgroup_is_measured_from_it() {
        let root = tempfile::tempdir().unwrap();
        let vms = root.path().join("vms");
        let cgroup = vms.join("sb-1");
        write_cgroup(&cgroup, 1_000_000, 700 * MIB);
        let dir = sandbox_dir(root.path(), "sb-1");
        write_stats(&dir, 100, 70_000, Some(&cgroup));
        let views = [view(root.path(), "sb-1", Some(100))];
        let mut sampler = Sampler::new(100, GAP, Measure::Cgroups(Tree { vms }));
        let start = Instant::now();
        assert!(!sampler.needs_processes(&views), "no /proc scan needed");

        let first = sampler.sample(&views, &ProcessTable::default(), start, 70_000);
        let sandbox = &first.sandboxes[0];
        assert_eq!(sandbox.accounting, Some(Accounting::Cgroup));
        assert_eq!(
            sandbox.memory_bytes,
            Some(700 * MIB),
            "anon, not page cache"
        );
        assert_eq!(
            (sandbox.block_read_bytes, sandbox.block_write_bytes),
            (Some(10), Some(20))
        );

        // 1.5 s of CPU over 2 s is 75% of a core.
        write_cgroup(&cgroup, 2_500_000, 700 * MIB);
        let second = sampler.sample(
            &views,
            &ProcessTable::default(),
            start + Duration::from_secs(2),
            72_000,
        );
        assert_eq!(second.sandboxes[0].cpu_percent, Some(75.0));
    }

    #[test]
    fn a_cgroup_outside_the_drivers_tree_is_not_read() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere/sb-1");
        write_cgroup(&elsewhere, 1, 1);
        let dir = sandbox_dir(root.path(), "sb-1");
        write_stats(&dir, 100, 70_000, Some(&elsewhere));
        let mut sampler = Sampler::new(
            100,
            GAP,
            Measure::Cgroups(Tree {
                vms: root.path().join("vms"),
            }),
        );
        let snapshot = sampler.sample(
            &[view(root.path(), "sb-1", Some(100))],
            &table(&[(100, 1, 10, 100)]),
            Instant::now(),
            70_000,
        );
        // Not measured at all: no figures from /proc in its place.
        assert_eq!(snapshot.sandboxes[0].accounting, None);
        assert_eq!(snapshot.sandboxes[0].memory_bytes, None);
        assert_eq!(snapshot.sandboxes[0].vsock_rx_bytes, Some(4000));
    }

    #[test]
    fn a_stale_or_foreign_stats_file_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-2");
        // Last written 11 s ago: the launcher has stopped updating it.
        write_stats(&dir, 100, 59_000, None);
        let mut sampler = Sampler::new(100, GAP, Measure::Processes);
        let stale = sampler.sample(
            &[view(root.path(), "sb-2", Some(100))],
            &table(&[(100, 1, 10, 100)]),
            Instant::now(),
            70_000,
        );
        assert_eq!(stale.sandboxes[0].vsock_rx_bytes, None);
        assert_eq!(
            stale.sandboxes[0].memory_bytes,
            Some(100 * 1024),
            "/proc still works"
        );

        // Fresh, but from another launcher.
        write_stats(&dir, 999, 70_000, None);
        let foreign = sampler.sample(
            &[view(root.path(), "sb-2", Some(100))],
            &table(&[(100, 1, 10, 100)]),
            Instant::now(),
            70_000,
        );
        assert_eq!(foreign.sandboxes[0].vsock_rx_bytes, None);
    }

    #[test]
    fn cpu_is_not_reported_across_a_long_gap_or_a_new_launcher() {
        let root = tempfile::tempdir().unwrap();
        sandbox_dir(root.path(), "sb-3");
        let mut sampler = Sampler::new(100, GAP, Measure::Processes);
        let start = Instant::now();
        let mut read = |pid: u32, ticks: u64, secs: u64| {
            sampler
                .sample(
                    &[view(root.path(), "sb-3", Some(pid))],
                    &table(&[(pid, 1, ticks, 100)]),
                    start + Duration::from_secs(secs),
                    70_000,
                )
                .sandboxes[0]
                .cpu_percent
        };
        assert_eq!(read(100, 10, 0), None);
        assert_eq!(read(100, 110, 30), None, "30 s apart");
        assert_eq!(read(200, 5, 32), None, "restarted launcher");
        assert_eq!(read(200, 105, 34), Some(50.0));
    }

    #[test]
    fn a_stopped_sandbox_reports_only_its_disk() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-4");
        std::fs::write(dir.join(OVERLAY_FILE), b"disk").unwrap();
        write_stats(&dir, 100, 70_000, None);
        let snapshot = Sampler::new(100, GAP, Measure::Processes).sample(
            &[view(root.path(), "sb-4", None)],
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
                sandbox.vsock_rx_bytes
            ),
            (None, None, None)
        );
        let json = serde_json::to_value(sandbox).unwrap();
        assert!(
            json.get("cpu_percent").is_none(),
            "unknown figures are left out"
        );
        assert!(json.get("accounting").is_none());
    }

    #[test]
    fn empty_vm_cgroups_of_unknown_sandboxes_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let vms = root.path().join("vms");
        std::fs::create_dir_all(vms.join("sb-5")).unwrap();
        std::fs::create_dir_all(vms.join("deleted")).unwrap();
        Sampler::new(100, GAP, Measure::Cgroups(Tree { vms: vms.clone() })).sample(
            &[view(root.path(), "sb-5", None)],
            &ProcessTable::default(),
            Instant::now(),
            0,
        );
        assert!(vms.join("sb-5").exists());
        assert!(!vms.join("deleted").exists());
    }

    #[test]
    fn sandboxes_are_ordered_by_workspace_then_name() {
        let root = tempfile::tempdir().unwrap();
        let mut b = view(root.path(), "b", None);
        b.workspace = "alpha".to_string();
        let a = view(root.path(), "a", None);
        let snapshot = Sampler::new(100, GAP, Measure::Processes).sample(
            &[a, b],
            &ProcessTable::default(),
            Instant::now(),
            0,
        );
        let ids: Vec<_> = snapshot.sandboxes.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn without_cgroups_or_processes_a_running_vm_has_no_cpu_or_memory() {
        let root = tempfile::tempdir().unwrap();
        let dir = sandbox_dir(root.path(), "sb-6");
        write_stats(&dir, 100, 70_000, None);
        let views = [view(root.path(), "sb-6", Some(100))];
        let mut sampler = Sampler::new(100, GAP, Measure::Nothing);
        assert!(!sampler.needs_processes(&views), "/proc is not read");

        let snapshot = sampler.sample(&views, &table(&[(100, 1, 10, 100)]), Instant::now(), 70_000);
        let sandbox = &snapshot.sandboxes[0];
        assert_eq!(
            (
                sandbox.accounting,
                sandbox.cpu_percent,
                sandbox.memory_bytes
            ),
            (None, None, None)
        );
        assert_eq!(
            sandbox.vsock_rx_bytes,
            Some(4000),
            "the stats file still counts"
        );
    }
}
