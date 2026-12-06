// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One host supervisor shared by every sandbox of this driver (not in
//! upstream).
//!
//! With `shared_supervisor` on, the driver runs one `openshell-supervisor
//! --mode=shared` process instead of one supervisor per VM. Upstream, a
//! shared supervisor takes its sandbox instances from the gateway over the
//! private `openshell.supervisor.host.v1` stream, which the gateway serves
//! only for its in-process Kubernetes driver. Here the driver serves that
//! stream itself on a private Unix socket, so the gateway is unchanged and
//! sees the same per-sandbox supervisor sessions as with dedicated
//! supervisors:
//!
//! - The driver's [`SupervisorHostController`] is a pool of one member: this
//!   host. The driver hands it the complete pool view every time a sandbox
//!   starts or stops; nothing is durable, since the driver stops every VM
//!   when it stops.
//! - Each sandbox's launch material is built from the same gateway-issued
//!   launch credentials a dedicated supervisor receives, with the same
//!   runtime-initiated Unix control socket. The supervisor listens on it for
//!   as long as it hosts the sandbox, so the guest side is exactly that of a
//!   dedicated supervisor. The host dials the real gateway for every sandbox
//!   session (`HostAccepted.peer_endpoint`).
//! - A route keys each sandbox on the supervisor. It never goes on the wire.
//!
//! This needs a supervisor that dials a `unix:` assignment endpoint and
//! serves a sandbox on its own socket (the fork's `patched` branch, from
//! `feat/shared-host-unix/mr-miles`).
//!
//! What it does not do: move a sandbox to another supervisor. Takeover needs
//! a gateway-signed grant, so a crashed shared supervisor loses every VM it
//! supervised; the driver stops them and starts a new supervisor for the
//! next launches.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use openshell_core::proto::supervisor_host::v1::supervisor_host_server::{
    SupervisorHost, SupervisorHostServer,
};
use openshell_core::proto::supervisor_host::v1::{
    HostGatewayMessage, HostMessage, RegisterSupervisorRequest, RegisterSupervisorResponse,
    SandboxInstanceAssignment, SandboxInstancePhase,
};
use openshell_supervisor_control::{
    DEFAULT_MAX_MEMBERS_PER_GATEWAY, HostIdentity, InstanceOwner, MemberView, ObservedInstance,
    PoolLimits, PoolView, SupervisorHostController,
};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tonic::{Request, Response, Status, Streaming};
use tracing::{debug, info, warn};

/// Pool member ID the shared supervisor announces; the only member.
pub const MEMBER_ID: &str = "openshell-vm-driver";
/// Most sandboxes the shared supervisor runs. Sizes its message bounds too.
pub const MAX_INSTANCES: usize = 256;
/// Subject of the supervisor tokens the driver mints.
const TOKEN_SUBJECT: &str = "openshell-supervisor:openshell-vm-driver";
/// Lifetime of one supervisor token. The controller ends the stream when the
/// token in use expires; the host reconnects with the renewed file.
const TOKEN_TTL: Duration = Duration::from_hours(12);
/// How often a new token is written; the previous one stays valid until it
/// expires, so a host that has not re-read the file yet keeps working.
const TOKEN_RENEWAL: Duration = Duration::from_hours(1);
/// How long a launch waits for the shared supervisor to be connected.
const CONNECT_WAIT: Duration = Duration::from_mins(1);
const RESPAWN_BACKOFF_MIN: Duration = Duration::from_secs(1);
const RESPAWN_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A supervisor that ran this long before exiting restarts with the shortest
/// backoff again.
const RESPAWN_STABLE_AFTER: Duration = Duration::from_mins(1);

