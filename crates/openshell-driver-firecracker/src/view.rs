// SPDX-License-Identifier: Apache-2.0

//! What the plugin knows about each sandbox.
//!
//! The plugin owns the Firecracker instances, so it keeps its own picture of them. The
//! driver says which sandboxes exist, with their names, workspaces and conditions
//! (`ListSandboxes`, the same call the gateway makes). Each launcher says where its
//! sandbox's state directory is and what its process id is, by writing a
//! [`LauncherRecord`] into the registry directory the plugin names in
//! [`REGISTRY_ENV`], which the launcher inherits from the driver. [`join`] puts the two
//! together.
//!
//! A record belongs to the sandbox whose id is the last component of the record's
//! `state_dir`: the driver keeps a sandbox's state in a directory named for its id.

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use openshell_core::proto::compute::v1::DriverSandbox;
use serde::{Deserialize, Serialize};

/// The environment variable that names the directory launchers register in.
///
/// The plugin sets it before the driver starts, so every launcher inherits it. The launcher
/// does nothing when it is unset.
pub const REGISTRY_ENV: &str = "OPENSHELL_FIRECRACKER_REGISTRY_DIR";

/// What a launcher records about the VM it runs.
///
/// The launcher's `registry::Record`; the two crates share no code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherRecord {
    /// The launcher's process id.
    pub pid: u32,
    /// The sandbox's state directory, where the launcher writes its stats file.
    pub state_dir: PathBuf,
}

/// A read-only view of one sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxView {
    pub id: String,
    pub name: String,
    pub workspace: String,
    /// `running` while its VM launcher runs, else `stopped`, or the reason of
    /// its latest condition (`Starting`, `ProcessExited`, ...). Readiness of the
    /// workload itself is the gateway's to report.
    pub state: String,
    /// The sandbox's state directory. Where the launcher has not registered, the
    /// directory the driver would use is unknown, so this is empty.
    pub state_dir: PathBuf,
    /// The VM launcher's process id while one is running.
    pub launcher_pid: Option<u32>,
}

/// Where the views come from, called for each reading.
pub type ViewSource = Box<dyn Fn() -> BoxFuture<'static, Vec<SandboxView>> + Send + Sync>;

/// The records in `registry_dir`, skipping any that cannot be read.
pub fn read_records(registry_dir: &Path) -> Vec<LauncherRecord> {
    let Ok(entries) = std::fs::read_dir(registry_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect()
}

/// One view per sandbox the driver lists.
///
/// A record whose process `is_alive` is the sandbox's running launcher.
pub fn join(
    sandboxes: &[DriverSandbox],
    records: &[LauncherRecord],
    is_alive: impl Fn(u32) -> bool,
) -> Vec<SandboxView> {
    sandboxes
        .iter()
        .map(|sandbox| {
            let record = records.iter().find(|record| {
                record.state_dir.file_name().and_then(|name| name.to_str()) == Some(&sandbox.id)
            });
            let launcher_pid = record.map(|record| record.pid).filter(|&pid| is_alive(pid));
            let state_dir = record.map(|record| record.state_dir.clone());
            let condition = sandbox
                .status
                .as_ref()
                .and_then(|status| status.conditions.first());
            let state = match condition {
                Some(c) if c.r#type == "Stopped" && c.status == "True" => "stopped".to_string(),
                _ if launcher_pid.is_some() => "running".to_string(),
                Some(c) if !c.reason.is_empty() => c.reason.clone(),
                _ => "unknown".to_string(),
            };
            SandboxView {
                id: sandbox.id.clone(),
                name: sandbox.name.clone(),
                workspace: sandbox.workspace.clone(),
                state,
                state_dir: state_dir.unwrap_or_default(),
                launcher_pid,
            }
        })
        .collect()
}

/// Whether a process with this id exists.
pub fn process_exists(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_core::proto::compute::v1::{DriverSandboxStatus, SandboxCondition};

    fn sandbox(id: &str, condition: Option<(&str, &str, &str)>) -> DriverSandbox {
        DriverSandbox {
            id: id.to_string(),
            name: format!("{id}-name"),
            workspace: "team".to_string(),
            status: condition.map(|(kind, status, reason)| DriverSandboxStatus {
                conditions: vec![SandboxCondition {
                    r#type: kind.to_string(),
                    status: status.to_string(),
                    reason: reason.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn record(id: &str, pid: u32) -> LauncherRecord {
        LauncherRecord {
            pid,
            state_dir: PathBuf::from("/state/sandboxes").join(id),
        }
    }

    #[test]
    fn a_live_launcher_makes_its_sandbox_running_with_its_state_dir() {
        let views = join(
            &[sandbox("sb-1", Some(("Ready", "False", "Starting")))],
            &[record("sb-1", 7)],
            |_| true,
        );
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id, "sb-1");
        assert_eq!(views[0].name, "sb-1-name");
        assert_eq!(views[0].workspace, "team");
        assert_eq!(views[0].state, "running");
        assert_eq!(views[0].launcher_pid, Some(7));
        assert_eq!(views[0].state_dir, PathBuf::from("/state/sandboxes/sb-1"));
    }

    #[test]
    fn a_record_whose_process_is_gone_is_not_a_running_launcher() {
        let views = join(
            &[sandbox("sb-1", Some(("Ready", "False", "ProcessExited")))],
            &[record("sb-1", 7)],
            |_| false,
        );
        assert_eq!(views[0].launcher_pid, None);
        assert_eq!(views[0].state, "ProcessExited");
        // The directory is still known, for the sandbox's last figures.
        assert_eq!(views[0].state_dir, PathBuf::from("/state/sandboxes/sb-1"));
    }

    #[test]
    fn a_stopped_sandbox_is_stopped_whatever_a_stale_record_says() {
        let views = join(
            &[sandbox("sb-1", Some(("Stopped", "True", "ComputeStopped")))],
            &[record("sb-1", 7)],
            |_| true,
        );
        assert_eq!(views[0].state, "stopped");
    }

    #[test]
    fn a_sandbox_without_a_record_or_condition_is_unknown_and_has_no_state_dir() {
        let views = join(&[sandbox("sb-1", None)], &[record("sb-2", 7)], |_| true);
        assert_eq!(views[0].state, "unknown");
        assert_eq!(views[0].launcher_pid, None);
        assert_eq!(views[0].state_dir, PathBuf::new());
    }

    #[test]
    fn records_are_matched_by_the_sandbox_id_not_by_a_prefix() {
        let views = join(
            &[sandbox("sb-1", None), sandbox("sb-10", None)],
            &[record("sb-10", 7)],
            |_| true,
        );
        assert_eq!(views[0].launcher_pid, None);
        assert_eq!(views[1].launcher_pid, Some(7));
    }

    #[test]
    fn records_are_read_from_json_files_and_unreadable_ones_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sb-1.json"),
            serde_json::to_vec(&record("sb-1", 7)).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.path().join("sb-2.json"), b"not json").unwrap();
        std::fs::write(dir.path().join("note.txt"), b"ignored").unwrap();

        assert_eq!(read_records(dir.path()), vec![record("sb-1", 7)]);
        assert!(read_records(&dir.path().join("absent")).is_empty());
    }

    #[test]
    fn this_process_exists_and_an_unused_pid_does_not() {
        assert!(process_exists(std::process::id()));
        assert!(!process_exists(u32::MAX));
    }
}
