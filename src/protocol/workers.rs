use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    DaemonMethod, DaemonRequest, DiagnosticCheck, HomeWorkspaceSelection, RepositoryScope,
};
use crate::domain::remote_worker::Installation;
pub(crate) use crate::domain::remote_worker::WorkerRegistration as WorkerRegisterParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerKind {
    Local,
    Ssh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerSummary {
    pub(crate) name: String,
    pub(crate) kind: WorkerKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerListParams {}

impl DaemonRequest for WorkerListParams {
    type Response = Vec<WorkerSummary>;
    const METHOD: DaemonMethod = DaemonMethod::WorkerList;
}

/// Resolve the original client's already-provisioned worker on this home.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerResolveParams {
    pub(crate) installation_id: Uuid,
}

impl DaemonRequest for WorkerResolveParams {
    type Response = Installation;
    const METHOD: DaemonMethod = DaemonMethod::WorkerResolve;
}

impl DaemonRequest for WorkerRegisterParams {
    type Response = WorkerSummary;
    const METHOD: DaemonMethod = DaemonMethod::WorkerRegister;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerRemoveParams {
    pub(crate) worker: String,
}

impl DaemonRequest for WorkerRemoveParams {
    type Response = WorkerRemoveResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkerRemove;
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerRemoveResult {
    pub(crate) still_configured: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum WorkspaceWorkerRequest {
    Named(String),
    Pinned(Installation),
}

impl WorkspaceWorkerRequest {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::Pinned(worker) => &worker.name,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerDoctorParams {
    pub(crate) worker: String,
}

impl DaemonRequest for WorkerDoctorParams {
    type Response = WorkerDoctorResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkerDoctor;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerDoctorResult {
    pub(crate) worker: WorkerSummary,
    pub(crate) checks: Vec<DiagnosticCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkerDestination {
    Home,
    Worker { name: String },
    Installation { id: uuid::Uuid },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerAssignmentReview {
    pub(crate) workspace_id: String,
    pub(crate) stamp: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerAssignParams {
    pub(crate) target: WorkerAssignTarget,
    pub(crate) destination: WorkerDestination,
    // The first request is read-only. A change must match that exact review.
    pub(crate) reviewed: Option<WorkerAssignmentReview>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkerAssignTarget {
    Scoped {
        scope: RepositoryScope,
        workspace: String,
    },
    Selected {
        selection: HomeWorkspaceSelection,
    },
}

impl DaemonRequest for WorkerAssignParams {
    type Response = WorkerAssignResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkerAssign;
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerAssignResult {
    pub(crate) review: WorkerAssignmentReview,
    pub(crate) workspace_name: String,
    pub(crate) previous_worker: Option<String>,
    pub(crate) worker: Option<String>,
    pub(crate) changes: bool,
    pub(crate) stops_runtime: bool,
    pub(crate) has_conversation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum RuntimeStopTarget {
    // Preserve the original Worker request and reply encoding.
    Worker {
        workspace_id: String,
        generation: NonZeroU32,
        ticket: uuid::Uuid,
        stage: crate::domain::remote_worker::Stage,
    },
    HomeMove {
        workspace_id: String,
        transfer_id: uuid::Uuid,
        stop_id: uuid::Uuid,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeStopParams {
    pub(crate) scope: RepositoryScope,
    pub(crate) workspace: String,
    // A request without a reviewed identity is read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expected: Option<RuntimeStopTarget>,
}

impl DaemonRequest for RuntimeStopParams {
    type Response = RuntimeStopResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceRuntimeStop;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeStopState {
    Preview,
    NotDispatched,
    Stopped,
    StoppedCleanupPending,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeStopResult {
    pub(crate) target: RuntimeStopTarget,
    pub(crate) workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worker: Option<String>,
    pub(crate) state: RuntimeStopState,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runtime_stop_keeps_the_worker_wire_and_distinguishes_a_home_move() {
        let worker = json!({
            "target": {
                "workspaceId": "fixture",
                "generation": 2,
                "ticket": Uuid::nil(),
                "stage": "registered"
            },
            "worker": "laptop",
            "workspaceName": "example",
            "state": "preview"
        });
        let reply: RuntimeStopResult = serde_json::from_value(worker.clone()).unwrap();
        assert!(matches!(reply.target, RuntimeStopTarget::Worker { .. }));
        assert_eq!(serde_json::to_value(reply).unwrap(), worker);

        let home = json!({
            "target": {
                "workspaceId": "fixture",
                "transferId": Uuid::nil(),
                "stopId": Uuid::nil(),
            },
            "workspaceName": "example",
            "state": "preview"
        });
        let reply: RuntimeStopResult = serde_json::from_value(home.clone()).unwrap();
        assert!(matches!(reply.target, RuntimeStopTarget::HomeMove { .. }));
        assert_eq!(serde_json::to_value(reply).unwrap(), home);
        let mut mixed = worker["target"].clone();
        mixed["stopId"] = json!(Uuid::nil());
        assert!(serde_json::from_value::<RuntimeStopTarget>(mixed).is_err());
    }
}
