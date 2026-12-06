// SPDX-License-Identifier: Apache-2.0

//! Live figures for one sandbox VM, for the driver's metrics endpoint.
//!
//! While a sandbox VM runs, the launcher rewrites [`STATS_FILE`] in the
//! sandbox's state directory every [`INTERVAL`]: its own process id (which the
//! driver matches against the launcher it started, so a file left by an
//! earlier launch is ignored), the VM's size, and the bytes the vsock bridge
//! has relayed each way. Every byte between the guest and the outside world
//! crosses that bridge: the guest has no network device.
//!
//! The file is written beside its final name and renamed into place, so a
//! reader never sees it half written. The launcher removes it when the VM
//! ends; a launcher that is killed leaves it, with a process id that no longer
//! matches.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bridge::Traffic;

/// The file name, in the sandbox's state directory.
pub const STATS_FILE: &str = "firecracker-stats.json";

/// How often the file is rewritten.
pub const INTERVAL: Duration = Duration::from_secs(2);

/// One write of the stats file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub pid: u32,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub vcpus: u8,
    pub mem_mib: u32,
    /// Bytes relayed from the guest to the supervisor.
    pub from_guest_bytes: u64,
    /// Bytes relayed from the supervisor to the guest.
    pub to_guest_bytes: u64,
    /// The VM's own cgroup, when it has one (see [`crate::cgroup`]).
    pub cgroup: Option<String>,
}

impl Snapshot {
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "pid": self.pid,
            "started_at_ms": self.started_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "vcpus": self.vcpus,
            "mem_mib": self.mem_mib,
            "from_guest_bytes": self.from_guest_bytes,
            "to_guest_bytes": self.to_guest_bytes,
            "cgroup": self.cgroup,
        })
        .to_string()
    }
}

/// Replace `path` with `snapshot`, readable by the driver's user only.
pub fn write(path: &Path, snapshot: &Snapshot) -> Result<(), String> {
    let staged = path.with_extension("json.tmp");
    std::fs::write(&staged, snapshot.to_json())
        .and_then(|()| std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)))
        .and_then(|()| std::fs::rename(&staged, path))
        .map_err(|error| format!("write {}: {error}", path.display()))
}

/// The running writer. [`Writer::finish`] stops it and removes the file.
pub struct Writer {
    path: PathBuf,
    /// Held across each write, and `true` once finished: after that nothing
    /// is written again.
    stopped: Arc<Mutex<bool>>,
    _thread: JoinHandle<()>,
}

impl Writer {
    /// Stop writing and remove the file. A write in progress completes first,
    /// so the file cannot reappear afterwards.
    pub fn finish(self) {
        let mut stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        *stopped = true;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Rewrite the stats file at `path` every [`INTERVAL`] until
/// [`Writer::finish`] or the process exits. A failed write is reported once
/// and retried on the next tick.
pub fn spawn(
    path: PathBuf,
    traffic: Arc<Traffic>,
    vcpus: u8,
    mem_mib: u32,
    cgroup: Option<PathBuf>,
) -> Writer {
    let cgroup = cgroup.map(|path| path.display().to_string());
    let started_at_ms = now_ms();
    let stopped = Arc::new(Mutex::new(false));
    let thread = {
        let path = path.clone();
        let stopped = stopped.clone();
        std::thread::spawn(move || {
            let mut reported = false;
            loop {
                let guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
                if *guard {
                    return;
                }
                let snapshot = Snapshot {
                    pid: std::process::id(),
                    started_at_ms,
                    updated_at_ms: now_ms(),
                    vcpus,
                    mem_mib,
                    from_guest_bytes: traffic.from_guest.load(Ordering::Relaxed),
                    to_guest_bytes: traffic.to_guest.load(Ordering::Relaxed),
                    cgroup: cgroup.clone(),
                };
                match write(&path, &snapshot) {
                    Ok(()) => reported = false,
                    Err(error) if !reported => {
                        eprintln!("openshell-firecracker-launcher: {error}; retrying");
                        reported = true;
                    }
                    Err(_) => {}
                }
                drop(guard);
                std::thread::sleep(INTERVAL);
            }
        })
    };
    Writer {
        path,
        stopped,
        _thread: thread,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Snapshot {
        Snapshot {
            pid: 4242,
            started_at_ms: 1_000,
            updated_at_ms: 3_000,
            vcpus: 2,
            mem_mib: 2048,
            from_guest_bytes: 10,
            to_guest_bytes: 20,
            cgroup: Some("/sys/fs/cgroup/vms/sb-1".to_string()),
        }
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn the_file_carries_every_field_as_json() {
        let value: serde_json::Value = serde_json::from_str(&sample().to_json()).unwrap();
        assert_eq!(value["pid"], 4242);
        assert_eq!(value["started_at_ms"], 1_000);
        assert_eq!(value["updated_at_ms"], 3_000);
        assert_eq!(value["vcpus"], 2);
        assert_eq!(value["mem_mib"], 2048);
        assert_eq!(value["from_guest_bytes"], 10);
        assert_eq!(value["to_guest_bytes"], 20);
        assert_eq!(value["cgroup"], "/sys/fs/cgroup/vms/sb-1");
    }

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_staging_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_FILE);
        write(&path, &sample()).unwrap();
        let second = Snapshot {
            to_guest_bytes: 99,
            ..sample()
        };
        write(&path, &second).unwrap();

        assert_eq!(read_json(&path)["to_guest_bytes"], 99);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [STATS_FILE]);
    }

    #[test]
    fn the_writer_publishes_live_traffic_until_finished() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_FILE);
        let traffic = Arc::new(Traffic::default());
        traffic.from_guest.store(7, Ordering::Relaxed);
        let writer = spawn(path.clone(), traffic, 1, 512, None);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let value = read_json(&path);
        assert_eq!(value["pid"], std::process::id());
        assert_eq!(value["from_guest_bytes"], 7);
        assert_eq!(value["mem_mib"], 512);
        assert!(value["cgroup"].is_null());

        writer.finish();
        assert!(!path.exists(), "finish removes the file");
    }
}
