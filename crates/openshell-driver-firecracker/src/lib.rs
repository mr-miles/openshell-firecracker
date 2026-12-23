// SPDX-License-Identifier: Apache-2.0

//! The `OpenShell` compute driver for Firecracker microVMs.
//!
//! This crate is its own executable: it serves the gateway, owns its process and the
//! state of the Firecracker instances, and uses `OpenShell`'s VM driver
//! (`openshell_driver_vm`, from the `desktop` repository) as a library to set sandboxes up,
//! boot them and shut them down. The per-VM work is the launcher's
//! (`openshell-firecracker-launcher`).
//!
//! - [`metrics`]: CPU, memory, disk and vsock figures for every sandbox, as
//!   server-sent events on a loopback listener of its own.
//! - [`view`]: what the plugin knows about each sandbox, from the driver's list and the
//!   records the launchers write.
//! - [`capabilities`]: the resource limits this driver declares it enforces.
//! - [`cgroup`]: a cgroup of its own for each sandbox VM, when systemd
//!   delegates the driver's, so those figures come from the kernel.

pub mod capabilities;
pub mod cgroup;
pub mod metrics;
pub mod procfs;
pub mod sample;
pub mod view;
