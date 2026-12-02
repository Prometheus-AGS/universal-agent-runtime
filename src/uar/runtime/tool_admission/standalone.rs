//! Standalone admission adapter for UAR deployments without a paired host.

use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use super::{
    AdmissionCancellationOutcome, AdmissionCancellationReason, AdmissionTerminalOutcome,
    AdmittedToolInvocation, HostAdmissionBinding, HostAdmissionDisposition,
    HostAdmissionPreparation, HostAdmissionReceipt, HostToolAdmissionPort,
    LocalAdmissionDisposition, PreparedToolInvocation, TOOL_ADMISSION_PROTOCOL_VERSION,
    ToolExecutionKind,
};

/// UAR remains fully usable without The Boss while routing every execution
/// through the same exact-invocation seam.
pub struct StandaloneToolAdmissionPort {
    binding: HostAdmissionBinding,
    child: Option<LocalChildBinding>,
}

impl std::fmt::Debug for StandaloneToolAdmissionPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneToolAdmissionPort")
            .field("binding", &self.binding)
            .field("child_scoped", &self.child.is_some())
            .finish()
    }
}

struct LocalChildBinding {
    root_run_id: String,
    executing_run_id: String,
    owner_id: String,
    principal_id: String,
}

impl LocalChildBinding {
    fn matches(&self, invocation: &PreparedToolInvocation) -> bool {
        invocation.execution_kind == ToolExecutionKind::HostMcp
            && invocation.root_run_id == self.root_run_id
            && invocation.executing_run_id == self.executing_run_id
            && invocation.owner_id == self.owner_id
            && invocation.principal_id == self.principal_id
    }
}

impl StandaloneToolAdmissionPort {
    #[must_use]
    pub fn new(runtime_epoch: &str) -> Self {
        Self {
            binding: HostAdmissionBinding {
                version: TOOL_ADMISSION_PROTOCOL_VERSION,
                host_epoch: format!("standalone:{runtime_epoch}"),
            },
            child: None,
        }
    }

    /// Capture the verified local child identity. The runtime still rechecks Cedar at claim time.
    pub(in crate::uar::runtime) fn for_governed_child(
        runtime_epoch: &str,
        thread: &crate::uar::runtime::thread::AgentThread,
        executing_run_id: String,
    ) -> Self {
        let mut port = Self::new(runtime_epoch);
        port.child = Some(LocalChildBinding {
            root_run_id: thread.root_run_id.clone(),
            executing_run_id,
            owner_id: thread.owner_id.clone(),
            principal_id: thread.artifact_id.clone(),
        });
        port
    }
}

#[async_trait]
impl HostToolAdmissionPort for StandaloneToolAdmissionPort {
    fn binding(&self) -> HostAdmissionBinding {
        self.binding.clone()
    }

    async fn prepare(
        &self,
        invocation: Arc<PreparedToolInvocation>,
    ) -> anyhow::Result<HostAdmissionPreparation> {
        anyhow::ensure!(
            invocation.version == self.binding.version
                && invocation.host_epoch == self.binding.host_epoch,
            "Tool invocation belongs to another host admission binding"
        );
        anyhow::ensure!(
            self.child.as_ref().is_none_or(|child| child.matches(&invocation)),
            "Tool invocation belongs to another local child"
        );
        let mut action_display = serde_json::json!({
            "operation": invocation.provider_tool_name,
            "detailsAvailable": false,
        });
        if invocation.provider_tool_name == "file_read"
            && let Some(target) = invocation
                .validated_arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
        {
            action_display["target"] = serde_json::Value::String(target.to_string());
            action_display["detailsAvailable"] = serde_json::Value::Bool(true);
        }
        Ok(HostAdmissionPreparation {
            version: self.binding.version,
            execution_kind: invocation.execution_kind,
            admission_id: Uuid::new_v4().to_string(),
            invocation_id: invocation.invocation_id.clone(),
            runtime_epoch: invocation.runtime_epoch.clone(),
            host_epoch: self.binding.host_epoch.clone(),
            authority_revision: invocation.authority_revision.clone(),
            host_disposition: HostAdmissionDisposition::Auto,
            action_display,
            managed_mcp_metadata: false,
        })
    }

