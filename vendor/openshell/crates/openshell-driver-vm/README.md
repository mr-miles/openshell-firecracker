# openshell-driver-vm (vendored)

This is a trimmed copy of OpenShell's VM compute driver, taken from NVIDIA/OpenShell
at the revision in `driver/UPSTREAM.env` in the repository root, for use with the Firecracker
launcher there. Only this crate is copied; the OpenShell crates it depends on are git
dependencies on the same revision (declared once, in the workspace `Cargo.toml`). It is the
control plane only: gRPC, images, overlays, launch authentication, the host supervisor and
the lifecycle-extension hooks. It starts no VMM itself; every VM is booted by the launcher
named in `OPENSHELL_VM_LAUNCHER_BIN`.

Changes from upstream:

- **Image `ENV` and `WORKDIR`.** They are read from the image configuration (registry
  images and local Docker images), stored as `image-config.json` beside the cached disk,
  and applied to the workload. The environment is layered image, then template, then spec.
  The workdir is created in the guest, handed to the sandbox user, and passed to the
  supervisor as `--workdir`, which also makes it writable under the filesystem policy. An
  image with no `WORKDIR` starts in `OPENSHELL_VM_DEFAULT_WORKDIR` (default `/sandbox`);
  an image `WORKDIR` elsewhere gets the default as a symlink to it, and the sandbox
  account OpenShell creates has the workdir as its home. See `src/image_config.rs`.
- **Launcher option.** `OPENSHELL_VM_LAUNCHER_BIN` selects the launcher executable.
- **Supervisor identity** (off by default, `OPENSHELL_VM_SUPERVISOR_IDENTITY`). The driver
  serves the JWT half of the SPIFFE Workload API on a socket in each sandbox's state
  directory, starts the host supervisor from a hard link of its binary there, passes the
  socket in `OPENSHELL_PROVIDER_SPIFFE_WORKLOAD_API_SOCKET`, and issues JWT-SVIDs only to
  that attested process. It serves OIDC discovery and JWKS endpoints over HTTP. The server
  stub is generated in `build.rs` without `protoc`. See `src/supervisor_identity/` and
  "Supervisor identity" in the repository README.
- **Shared supervisor** (off by default, `OPENSHELL_VM_SHARED_SUPERVISOR`). One
  `openshell-supervisor --mode=shared` process for every sandbox instead of one each. The
  driver serves the supervisor's private `openshell.supervisor.host.v1` assignment stream
  itself, on a private Unix socket with a driver-minted token, using
  `openshell-supervisor-control`'s controller as a one-member pool. Each generation keeps the
  dedicated runtime-initiated Unix control socket, which the shared supervisor listens on
  while it hosts the sandbox, so the guest side is unchanged. Needs the fork's supervisor
  changes (`feat/shared-host-unix/mr-miles`). See `src/shared_supervisor.rs` and "Shared
  supervisor" in the repository README.
- **CPU and memory limits.** Upstream ignores a template's `cpu_limit` and `memory_limit`
  (`sandbox create --cpu / --memory`) and reports both limits unsupported. Here they set the
  VM's vCPUs (whole CPUs only, up to `OPENSHELL_VM_MAX_VCPUS`, at most 32) and memory (256 MiB
  up to `OPENSHELL_VM_MAX_MEM_MIB`); each maximum defaults to the default size,
  `OPENSHELL_VM_DRIVER_VCPUS` and `OPENSHELL_VM_DRIVER_MEM_MIB`. Both are checked at create
  and again at every launch. See `VmDriverConfig::sandbox_machine` in `src/driver.rs`.
- **Per-sandbox disk size and files.** `driver_config.overlay_disk_mib` sets the size of a
  sandbox's writable overlay disk, up to `OPENSHELL_VM_MAX_OVERLAY_DISK_MIB`.
  `driver_config.files` copies files and directories from `OPENSHELL_VM_FILES_ROOT` into the
  guest: the driver stages them in the overlay's upper layer and a guest init drop-in copies
  them into place with the requested owner and mode. See `src/sandbox_storage.rs` and
  "Per-sandbox CPU, memory, disk size and files" in the repository README.
