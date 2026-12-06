// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::path::Path;

use clap::Parser;
use openshell_driver_firecracker::cgroup;
use openshell_driver_firecracker::metrics::{self, Cgroups};
use openshell_driver_vm::cli;

/// `OpenShell` compute driver that runs sandboxes as Firecracker microVMs.
#[derive(Parser, Debug)]
#[command(name = "openshell-driver-firecracker")]
#[command(version = openshell_driver_vm::VERSION)]
struct Args {
    #[command(flatten)]
    driver: cli::Args,

    /// Serve every sandbox's CPU, memory, disk and vsock figures as
    /// server-sent events at `/v1/sandboxes/metrics` on this address. Loopback
    /// addresses only (the endpoint has no authentication); off when unset.
    #[arg(long, env = "OPENSHELL_VM_FIRECRACKER_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,
}

fn main() -> miette::Result<()> {
    let args = Args::parse();
    // The driver runs this binary as its image-preparation worker too; the
    // worker starts none of the driver's services.
    let metrics_bind = args
        .metrics_bind
        .filter(|_| !args.driver.is_internal_worker());
    let cgroups = metrics_bind.map(|_| prepare_cgroups());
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
        cli::run(args.driver, extras).await
    })
}

/// Give sandbox VMs cgroups of their own, if systemd delegated ours.
fn prepare_cgroups() -> Cgroups {
    let own = match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(own) => own,
        Err(error) => return Cgroups::Unavailable(format!("read /proc/self/cgroup: {error}")),
    };
    let Some(path) = cgroup::own_path(&own) else {
        return Cgroups::Unavailable("the host does not use cgroup v2".to_string());
    };
    let root = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    if !cgroup::is_delegated(&root) {
        return Cgroups::Unavailable(format!(
            "{} is not delegated to the driver (Delegate=yes in its systemd unit)",
            root.display()
        ));
    }
    match cgroup::prepare(&root, std::process::id()) {
        Ok(tree) => Cgroups::Delegated(tree),
        Err(error) => Cgroups::Unavailable(error),
    }
}