/// What the driver supplies to start the shared supervisor.
pub struct SharedSupervisorSettings {
    /// The host supervisor binary, the same one dedicated supervisors run.
    pub supervisor_binary: PathBuf,
    /// Private directory for the token and the logs.
    pub dir: PathBuf,
    /// Private directory, short enough for Unix socket paths, for the
    /// supervisor's per-sandbox files.
    pub session_root: PathBuf,
    /// The assignment stream's socket, also short enough for a socket path.
    pub host_socket: PathBuf,
    /// Gateway endpoint as a host supervisor dials it.
    pub gateway_endpoint: String,
    /// TLS server name the supervisor verifies the gateway with, when it
    /// differs from the endpoint's host.
    pub gateway_tls_server_name: Option<String>,
    /// The gateway's CA, when the gateway uses TLS.
    pub gateway_ca: Option<PathBuf>,
    /// Extra supervisor environment (log level, telemetry).
    pub environment: Vec<(String, String)>,
    /// Extra supervisor arguments (policy DNS IPv6 egress, NAT64 prefixes).
    pub args: Vec<String>,
}
/// What the shared supervisor reports for one sandbox's route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteState {
    /// Assigned; the supervisor has not reported it running yet.
    Pending,
    /// The supervisor runs the sandbox.
    Running,
    /// The sandbox's canonical process exited.
    Exited(i32),
    /// The supervisor could not run the sandbox.
    Failed(String),
    /// The supervisor process that ran the sandbox is gone, or the route was
    /// never assigned. Its workload cannot be supervised again.
    Lost,
}

/// One sandbox's route as the driver assigned it.
struct RouteEntry {
    assignment: SandboxInstanceAssignment,
    auth_epoch: u64,
    /// Supervisor process the route was assigned to.
    process_id: String,
    /// Withdrawn: no longer desired, so its owner stops it, but still owned
    /// so the driver can watch it stop.
    withdrawn: bool,
}

#[derive(Default)]
struct HostState {
    /// The connected shared supervisor process.
    process_id: Option<String>,
    routes: BTreeMap<String, RouteEntry>,
}

/// The driver's shared supervisor: the process, its assignment stream, and
/// the routes of the sandboxes it supervises.
pub struct SharedSupervisorHost {
    controller: SupervisorHostController,
    runtime_address: SocketAddr,
    state: StdMutex<HostState>,
    /// The connected supervisor process, `None` while there is none.
    process: watch::Sender<Option<String>>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for SharedSupervisorHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedSupervisorHost")
            .field("runtime_address", &self.runtime_address)
            .finish_non_exhaustive()
    }
}