    async fn resolve(
        &self,
        invocation: Arc<PreparedToolInvocation>,
        preparation: HostAdmissionPreparation,
        local_disposition: LocalAdmissionDisposition,
        approved: bool,
    ) -> anyhow::Result<Option<AdmittedToolInvocation>> {
        anyhow::ensure!(
            preparation.invocation_id == invocation.invocation_id
                && preparation.execution_kind == invocation.execution_kind
                && preparation.host_epoch == self.binding.host_epoch,
            "Standalone admission preparation does not match the invocation"
        );
        if !approved {
            return Ok(None);
        }
        let receipt = HostAdmissionReceipt {
            version: preparation.version,
            execution_kind: preparation.execution_kind,
            admission_id: preparation.admission_id,
            invocation_id: preparation.invocation_id,
            runtime_epoch: preparation.runtime_epoch,
            host_epoch: preparation.host_epoch,
            authority_revision: preparation.authority_revision,
            managed_mcp_metadata: preparation.managed_mcp_metadata,
        };
        Ok(Some(AdmittedToolInvocation {
            prepared: invocation,
            local_disposition,
            host_receipt: receipt,
        }))
    }

    async fn cancel(
        &self,
        invocation: &PreparedToolInvocation,
        _admission_id: &str,
        _reason: AdmissionCancellationReason,
    ) -> anyhow::Result<AdmissionCancellationOutcome> {
        anyhow::ensure!(
            invocation.host_epoch == self.binding.host_epoch,
            "Standalone admission belongs to another host binding"
        );
        Ok(AdmissionCancellationOutcome::Cancelled)
    }

    async fn revalidate_claim(
        &self,
        admitted: &AdmittedToolInvocation,
    ) -> anyhow::Result<HostAdmissionReceipt> {
        let invocation = admitted.prepared.as_ref();
        invocation.validate_authority_envelope()?;
        let within_scope = match &self.child {
            Some(child) => {
                child.matches(invocation)
                    && matches!(
                        admitted.local_disposition,
                        LocalAdmissionDisposition::Allowed | LocalAdmissionDisposition::Approved
                    )
            }
            None => invocation.root_run_id == invocation.executing_run_id,
        };
        anyhow::ensure!(
            invocation.version == self.binding.version
                && invocation.host_epoch == self.binding.host_epoch
                && within_scope
                && admitted.host_receipt.invocation_id == invocation.invocation_id
                && admitted.host_receipt.version == invocation.version
                && admitted.host_receipt.execution_kind == invocation.execution_kind
                && admitted.host_receipt.runtime_epoch == invocation.runtime_epoch
                && admitted.host_receipt.host_epoch == invocation.host_epoch
                && admitted.host_receipt.authority_revision == invocation.authority_revision
                && !admitted.host_receipt.managed_mcp_metadata,
            "Standalone claim does not match its constrained local invocation"
        );
        Ok(admitted.host_receipt.clone())
    }

    async fn consume_native(
        &self,
        admitted: &AdmittedToolInvocation,
    ) -> anyhow::Result<HostAdmissionReceipt> {
        // The runtime's existing lifecycle owns one-shot consumption and its
        // persisted intent; standalone has no separate host authority ledger.
        anyhow::ensure!(
            admitted.prepared.execution_kind == ToolExecutionKind::RuntimeNative,
            "Native claim requires runtime-native authority"
        );
        self.revalidate_claim(admitted).await
    }

    async fn finish(
        &self,
        invocation: &PreparedToolInvocation,
        _admission_id: &str,
        _outcome: AdmissionTerminalOutcome,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            invocation.host_epoch == self.binding.host_epoch,
            "Standalone admission belongs to another host binding"
        );
        Ok(())
    }
}
