use std::collections::HashMap;
use std::error::Error as StdError;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;

use crate::diagnostics::CheckoutInspection;
use crate::domain::control::InheritedMcpServer;
use crate::domain::remote_worker::{Installation, Placement, Route, WorkspaceRoute};
use crate::domain::runtime::{
    WorkspaceExecutorStatus, WorkspaceResourceCapabilities, WorkspaceResourceControllerStatus,
    WorkspaceResourcePolicySnapshot, WorkspaceRuntimeResources, WorkspaceRuntimeState,
};
use crate::domain::turns::TurnTerminalStatus;
use crate::domain::usage::NativeThreadCostEstimate;
use crate::domain::{CodexModel, CodexThreadStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeTurnOutcome {
    InProgress,
    Finished(TurnTerminalStatus),
    Unavailable,
    HistoryUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeAccountQuota {
    pub(crate) ordinary_usage_allowed: Option<bool>,
    pub(crate) buckets: Vec<NativeAccountQuotaBucket>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeAccountQuotaBucket {
    pub(crate) limit_id: String,
    pub(crate) limit_name: Option<String>,
    pub(crate) normal_model_slug: Option<String>,
    pub(crate) primary: Option<NativeAccountQuotaWindow>,
    pub(crate) secondary: Option<NativeAccountQuotaWindow>,
    pub(crate) rate_limit_reached_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeAccountQuotaWindow {
    pub(crate) used_percent: i32,
    pub(crate) window_duration_mins: Option<i64>,
    pub(crate) resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NativeAccountQuotaRead {
    Available(NativeAccountQuota),
    UnsupportedAuthentication,
    UnsupportedServer,
    NotReported,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StartedThread {
    pub(crate) id: String,
    pub(crate) status: CodexThreadStatus,
    pub(crate) cwd: PathBuf,
    pub(crate) response: Value,
}

pub(crate) struct ForkThreadTarget<'a> {
    pub(crate) workspace_id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) cwd: &'a Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartedTurn {
    pub(crate) id: String,
}

/// Opaque execution placement selected by the worker adapter for one CoCo
/// workspace. The coordinator only carries this to trusted interactive
/// clients; Codex-specific registration and process ownership stay in the
/// daemon adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerExecutionEnvironment {
    pub(crate) environment_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) runtime_workspace_roots: Vec<PathBuf>,
}

/// Stable subset of a native Codex thread used to hydrate CoCo projections.
///
/// App Server wire payloads stay in the daemon adapter. In particular, callers
/// cannot accidentally make storage or public protocol types depend on the
/// complete native response shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeThread {
    pub(crate) id: String,
    pub(crate) recency_at_ms: Option<i64>,
    pub(crate) cwd: PathBuf,
    pub(crate) name: Option<String>,
    pub(crate) status: CodexThreadStatus,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) forked_from_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocatedNativeThread {
    pub(crate) thread: NativeThread,
    pub(crate) archived: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerCheckoutProbe {
    Verified {
        inspection: Option<CheckoutInspection>,
    },
    Unconfirmed,
    NotConfigured,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpectedWorkerCheckout<'a> {
    Branch(&'a str),
    Detached,
}

#[derive(Debug, Error)]
pub(crate) enum WorkerError {
    #[error(transparent)]
    Runtime(Box<dyn StdError + Send + Sync>),
    /// The worker proves that no turn was started. Transport failures and
    /// unclassified RPC errors must remain `Runtime`, never this variant.
    #[error(transparent)]
    TurnRejected(Box<dyn StdError + Send + Sync>),
    #[error("Codex response is missing required field {0}")]
    InvalidResponse(&'static str),
    #[error("Codex response contains an invalid native thread status: {0}")]
    InvalidThreadStatus(String),
    #[error("Codex returned an invalid model catalog: {0}")]
    InvalidModelCatalog(String),
    #[error("Codex returned an invalid thread read response: {0}")]
    InvalidThreadRead(String),
    #[error("Codex did not confirm the approval policy selected in the workspace profile")]
    ApprovalPolicyUnconfirmed,
    #[error("{0}")]
    RuntimeStopBlocked(&'static str),
    #[error(
        "recorded Codex conversation is {actual_bytes} bytes; Move allows up to {limit_mib} MiB",
        limit_mib = crate::domain::workspace_transfer::MAX_MOVE_ROLLOUT_BYTES / (1024 * 1024)
    )]
    TransferHistoryTooLarge { actual_bytes: u64 },
    #[error("worker stop is unconfirmed; inspect the same generation and retry runtime stop")]
    RuntimeStopUnconfirmed,
    #[error("{message}")]
    RemoteExecution {
        message: &'static str,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error(
        "This conversation has older Codex history without a usable fork boundary. Finish a new turn in the source with current Codex, then retry"
    )]
    ContextBoundaryUnsupported,
    #[error(
        "the execution backend cannot guarantee atomic exact-turn interruption; no interrupt was sent"
    )]
    ExactInterruptUnsupported,
    #[error(
        "the execution backend does not support verified best-effort interruption; no interrupt was sent"
    )]
    BestEffortInterruptUnsupported,
    #[error("Codex rejected the stored interrupt target; no fallback interrupt was sent")]
    TurnInterruptRejected,
    #[error(
        "the interrupt reply timed out; its outcome is unknown; inspect the same operation before retrying"
    )]
    TurnInterruptTimedOut,
    #[error("Codex returned an invalid thread usage response: {0}")]
    InvalidThreadUsage(String),
    #[error("Codex returned an invalid account quota response: {0}")]
    InvalidAccountQuota(String),
    #[error("Codex thread ID mismatch: expected {expected}, received {actual}")]
    ThreadIdMismatch { expected: String, actual: String },
    #[error("Codex thread cwd mismatch: expected {expected}, received {actual}")]
    CwdMismatch { expected: PathBuf, actual: PathBuf },
    #[error("workspace resource limits are unsupported by the selected execution backend: {fields}", fields = .fields.join(", "))]
    ResourcePolicyUnsupported { fields: Vec<&'static str> },
}