impl Drop for SharedSupervisorHost {
    fn drop(&mut self) {
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

impl SharedSupervisorHost {
    /// Start the assignment listener and the shared supervisor process.
    /// Returns once both are running; the supervisor connects in the
    /// background, and [`Self::launch`] waits for it.
    pub(crate) fn start(settings: SharedSupervisorSettings) -> Result<Arc<Self>, String> {
        create_private_dir(&settings.dir)?;
        create_private_dir(&settings.session_root)?;

        let token_path = settings.dir.join("token");
        let tokens = Arc::new(StdMutex::new(Tokens::new()?));
        write_private_file(&token_path, lock(&tokens).current.token.as_bytes())?;

        let _ = std::fs::remove_file(&settings.host_socket);
        let listener = tokio::net::UnixListener::bind(&settings.host_socket).map_err(|error| {
            format!(
                "listen for the shared supervisor on {}: {error}",
                settings.host_socket.display()
            )
        })?;
        set_private_mode(&settings.host_socket)?;
        // The supervisor still opens its shared runtime listener and
        // advertises it, though every sandbox here has its own socket.
        let runtime_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), free_port()?);
        let health_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), free_port()?);

        let controller = SupervisorHostController::new();
        controller.set_pool_limits(
            PoolLimits::new(MAX_INSTANCES, DEFAULT_MAX_MEMBERS_PER_GATEWAY)
                .map_err(|error| format!("shared supervisor pool limits: {error}"))?,
        );
        controller.set_gateway_replicas(1);
        // Sandbox sessions go to the real gateway, not to this socket.
        controller.set_peer_endpoint(settings.gateway_endpoint.clone());

        let host = Arc::new(Self {
            controller: controller.clone(),
            runtime_address,
            state: StdMutex::new(HostState::default()),
            process: watch::channel(None).0,
            tasks: StdMutex::new(Vec::new()),
        });
        // An empty view lets the first stream receive its (empty) snapshot.
        host.publish();

        let service = HostService {
            controller,
            tokens: tokens.clone(),
            uid: rustix::process::geteuid().as_raw(),
        };
        let serve = tokio::spawn(serve_assignments(listener, service));
        let renew = tokio::spawn(renew_tokens(tokens, token_path.clone()));
        let watch_members = tokio::spawn(watch_membership(Arc::downgrade(&host)));
        let command = SupervisorCommand {
            binary: settings.supervisor_binary,
            dir: settings.dir,
            session_root: settings.session_root,
            assignment_endpoint: format!("unix:{}", settings.host_socket.display()),
            token_path,
            gateway_ca: settings.gateway_ca,
            gateway_tls_server_name: settings.gateway_tls_server_name,
            runtime_address,
            health_address,
            environment: settings.environment,
            args: settings.args,
        };
        let keep = tokio::spawn(keep_supervisor(command, Arc::downgrade(&host)));
        lock(&host.tasks).extend([serve, renew, watch_members, keep]);
        info!(
            assignments = %settings.host_socket.display(),
            "vm driver: shared supervisor started"
        );
        Ok(host)
    }

    /// Assign a sandbox generation to the shared supervisor, which starts
    /// supervising it once the guest dials in. Waits for a connected
    /// supervisor process.
    pub(crate) async fn launch(
        &self,
        assignment: SandboxInstanceAssignment,
        auth_epoch: u64,
    ) -> Result<(), String> {
        let mut process = self.process.subscribe();
        let process_id = tokio::time::timeout(CONNECT_WAIT, process.wait_for(Option::is_some))
            .await
            .map_err(|_| "the shared supervisor did not connect in time".to_string())?
            .map_err(|_| "the shared supervisor stopped".to_string())?
            .clone()
            .ok_or_else(|| "the shared supervisor is not connected".to_string())?;
        {
            let mut state = lock(&self.state);
            let route = assignment.route.clone();
            if !state.routes.contains_key(&route) && state.routes.len() >= MAX_INSTANCES {
                return Err(format!(
                    "the shared supervisor already runs {MAX_INSTANCES} sandboxes"
                ));
            }
            if state.process_id.as_deref() != Some(process_id.as_str()) {
                return Err("the shared supervisor restarted; retry the launch".to_string());
            }
            state.routes.insert(
                route,
                RouteEntry {
                    assignment,
                    auth_epoch,
                    process_id,
                    withdrawn: false,
                },
            );
        }
        self.publish();
        Ok(())
    }

    /// Ask the shared supervisor to stop a sandbox. The route stays owned so
    /// [`Self::route_state`] can watch it stop; [`Self::forget`] drops it.
    pub(crate) fn withdraw(&self, route: &str) {
        let changed = lock(&self.state)
            .routes
            .get_mut(route)
            .is_some_and(|entry| !std::mem::replace(&mut entry.withdrawn, true));
        if changed {
            self.publish();
        }
    }

    /// Drop a stopped sandbox's route.
    pub(crate) fn forget(&self, route: &str) {
        if lock(&self.state).routes.remove(route).is_some() {
            self.publish();
        }
    }

    /// What the shared supervisor reports for `route`.
    pub(crate) fn route_state(&self, route: &str) -> RouteState {
        {
            let state = lock(&self.state);
            let Some(entry) = state.routes.get(route) else {
                return RouteState::Lost;
            };
            if state.process_id.as_deref() != Some(entry.process_id.as_str()) {
                return RouteState::Lost;
            }
        }
        match self.controller.observed(route) {
            ObservedInstance::Reported(status) => {
                match SandboxInstancePhase::try_from(status.phase)
                    .unwrap_or(SandboxInstancePhase::Unspecified)
                {
                    SandboxInstancePhase::Exited => RouteState::Exited(status.exit_code),
                    SandboxInstancePhase::Failed => RouteState::Failed(status.error),
                    SandboxInstancePhase::Supervising if status.ready => RouteState::Running,
                    _ => RouteState::Pending,
                }
            }
            ObservedInstance::NoHost | ObservedInstance::Pending | ObservedInstance::Absent => {
                RouteState::Pending
            }
        }
    }

    /// Replace the controller's pool view with the driver's routes. The
    /// controller sends the supervisor a snapshot of the routes it owns and
    /// lists withdrawn ones for it to stop.
    fn publish(&self) {
        let view = {
            let state = lock(&self.state);
            pool_view(&state, self.runtime_address)
        };
        self.controller
            .update_pool(view, tokio::time::Instant::now());
    }

    /// A supervisor stream connected or ended. A new supervisor process loses
    /// the routes of the one before it.
    fn membership_changed(&self) {
        let connected = self
            .controller
            .connected_members()
            .into_iter()
            .filter(|member| member.member_id == MEMBER_ID && !member.leaving)
            .max_by_key(|member| member.connected_at_ms)
            .map(|member| member.process_id);
        let Some(process_id) = connected else {
            return;
        };
        let changed = {
            let mut state = lock(&self.state);
            if state.process_id.as_deref() == Some(process_id.as_str()) {
                false
            } else {
                state.process_id = Some(process_id.clone());
                state
                    .routes
                    .retain(|_, entry| entry.process_id == process_id);
                true
            }
        };
        if changed {
            info!(process = %process_id, "vm driver: shared supervisor connected");
            self.publish();
            self.process.send_replace(Some(process_id));
        }
    }

    /// The supervisor process exited: every route it ran is lost.
    fn process_exited(&self) {
        {
            let mut state = lock(&self.state);
            state.process_id = None;
            state.routes.clear();
        }
        self.publish();
        self.process.send_replace(None);
    }
}

