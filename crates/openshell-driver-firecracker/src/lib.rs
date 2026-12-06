// SPDX-License-Identifier: Apache-2.0

//! The `OpenShell` compute driver for Firecracker microVMs.
//!
//! The control plane is `OpenShell`'s VM driver, vendored in `vendor/openshell`
//! and used here as a library ([`openshell_driver_vm::cli::run`]). This crate
//! adds what only a Firecracker deployment has, as services that run beside
//! it; the per-VM work is the launcher's (`openshell-firecracker-launcher`).
//!
//! - [`metrics`]: CPU, memory, disk and vsock figures for every sandbox, as
//!   server-sent events on a loopback listener of its own.
//! - [`cgroup`]: a cgroup of its own for each sandbox VM, when systemd
//!   delegates the driver's, so those figures come from the kernel.

pub mod cgroup;
pub mod metrics;
pub mod procfs;
pub mod sample;
