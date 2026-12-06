// SPDX-License-Identifier: Apache-2.0

//! A cgroup of its own for each sandbox VM, for exact CPU, memory and I/O.
//!
//! When systemd delegates the driver's cgroup to it (`Delegate=yes` in the
//! unit), the driver turns it into:
//!
//! ```text
//! <service cgroup>/          controllers enabled for its children
//!   driver/                  the driver and its helpers
//!   vms/                     controllers enabled for its children
//!     <sandbox id>/          one VM: launcher, jail shim, Firecracker
//! ```
//!
//! The driver moves itself into `driver/` (a cgroup with children cannot hold
//! processes) and names `vms/` to its launchers in `ENV_CGROUP_DIR`; each
//! launcher creates its VM's cgroup and joins it before starting the VM.
//! Nothing is limited: the cgroups only measure. A launcher cannot remove the
//! cgroup it is in, so the driver removes VM cgroups that are empty.
//!
//! Without delegation (no systemd, an older systemd, or a driver started by
//! hand) nothing changes and metrics come from `/proc`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Names the `vms/` directory to the launchers (the launcher's
/// `cgroup::ENV_CGROUP_DIR`; the two crates share no code).
pub const ENV_CGROUP_DIR: &str = "OPENSHELL_VM_FIRECRACKER_CGROUP_DIR";

/// The controllers enabled for VM cgroups, where the delegation has them.
const CONTROLLERS: [&str; 4] = ["cpu", "memory", "io", "pids"];

/// The prepared subtree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// The directory VM cgroups are created in.
    pub vms: PathBuf,
}

/// This process's cgroup v2 path, from the text of `/proc/self/cgroup`.
pub fn own_path(proc_self_cgroup: &str) -> Option<&str> {
    proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
        .filter(|path| path.starts_with('/'))
}

/// Whether systemd delegated `cgroup` (it marks a delegated cgroup with the
/// `user.delegate` extended attribute).
pub fn is_delegated(cgroup: &Path) -> bool {
    let mut value = [0_u8; 8];
    rustix::fs::getxattr(cgroup, "user.delegate", &mut value)
        .is_ok_and(|len| value.get(..len) == Some(b"1".as_slice()))
}

/// Turn the delegated cgroup `root` into the layout above, moving the process
/// `pid` into `driver/`.
pub fn prepare(root: &Path, pid: u32) -> Result<Tree, String> {
    let driver = root.join("driver");
    let vms = root.join("vms");
    create_dir(&driver)?;
    write(&driver.join("cgroup.procs"), &pid.to_string())?;

    let available = std::fs::read_to_string(root.join("cgroup.controllers")).map_err(|error| {
        format!(
            "read {}: {error}",
            root.join("cgroup.controllers").display()
        )
    })?;
    let enable = enable_line(&available);
    if !enable.is_empty() {
        write(&root.join("cgroup.subtree_control"), &enable)?;
    }
    create_dir(&vms)?;
    if !enable.is_empty() {
        write(&vms.join("cgroup.subtree_control"), &enable)?;
    }
    Ok(Tree { vms })
}