/// One generation's launch material for the shared supervisor: what a
/// dedicated supervisor receives as files and environment.
pub struct InstanceLaunch {
    pub route: String,
    pub sandbox_id: String,
    pub sandbox_name: String,
    /// Supervisor-side descriptor using the routed transport for `route`.
    pub runtime_descriptor: openshell_sandbox_backend::boundary_protocol::SandboxRuntimeDescriptor,
    pub auth: openshell_core::jwt::SupervisorAuthBundle,
    pub main_process_spec: String,
    pub workdir: Option<String>,
    pub container_image: String,
}

impl InstanceLaunch {
    /// Validate the registration and encode it as an assignment, with the
    /// credential epoch of its launch term.
    pub(crate) fn into_assignment(self) -> Result<(SandboxInstanceAssignment, u64), String> {
        let auth_epoch = self.auth.auth_epoch.get();
        let registration = openshell_supervisor_control::SandboxInstanceRegistration {
            route: self.route,
            sandbox_id: self.sandbox_id,
            sandbox_name: self.sandbox_name,
            runtime_descriptor: self.runtime_descriptor,
            auth: self.auth,
            main_process_spec: self.main_process_spec,
            workdir: self.workdir,
            container_image: self.container_image,
            proxy_ca: generate_proxy_ca()?,
            trace_context: openshell_supervisor_control::RegistrationTraceContext::current(),
        };
        registration
            .validate()
            .map_err(|error| format!("shared supervisor launch material: {error}"))?;
        let assignment = registration
            .to_assignment()
            .map_err(|error| format!("shared supervisor launch material: {error}"))?;
        Ok((assignment, auth_epoch))
    }
}

/// A proxy interception CA for one generation. A dedicated supervisor makes
/// its own; a shared one receives it with the launch material.
fn generate_proxy_ca() -> Result<openshell_supervisor_control::ProxyCaMaterial, String> {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyUsagePurpose};
    let key = openshell_crypto::pki::generate_keypair()
        .map_err(|error| format!("generate proxy CA key: {error}"))?;
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "OpenShell Sandbox CA");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "OpenShell");
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let certificate = openshell_crypto::pki::self_signed(params, &key)
        .map_err(|error| format!("generate proxy CA certificate: {error}"))?;
    Ok(openshell_supervisor_control::ProxyCaMaterial {
        certificate_pem: certificate.pem(),
        private_key_pem: openshell_supervisor_control::SecretPem::new(
            key.serialize_pem()
                .map_err(|error| format!("export proxy CA key: {error}"))?,
        ),
    })
}

/// The single-member pool view of `state`.
fn pool_view(state: &HostState, runtime_address: SocketAddr) -> PoolView {
    let mut view = PoolView::default();
    if let Some(process_id) = &state.process_id {
        view.members.push(MemberView {
            member_id: MEMBER_ID.to_string(),
            process_id: process_id.clone(),
            runtime_address: runtime_address.to_string(),
            leaving: false,
        });
    }
    for (route, entry) in &state.routes {
        view.owners.insert(
            route.clone(),
            InstanceOwner {
                member_id: MEMBER_ID.to_string(),
                process_id: entry.process_id.clone(),
                auth_epoch: entry.auth_epoch,
                supervisor_instance_id: None,
                takeover: None,
            },
        );
        if !entry.withdrawn {
            view.desired.insert(route.clone());
            view.assignments
                .insert(route.clone(), entry.assignment.clone());
        }
    }
    view
}

// --- the supervisor process ---------------------------------------------

struct SupervisorCommand {
    binary: PathBuf,
    dir: PathBuf,
    session_root: PathBuf,
    assignment_endpoint: String,
    token_path: PathBuf,
    /// The gateway's CA, for the sandbox sessions when the gateway uses TLS.
    gateway_ca: Option<PathBuf>,
    gateway_tls_server_name: Option<String>,
    runtime_address: SocketAddr,
    health_address: SocketAddr,
    environment: Vec<(String, String)>,
    args: Vec<String>,
}

