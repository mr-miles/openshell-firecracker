// SPDX-License-Identifier: Apache-2.0

//! The `OpenShell` compute driver for Firecracker microVMs.
//!
//! The control plane is `OpenShell`'s VM driver, vendored in `vendor/openshell`
//! and used here as a library ([`openshell_driver_vm::cli::run`]). This crate
//! adds what only a Firecracker deployment has, as services that run beside
//! it; the per-VM work is the launcher's (`openshell-firecracker-launcher`).
//!
//! - [`metrics`]: CPU, memory, disk and network figures for every sandbox, as
//!   server-sent events on a loopback listener of its own.

pub mod metrics;
pub mod procfs;
pub mod sample;
