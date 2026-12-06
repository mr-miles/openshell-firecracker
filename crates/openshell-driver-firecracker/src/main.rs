// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::path::Path;

use clap::{Parser, ValueEnum};
use openshell_driver_firecracker::cgroup;
use openshell_driver_firecracker::metrics::{self, Cgroups};
use openshell_driver_vm::cli;

/// `OpenShell` compute driver that runs sandboxes as Firecracker microVMs.
#[derive(Parser, Debug)]
#[command(name = "openshell-driver-firecracker")]
#[command(version = openshell_driver_vm::VERSION)]
struct FirecrackerArgs {
    #[command(flatten)]
    driver: cli::Args,

    /// Serve every sandbox's CPU, memory, disk and vsock figures as
    /// server-sent events at `/v1/sandboxes/metrics` on this address. Loopback
    /// addresses only (the endpoint has no authentication); off when unset.
    #[arg(long, env = "OPENSHELL_VM_FIRECRACKER_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,

    /// `on` (default): give each sandbox VM a cgroup of its own, for exact CPU,
    /// memory and block I/O figures. It assumes the driver's cgroup is delegated
    /// to it (`Delegate=yes` in its systemd unit); if it is not, the driver warns
    /// and reports no CPU, memory or block I/O. `off`: read CPU and memory from
    /// `/proc`. Used only with the metrics endpoint.
    #[arg(
        long,
        env = "OPENSHELL_VM_FIRECRACKER_CGROUPS",
        value_enum,
        default_value_t = Switch::On
    )]
    cgroups: Switch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Switch {
    On,
    Off,
}

fn main() -> miette::Result<()> {
    let args = FirecrackerArgs::parse();
    // The driver runs this binary as its image-preparation worker too; the
    // worker starts none of the driver's services.
    let metrics_bind = args
        .metrics_bind
        .filter(|_| !args.driver.is_internal_worker());
    let cgroups = metrics_bind.map(|_| match args.cgroups {
        Switch::On => prepare_cgroups(),
        Switch::Off => Cgroups::Off,
    });
    if let Some(Cgroups::Delegated(tree)) = &cgroups {
        // SAFETY: no other thread exists yet: the runtime is built below.
        // Launchers inherit the variable and create their VM cgroups there.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var(cgroup::ENV_CGROUP_DIR, &tree.vms);
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| miette::miette!("start the async runtime: {error}"))?;
    runtime.block_on(async move {
        let mut extras = Vec::new();
        if let (Some(addr), Some(cgroups)) = (metrics_bind, cgroups) {
            let listener = metrics::bind(addr)
                .await
                .map_err(|error| miette::miette!("{error}"))?;
            extras.push(metrics::service(listener, cgroups));
        }
        // The driver's future is large; keep it on the heap, not the stack.
        Box::pin(cli::run(args.driver, extras)).await
    })
}

/// Give sandbox VMs cgroups of their own, under this process's cgroup, which
/// is assumed to be delegated to it.
fn prepare_cgroups() -> Cgroups {
    let own = match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(own) => own,
        Err(error) => return Cgroups::Failed(format!("read /proc/self/cgroup: {error}")),
    };
    let Some(path) = cgroup::own_path(&own) else {
        return Cgroups::Failed("the host does not use cgroup v2".to_string());
    };
    let root = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    match cgroup::prepare(&root, std::process::id()) {
        Ok(tree) => Cgroups::Delegated(tree),
        Err(error) => Cgroups::Failed(format!(
            "{error} (is {} delegated to the driver, with Delegate=yes in its systemd unit?)",
            root.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_cgroups_are_on_or_off_and_on_by_default() {
        let parse = |extra: &[&str]| {
            FirecrackerArgs::try_parse_from(
                std::iter::once("openshell-driver-firecracker").chain(extra.iter().copied()),
            )
        };
        assert_eq!(parse(&[]).unwrap().cgroups, Switch::On);
        assert_eq!(parse(&["--cgroups", "on"]).unwrap().cgroups, Switch::On);
        assert_eq!(parse(&["--cgroups", "off"]).unwrap().cgroups, Switch::Off);
        assert!(parse(&["--cgroups", "auto"]).is_err());
    }
}