impl SupervisorCommand {
    fn command(&self) -> Result<Command, String> {
        let log = |name: &str| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join(name))
                .map_err(|error| format!("open shared supervisor log {name}: {error}"))
        };
        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(log("supervisor.log")?)
            .stderr(log("supervisor.err.log")?)
            .arg("--mode")
            .arg("shared")
            .arg("--gateway-endpoint")
            .arg(&self.assignment_endpoint)
            .arg("--address")
            .arg(self.health_address.to_string())
            .arg("--token-file")
            .arg(&self.token_path)
            .arg("--runtime-listen")
            .arg(self.runtime_address.to_string())
            .arg("--session-root")
            .arg(&self.session_root)
            .arg("--pool-member-id")
            .arg(MEMBER_ID)
            .arg("--pool-advertise-ip")
            .arg(self.runtime_address.ip().to_string())
            .arg("--pool-max-instances")
            .arg(MAX_INSTANCES.to_string())
            .args(&self.args)
            .envs(self.environment.iter().map(|(key, value)| (key, value)));
        if let Some(ca) = &self.gateway_ca {
            command.env(openshell_core::sandbox_env::TLS_CA, ca);
        }
        if let Some(name) = &self.gateway_tls_server_name {
            command.env(openshell_core::sandbox_env::GATEWAY_TLS_SERVER_NAME, name);
        }
        // SAFETY: the closure only calls the async-signal-safe prctl(2).
        #[cfg(target_os = "linux")]
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(|| {
                nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL)
                    .map_err(std::io::Error::other)
            });
        }
        Ok(command)
    }
}

/// Run the shared supervisor, restarting it when it exits, until the host is
/// dropped.
async fn keep_supervisor(command: SupervisorCommand, host: std::sync::Weak<SharedSupervisorHost>) {
    let mut backoff = RESPAWN_BACKOFF_MIN;
    loop {
        if host.strong_count() == 0 {
            return;
        }
        let started = tokio::time::Instant::now();
        let result = match command.command() {
            Ok(mut command) => match command.spawn() {
                Ok(mut child) => {
                    info!(
                        pid = child.id().unwrap_or(0),
                        "vm driver: shared supervisor process started"
                    );
                    child
                        .wait()
                        .await
                        .map(|status| status.to_string())
                        .map_err(|error| error.to_string())
                }
                Err(error) => Err(format!(
                    "start shared supervisor '{}': {error}",
                    command.as_std().get_program().to_string_lossy()
                )),
            },
            Err(error) => Err(error),
        };
        let Some(live) = host.upgrade() else {
            return;
        };
        let stderr = log_tail(&command.dir.join("supervisor.err.log"));
        match result {
            Ok(status) => {
                warn!(%status, stderr = stderr.unwrap_or_default(), "vm driver: shared supervisor exited; its sandboxes are lost");
            }
            Err(error) => warn!(%error, "vm driver: shared supervisor could not run"),
        }
        live.process_exited();
        drop(live);
        if started.elapsed() >= RESPAWN_STABLE_AFTER {
            backoff = RESPAWN_BACKOFF_MIN;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RESPAWN_BACKOFF_MAX);
    }
}

async fn watch_membership(host: std::sync::Weak<SharedSupervisorHost>) {
    let Some(mut changes) = host
        .upgrade()
        .map(|host| host.controller.membership_changes())
    else {
        return;
    };
    while changes.changed().await.is_ok() {
        let Some(host) = host.upgrade() else {
            return;
        };
        host.membership_changed();
    }
}

// --- the assignment stream ----------------------------------------------

#[derive(Clone)]
struct HostService {
    controller: SupervisorHostController,
    tokens: Arc<StdMutex<Tokens>>,
    /// The driver's own uid; only its processes may attach.
    uid: u32,
}

#[tonic::async_trait]
impl SupervisorHost for HostService {
    type RegisterSupervisorStream = Pin<
        Box<
            dyn tokio_stream::Stream<Item = Result<RegisterSupervisorResponse, Status>>
                + Send
                + 'static,
        >,
    >;

