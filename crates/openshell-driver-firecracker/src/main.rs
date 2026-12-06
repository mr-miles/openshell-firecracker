// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;

use clap::Parser;
use openshell_driver_firecracker::metrics;
use openshell_driver_vm::cli;

/// `OpenShell` compute driver that runs sandboxes as Firecracker microVMs.
#[derive(Parser, Debug)]
#[command(name = "openshell-driver-firecracker")]
#[command(version = openshell_driver_vm::VERSION)]
struct Args {
    #[command(flatten)]
    driver: cli::Args,

    /// Serve every sandbox's CPU, memory, disk and network figures as
    /// server-sent events at `/v1/sandboxes/metrics` on this address. Loopback
    /// addresses only (the endpoint has no authentication); off when unset.
    #[arg(long, env = "OPENSHELL_VM_FIRECRACKER_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> miette::Result<()> {
    let args = Args::parse();
    let mut extras = Vec::new();
    if let Some(addr) = args.metrics_bind {
        let listener = metrics::bind(addr)
            .await
            .map_err(|error| miette::miette!("{error}"))?;
        extras.push(metrics::service(listener));
    }
    cli::run(args.driver, extras).await
}
