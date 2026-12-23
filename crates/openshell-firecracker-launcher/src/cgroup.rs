// SPDX-License-Identifier: Apache-2.0

//! A cgroup of its own for each sandbox VM, so the driver can read the VM's
//! CPU, memory and I/O from the kernel instead of adding up processes.
//!
//! The driver (`openshell-driver-firecracker`) prepares a delegated cgroup v2
//! subtree and names its `vms` directory in [`ENV_CGROUP_DIR`]. Before it starts
//! the jail, the launcher creates `<vms>/<sandbox id>` and moves itself in;
//! the jail shim and Firecracker inherit it. Nothing is limited: the cgroup
//! only measures. Without the variable, or when joining fails, the VM runs
//! where the launcher was and the driver falls back to reading `/proc`.
//!
//! The launcher cannot remove a cgroup it is in, so empty ones are removed by
//! the driver.

use std::path::{Path, PathBuf};

/// The delegated directory the driver creates VM cgroups under.
pub const ENV_CGROUP_DIR: &str = "OPENSHELL_VM_FIRECRACKER_CGROUP_DIR";

/// Move this process into `<dir>/<name>`, creating it if needed, and return
/// its path.
pub fn join(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(format!("invalid cgroup name '{name}'"));
    }
    let cgroup = dir.join(name);
    // The driver removes empty VM cgroups, so one created here can vanish
    // before this process is in it: try twice.
    let mut last_error = String::new();
    for _ in 0..2 {
        match std::fs::create_dir(&cgroup) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("create cgroup {}: {error}", cgroup.display())),
        }
        match std::fs::write(cgroup.join("cgroup.procs"), std::process::id().to_string()) {
            Ok(()) => return Ok(cgroup),
            Err(error) => {
                last_error = format!("join cgroup {}: {error}", cgroup.display());
            }
        }
    }
    Err(last_error)
}

/// The VM cgroup directory from the environment, if the driver set one.
pub fn dir_from_env() -> Option<PathBuf> {
    std::env::var_os(ENV_CGROUP_DIR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_writes_this_process_into_the_named_cgroup() {
        // A plain directory stands in for cgroupfs: it accepts the write.
        let dir = tempfile::tempdir().unwrap();
        let cgroup = join(dir.path(), "sb-1").unwrap();
        assert_eq!(cgroup, dir.path().join("sb-1"));
        assert_eq!(
            std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap(),
            std::process::id().to_string()
        );
        // A second launch of the same sandbox reuses the directory.
        assert_eq!(join(dir.path(), "sb-1").unwrap(), cgroup);
    }

    #[test]
    fn names_cannot_leave_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["", "..", ".hidden", "a/b"] {
            assert!(join(dir.path(), name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = join(&dir.path().join("absent"), "sb-1").unwrap_err();
        assert!(error.contains("create cgroup"), "{error}");
    }
}
