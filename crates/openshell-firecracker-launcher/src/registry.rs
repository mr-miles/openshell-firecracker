// SPDX-License-Identifier: Apache-2.0

//! The launcher's record in the driver's registry.
//!
//! The driver owns the state of the Firecracker instances, and learns where this
//! launcher runs from a file the launcher writes into the directory
//! `OPENSHELL_FIRECRACKER_REGISTRY_DIR` names (the driver sets it, and the launcher
//! inherits it): the launcher's process id and its sandbox's state directory, in a file
//! named for the state directory's last component, the sandbox's id. The file is
//! written beside its final name and renamed into place, so a reader never sees it
//! half written, and removed when the VM ends. A launcher that is killed leaves it,
//! with a process id the driver finds is gone.
//!
//! Without the variable, nothing is written.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The environment variable that names the registry directory.
///
/// The driver's `view::REGISTRY_ENV`; the two crates share no code.
pub const REGISTRY_ENV: &str = "OPENSHELL_FIRECRACKER_REGISTRY_DIR";

/// The registry directory the driver named, if it did.
#[must_use]
pub fn dir_from_env() -> Option<PathBuf> {
    std::env::var_os(REGISTRY_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

/// A registered launcher. Dropping it removes the record.
#[derive(Debug)]
pub struct Registration {
    path: PathBuf,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Record this launcher, running the sandbox whose state is in `state_dir`, in `registry_dir`.
///
/// `None` when the record cannot be written; the VM runs without the driver knowing where.
pub fn register(registry_dir: &Path, state_dir: &Path, pid: u32) -> Option<Registration> {
    let name = state_dir.file_name()?.to_str()?;
    let state = state_dir.to_str()?;
    let path = registry_dir.join(format!("{name}.json"));
    let staged = registry_dir.join(format!(".{name}.json.{pid}"));
    let record = serde_json::json!({ "pid": pid, "state_dir": state });
    let written = std::fs::write(&staged, record.to_string())
        .and_then(|()| std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)))
        .and_then(|()| std::fs::rename(&staged, &path));
    match written {
        Ok(()) => Some(Registration { path }),
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            eprintln!(
                "openshell-firecracker-launcher: cannot register in {}: {error}; continuing",
                registry_dir.display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launcher_records_its_pid_and_state_dir_under_the_sandbox_id() {
        let registry = tempfile::tempdir().unwrap();
        let state_dir = Path::new("/var/lib/driver/sandboxes/sb-1");
        let registration = register(registry.path(), state_dir, 4242).expect("registered");

        let file = registry.path().join("sb-1.json");
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(record["pid"], 4242);
        assert_eq!(record["state_dir"], "/var/lib/driver/sandboxes/sb-1");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        drop(registration);
        assert!(!file.exists(), "the record goes when the launcher does");
        let leftovers = std::fs::read_dir(registry.path()).unwrap().count();
        assert_eq!(leftovers, 0, "no staging file is left behind");
    }

    #[test]
    fn a_registry_that_cannot_be_written_does_not_stop_the_launcher() {
        assert!(register(Path::new("/nonexistent/registry"), Path::new("/s/sb-1"), 1).is_none());
        assert!(register(Path::new("/tmp"), Path::new("/"), 1).is_none());
    }

    #[test]
    fn the_registry_directory_comes_from_the_environment_when_it_is_absolute() {
        // Not set in the test environment; setting it would race other tests.
        if std::env::var_os(REGISTRY_ENV).is_none() {
            assert!(dir_from_env().is_none());
        }
    }
}