impl WorkerError {
    pub(crate) fn runtime(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Runtime(Box::new(source))
    }
}

#[async_trait]
pub(crate) trait WorkerRuntime: Send + Sync + 'static {
    /// Resolve a configured worker for a new assignment, without starting it.
    fn select_worker(&self, _name: &str) -> Option<Installation> {
        None
    }

    fn worker_installations_with_id(&self, _id: uuid::Uuid) -> Vec<Installation> {
        Vec::new()
    }

    async fn check_worker_assignment_target(
        &self,
        _workspace: &str,
        _installation: &crate::domain::remote_worker::Installation,
        _cwd: &Path,
        _common_dir: &Path,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "worker assignment is not available",
        ))
    }

    async fn native_thread_is_loaded(&self, _thread: &str) -> Result<bool, WorkerError> {
        Err(WorkerError::InvalidResponse("native loaded thread list"))
    }

    async fn list_models(&self) -> Result<Vec<CodexModel>, WorkerError>;

    /// Enumerate inherited names and transport kinds, never recipes. Disabled
    /// project layers must remain excluded after native folder-trust changes.
    async fn control_mcp_servers(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<InheritedMcpServer>, WorkerError> {
        Err(WorkerError::InvalidResponse(
            "verified control session configuration",
        ))
    }

    /// Must reject any preexisting effective native server slot. Codex merges
    /// tables recursively, so replacing a partial entry is not safe.
    async fn verify_worker_mcp_slots(
        &self,
        _cwd: &Path,
        _slots: &[String],
    ) -> Result<(), WorkerError> {
        Err(WorkerError::InvalidResponse(
            "verified worker MCP base config",
        ))
    }

    /// Reads account-global Codex quota without loading a native thread or
    /// starting a workspace executor.
    async fn read_account_quota(&self) -> Result<NativeAccountQuotaRead, WorkerError> {
        Ok(NativeAccountQuotaRead::NotReported)
    }

    /// Reads native thread truth without loading it or applying configuration.
    ///
    /// The default keeps existing test and alternate worker implementations
    /// source-compatible while the read path is introduced behind this port.
    async fn read_thread(&self, _thread_id: &str) -> Result<NativeThread, WorkerError> {
        Err(WorkerError::InvalidThreadRead(
            "thread/read is not supported by this worker".to_owned(),
        ))
    }

    /// Returns the latest terminal native turn boundary without loading the
    /// source or exposing its conversation items to the coordinator.
    async fn last_completed_turn_id(&self, thread_id: &str) -> Result<Option<String>, WorkerError>;

    /// Metadata-only lookup. Unavailable is not proof of absence. Do not scan
    /// legacy transcripts: return HistoryUnavailable without a history read.
    /// The application supplies the total native-response deadline.
    async fn read_turn_outcome(
        &self,
        _thread_id: &str,
        _turn_id: &str,
    ) -> Result<NativeTurnOutcome, WorkerError> {
        Ok(NativeTurnOutcome::Unavailable)
    }

    /// The native implementation must atomically target this exact turn;
    /// checking and then interrupting the current turn is not equivalent.
    fn supports_exact_turn_interrupt(&self) -> bool {
        false
    }

    async fn interrupt_turn(&self, _thread_id: &str, _turn_id: &str) -> Result<(), WorkerError> {
        Err(WorkerError::ExactInterruptUnsupported)
    }

    /// Best-effort support does NOT imply atomic exact-target cancellation.
    fn supports_best_effort_turn_interrupt(&self) -> bool {
        false
    }

    async fn interrupt_turn_best_effort(
        &self,
        _thread_id: &str,
        _turn_id: &str,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::BestEffortInterruptUnsupported)
    }

    /// Reads an optional backend-owned billing estimate without loading the
    /// native thread or starting its workspace executor.
    async fn read_thread_cost(
        &self,
        _thread_id: &str,
    ) -> Result<Option<NativeThreadCostEstimate>, WorkerError> {
        Ok(None)
    }

    /// Finds a thread only after Codex has persisted it. An in-memory thread or
    /// an empty rollout is not proof, even when the thread is loaded.
    async fn find_materialized_thread(
        &self,
        thread_id: &str,
        _cwd: &Path,
    ) -> Result<Option<NativeThread>, WorkerError> {
        self.read_thread(thread_id).await.map(Some)
    }

    async fn set_thread_name(&self, thread_id: &str, name: &str) -> Result<(), WorkerError>;

    /// Locates a persisted thread without loading it, including archived storage.
    async fn locate_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<LocatedNativeThread>, WorkerError>;

    /// Lists every native descendant because archive/delete cascade in Codex.
    async fn list_thread_descendants(&self, thread_id: &str) -> Result<Vec<String>, WorkerError>;

    async fn background_terminal_count(&self, thread_id: &str) -> Result<usize, WorkerError>;

    async fn unsubscribe_thread(&self, thread_id: &str) -> Result<(), WorkerError>;

    async fn archive_thread(&self, thread_id: &str) -> Result<(), WorkerError>;

    async fn unarchive_thread(&self, thread_id: &str) -> Result<NativeThread, WorkerError>;

    async fn delete_thread(&self, thread_id: &str) -> Result<(), WorkerError>;

    /// Lazily prepares an execution environment for a workspace. Workers that
    /// execute in their control-plane process retain the legacy `None`
    /// behavior.
    async fn prepare_workspace_execution(
        &self,
        _workspace_id: &str,
        _cwd: &Path,
    ) -> Result<Option<WorkerExecutionEnvironment>, WorkerError> {
        Ok(None)
    }

    fn observe_workspace_executor(
        &self,
        _workspace_id: &str,
        _route: &WorkspaceRoute,
    ) -> Option<WorkspaceExecutorStatus> {
        None
    }

    fn remote_placement_enabled(&self) -> bool {
        false
    }

    fn home_execution_binding(&self) -> Option<String> {
        None
    }

    async fn stop_held_home_scope(
        &self,
        _workspace: &str,
        _scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        Ok(crate::domain::transfer_stop::ScopeObservation::Unconfirmed)
    }

    /// Observe the exact environment selected when a remote terminal joined.
    /// Never start, repair or reassign a worker from a lease check.
    async fn remote_environment_ready(
        &self,
        _workspace_id: &str,
        _environment_id: &str,
    ) -> Result<bool, WorkerError> {
        Ok(false)
    }

    /// Stops an execution boundary owned by one workspace. Implementations
    /// without per-workspace runtimes have nothing to stop.
    async fn stop_workspace_execution(&self, _workspace_id: &str) -> Result<(), WorkerError> {
        Ok(())
    }

    async fn capture_home_scope(
        &self,
        _workspace: &str,
        _cwd: &Path,
    ) -> Result<crate::domain::transfer_stop::ScopeIdentity, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "no verified home execution scope",
        ))
    }

    async fn stop_owned_transfer_scope(
        &self,
        _workspace: &str,
        _scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "no verified local transfer stop boundary",
        ))
    }

    async fn observe_local_transfer_stop(
        &self,
        _workspace: &str,
        _scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        Ok(crate::domain::transfer_stop::ScopeObservation::Unconfirmed)
    }

    /// Revoke only the pinned remote attempt. The transfer journal already
    /// holds the workspace; positive observation is a separate operation.
    async fn stop_remote_transfer_execution(
        &self,
        _workspace: &str,
        _boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "no verified Worker stop boundary",
        ))
    }

    async fn observe_remote_transfer_stop(
        &self,
        _workspace: &str,
        _boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "no verified Worker stop boundary",
        ))
    }

    /// Check only the persisted file metadata of the exact bound conversation.
    /// Do not load its turns, resume it or read rollout contents.
    async fn transfer_history_size(
        &self,
        _thread: &str,
        _cwd: &Path,
        _codex_home: &Path,
    ) -> Result<u64, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "native transfer history size is unavailable",
        ))
    }

    /// Resolve and copy just the exact bound rollout. Returning None means
    /// the conversation has not unloaded; no stop or resume is triggered.
    async fn transfer_history(
        &self,
        _thread: &str,
        _cwd: &Path,
        _codex_home: &Path,
        _require_unloaded: bool,
    ) -> Result<Option<crate::domain::workspace_transfer::TransferHistory>, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "native transfer history is unavailable",
        ))
    }

    fn transfer_version(&self) -> Option<crate::domain::workspace_transfer::MoveCodexVersion> {
        None
    }

    async fn transfer_probe_version(
        &self,
    ) -> Result<crate::domain::workspace_transfer::MoveCodexVersion, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "the destination's native Move verifier is unavailable",
        ))
    }

    async fn probe_transfer_history(
        &self,
        _stage: &Path,
        _cwd: &Path,
        _conversation: &crate::domain::workspace_transfer::ArchivedConversation,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "isolated target history proof is unavailable",
        ))
    }

    async fn check_handoff_history(
        &self,
        _home: &Path,
        _cwd: &Path,
        _conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        _rollout: &[u8],
        _allow_adoption: bool,
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "live handoff is unavailable",
        ))
    }

    async fn adopt_handoff_history(
        &self,
        _home: &Path,
        _cwd: &Path,
        _conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        _rollout: &[u8],
    ) -> Result<(), WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "live handoff is unavailable",
        ))
    }

    /// Probe the pinned installation, optionally inspecting saved Git paths.
    async fn diagnose_worker_checkout(
        &self,
        _placement: &Placement,
        _checkout: Option<ExpectedWorkerCheckout<'_>>,
    ) -> WorkerCheckoutProbe {
        WorkerCheckoutProbe::Unconfirmed
    }

    /// Stop only the reviewed, lost worker generation. `Ok(false)` confirms
    /// physical stop but not cleanup of its stale native terminal state.
    async fn stop_lost_workspace_execution(
        &self,
        _workspace_id: &str,
        _attempt: crate::domain::remote_worker::Attempt,
        _thread_id: Option<&str>,
    ) -> Result<bool, WorkerError> {
        Err(WorkerError::RuntimeStopBlocked(
            "experimental remote runtime stop is not available",
        ))
    }

    /// Returns an ephemeral observation without starting an inactive runtime.
    async fn workspace_resources(
        &self,
        _workspace_id: &str,
    ) -> Result<Option<WorkspaceRuntimeResources>, WorkerError> {
        Ok(None)
    }

    /// Remote snapshots are opt-in status data, never a statusline probe.
    async fn observe_remote_resources(
        &self,
        _targets: &[(String, Route)],
    ) -> HashMap<String, WorkspaceRuntimeResources> {
        HashMap::new()
    }

    fn workspace_resource_capabilities(&self) -> WorkspaceResourceCapabilities {
        WorkspaceResourceCapabilities::unavailable()
    }

    async fn workspace_resource_policy_status(
        &self,
        _workspace_id: &str,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        Ok(WorkspaceResourceControllerStatus {
            capabilities: self.workspace_resource_capabilities(),
            runtime_state: WorkspaceRuntimeState::Inactive,
            applied_policy: None,
        })
    }

    async fn configure_workspace_resource_policy(
        &self,
        workspace_id: &str,
        snapshot: WorkspaceResourcePolicySnapshot,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        let unsupported = self
            .workspace_resource_capabilities()
            .unsupported_fields(&snapshot.policy);
        if !unsupported.is_empty() {
            return Err(WorkerError::ResourcePolicyUnsupported {
                fields: unsupported,
            });
        }
        self.workspace_resource_policy_status(workspace_id).await
    }

    async fn start_thread(
        &self,
        workspace_id: &str,
        name: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError>;

    async fn fork_thread(
        &self,
        target: ForkThreadTarget<'_>,
        source_thread_id: &str,
        last_turn_id: Option<&str>,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError>;

    /// Requests compaction. Completion is observed through App Server events
    /// by the coordinator rather than inferred from this immediate response.
    async fn compact_thread(&self, thread_id: &str) -> Result<(), WorkerError>;

    async fn resume_thread(
        &self,
        workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError>;

    async fn start_turn(
        &self,
        workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        client_message_id: &str,
        message: &str,
        additional_context: Option<Value>,
    ) -> Result<StartedTurn, WorkerError>;

    async fn respond_to_request(&self, id: Value, result: Value) -> Result<(), WorkerError>;
}

impl super::Coordinator {
    pub(crate) async fn list_models(&self) -> Result<Vec<CodexModel>, super::CoordinatorError> {
        Ok(self.worker.list_models().await?)
    }
}
