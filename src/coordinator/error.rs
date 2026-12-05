use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

use super::WorkerError;
use crate::domain::WorkspacePhase;
use crate::domain::runtime::WorkspaceResourcePolicyError;
use crate::domain::signals::SignalError;
use crate::git::GitError;
use crate::hooks::{GuardRejection, HookConfigError};
use crate::profile::ProfileError;
use crate::store::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceReferenceCandidate {
    pub(crate) workspace_id: String,
    pub(crate) workspace_name: String,
    pub(crate) repository_path: PathBuf,
}

#[derive(Debug, Error)]
pub(crate) enum CoordinatorError {
    #[error("could not capture or verify the local transfer snapshot: {0}")]
    TransferSnapshot(#[source] anyhow::Error),
    #[error(transparent)]
    Signal(#[from] SignalError),
    #[error("invalid request parameters: {0}")]
    InvalidParams(String),
    #[error(transparent)]
    WorkerMcp(#[from] crate::worker_mcp::WorkerMcpError),
    #[error(
        "send the first instruction before opening this worker-bound workspace in the Codex UI"
    )]
    WorkerMcpFirstSendRequired,
    #[error(transparent)]
    HookConfig(#[from] HookConfigError),
    #[error(transparent)]
    Guard(#[from] GuardRejection),
    #[error("repository is not registered: {0}")]
    RepositoryNotRegistered(PathBuf),
    #[error(
        "repository cannot be removed while it has workspaces: {path} ({workspace_count} found); delete them first"
    )]
    RepositoryHasWorkspaces {
        path: PathBuf,
        workspace_count: usize,
    },
    #[error("workspace already exists: {0}")]
    WorkspaceExists(String),
    #[error("workspace not found: {reference}")]
    WorkspaceNotFound {
        reference: String,
        candidates: Vec<WorkspaceReferenceCandidate>,
    },
    #[error("workspace reference is ambiguous across repositories: {reference}")]
    WorkspaceReferenceAmbiguous {
        reference: String,
        candidates: Vec<WorkspaceReferenceCandidate>,
    },
    #[error(
        "context reference {reference:?} did not match a workspace in the destination repository and could not be read as a native Codex thread: {source}"
    )]
    ContextReferenceUnresolved {
        reference: String,
        #[source]
        source: WorkerError,
    },
    #[error("operation ID was already used with different parameters")]
    IdempotencyConflict,
    #[error("the selected Git base changed; run create again to review its current commit")]
    CreationBaseChanged,
    #[error(
        "the creation key has a workspace but no original receipt; inspect it without creating again"
    )]
    CreationEvidenceUnavailable,
    #[error("turn operation not found in the selected workspace")]
    TurnOperationNotFound,
    #[error(
        "operation {operation_id} may already have reached Codex and will not be retried automatically"
    )]
    OperationUncertain { operation_id: String },
    #[error("workspace must be {expected}, but is {actual:?}")]
    InvalidWorkspaceState {
        expected: &'static str,
        actual: WorkspacePhase,
    },
    #[error("workspace has no bound {0}")]
    IncompleteWorkspace(&'static str),
    #[error("workspace worktree is unavailable: {0}; inspect it with `coco doctor`")]
    WorktreeUnavailable(PathBuf),
    #[error("workspace is already being opened in the Codex terminal UI")]
    WorkspaceAttachInProgress,
    #[error("workspace cannot be retired safely: {blockers}", blockers = .0.join("; "))]
    WorkspaceRetirementBlocked(Vec<String>),
    #[error("workspace deletion is incomplete; the worktree is gone, but resource cleanup remains")]
    WorkspaceDeletionIncomplete {
        workspace_id: String,
        #[source]
        source: Box<CoordinatorError>,
    },
    #[error("the temporary workspace attach lease is missing, expired, or does not match")]
    InvalidWorkspaceAttachLease,
    #[error("profile {0:?} changed since this workspace was created")]
    ProfileChanged(String),
    #[error("Codex thread compaction failed: {0}")]
    CompactionFailed(String),
    #[error("Codex thread compaction did not finish within 15 minutes")]
    CompactionTimedOut,
    #[error(transparent)]
    ResourcePolicy(#[from] WorkspaceResourcePolicyError),
    #[error("workspace resource limits are unavailable for: {fields}", fields = .fields.join(", "))]
    ResourcePolicyUnsupported { fields: Vec<&'static str> },
    #[error("workspace resource limits could not be applied: {0}")]
    ResourcePolicyApplication(#[source] WorkerError),
    #[error("workspace resource limit recovery is incomplete for {workspace_id}")]
    ResourcePolicyRecoveryIncomplete {
        workspace_id: String,
        #[source]
        source: StoreError,
    },
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
}

impl CoordinatorError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Signal(error) | Self::Store(StoreError::Signal(error)) => error.code(),
            Self::InvalidParams(_) => "INVALID_PARAMS",
            Self::WorkerMcp(_) => "WORKER_MCP_BINDING_INVALID",
            Self::WorkerMcpFirstSendRequired => "WORKER_MCP_FIRST_SEND_REQUIRED",
            Self::HookConfig(_) => "HOOK_CONFIG_INVALID",
            Self::Guard(error) => error.code(),
            Self::RepositoryNotRegistered(_) => "REPOSITORY_NOT_REGISTERED",
            Self::RepositoryHasWorkspaces { .. } => "REPOSITORY_HAS_WORKSPACES",
            Self::WorkspaceExists(_) => "WORKSPACE_EXISTS",
            Self::WorkspaceNotFound { .. } => "WORKSPACE_NOT_FOUND",
            Self::WorkspaceReferenceAmbiguous { .. } => "WORKSPACE_REFERENCE_AMBIGUOUS",
            Self::ContextReferenceUnresolved { .. } => "CONTEXT_REFERENCE_UNRESOLVED",
            Self::IdempotencyConflict => "IDEMPOTENCY_CONFLICT",
            Self::CreationBaseChanged => "CREATE_BASE_CHANGED",
            Self::CreationEvidenceUnavailable => "CREATION_RECEIPT_MISSING",
            Self::TurnOperationNotFound => "TURN_OPERATION_NOT_FOUND",
            Self::OperationUncertain { .. } => "OPERATION_UNCERTAIN",
            Self::InvalidWorkspaceState { .. } => "INVALID_WORKSPACE_STATE",
            Self::IncompleteWorkspace(_) => "INCOMPLETE_WORKSPACE",
            Self::WorktreeUnavailable(_) => "WORKTREE_UNAVAILABLE",
            Self::WorkspaceAttachInProgress => "WORKSPACE_BUSY",
            Self::WorkspaceRetirementBlocked(_) => "WORKSPACE_RETIREMENT_BLOCKED",
            Self::WorkspaceDeletionIncomplete { .. } => "WORKSPACE_DELETION_INCOMPLETE",
            Self::InvalidWorkspaceAttachLease => "ATTACH_LEASE_INVALID",
            Self::ProfileChanged(_) => "PROFILE_CHANGED",
            Self::CompactionFailed(_) => "CODEX_COMPACTION_FAILED",
            Self::CompactionTimedOut => "CODEX_COMPACTION_TIMEOUT",
            Self::ResourcePolicy(_) => "INVALID_RESOURCE_POLICY",
            Self::ResourcePolicyUnsupported { .. } => "RESOURCE_LIMITS_UNAVAILABLE",
            Self::ResourcePolicyApplication(_) => "RESOURCE_LIMIT_APPLICATION_FAILED",
            Self::ResourcePolicyRecoveryIncomplete { .. } => "RESOURCE_LIMIT_UPDATE_INCOMPLETE",
            Self::Git(GitError::DirtyRepository(_)) => "DIRTY_SOURCE",
            Self::Git(GitError::InvalidWorkspaceName(_)) => "INVALID_WORKSPACE_NAME",
            Self::Git(GitError::BranchCollision { .. } | GitError::DestinationExists(_)) => {
                "WORKSPACE_COLLISION"
            }
            Self::Git(GitError::NotAWorktree(_)) => "NOT_A_GIT_REPOSITORY",
            Self::Git(_) => "GIT_ERROR",
            Self::Store(StoreError::NotFound { .. }) => "NOT_FOUND",
            Self::Store(StoreError::InvalidWorkspaceTransition { .. }) => "INVALID_WORKSPACE_STATE",
            Self::Store(StoreError::InvalidDecisionState { .. }) => "INVALID_DECISION_STATE",
            Self::Store(StoreError::DecisionGenerationMismatch { .. }) => "STALE_DECISION",
            Self::Store(StoreError::InterruptModeConflict { .. }) => "TURN_INTERRUPT_MODE_CONFLICT",
            Self::Store(StoreError::CreationKeyRetired) => "IDEMPOTENCY_CONFLICT",
            Self::Store(StoreError::DeletionClaimMismatch) => "DELETION_CLAIM_INVALID",
            Self::Store(StoreError::WorkerMcpBindingMissing) => "WORKER_MCP_BINDING_UNAVAILABLE",
            Self::Store(StoreError::RemoteWorkerConflict) => "REMOTE_WORKER_CONFLICT",
            Self::Store(StoreError::WorkerAssignmentBusy) => "WORKER_ASSIGNMENT_BUSY",
            Self::Store(StoreError::HomeExecutionStopPending) => "HOME_EXECUTION_STOP_PENDING",
            Self::Store(StoreError::RemoteExecutorStopRequired) => "REMOTE_STOP_REQUIRED",
            Self::Store(StoreError::WorkerResourcePolicyBusy) => "RESOURCE_LIMITS_RUNTIME_BUSY",
            Self::Store(StoreError::WorkspaceTransferHeld) => "WORKSPACE_TRANSFER_HELD",
            Self::Store(StoreError::WorkspaceTransferConflict) => "WORKSPACE_TRANSFER_CONFLICT",
            Self::Store(StoreError::WorkspaceTransferHookBusy) => "WORKSPACE_TRANSFER_HOOK_BUSY",
            Self::TransferSnapshot(_) => "WORKSPACE_TRANSFER_SNAPSHOT_UNAVAILABLE",
            Self::Store(_) => "INTERNAL",
            Self::Profile(ProfileError::NotFound { .. }) => "PROFILE_NOT_FOUND",
            Self::Profile(_) => "INVALID_PROFILE",
            Self::Worker(WorkerError::ApprovalPolicyUnconfirmed) => {
                "CODEX_APPROVAL_POLICY_UNCONFIRMED"
            }
            Self::Worker(WorkerError::ContextBoundaryUnsupported) => "CONTEXT_SOURCE_UNSUPPORTED",
            Self::Worker(WorkerError::ExactInterruptUnsupported) => "TURN_INTERRUPT_UNSUPPORTED",
            Self::Worker(WorkerError::BestEffortInterruptUnsupported) => {
                "TURN_INTERRUPT_UNSUPPORTED"
            }
            Self::Worker(WorkerError::TurnInterruptRejected) => "TURN_INTERRUPT_REJECTED",
            Self::Worker(WorkerError::TurnInterruptTimedOut) => "TURN_INTERRUPT_UNCERTAIN",
            Self::Worker(WorkerError::RuntimeStopBlocked(_)) => "RUNTIME_STOP_BLOCKED",
            Self::Worker(WorkerError::TransferHistoryTooLarge { .. }) => "MOVE_HISTORY_TOO_LARGE",
            Self::Worker(WorkerError::RuntimeStopUnconfirmed) => "RUNTIME_STOP_UNCONFIRMED",
            Self::Worker(WorkerError::RemoteExecution { .. }) => "REMOTE_EXECUTION_UNAVAILABLE",
            Self::Worker(_) => "CODEX_ERROR",
        }
    }

    pub(crate) fn data(&self) -> Option<Value> {
        match self {
            Self::WorkspaceNotFound { candidates, .. } if !candidates.is_empty() => {
                Some(json!({"matches": candidates}))
            }
            Self::WorkspaceReferenceAmbiguous { candidates, .. } => {
                Some(json!({"matches": candidates}))
            }
            Self::OperationUncertain { operation_id } => Some(json!({"operationId": operation_id})),
            Self::RepositoryHasWorkspaces {
                path,
                workspace_count,
            } => Some(json!({
                "repositoryPath": path,
                "workspaceCount": workspace_count,
            })),
            Self::WorkspaceRetirementBlocked(blockers) => Some(json!({"blockers": blockers})),
            Self::WorkspaceDeletionIncomplete {
                workspace_id,
                source,
            } => Some(json!({
                "workspaceId": workspace_id, "worktreeRemoved": true, "causeCode": source.code(),
            })),
            Self::ResourcePolicyRecoveryIncomplete { workspace_id, .. } => {
                Some(json!({"workspaceId": workspace_id}))
            }
            Self::Git(GitError::DirtyRepository(path)) => Some(json!({"repositoryPath": path})),
            Self::Guard(error) => {
                let (guard_id, action, reason) = error.details();
                Some(json!({
                    "guardId": guard_id,
                    "action": action.as_str(),
                    "reason": reason,
                }))
            }
            _ => None,
        }
    }
}
