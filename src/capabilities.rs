// SPDX-License-Identifier: Apache-2.0

//! What the Firecracker driver says it can enforce.
//!
//! The VM driver reports what a generic VM backend promises, and does not promise
//! sandbox CPU and memory limits. This driver does: its launcher sizes the VM from them.
//! The plugin owns the server, so it makes that declaration itself, around the VM driver,
//! instead of the VM driver being configured to claim it.

use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriver;
use openshell_core::proto::compute::v1::{
    AuthenticateSandboxRequest, AuthenticateSandboxResponse, CpuResourceCapabilities,
    CreateSandboxRequest, CreateSandboxResponse, DeleteSandboxRequest, DeleteSandboxResponse,
    DeleteWorkspaceRequest, DeleteWorkspaceResponse, EnsureWorkspaceRequest,
    EnsureWorkspaceResponse, GetCapabilitiesRequest, GetCapabilitiesResponse, GetSandboxRequest,
    GetSandboxResponse, ListSandboxesRequest, ListSandboxesResponse, MemoryResourceCapabilities,
    StartSandboxRequest, StartSandboxResponse, StopSandboxRequest, StopSandboxResponse,
    SuspendSandboxRequest, SuspendSandboxResponse, ValidateSandboxCreateRequest,
    ValidateSandboxCreateResponse, WatchSandboxesRequest,
};
use tonic::{Request, Response, Status};

/// `capabilities` with CPU and memory limits declared as supported.
pub fn declare_resource_limits(
    mut capabilities: GetCapabilitiesResponse,
) -> GetCapabilitiesResponse {
    let resources = capabilities.resource_capabilities.get_or_insert_default();
    resources
        .cpu
        .get_or_insert_with(CpuResourceCapabilities::default)
        .limit_supported = true;
    resources
        .memory
        .get_or_insert_with(MemoryResourceCapabilities::default)
        .limit_supported = true;
    capabilities
}

/// A compute driver whose capabilities declare CPU and memory limits; every call is the
/// inner driver's.
#[derive(Clone)]
pub struct EnforcesResourceLimits<D>(pub D);

#[tonic::async_trait]
impl<D: ComputeDriver> ComputeDriver for EnforcesResourceLimits<D> {
    async fn get_capabilities(
        &self,
        request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        let response = self.0.get_capabilities(request).await?;
        Ok(response.map(declare_resource_limits))
    }

    async fn authenticate_sandbox(
        &self,
        request: Request<AuthenticateSandboxRequest>,
    ) -> Result<Response<AuthenticateSandboxResponse>, Status> {
        self.0.authenticate_sandbox(request).await
    }

    async fn validate_sandbox_create(
        &self,
        request: Request<ValidateSandboxCreateRequest>,
    ) -> Result<Response<ValidateSandboxCreateResponse>, Status> {
        self.0.validate_sandbox_create(request).await
    }

    async fn create_sandbox(
        &self,
        request: Request<CreateSandboxRequest>,
    ) -> Result<Response<CreateSandboxResponse>, Status> {
        self.0.create_sandbox(request).await
    }

    async fn get_sandbox(
        &self,
        request: Request<GetSandboxRequest>,
    ) -> Result<Response<GetSandboxResponse>, Status> {
        self.0.get_sandbox(request).await
    }

    async fn list_sandboxes(
        &self,
        request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        self.0.list_sandboxes(request).await
    }

    async fn suspend_sandbox(
        &self,
        request: Request<SuspendSandboxRequest>,
    ) -> Result<Response<SuspendSandboxResponse>, Status> {
        self.0.suspend_sandbox(request).await
    }

    async fn stop_sandbox(
        &self,
        request: Request<StopSandboxRequest>,
    ) -> Result<Response<StopSandboxResponse>, Status> {
        self.0.stop_sandbox(request).await
    }

    async fn start_sandbox(
        &self,
        request: Request<StartSandboxRequest>,
    ) -> Result<Response<StartSandboxResponse>, Status> {
        self.0.start_sandbox(request).await
    }

    async fn delete_sandbox(
        &self,
        request: Request<DeleteSandboxRequest>,
    ) -> Result<Response<DeleteSandboxResponse>, Status> {
        self.0.delete_sandbox(request).await
    }

    type WatchSandboxesStream = D::WatchSandboxesStream;

    async fn watch_sandboxes(
        &self,
        request: Request<WatchSandboxesRequest>,
    ) -> Result<Response<Self::WatchSandboxesStream>, Status> {
        self.0.watch_sandboxes(request).await
    }

    async fn ensure_workspace(
        &self,
        request: Request<EnsureWorkspaceRequest>,
    ) -> Result<Response<EnsureWorkspaceResponse>, Status> {
        self.0.ensure_workspace(request).await
    }

    async fn delete_workspace(
        &self,
        request: Request<DeleteWorkspaceRequest>,
    ) -> Result<Response<DeleteWorkspaceResponse>, Status> {
        self.0.delete_workspace(request).await
    }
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
                cpu: Some(CpuResourceCapabilities {
                    limit_supported: cpu,
                }),
                memory: Some(MemoryResourceCapabilities {
                    limit_supported: memory,
                }),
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