- **Image cache cleanup.** Upstream never deletes a prepared disk. When the driver starts
  and after each sandbox start, stop or delete, it removes cache entries no sandbox
  references: those from other driver builds at once, and its own build's once unused for
  `OPENSHELL_VM_IMAGE_CACHE_MAX_IDLE_HOURS` (default 48; 0 turns cleanup off). Provisioning
  holds an image-use lock shared, and cleanup takes it exclusively along with
  `preparation.lock`. See `src/image_cache_gc.rs`.
- **Graceful shutdown.** On SIGTERM or Ctrl-C, `VmDriver::shutdown` refuses new launches
  and stops every running VM the way `StopSandbox` does, but without the stop marker and with
  the exit monitor detached, so the next start relaunches those sandboxes. Then watch
  streams end so the RPC server can exit. Upstream stops serving and leaves the VMs to be
  killed with the process.
- **Image sources.** A name with a registry host (a first component with a `.` or a `:`,
  such as `192.168.1.239:5000/app` or `docker.io/library/ubuntu`) always comes from that
  registry. A name without one (`app:latest`, `localhost/app`) only comes from the local
  container engine, and is an error if it is missing there; there is no implicit Docker Hub.
  Upstream looks every name up in Docker or Podman first, so a stale local copy can stand in
  for a registry image. `OPENSHELL_VM_LOCAL_IMAGE_SOURCE` (`auto`, `docker`, `podman` or
  `off`) and `OPENSHELL_VM_LOCAL_IMAGE_SOURCE_SOCKET` choose the engine. `DOCKER_HOST`,
  `OPENSHELL_PODMAN_SOCKET` and `podman info` are no longer consulted. See
  `src/local_images.rs`.
- **Launch bookkeeping (from the fork's `patched` branch, ai-openshell/openshell#6056 and
  #6057, not yet upstream).** A launch writes its overlay files in one `debugfs` run, the guest
  runtime identity is hashed at build time, a cached host supervisor is re-hashed only when the
  file changes, and a cached digest-pinned bootstrap image is resolved without a preparation
  worker. Adapted here: no mount manifest is written (bind mounts are refused), and the
  worker is skipped only for a name with a registry host, since those never consult a local
  engine (see Image sources), so no engine is probed.
- **Library entry point and sandbox views.** `src/main.rs` is compiled into the library as the
  `cli` module, at its upstream path, and runs as `cli::run(args, extras)`, so a crate built on
  this one can run the same driver with services of its own beside it (`ExtraService`). The
  binary is `src/bin/openshell-driver-vm.rs`. `extern crate self` keeps upstream's
  `openshell_driver_vm::` paths in it unchanged. `VmDriver::sandbox_views` gives such a service a
  read-only view of each sandbox: id, name, workspace, state, state directory and launcher pid.
  Both are backend-agnostic. The plugin's `crates/openshell-driver-firecracker` is built this
  way; `openshell-driver-vm` is `run` with no extras.
- **Removed.** libkrun and its embedded runtime, QEMU, GPU passthrough and `openshell-vfio`,
  virtiofs bind mounts, and the backend negotiation in the lifecycle extension API. A
  sandbox that asks for a GPU or bind mounts is rejected. Also the launched mode upstream
  added in v0.1.11 (`serve` and `preflight`, with the table on stdin and the gateway's
  `Configure` call, in `src/serve.rs`, `src/settings.rs` and `src/listener.rs`): this driver
  runs as an external service the gateway reaches by `socket_path`, so it keeps the flag and
  environment mode, which upstream still supports.

Kept: Docker/Podman and registry image sources, rootfs tar uploads, telemetry.
