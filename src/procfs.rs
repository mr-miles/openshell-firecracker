// SPDX-License-Identifier: Apache-2.0

//! The host's processes, read from `/proc`.
//!
//! Only what metrics need: each process's parent, CPU time and resident
//! memory.
//!
//! A sandbox's cost on the host is its VM launcher's whole process tree: the
//! launcher, the jail shim and Firecracker, whose `vCPU` threads run the guest.
//! Every process is found by scanning `/proc`, so nothing depends on the
//! kernel's optional `children` files.

use std::collections::HashMap;
use std::path::Path;

/// One process, as read from `/proc/<pid>/stat` and `/proc/<pid>/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    pub parent: u32,
    /// User plus system CPU time of all its threads, in clock ticks.
    pub cpu_ticks: u64,
    /// Resident memory, when the kernel reports it (not for kernel threads).
    pub rss_bytes: Option<u64>,
}

/// A snapshot of the processes on the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessTable {
    processes: HashMap<u32, Process>,
}

/// Totals over one process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeUsage {
    pub cpu_ticks: u64,
    pub rss_bytes: u64,
}

impl ProcessTable {
    /// Read every process under `proc_root` (normally `/proc`).
    ///
    /// Processes that exit while being read are skipped.
    pub fn read(proc_root: &Path) -> std::io::Result<Self> {
        let mut processes = HashMap::new();
        for entry in std::fs::read_dir(proc_root)? {
            let Ok(entry) = entry else { continue };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some((parent, cpu_ticks)) = parse_stat(&stat) else {
                continue;
            };
            let rss_bytes = std::fs::read_to_string(entry.path().join("status"))
                .ok()
                .and_then(|status| parse_status_rss(&status));
            processes.insert(
                pid,
                Process {
                    parent,
                    cpu_ticks,
                    rss_bytes,
                },
            );
        }
        Ok(Self { processes })
    }

    /// Totals for `root` and all its descendants, or `None` when `root` is
    /// not running.
    pub fn tree_usage(&self, root: u32) -> Option<TreeUsage> {
        let root_process = self.processes.get(&root)?;
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, process) in &self.processes {
            children.entry(process.parent).or_default().push(pid);
        }
        let mut usage = TreeUsage {
            cpu_ticks: root_process.cpu_ticks,
            rss_bytes: root_process.rss_bytes.unwrap_or(0),
        };
        let mut pending = children.get(&root).cloned().unwrap_or_default();
        while let Some(pid) = pending.pop() {
            if pid == root {
                continue;
            }
            if let Some(process) = self.processes.get(&pid) {
                usage.cpu_ticks += process.cpu_ticks;
                usage.rss_bytes += process.rss_bytes.unwrap_or(0);
            }
            if let Some(grandchildren) = children.get(&pid) {
                pending.extend(grandchildren);
            }
        }
        Some(usage)
    }
}

#[cfg(test)]
impl FromIterator<(u32, Process)> for ProcessTable {
    fn from_iter<T: IntoIterator<Item = (u32, Process)>>(iter: T) -> Self {
        Self {
            processes: iter.into_iter().collect(),
        }
    }
}

/// The parent pid and `utime + stime` from a `/proc/<pid>/stat` line.
///
/// The command name (field 2) is in parentheses and may itself contain spaces
/// and parentheses, so fields are counted from the last `)`.
pub fn parse_stat(stat: &str) -> Option<(u32, u64)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state, ppid, ..., utime (14th field overall), stime (15th).
    let parent = fields.get(1)?.parse().ok()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((parent, utime + stime))
}

/// `VmRSS` from `/proc/<pid>/status`, in bytes.
pub fn parse_status_rss(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut parts = line.split_whitespace();
    let value: u64 = parts.next()?.parse().ok()?;
    match parts.next() {
        Some("kB") => value.checked_mul(1024),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat_line(pid: u32, name: &str, parent: u32, utime: u64, stime: u64) -> String {
        format!(
            "{pid} ({name}) S {parent} {pid} {pid} 0 -1 4194560 100 0 0 0 {utime} {stime} 0 0 20 0 3 0 12345 1000000 200 \
             18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 1 0 0 0 0 0"
        )
    }

    #[test]
    fn stat_fields_are_counted_from_the_last_parenthesis() {
        let line = stat_line(42, "fire (cracker) x", 7, 150, 50);
        assert_eq!(parse_stat(&line), Some((7, 200)));
        assert_eq!(parse_stat("42 (short) S"), None);
        assert_eq!(parse_stat("not a stat line"), None);
    }

    #[test]
    fn rss_is_read_in_kilobytes() {
        let status = "Name:\tfirecracker\nVmPeak:\t  9000 kB\nVmRSS:\t   2048 kB\nThreads:\t3\n";
        assert_eq!(parse_status_rss(status), Some(2048 * 1024));
        assert_eq!(parse_status_rss("Name:\tkthreadd\n"), None);
        assert_eq!(parse_status_rss("VmRSS:\t12 MB\n"), None);
    }

    fn process(parent: u32, cpu_ticks: u64, rss_kib: Option<u64>) -> Process {
        Process {
            parent,
            cpu_ticks,
            rss_bytes: rss_kib.map(|kib| kib * 1024),
        }
    }

    #[test]
    fn a_tree_sums_the_root_and_every_descendant_only() {
        let table: ProcessTable = [
            (1, process(0, 1_000, Some(10))),
            // The launcher, its jail shim and Firecracker.
            (100, process(1, 5, Some(4))),
            (101, process(100, 1, Some(2))),
            (102, process(101, 300, Some(1000))),
            // A sibling of the launcher is not part of its tree.
            (200, process(1, 7, Some(8))),
            // A kernel thread without memory figures.
            (103, process(102, 2, None)),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            table.tree_usage(100),
            Some(TreeUsage {
                cpu_ticks: 308,
                rss_bytes: 1006 * 1024,
            })
        );
        assert_eq!(table.tree_usage(999), None, "a launcher that is gone");
    }

    #[test]
    fn processes_are_read_from_a_proc_tree() {
        let root = tempfile::tempdir().unwrap();
        let add = |pid: u32, stat: String, status: Option<&str>| {
            let dir = root.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("stat"), stat).unwrap();
            if let Some(status) = status {
                std::fs::write(dir.join("status"), status).unwrap();
            }
        };
        add(
            10,
            stat_line(10, "launcher", 1, 3, 2),
            Some("VmRSS:\t100 kB\n"),
        );
        add(
            11,
            stat_line(11, "firecracker", 10, 40, 10),
            Some("VmRSS:\t900 kB\n"),
        );
        add(12, "garbage".to_string(), None);
        std::fs::create_dir(root.path().join("self")).unwrap();
        std::fs::write(root.path().join("uptime"), "1.0 1.0").unwrap();

        let table = ProcessTable::read(root.path()).unwrap();
        assert_eq!(
            table.tree_usage(10),
            Some(TreeUsage {
                cpu_ticks: 55,
                rss_bytes: 1000 * 1024,
            })
        );
        assert_eq!(
            table.tree_usage(12),
            None,
            "unparseable entries are skipped"
        );
    }
}
