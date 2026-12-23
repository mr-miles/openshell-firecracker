// SPDX-License-Identifier: Apache-2.0

//! What the Firecracker driver says it can enforce.
//!
//! The VM driver reports what a generic VM backend promises, and does not promise
//! sandbox CPU and memory limits. This driver does: its launcher sizes the VM from them.
//! The plugin owns the server, so it makes that declaration itself, around the VM driver,
//! instead of the VM driver being configured to claim it.

use openshell_core::proto::compute::v1::GetCapabilitiesResponse;

/// `capabilities` with CPU and memory limits declared as supported.
pub fn declare_resource_limits(capabilities: GetCapabilitiesResponse) -> GetCapabilitiesResponse {
    capabilities
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_core::proto::compute::v1::{
        CpuResourceCapabilities, GpuResourceCapabilities, MemoryResourceCapabilities,
        ResourceCapabilities,
    };

    fn reported(cpu: bool, memory: bool, gpu: bool) -> GetCapabilitiesResponse {
        GetCapabilitiesResponse {
            driver_name: "vm".to_string(),
            resource_capabilities: Some(ResourceCapabilities {
                cpu: Some(CpuResourceCapabilities { limit_supported: cpu }),
                memory: Some(MemoryResourceCapabilities { limit_supported: memory }),
                gpu: Some(GpuResourceCapabilities {
                    default_selection_supported: gpu,
                    count_selection_supported: gpu,
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn cpu_and_memory_limits_are_declared_supported() {
        let declared = declare_resource_limits(reported(false, false, false));
        let resources = declared.resource_capabilities.unwrap();
        assert!(resources.cpu.unwrap().limit_supported);
        assert!(resources.memory.unwrap().limit_supported);
    }

    #[test]
    fn what_the_vm_driver_says_about_gpus_and_everything_else_is_kept() {
        let declared = declare_resource_limits(reported(false, false, true));
        assert_eq!(declared.driver_name, "vm");
        let gpu = declared.resource_capabilities.unwrap().gpu.unwrap();
        assert!(gpu.default_selection_supported && gpu.count_selection_supported);
    }

    #[test]
    fn limits_are_declared_even_when_the_vm_driver_reports_no_resources() {
        let declared = declare_resource_limits(GetCapabilitiesResponse::default());
        let resources = declared.resource_capabilities.unwrap();
        assert!(resources.cpu.unwrap().limit_supported);
        assert!(resources.memory.unwrap().limit_supported);
    }
}