    /// Warm supervisors wait here for a prepared runtime to be claimed. This
    /// driver prepares no runtimes, so it has nothing to hand out.
    async fn register_supervisor(
        &self,
        _request: Request<RegisterSupervisorRequest>,
    ) -> Result<Response<Self::RegisterSupervisorStream>, Status> {
        Err(Status::unimplemented(
            "the VM driver does not prepare warm supervisors",
        ))
    }

    type AttachStream = Pin<
        Box<dyn tokio_stream::Stream<Item = Result<HostGatewayMessage, Status>> + Send + 'static>,
    >;

    async fn attach(
        &self,
        request: Request<Streaming<HostMessage>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        // The socket sits in a private directory; the peer check and the
        // token are defense in depth.
        let peer_uid = request
            .extensions()
            .get::<tonic::transport::server::UdsConnectInfo>()
            .and_then(|info| info.peer_cred)
            .map(|credentials| credentials.uid());
        if peer_uid != Some(self.uid) {
            return Err(Status::permission_denied(
                "the shared supervisor must run as the driver's user",
            ));
        }
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .strip_prefix("Bearer ")
                    .unwrap_or(value)
                    .trim()
                    .to_string()
            })
            .ok_or_else(|| Status::unauthenticated("supervisor token required"))?;
        let identity = lock(&self.tokens)
            .verify(&bearer, unix_seconds())
            .ok_or_else(|| Status::unauthenticated("unknown or expired supervisor token"))?;
        let (member_id, outbound) = self
            .controller
            .attach(identity, request.into_inner(), |_, _| None)
            .await?;
        if member_id != MEMBER_ID {
            warn!(%member_id, "vm driver: an unexpected pool member attached to the shared supervisor socket");
        }
        Ok(Response::new(Box::pin(outbound)))
    }
}

/// Serve the assignment stream on the driver's private Unix socket.
async fn serve_assignments(listener: tokio::net::UnixListener, service: HostService) {
    let (connections, incoming) =
        tokio::sync::mpsc::channel::<std::io::Result<tokio::net::UnixStream>>(16);
    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    if connections.send(Ok(stream)).await.is_err() {
                        return;
                    }
                }
                Err(error) => {
                    warn!(%error, "vm driver: shared supervisor socket accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
    let result = tonic::transport::Server::builder()
        .add_service(SupervisorHostServer::new(service))
        .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(incoming))
        .await;
    accept.abort();
    if let Err(error) = result {
        warn!(%error, "vm driver: shared supervisor assignment server stopped");
    }
}

// --- supervisor tokens ------------------------------------------------------

/// One minted supervisor token. Only this driver verifies it, by comparing it
/// with what it minted, so it is JWT-shaped (the supervisor reads its `exp`)
/// but its signature is random.
struct Issued {
    token: String,
    id: String,
    expires_at: i64,
}

impl Issued {
    fn mint(now: i64) -> Result<Self, String> {
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let random = |what: &str| {
            openshell_crypto::random_bytes::<32>()
                .map_err(|error| format!("generate supervisor token {what}: {error}"))
        };
        let id = encode(&random("id")?[..16]);
        let expires_at = now.saturating_add(i64::try_from(TOKEN_TTL.as_secs()).unwrap_or(i64::MAX));
        let header = encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = encode(
            serde_json::json!({
                "sub": TOKEN_SUBJECT,
                "jti": id,
                "iat": now,
                "exp": expires_at,
            })
            .to_string()
            .as_bytes(),
        );
        let signature = encode(&random("signature")?);
        Ok(Self {
            token: format!("{header}.{payload}.{signature}"),
            id,
            expires_at,
        })
    }
}

struct Tokens {
    current: Issued,
    previous: Option<Issued>,
}

impl Tokens {
    fn new() -> Result<Self, String> {
        Ok(Self {
            current: Issued::mint(unix_seconds())?,
            previous: None,
        })
    }

    fn renew(&mut self) -> Result<(), String> {
        let next = Issued::mint(unix_seconds())?;
        self.previous = Some(std::mem::replace(&mut self.current, next));
        Ok(())
    }

    /// The identity of an unexpired token this driver minted.
    fn verify(&self, bearer: &str, now: i64) -> Option<HostIdentity> {
        std::iter::once(&self.current)
            .chain(self.previous.as_ref())
            .find(|issued| issued.expires_at > now && constant_time_eq(&issued.token, bearer))
            .map(|issued| HostIdentity {
                subject: TOKEN_SUBJECT.to_string(),
                token_id: issued.id.clone(),
                expires_at: issued.expires_at,
            })
    }
}

