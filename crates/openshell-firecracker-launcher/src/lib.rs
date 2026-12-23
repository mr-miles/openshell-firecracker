// SPDX-License-Identifier: Apache-2.0

//! Runs one sandbox's Firecracker VM.
//!
//! The Firecracker compute driver (the repository root) starts one of these for every
//! sandbox: the OpenShell VM driver it uses as a library runs this executable with
//! `--internal-run-vm` and a fixed set of flags (`--launcher-bin`). It lives and dies with
//! its sandbox, and boots the guest under Firecracker.
//!
//! - [`launcher`] handles one VM: writes the guest environment into the overlay
//!   disk, boots Firecracker in a rootless jail ([`confine`]), and bridges its
//!   vsock socket to the host supervisor ([`bridge`]).
//! - [`cli`] parses the driver's launcher flags.
//! - [`check`] is the operator's pre-flight (`openshell-firecracker-launcher check`).
//! - The driver's image-preparation worker is not a VM, so it is handed back to
//!   the driver binary that started the launcher ([`delegate`]).

pub mod bridge;
pub mod cgroup;
pub mod check;
pub mod cli;
pub mod config;
pub mod confine;
pub mod console;
pub mod delegate;
pub mod envfile;
pub mod launcher;
pub mod locate;
pub mod registry;
pub mod signals;
pub mod stats;
pub mod subids;
