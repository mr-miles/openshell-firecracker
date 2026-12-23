// SPDX-License-Identifier: Apache-2.0

//! The `openshell-driver-firecracker` executable.
//!
//! It owns its process: it serves the gateway's compute-driver socket, decides when to
//! drain on a signal, and owns the state of the Firecracker instances (the metrics
//! service reads it). It uses `OpenShell`'s VM driver as a library to set sandboxes up, boot
//! them and shut them down: `VmDriver` is the `ComputeDriver` it serves, and the driver's
//! own command line (`cli::Args`) is part of this one.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use miette::{IntoDiagnostic, Result};
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_driver_firecracker::capabilities::EnforcesResourceLimits;
use openshell_driver_firecracker::cgroup;
use openshell_driver_firecracker::metrics::{self, Cgroups};
use openshell_driver_firecracker::view::{self, REGISTRY_ENV, ViewSource};
use openshell_driver_vm::cli::listener::{
    AuthenticatedUnixIncoming, prepare_compute_driver_socket, restrict_socket_permissions,
    shutdown_signal,
};
use openshell_driver_vm::cli::{self, ListenMode};
use openshell_driver_vm::{VmDriver, procguard};
use tokio::net::UnixListener;

/// `OpenShell` compute driver that runs sandboxes as Firecracker microVMs.
#[derive(Parser, Debug)]
#[command(name = "openshell-driver-firecracker")]
#[command(version = openshell_core::VERSION)]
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

fn main() -> Result<()> {
    let args = FirecrackerArgs::parse();
    // The driver runs this binary as its image-preparation worker too; a worker
    // starts none of the driver's services.
    let serving = !args.driver.is_internal_worker();
    let metrics_bind = args.metrics_bind.filter(|_| serving);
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
    // Launchers register here, so the metrics service knows where each one runs.
    let registry_dir = match metrics_bind {
        Some(_) => {
            let config = args
                .driver
                .driver_config()
                .map_err(|error| miette::miette!("{error}"))?;
            Some(config.state_dir.join("firecracker/launchers"))
        }
        None => None,
    };
    if let Some(dir) = &registry_dir {
        std::fs::create_dir_all(dir)
            .map_err(|error| miette::miette!("create {}: {error}", dir.display()))?;
        // SAFETY: as above, the runtime is not built yet.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var(REGISTRY_ENV, dir);
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| miette::miette!("start the async runtime: {error}"))?;
    runtime.block_on(Box::pin(run(args, metrics_bind, cgroups, registry_dir)))
}

async fn run(
    args: FirecrackerArgs,
    metrics_bind: Option<SocketAddr>,
    cgroups: Option<Cgroups>,
    registry_dir: Option<PathBuf>,
) -> Result<()> {
    if let Some(result) = cli::run_internal_mode(&args.driver).await {
        return result;
    }
    let _tracing = args.driver.install_tracing();
    let listen_mode = args
        .driver
        .listen_mode()
        .map_err(|error| miette::miette!("{error}"))?;

    // If the gateway is killed we die with it, rather than keep VMs alive for nobody.
    if let Err(error) = procguard::die_with_parent() {
        tracing::warn!(%error, "procguard arm failed; gateway crashes may orphan this driver");
    }
    let host_supervisor = openshell_driver_vm::driver::require_host_supervisor_from_env()
        .map_err(|error| miette::miette!("{error}"))?;

    let config = args
        .driver
        .driver_config()
        .map_err(|error| miette::miette!("{error}"))?;
    let driver = VmDriver::new(config)
        .await
        .map_err(|error| miette::miette!("{error}"))?
        .with_host_supervisor_command(host_supervisor, Vec::new());

    let metrics_task = match (metrics_bind, cgroups, registry_dir) {
        (Some(addr), Some(cgroups), Some(registry_dir)) => {
            let listener = metrics::bind(addr)
                .await
                .map_err(|error| miette::miette!("{error}"))?;
            Some(tokio::spawn(metrics::serve(
                listener,
                cgroups,
                view_source(driver.clone(), registry_dir),
            )))
        }
        _ => None,
    };

    let result = serve(driver.clone(), listen_mode).await;
    if let Some(task) = metrics_task {
        task.abort();
    }
    driver.remove_socket_root();
    result
}

/// Serve the gateway until a signal asks for the end.
///
/// On SIGTERM or Ctrl-C the VMs are stopped in order first (see `VmDriver::shutdown`), so a
/// restart of this service relaunches the sandboxes with their disks flushed. The server
/// stops accepting once they are down; its open watch streams end with them.
async fn serve(driver: VmDriver, listen_mode: ListenMode) -> Result<()> {
    let shutdown = {
        let driver = driver.clone();
        async move {
            shutdown_signal().await;
            driver.shutdown().await;
        }
    };
    let service = || {
        tonic::transport::Server::builder()
            .layer(openshell_otel::compute_driver_rpc_layer())
            .add_service(ComputeDriverServer::new(EnforcesResourceLimits(
                driver.clone(),
            )))
    };
    match listen_mode {
        ListenMode::Unix {
            socket_path,
            expected_peer_pid,
        } => {
            prepare_compute_driver_socket(&socket_path)
                .map_err(|error| miette::miette!("{error}"))?;
            tracing::info!(socket = %socket_path.display(), "Starting the Firecracker compute driver");
            let listener = UnixListener::bind(&socket_path).into_diagnostic()?;
            restrict_socket_permissions(&socket_path)
                .map_err(|error| miette::miette!("{error}"))?;
            let result = service()
                .serve_with_incoming_shutdown(
                    AuthenticatedUnixIncoming::new(listener, expected_peer_pid),
                    shutdown,
                )
                .await
                .into_diagnostic();
            let _ = std::fs::remove_file(&socket_path);
            result
        }
        ListenMode::Tcp(bind_address) => {
            tracing::info!(address = %bind_address, "Starting the unauthenticated dev compute driver");
            service()
                .serve_with_shutdown(bind_address, shutdown)
                .await
                .into_diagnostic()
        }
    }
}

/// Where the metrics service learns which sandboxes exist and where their launchers run:
/// the driver's list (the call the gateway makes) joined with the launchers' records.
fn view_source(driver: VmDriver, registry_dir: PathBuf) -> ViewSource {
    use openshell_core::proto::compute::v1::ListSandboxesRequest;
    use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriver;
    let driver = Arc::new(driver);
    let registry_dir = Arc::new(registry_dir);
    Box::new(move || {
        let driver = Arc::clone(&driver);
        let registry_dir = Arc::clone(&registry_dir);
        Box::pin(async move {
            let sandboxes = match <VmDriver as ComputeDriver>::list_sandboxes(
                &driver,
                tonic::Request::new(ListSandboxesRequest {}),
            )
            .await
            {
                Ok(response) => response.into_inner().sandboxes,
                Err(status) => {
                    tracing::warn!(%status, "listing sandboxes for the metrics failed");
                    return Vec::new();
                }
            };
            tokio::task::spawn_blocking(move || {
                let records = view::read_records(&registry_dir);
                view::join(&sandboxes, &records, view::process_exists)
            })
            .await
            .unwrap_or_default()
        })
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