async fn renew_tokens(tokens: Arc<StdMutex<Tokens>>, path: PathBuf) {
    loop {
        tokio::time::sleep(TOKEN_RENEWAL).await;
        let renewed = {
            let mut tokens = lock(&tokens);
            tokens.renew().map(|()| tokens.current.token.clone())
        };
        match renewed.and_then(|token| write_private_file(&path, token.as_bytes())) {
            Ok(()) => debug!("vm driver: renewed the shared supervisor token"),
            Err(error) => warn!(%error, "vm driver: renewing the shared supervisor token failed"),
        }
    }
}

/// The last few KiB of a log, for a diagnostic.
fn log_tail(path: &Path) -> Option<String> {
    const LIMIT: usize = 4096;
    let bytes = std::fs::read(path).ok()?;
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(LIMIT)..])
        .trim()
        .to_string();
    (!tail.is_empty()).then_some(tail)
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

// --- helpers ------------------------------------------------------------------

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// A loopback TCP port free at the moment of the call. The supervisor binds
/// it right after; it needs a concrete port because it advertises it.
fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| format!("find a free loopback port: {error}"))
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)))
        .map_err(|error| format!("create {}: {error}", path.display()))
}

/// Restrict a socket the driver created to its own user.
fn set_private_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("restrict {}: {error}", path.display()))
}

/// Write `contents` to `path` with mode 0600, replacing it atomically.
fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(contents).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| format!("write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(route: &str, process_id: &str, withdrawn: bool) -> (String, RouteEntry) {
        (
            route.to_string(),
            RouteEntry {
                assignment: SandboxInstanceAssignment {
                    route: route.to_string(),
                    sandbox_id: format!("sandbox-{route}"),
                    generation: "generation-1".to_string(),
                    launch_material: b"{}".to_vec(),
                    takeover: None,
                    prepared: false,
                },
                auth_epoch: 1,
                process_id: process_id.to_string(),
                withdrawn,
            },
        )
    }

    #[test]
    fn pool_view_owns_every_route_and_desires_only_live_ones() {
        let state = HostState {
            process_id: Some("process-1".to_string()),
            routes: BTreeMap::from([
                entry("route-a", "process-1", false),
                entry("route-b", "process-1", true),
            ]),
        };
        let address: SocketAddr = "127.0.0.1:5600".parse().unwrap();
        let view = pool_view(&state, address);
        assert_eq!(view.members.len(), 1);
        assert_eq!(view.members[0].member_id, MEMBER_ID);
        assert_eq!(view.members[0].process_id, "process-1");
        assert_eq!(view.members[0].runtime_address, "127.0.0.1:5600");
        assert_eq!(view.owners.len(), 2);
        assert!(
            view.owners
                .values()
                .all(|owner| owner.process_id == "process-1"
                    && owner.takeover.is_none()
                    && owner.supervisor_instance_id.is_none())
        );
        assert_eq!(view.desired.iter().collect::<Vec<_>>(), ["route-a"]);
        assert_eq!(view.assignments.keys().collect::<Vec<_>>(), ["route-a"]);
    }

    #[test]
    fn pool_view_without_a_process_has_no_member() {
        let view = pool_view(&HostState::default(), "127.0.0.1:1".parse().unwrap());
        assert!(view.members.is_empty());
        assert!(view.owners.is_empty());
    }

    #[test]
    fn tokens_verify_only_what_was_minted_and_unexpired() {
        let mut tokens = Tokens::new().unwrap();
        let now = unix_seconds();
        let first = tokens.current.token.clone();
        assert!(openshell_core::jwt::parse_exp_secs(&first).is_some_and(|exp| exp > now));
        assert_eq!(tokens.verify(&first, now).unwrap().subject, TOKEN_SUBJECT);
        assert!(tokens.verify("not-a-token", now).is_none());
        assert!(tokens.verify(&first, tokens.current.expires_at).is_none());

        tokens.renew().unwrap();
        let second = tokens.current.token.clone();
        assert_ne!(first, second);
        // The previous token keeps working until it expires.
        assert!(tokens.verify(&first, now).is_some());
        assert!(tokens.verify(&second, now).is_some());
        tokens.renew().unwrap();
        assert!(tokens.verify(&first, now).is_none());
    }

    #[test]
    fn constant_time_eq_compares_whole_strings() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}