/// `+cpu +memory ...` for the wanted controllers that `available` lists.
fn enable_line(available: &str) -> String {
    let available: HashSet<&str> = available.split_whitespace().collect();
    CONTROLLERS
        .iter()
        .filter(|controller| available.contains(*controller))
        .map(|controller| format!("+{controller}"))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Tree {
    /// Remove the VM cgroups not named in `keep` that are empty. A cgroup
    /// with processes in it cannot be removed, so a live VM is never touched.
    pub fn remove_empty(&self, keep: &HashSet<&str>) {
        let Ok(entries) = std::fs::read_dir(&self.vms) else {
            return;
        };
        for entry in entries.flatten() {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let name = entry.file_name();
            if is_dir && !name.to_str().is_some_and(|name| keep.contains(name)) {
                let _ = std::fs::remove_dir(entry.path());
            }
        }
    }

    /// Whether `cgroup` is a VM cgroup of this tree.
    pub fn contains(&self, cgroup: &Path) -> bool {
        cgroup.parent() == Some(self.vms.as_path())
    }
}

fn create_dir(path: &Path) -> Result<(), String> {
    match std::fs::create_dir(path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(format!("create {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

fn write(path: &Path, value: &str) -> Result<(), String> {
    std::fs::write(path, value).map_err(|error| format!("write {}: {error}", path.display()))
}

/// What a VM cgroup has used. A figure its controllers do not provide is
/// `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// CPU time of every process in it, in microseconds.
    pub cpu_usec: Option<u64>,
    /// Anonymous memory: for a VM, mostly the guest memory it has touched.
    /// Page cache from disk I/O is left out.
    pub memory_bytes: Option<u64>,
    pub block_read_bytes: Option<u64>,
    pub block_write_bytes: Option<u64>,
}

/// Read the usage of the cgroup at `dir`, or `None` if it is gone.
pub fn usage(dir: &Path) -> Option<Usage> {
    let cpu = std::fs::read_to_string(dir.join("cpu.stat")).ok()?;
    let memory = std::fs::read_to_string(dir.join("memory.stat")).ok();
    let io = std::fs::read_to_string(dir.join("io.stat")).ok();
    let (block_read_bytes, block_write_bytes) = io.as_deref().map(parse_io_stat).unzip();
    Some(Usage {
        cpu_usec: stat_value(&cpu, "usage_usec"),
        memory_bytes: memory
            .as_deref()
            .and_then(|memory| stat_value(memory, "anon")),
        block_read_bytes,
        block_write_bytes,
    })
}

/// The value of `key` in a flat-keyed file such as `cpu.stat`.
fn stat_value(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse().ok()).flatten()
    })
}

/// Total bytes read and written over every device in `io.stat`.
fn parse_io_stat(text: &str) -> (u64, u64) {
    let mut totals = (0_u64, 0_u64);
    for field in text.split_whitespace() {
        if let Some(value) = field.strip_prefix("rbytes=") {
            totals.0 += value.parse().unwrap_or(0);
        } else if let Some(value) = field.strip_prefix("wbytes=") {
            totals.1 += value.parse().unwrap_or(0);
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_own_path_is_the_v2_entry() {
        assert_eq!(
            own_path("0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.service\n"),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice/x.service")
        );
        assert_eq!(
            own_path("12:memory:/x\n1:name=systemd:/x\n"),
            None,
            "cgroup v1"
        );
        assert_eq!(own_path("0::\n"), None);
    }

    #[test]
    fn only_available_controllers_are_enabled() {
        assert_eq!(
            enable_line("cpuset cpu io memory hugetlb pids"),
            "+cpu +memory +io +pids"
        );
        assert_eq!(enable_line("memory pids"), "+memory +pids");
        assert_eq!(enable_line(""), "");
    }

    #[test]
    fn preparing_moves_the_driver_and_enables_controllers() {
        // Plain directories stand in for cgroupfs, which creates the control
        // files of a new cgroup itself.
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        let tree = prepare(root.path(), 4242).unwrap();

        assert_eq!(tree.vms, root.path().join("vms"));
        let read = |path: &str| std::fs::read_to_string(root.path().join(path)).unwrap();
        assert_eq!(read("driver/cgroup.procs"), "4242");
        assert_eq!(read("cgroup.subtree_control"), "+cpu +memory +pids");
        assert_eq!(read("vms/cgroup.subtree_control"), "+cpu +memory +pids");
        // Preparing again, after a driver restart, is fine.
        prepare(root.path(), 4243).unwrap();
    }

    #[test]
    fn only_unwanted_empty_vm_cgroups_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let tree = Tree {
            vms: root.path().to_path_buf(),
        };
        for name in ["live", "gone", "busy"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        // cgroupfs refuses to remove a cgroup with processes; a non-empty
        // directory is refused the same way.
        std::fs::write(root.path().join("busy/cgroup.procs"), "1").unwrap();

        tree.remove_empty(&HashSet::from(["live"]));
        assert!(root.path().join("live").exists());
        assert!(!root.path().join("gone").exists());
        assert!(root.path().join("busy").exists());
        assert!(tree.contains(&root.path().join("live")));
        assert!(!tree.contains(Path::new("/sys/fs/cgroup/elsewhere/live")));
    }

    #[test]
    fn usage_is_read_from_the_controllers_files() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write(
            "cpu.stat",
            "usage_usec 2500000\nuser_usec 2000000\nsystem_usec 500000\n",
        );
        write(
            "memory.stat",
            "anon 734003200\nfile 99999999\nkernel 1000\n",
        );
        write(
            "io.stat",
            "8:0 rbytes=1000 wbytes=4000 rios=1 wios=2 dbytes=0 dios=0\n259:0 rbytes=24 wbytes=96 rios=1 wios=1\n",
        );
        assert_eq!(
            usage(dir.path()),
            Some(Usage {
                cpu_usec: Some(2_500_000),
                memory_bytes: Some(734_003_200),
                block_read_bytes: Some(1024),
                block_write_bytes: Some(4096),
            })
        );

        std::fs::remove_file(dir.path().join("memory.stat")).unwrap();
        std::fs::remove_file(dir.path().join("io.stat")).unwrap();
        let cpu_only = usage(dir.path()).unwrap();
        assert_eq!(
            (cpu_only.memory_bytes, cpu_only.block_read_bytes),
            (None, None)
        );
        assert_eq!(usage(&dir.path().join("absent")), None);
    }
}
