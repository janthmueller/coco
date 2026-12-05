use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::activity::WorkspaceActivity;
use crate::domain::clients::{ClientMetadata, WorkspaceClient};
pub(crate) use crate::domain::git_tracking::{GitTracking, GitTrackingState};
pub(crate) use crate::domain::remote_worker::WorkspaceExecutionTarget;
pub(crate) use crate::domain::runtime::WorkspaceExecutorStatus;
use crate::domain::runtime::{
    WorkspaceResourceControllerStatus, WorkspaceResourcePolicySnapshot, WorkspaceRuntimeResources,
};
use crate::domain::usage::{NativeThreadCostGroup, WorkspaceTokenUsageCheckpoint};
use crate::domain::{
    Audit, AuditOutcome, CodexModel, ContextMode, Decision, GitObservation, NormalizedEvent,
    Repository, Workspace,
};

#[cfg(test)]
mod clients_tests;
mod control;
mod doctor;
mod git_source;
mod home_decision;
mod home_jump;
mod hooks;
mod navigation;
mod repo_import;
mod retirement;
mod setup;
mod signals;
mod statusline;
mod temporary;
mod transfer_handoff;
mod transfer_peer;
mod transfer_source;
mod transfer_stop;
mod transfer_target;
mod turns;
mod workers;
pub(crate) use crate::domain::turns::{
    TurnInterruptAttempt, TurnInterruptAttemptState, TurnInterruptMode, TurnTerminalStatus,
};
pub(crate) use control::*;
pub(crate) use doctor::*;
pub(crate) use git_source::*;
pub(crate) use home_decision::*;
pub(crate) use home_jump::*;
pub(crate) use hooks::*;
pub(crate) use navigation::*;
pub(crate) use repo_import::*;
pub(crate) use retirement::*;
pub(crate) use setup::*;
pub(crate) use signals::*;
pub(crate) use statusline::*;
pub(crate) use temporary::*;
pub(crate) use transfer_handoff::*;
pub(crate) use transfer_peer::*;
pub(crate) use transfer_source::*;
pub(crate) use transfer_stop::*;
pub(crate) use transfer_target::*;
pub(crate) use turns::*;
pub(crate) use workers::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DaemonMethod {
    Health,
    Doctor,
    WorkspaceDoctor,
    WorkerList,
    WorkerResolve,
    WorkerDoctor,
    WorkerRegister,
    WorkerRemove,
    WorkerAssign,
    WorkspaceRuntimeStop,
    WorkspaceTransferSource,
    WorkspaceTransferSourceStop,
    WorkspaceTransferTarget,
    WorkspaceTransferHandoff,
    WorkspaceTransferPeer,
    ControlSessionPrepare,
    ModelList,
    AccountQuotaGet,
    RepositoryRegister,
    RepositoryProvision,
    RepositoryRemove,
    RepositoryResolve,
    RepositoryList,
    RepositoryGitInspect,
    WorkspaceCreate,
    WorkspaceSetup,
    WorkspaceCreationGet,
    WorkspaceClose,
    WorkspaceReopen,
    WorkspaceDelete,
    WorkspaceDeleteOperation,
    WorkspaceDeletionGet,
    WorkspaceList,
    WorkspaceGet,
    WorkspaceStatusline,
    WorkspacePathGet,
    WorkspacePathList,
    WorkspaceHomeJumpCatalog,
    WorkspaceHomeJumpAttach,
    WorkspaceUsageList,
    WorkspaceUsageGet,
    WorkspaceLimitsGet,
    WorkspaceLimitsSet,
    WorkspaceLimitsReset,
    WorkspaceAttach,
    WorkspaceAttachRenew,
    WorkspaceAttachAdopt,
    WorkspaceAttachRelease,
    WorkspaceAttachFinish,
    WorkspaceAttachDisarmCleanup,
    TurnStart,
    WorkspaceHomeTurnStart,
    TurnResult,
    TurnGet,
    TurnInterrupt,
    EventList,
    WorkspaceDiff,
    DecisionHomeLookup,
    DecisionGet,
    DecisionRespond,
    AuditRecord,
    SignalCatalogLoad,
    SignalTypeList,
    SignalEmit,
    SignalList,
    HookList,
    HookReload,
    HookDeliveryList,
}

impl DaemonMethod {
    #[cfg(test)]
    pub const ALL: [Self; 68] = [
        Self::Health,
        Self::Doctor,
        Self::WorkspaceDoctor,
        Self::WorkerList,
        Self::WorkerResolve,
        Self::WorkerDoctor,
        Self::WorkerRegister,
        Self::WorkerRemove,
        Self::WorkerAssign,
        Self::WorkspaceRuntimeStop,
        Self::WorkspaceTransferSource,
        Self::WorkspaceTransferSourceStop,
        Self::WorkspaceTransferTarget,
        Self::WorkspaceTransferHandoff,
        Self::WorkspaceTransferPeer,
        Self::ControlSessionPrepare,
        Self::ModelList,
        Self::AccountQuotaGet,
        Self::RepositoryRegister,
        Self::RepositoryProvision,
        Self::RepositoryRemove,
        Self::RepositoryResolve,
        Self::RepositoryList,
        Self::RepositoryGitInspect,
        Self::WorkspaceCreate,
        Self::WorkspaceSetup,
        Self::WorkspaceCreationGet,
        Self::WorkspaceClose,
        Self::WorkspaceReopen,
        Self::WorkspaceDelete,
        Self::WorkspaceDeleteOperation,
        Self::WorkspaceDeletionGet,
        Self::WorkspaceList,
        Self::WorkspaceGet,
        Self::WorkspaceStatusline,
        Self::WorkspacePathGet,
        Self::WorkspacePathList,
        Self::WorkspaceHomeJumpCatalog,
        Self::WorkspaceHomeJumpAttach,
        Self::WorkspaceUsageList,
        Self::WorkspaceUsageGet,
        Self::WorkspaceLimitsGet,
        Self::WorkspaceLimitsSet,
        Self::WorkspaceLimitsReset,
        Self::WorkspaceAttach,
        Self::WorkspaceAttachRenew,
        Self::WorkspaceAttachAdopt,
        Self::WorkspaceAttachRelease,
        Self::WorkspaceAttachFinish,
        Self::WorkspaceAttachDisarmCleanup,
        Self::TurnStart,
        Self::WorkspaceHomeTurnStart,
        Self::TurnResult,
        Self::TurnGet,
        Self::TurnInterrupt,
        Self::EventList,
        Self::WorkspaceDiff,
        Self::DecisionHomeLookup,
        Self::DecisionGet,
        Self::DecisionRespond,
        Self::AuditRecord,
        Self::SignalCatalogLoad,
        Self::SignalTypeList,
        Self::SignalEmit,
        Self::SignalList,
        Self::HookList,
        Self::HookReload,
        Self::HookDeliveryList,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Doctor => "doctor",
            Self::WorkspaceDoctor => "workspace.doctor",
            Self::WorkerList => "worker.list",
            Self::WorkerResolve => "worker.resolve",
            Self::WorkerDoctor => "worker.doctor",
            Self::WorkerRegister => "worker.register",
            Self::WorkerRemove => "worker.remove",
            Self::WorkerAssign => "worker.assign",
            Self::WorkspaceRuntimeStop => "workspace.runtime.stop",
            Self::WorkspaceTransferSource => "workspace.transfer.source",
            Self::WorkspaceTransferSourceStop => "workspace.transfer.source.stop",
            Self::WorkspaceTransferTarget => "workspace.transfer.target",
            Self::WorkspaceTransferHandoff => "workspace.transfer.handoff",
            Self::WorkspaceTransferPeer => "workspace.transfer.peer",
            Self::ControlSessionPrepare => "controlSession.prepare",
            Self::ModelList => "model.list",
            Self::AccountQuotaGet => "account.quota.get",
            Self::RepositoryRegister => "repository.register",
            Self::RepositoryProvision => "repository.provision.local",
            Self::RepositoryRemove => "repository.remove",
            Self::RepositoryResolve => "repository.resolve",
            Self::RepositoryList => "repository.list",
            Self::RepositoryGitInspect => "repository.git.inspect",
            Self::WorkspaceCreate => "workspace.create",
            Self::WorkspaceSetup => "workspace.setup",
            Self::WorkspaceCreationGet => "workspaceCreation.get",
            Self::WorkspaceClose => "workspace.close",
            Self::WorkspaceReopen => "workspace.reopen",
            Self::WorkspaceDelete => "workspace.delete",
            Self::WorkspaceDeleteOperation => "workspace.deleteOperation",
            Self::WorkspaceDeletionGet => "workspaceDeletion.get",
            Self::WorkspaceList => "workspace.list",
            Self::WorkspaceGet => "workspace.get",
            Self::WorkspaceStatusline => "workspace.statusline",
            Self::WorkspacePathGet => "workspace.path.get",
            Self::WorkspacePathList => "workspace.path.list",
            Self::WorkspaceHomeJumpCatalog => "workspace.homeJump.catalog",
            Self::WorkspaceHomeJumpAttach => "workspace.homeJump.attach",
            Self::WorkspaceUsageList => "workspace.usage.list",
            Self::WorkspaceUsageGet => "workspace.usage.get",
            Self::WorkspaceLimitsGet => "workspace.limits.get",
            Self::WorkspaceLimitsSet => "workspace.limits.set",
            Self::WorkspaceLimitsReset => "workspace.limits.reset",
            Self::WorkspaceAttach => "workspace.attach",
            Self::WorkspaceAttachRenew => "workspace.attach.renew",
            Self::WorkspaceAttachAdopt => "workspace.attach.adopt",
            Self::WorkspaceAttachRelease => "workspace.attach.release",
            Self::WorkspaceAttachFinish => "workspace.attach.finish",
            Self::WorkspaceAttachDisarmCleanup => "workspace.attach.disarmCleanup",
            Self::TurnStart => "turn.start",
            Self::WorkspaceHomeTurnStart => "workspace.homeTurn.start",
            Self::TurnResult => "turn.result",
            Self::TurnGet => "turn.get",
            Self::TurnInterrupt => "turn.interrupt",
            Self::EventList => "event.list",
            Self::WorkspaceDiff => "workspace.diff",
            Self::DecisionHomeLookup => "decision.homeLookup",
            Self::DecisionGet => "decision.get",
            Self::DecisionRespond => "decision.respond",
            Self::AuditRecord => "audit.record",
            Self::SignalCatalogLoad => "signal.catalog.load",
            Self::SignalTypeList => "signal.type.list",
            Self::SignalEmit => "signal.emit",
            Self::SignalList => "signal.list",
            Self::HookList => "hook.list",
            Self::HookReload => "hook.reload",
            Self::HookDeliveryList => "hook.delivery.list",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "health" => Some(Self::Health),
            "doctor" => Some(Self::Doctor),
            "workspace.doctor" => Some(Self::WorkspaceDoctor),
            "worker.list" => Some(Self::WorkerList),
            "worker.resolve" => Some(Self::WorkerResolve),
            "worker.doctor" => Some(Self::WorkerDoctor),
            "worker.register" => Some(Self::WorkerRegister),
            "worker.remove" => Some(Self::WorkerRemove),
            "worker.assign" => Some(Self::WorkerAssign),
            "workspace.runtime.stop" => Some(Self::WorkspaceRuntimeStop),
            "workspace.transfer.source" => Some(Self::WorkspaceTransferSource),
            "workspace.transfer.source.stop" => Some(Self::WorkspaceTransferSourceStop),
            "workspace.transfer.target" => Some(Self::WorkspaceTransferTarget),
            "workspace.transfer.handoff" => Some(Self::WorkspaceTransferHandoff),
            "workspace.transfer.peer" => Some(Self::WorkspaceTransferPeer),
            "controlSession.prepare" => Some(Self::ControlSessionPrepare),
            "model.list" => Some(Self::ModelList),
            "account.quota.get" => Some(Self::AccountQuotaGet),
            "repository.register" => Some(Self::RepositoryRegister),
            "repository.provision.local" => Some(Self::RepositoryProvision),
            "repository.remove" => Some(Self::RepositoryRemove),
            "repository.resolve" => Some(Self::RepositoryResolve),
            "repository.list" => Some(Self::RepositoryList),
            "repository.git.inspect" => Some(Self::RepositoryGitInspect),
            "workspace.create" => Some(Self::WorkspaceCreate),
            "workspace.setup" => Some(Self::WorkspaceSetup),
            "workspaceCreation.get" => Some(Self::WorkspaceCreationGet),
            "workspace.close" => Some(Self::WorkspaceClose),
            "workspace.reopen" => Some(Self::WorkspaceReopen),
            "workspace.delete" => Some(Self::WorkspaceDelete),
            "workspace.deleteOperation" => Some(Self::WorkspaceDeleteOperation),
            "workspaceDeletion.get" => Some(Self::WorkspaceDeletionGet),
            "workspace.list" => Some(Self::WorkspaceList),
            "workspace.get" => Some(Self::WorkspaceGet),
            "workspace.statusline" => Some(Self::WorkspaceStatusline),
            "workspace.path.get" => Some(Self::WorkspacePathGet),
            "workspace.path.list" => Some(Self::WorkspacePathList),
            "workspace.homeJump.catalog" => Some(Self::WorkspaceHomeJumpCatalog),
            "workspace.homeJump.attach" => Some(Self::WorkspaceHomeJumpAttach),
            "workspace.usage.list" => Some(Self::WorkspaceUsageList),
            "workspace.usage.get" => Some(Self::WorkspaceUsageGet),
            "workspace.limits.get" => Some(Self::WorkspaceLimitsGet),
            "workspace.limits.set" => Some(Self::WorkspaceLimitsSet),
            "workspace.limits.reset" => Some(Self::WorkspaceLimitsReset),
            "workspace.attach" => Some(Self::WorkspaceAttach),
            "workspace.attach.renew" => Some(Self::WorkspaceAttachRenew),
            "workspace.attach.adopt" => Some(Self::WorkspaceAttachAdopt),
            "workspace.attach.release" => Some(Self::WorkspaceAttachRelease),
            "workspace.attach.finish" => Some(Self::WorkspaceAttachFinish),
            "workspace.attach.disarmCleanup" => Some(Self::WorkspaceAttachDisarmCleanup),
            "turn.start" => Some(Self::TurnStart),
            "workspace.homeTurn.start" => Some(Self::WorkspaceHomeTurnStart),
            "turn.result" => Some(Self::TurnResult),
            "turn.get" => Some(Self::TurnGet),
            "turn.interrupt" => Some(Self::TurnInterrupt),
            "event.list" => Some(Self::EventList),
            "workspace.diff" => Some(Self::WorkspaceDiff),
            "decision.homeLookup" => Some(Self::DecisionHomeLookup),
            "decision.get" => Some(Self::DecisionGet),
            "decision.respond" => Some(Self::DecisionRespond),
            "audit.record" => Some(Self::AuditRecord),
            "signal.catalog.load" => Some(Self::SignalCatalogLoad),
            "signal.type.list" => Some(Self::SignalTypeList),
            "signal.emit" => Some(Self::SignalEmit),
            "signal.list" => Some(Self::SignalList),
            "hook.list" => Some(Self::HookList),
            "hook.reload" => Some(Self::HookReload),
            "hook.delivery.list" => Some(Self::HookDeliveryList),
            _ => None,
        }
    }
}

impl std::fmt::Display for DaemonMethod {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

pub trait DaemonRequest: Serialize {
    type Response: Serialize + DeserializeOwned;

    const METHOD: DaemonMethod;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppServerEndpoint {
    pub schema_version: u32,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountQuotaGetParams {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRegisterParams {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRemoveParams {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryResolveParams {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryListParams {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum RepositoryScope {
    Repository { path: PathBuf },
    AllRepositories,
}

impl RepositoryScope {
    pub fn repository(path: impl Into<PathBuf>) -> Self {
        Self::Repository { path: path.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum WorkspaceBaseRequest {
    Revision { revision: String },
    Workspace { workspace: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceContextSource {
    Reference { reference: String },
    Workspace { workspace: String },
    Thread { thread_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum WorkspaceContextRequest {
    Fresh,
    Fork {
        source: WorkspaceContextSource,
        #[serde(default)]
        compact: bool,
    },
}

impl WorkspaceContextRequest {
    pub const fn mode(&self) -> ContextMode {
        match self {
            Self::Fresh => ContextMode::Fresh,
            Self::Fork { .. } => ContextMode::Fork,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum WorkspaceWorktreeRequest {
    NewBranch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        base: WorkspaceBaseRequest,
    },
    ExistingBranch {
        branch: String,
    },
    Detached {
        base: WorkspaceBaseRequest,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceChangesRequest {
    Reject,
    Ignore,
    CarryTracked,
    CarryTrackedAndUntracked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceCreateParams {
    pub repository_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worker: Option<WorkspaceWorkerRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary: Option<crate::domain::TemporaryWorkspacePolicy>,
    pub name: String,
    pub context: WorkspaceContextRequest,
    pub worktree: WorkspaceWorktreeRequest,
    pub changes: WorkspaceChangesRequest,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceListParams {
    pub scope: RepositoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phases: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_resources: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_activity: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_clients: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceCloseParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    #[serde(default)]
    pub archive_thread: bool,
    #[serde(default)]
    pub discard_changes: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_plan: Option<WorkspaceRetirementPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceReopenParams {
    pub scope: RepositoryScope,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceDeleteParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    // Explicit wire policies: omitted fields must never authorize deletion.
    pub delete_thread: bool,
    pub delete_branch: bool,
    #[serde(default)]
    pub discard_changes: bool,
    #[serde(default)]
    pub discard_unretained_commits: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_plan: Option<WorkspaceRetirementPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceGetParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_resources: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_clients: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceUsageListParams {
    pub scope: RepositoryScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceUsageGetParams {
    pub scope: RepositoryScope,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    content = "value",
    rename_all = "camelCase",
    deny_unknown_fields
)]
pub enum ResourcePolicyUpdate<T> {
    Set(T),
    Clear,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceResourcePolicyPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_high_bytes: Option<ResourcePolicyUpdate<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_bytes: Option<ResourcePolicyUpdate<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_max_millicores: Option<ResourcePolicyUpdate<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<ResourcePolicyUpdate<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks_max: Option<ResourcePolicyUpdate<u64>>,
}

impl WorkspaceResourcePolicyPatch {
    pub const fn is_empty(&self) -> bool {
        self.memory_high_bytes.is_none()
            && self.memory_max_bytes.is_none()
            && self.cpu_max_millicores.is_none()
            && self.cpu_weight.is_none()
            && self.tasks_max.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceLimitsGetParams {
    pub scope: RepositoryScope,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceLimitsSetParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    pub patch: WorkspaceResourcePolicyPatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceLimitsResetParams {
    pub scope: RepositoryScope,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachRenewParams {
    pub workspace_id: String,
    pub lease_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachAdoptParams {
    pub workspace_id: String,
    pub lease_id: String,
    pub thread_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachReleaseParams {
    pub workspace_id: String,
    pub lease_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnStartParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    pub message: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnResultParams {
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventListParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    #[serde(default)]
    pub after_sequence: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceDiffParams {
    pub scope: RepositoryScope,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionGetParams {
    pub decision_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum DecisionSubmission {
    Choice { choice: u32 },
    Answers { answers: BTreeMap<String, String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionRespondParams {
    pub decision_id: String,
    pub submission: DecisionSubmission,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuditRecordParams {
    pub source: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub outcome: AuditOutcome,
    #[serde(default)]
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HealthResult {
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceResult {
    pub workspace: Workspace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceLimitsResult {
    pub workspace: Workspace,
    pub policy: WorkspaceResourcePolicySnapshot,
    pub controller: WorkspaceResourceControllerStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountQuotaWindow {
    pub used_percent: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountQuotaBucket {
    pub limit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_model_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<AccountQuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<AccountQuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountQuotaUnavailableReason {
    UnsupportedAuthentication,
    UnsupportedServer,
    NotReported,
    ReadFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AccountQuotaResult {
    Available {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ordinary_usage_allowed: Option<bool>,
        buckets: Vec<AccountQuotaBucket>,
        observed_at_ms: i64,
    },
    Unavailable {
        reason: AccountQuotaUnavailableReason,
        checked_at_ms: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceUsageSource {
    ThreadTokenUsageUpdated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceTokenUsageSnapshot {
    #[serde(flatten)]
    pub checkpoint: WorkspaceTokenUsageCheckpoint,
    pub source: WorkspaceUsageSource,
    pub is_fresh: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceCostUnavailableReason {
    NoThread,
    NotReported,
    ReadFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceCostEstimate {
    Available {
        estimated_usage_credits_micros: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        estimated_usage_usd_micros: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_usage_usd_micros: Option<i64>,
        groups: Vec<NativeThreadCostGroup>,
        observed_at_ms: i64,
    },
    Unavailable {
        reason: WorkspaceCostUnavailableReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checked_at_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceUsageItem {
    pub workspace: Workspace,
    pub repository: RepositorySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<WorkspaceTokenUsageSnapshot>,
    pub cost: WorkspaceCostEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TurnResult {
    Pending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_turn_id: Option<String>,
    },
    Finished {
        codex_turn_id: String,
        status: TurnTerminalStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<String>,
        response_truncated: bool,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachResult {
    pub workspace: Workspace,
    pub launch: WorkspaceAttachLaunch,
    /// Required for every attachment sharing an instance with remote routes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub thread_scoped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_environment: Option<WorkspaceExecutionEnvironment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceExecutionEnvironment {
    pub environment_id: String,
    pub cwd: PathBuf,
    pub runtime_workspace_roots: Vec<PathBuf>,
    /// Remote placement requires the narrowly scoped native TUI relay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceAttachLaunch {
    Resume { thread_id: String, lease_id: String },
    Start { lease_id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceAttachAdoptResult {
    Pending,
    Bound { workspace: Box<Workspace> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachRenewResult {
    /// Present only for a remote lease; a false result does not invalidate
    /// the view or prove the old worker stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_execution_ready: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceAttachReleaseResult {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySummary {
    pub id: String,
    pub display_name: String,
    pub root_path: PathBuf,
}

impl From<&Repository> for RepositorySummary {
    fn from(repository: &Repository) -> Self {
        Self {
            id: repository.id.clone(),
            display_name: repository.display_name.clone(),
            root_path: repository.root_path.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceListItem {
    #[serde(flatten)]
    pub workspace: Workspace,
    pub repository: RepositorySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution: Option<WorkspaceExecutionTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) executor_status: Option<WorkspaceExecutorStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_resources: Option<WorkspaceRuntimeResources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<WorkspaceActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<Vec<WorkspaceClient>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tracking: Option<GitTracking>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceCloseResult {
    pub workspace: Workspace,
    pub plan: WorkspaceRetirementPlan,
    pub applied: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceReopenResult {
    pub workspace: Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceDeleteResult {
    pub plan: WorkspaceRetirementPlan,
    pub applied: bool,
}

impl WorkspaceResult {
    pub fn prepared(workspace: Workspace) -> Self {
        Self {
            workspace,
            turn_id: None,
            codex_turn_id: None,
        }
    }

    pub fn with_operation(
        workspace: Workspace,
        operation_id: &str,
        native_result_id: Option<&str>,
    ) -> Self {
        Self {
            workspace,
            turn_id: Some(operation_id.to_owned()),
            codex_turn_id: native_result_id.map(ToOwned::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkspaceGitStatus {
    Observed(GitObservation),
    Unavailable(GitUnavailable),
    Incomplete(GitIncomplete),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitUnavailable {
    pub observed: bool,
    pub error: GitObservationError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitObservationError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitIncomplete {
    pub observed: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceStatusResult {
    pub workspace: Workspace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution: Option<WorkspaceExecutionTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) executor_status: Option<WorkspaceExecutorStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_transfer_id: Option<uuid::Uuid>,
    pub git: WorkspaceGitStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tracking: Option<GitTracking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_resources: Option<WorkspaceRuntimeResources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<WorkspaceActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<Vec<WorkspaceClient>>,
    pub open_decisions: Vec<Decision>,
    pub next_sequence: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventListResult {
    pub workspace: Workspace,
    pub events: Vec<NormalizedEvent>,
    pub open_decisions: Vec<Decision>,
    pub next_sequence: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionResult {
    pub decision: Decision,
    pub workspace: Workspace,
    pub repository: RepositorySummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceDiffResult {
    pub patch: String,
    pub patch_truncated: bool,
    pub untracked_paths: Vec<PathBuf>,
}

macro_rules! daemon_request {
    ($request:ty, $method:ident, $response:ty) => {
        impl DaemonRequest for $request {
            type Response = $response;

            const METHOD: DaemonMethod = DaemonMethod::$method;
        }
    };
}

daemon_request!(HealthParams, Health, HealthResult);
daemon_request!(ModelListParams, ModelList, Vec<CodexModel>);
daemon_request!(AccountQuotaGetParams, AccountQuotaGet, AccountQuotaResult);
daemon_request!(RepositoryRegisterParams, RepositoryRegister, Repository);
daemon_request!(RepositoryRemoveParams, RepositoryRemove, Repository);
daemon_request!(
    RepositoryResolveParams,
    RepositoryResolve,
    RepositorySummary
);
daemon_request!(RepositoryListParams, RepositoryList, Vec<RepositorySummary>);
daemon_request!(WorkspaceCreateParams, WorkspaceCreate, WorkspaceResult);
daemon_request!(WorkspaceCloseParams, WorkspaceClose, WorkspaceCloseResult);
daemon_request!(
    WorkspaceReopenParams,
    WorkspaceReopen,
    WorkspaceReopenResult
);
daemon_request!(
    WorkspaceDeleteParams,
    WorkspaceDelete,
    WorkspaceDeleteResult
);
daemon_request!(WorkspaceListParams, WorkspaceList, Vec<WorkspaceListItem>);
daemon_request!(WorkspaceGetParams, WorkspaceGet, WorkspaceStatusResult);
daemon_request!(
    WorkspaceUsageListParams,
    WorkspaceUsageList,
    Vec<WorkspaceUsageItem>
);
daemon_request!(
    WorkspaceUsageGetParams,
    WorkspaceUsageGet,
    WorkspaceUsageItem
);
daemon_request!(
    WorkspaceLimitsGetParams,
    WorkspaceLimitsGet,
    WorkspaceLimitsResult
);
daemon_request!(
    WorkspaceLimitsSetParams,
    WorkspaceLimitsSet,
    WorkspaceLimitsResult
);
daemon_request!(
    WorkspaceLimitsResetParams,
    WorkspaceLimitsReset,
    WorkspaceLimitsResult
);
daemon_request!(
    WorkspaceAttachParams,
    WorkspaceAttach,
    WorkspaceAttachResult
);
daemon_request!(
    WorkspaceAttachRenewParams,
    WorkspaceAttachRenew,
    WorkspaceAttachRenewResult
);
daemon_request!(
    WorkspaceAttachAdoptParams,
    WorkspaceAttachAdopt,
    WorkspaceAttachAdoptResult
);
daemon_request!(
    WorkspaceAttachReleaseParams,
    WorkspaceAttachRelease,
    WorkspaceAttachReleaseResult
);
daemon_request!(TurnStartParams, TurnStart, WorkspaceResult);
daemon_request!(TurnResultParams, TurnResult, TurnResult);
daemon_request!(EventListParams, EventList, EventListResult);
daemon_request!(WorkspaceDiffParams, WorkspaceDiff, WorkspaceDiffResult);
daemon_request!(DecisionGetParams, DecisionGet, DecisionResult);
daemon_request!(DecisionRespondParams, DecisionRespond, DecisionResult);
daemon_request!(AuditRecordParams, AuditRecord, Audit);

fn default_profile() -> String {
    "default".to_owned()
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn method_registry_is_closed_and_round_trips_every_wire_name() {
        let names = DaemonMethod::ALL.map(DaemonMethod::as_str);
        assert_eq!(
            names,
            [
                "health",
                "doctor",
                "workspace.doctor",
                "worker.list",
                "worker.resolve",
                "worker.doctor",
                "worker.register",
                "worker.remove",
                "worker.assign",
                "workspace.runtime.stop",
                "workspace.transfer.source",
                "workspace.transfer.source.stop",
                "workspace.transfer.target",
                "workspace.transfer.handoff",
                "workspace.transfer.peer",
                "controlSession.prepare",
                "model.list",
                "account.quota.get",
                "repository.register",
                "repository.provision.local",
                "repository.remove",
                "repository.resolve",
                "repository.list",
                "repository.git.inspect",
                "workspace.create",
                "workspace.setup",
                "workspaceCreation.get",
                "workspace.close",
                "workspace.reopen",
                "workspace.delete",
                "workspace.deleteOperation",
                "workspaceDeletion.get",
                "workspace.list",
                "workspace.get",
                "workspace.statusline",
                "workspace.path.get",
                "workspace.path.list",
                "workspace.homeJump.catalog",
                "workspace.homeJump.attach",
                "workspace.usage.list",
                "workspace.usage.get",
                "workspace.limits.get",
                "workspace.limits.set",
                "workspace.limits.reset",
                "workspace.attach",
                "workspace.attach.renew",
                "workspace.attach.adopt",
                "workspace.attach.release",
                "workspace.attach.finish",
                "workspace.attach.disarmCleanup",
                "turn.start",
                "workspace.homeTurn.start",
                "turn.result",
                "turn.get",
                "turn.interrupt",
                "event.list",
                "workspace.diff",
                "decision.homeLookup",
                "decision.get",
                "decision.respond",
                "audit.record",
                "signal.catalog.load",
                "signal.type.list",
                "signal.emit",
                "signal.list",
                "hook.list",
                "hook.reload",
                "hook.delivery.list",
            ]
        );
        for method in DaemonMethod::ALL {
            assert_eq!(DaemonMethod::parse(method.as_str()), Some(method));
            assert_eq!(method.to_string(), method.as_str());
        }
        assert_eq!(DaemonMethod::parse("workspace.unknown"), None);
    }

    #[test]
    fn request_dtos_preserve_all_wire_field_names_and_defaults() {
        assert_request(HealthParams {}, DaemonMethod::Health, json!({}));
        assert_request(DoctorParams {}, DaemonMethod::Doctor, json!({}));
        let workspace_id = uuid::Uuid::new_v4();
        assert_request(
            WorkspaceDoctorParams {
                selection: HomeWorkspaceSelection {
                    generation: "fixture".into(),
                    workspace_id,
                },
            },
            DaemonMethod::WorkspaceDoctor,
            json!({"selection":{"generation":"fixture","workspaceId":workspace_id}}),
        );
        assert_request(WorkerListParams {}, DaemonMethod::WorkerList, json!({}));
        let installation_id = uuid::Uuid::new_v4();
        assert_request(
            WorkerResolveParams { installation_id },
            DaemonMethod::WorkerResolve,
            json!({"installationId": installation_id}),
        );
        assert_request(
            WorkerDoctorParams {
                worker: "workstation".to_owned(),
            },
            DaemonMethod::WorkerDoctor,
            json!({"worker": "workstation"}),
        );
        assert_request(
            WorkerRegisterParams {
                name: "workstation".to_owned(),
                ssh: "build-host".to_owned(),
                installation_id,
            },
            DaemonMethod::WorkerRegister,
            json!({"name": "workstation", "ssh": "build-host", "installationId": installation_id}),
        );
        assert_request(
            WorkerRemoveParams {
                worker: "workstation".to_owned(),
            },
            DaemonMethod::WorkerRemove,
            json!({"worker": "workstation"}),
        );
        assert_request(ModelListParams {}, DaemonMethod::ModelList, json!({}));
        assert_request(HookListParams {}, DaemonMethod::HookList, json!({}));
        assert_request(HookReloadParams {}, DaemonMethod::HookReload, json!({}));
        assert_request(
            HookDeliveryListParams { limit: 20 },
            DaemonMethod::HookDeliveryList,
            json!({"limit": 20}),
        );
        assert_request(
            RepositoryRegisterParams {
                path: PathBuf::from("/repo"),
            },
            DaemonMethod::RepositoryRegister,
            json!({"path": "/repo"}),
        );
        assert_request(
            RepositoryListParams {},
            DaemonMethod::RepositoryList,
            json!({}),
        );
        assert_request(
            RepositoryResolveParams {
                path: PathBuf::from("/repo/worktree"),
            },
            DaemonMethod::RepositoryResolve,
            json!({"path": "/repo/worktree"}),
        );
    }

    #[test]
    fn create_request_dtos_preserve_wire_names_and_omit_absent_expectations() {
        assert_request(
            WorkspaceCreateParams {
                repository_path: PathBuf::from("/repo"),
                worker: None,
                expected_base_sha: None,
                temporary: None,
                name: "workspace".to_owned(),
                context: WorkspaceContextRequest::Fresh,
                worktree: WorkspaceWorktreeRequest::NewBranch {
                    branch: None,
                    base: WorkspaceBaseRequest::Revision {
                        revision: "HEAD".to_owned(),
                    },
                },
                changes: WorkspaceChangesRequest::Reject,
                profile: "dev".to_owned(),
                model: Some("gpt-explicit".to_owned()),
                operation_id: "create-1".to_owned(),
            },
            DaemonMethod::WorkspaceCreate,
            json!({
                "repositoryPath": "/repo",
                "name": "workspace",
                "context": {"kind": "fresh"},
                "worktree": {
                    "kind": "newBranch",
                    "base": {"kind": "revision", "revision": "HEAD"}
                },
                "changes": "reject",
                "profile": "dev",
                "model": "gpt-explicit",
                "operationId": "create-1",
            }),
        );
        assert_request(
            WorkspaceCreateParams {
                repository_path: PathBuf::from("/repo"),
                worker: None,
                expected_base_sha: None,
                temporary: None,
                name: "child".to_owned(),
                context: WorkspaceContextRequest::Fork {
                    source: WorkspaceContextSource::Reference {
                        reference: "thread-source".to_owned(),
                    },
                    compact: true,
                },
                worktree: WorkspaceWorktreeRequest::Detached {
                    base: WorkspaceBaseRequest::Workspace {
                        workspace: "source".to_owned(),
                    },
                },
                changes: WorkspaceChangesRequest::CarryTrackedAndUntracked,
                profile: "default".to_owned(),
                model: None,
                operation_id: "create-fork".to_owned(),
            },
            DaemonMethod::WorkspaceCreate,
            json!({
                "repositoryPath": "/repo",
                "name": "child",
                "context": {
                    "kind": "fork",
                    "source": {"kind": "reference", "reference": "thread-source"},
                    "compact": true
                },
                "worktree": {
                    "kind": "detached",
                    "base": {"kind": "workspace", "workspace": "source"}
                },
                "changes": "carryTrackedAndUntracked",
                "profile": "default",
                "operationId": "create-fork",
            }),
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive assertion keeps every scoped request wire shape together"
    )]
    fn scoped_request_dtos_preserve_all_wire_field_names() {
        assert_request(
            WorkspaceListParams {
                include_clients: false,
                scope: RepositoryScope::repository("/repo"),
                phases: None,
                include_resources: false,
                include_activity: false,
            },
            DaemonMethod::WorkspaceList,
            json!({"scope": {"kind": "repository", "path": "/repo"}}),
        );
        assert_request(
            WorkspaceListParams {
                include_clients: false,
                scope: RepositoryScope::repository("/repo"),
                phases: None,
                include_resources: true,
                include_activity: true,
            },
            DaemonMethod::WorkspaceList,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "includeResources": true,
                "includeActivity": true,
            }),
        );
        assert_request(
            WorkspaceCloseParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
                archive_thread: true,
                discard_changes: true,
                dry_run: true,
                expected_plan: None,
            },
            DaemonMethod::WorkspaceClose,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
                "archiveThread": true,
                "discardChanges": true,
                "dryRun": true,
            }),
        );
        assert_request(
            WorkspaceReopenParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
            },
            DaemonMethod::WorkspaceReopen,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
            }),
        );
        assert_request(
            WorkspaceDeleteParams {
                scope: RepositoryScope::AllRepositories,
                workspace: "workspace".to_owned(),
                delete_thread: true,
                delete_branch: true,
                discard_changes: false,
                discard_unretained_commits: false,
                dry_run: false,
                expected_plan: None,
            },
            DaemonMethod::WorkspaceDelete,
            json!({
                "scope": {"kind": "allRepositories"},
                "workspace": "workspace",
                "deleteThread": true,
                "deleteBranch": true,
                "discardChanges": false,
                "discardUnretainedCommits": false,
                "dryRun": false,
            }),
        );
        assert_request(
            WorkspaceGetParams {
                include_clients: false,
                scope: RepositoryScope::AllRepositories,
                workspace: "workspace".to_owned(),
                include_resources: false,
            },
            DaemonMethod::WorkspaceGet,
            json!({"scope": {"kind": "allRepositories"}, "workspace": "workspace"}),
        );
        assert_request(
            WorkspaceGetParams {
                include_clients: false,
                scope: RepositoryScope::AllRepositories,
                workspace: "workspace".to_owned(),
                include_resources: true,
            },
            DaemonMethod::WorkspaceGet,
            json!({
                "scope": {"kind": "allRepositories"},
                "workspace": "workspace",
                "includeResources": true,
            }),
        );
        assert_request(
            WorkspaceLimitsGetParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
            },
            DaemonMethod::WorkspaceLimitsGet,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
            }),
        );
        assert_request(
            WorkspaceLimitsSetParams {
                scope: RepositoryScope::AllRepositories,
                workspace: "workspace".to_owned(),
                patch: WorkspaceResourcePolicyPatch {
                    memory_high_bytes: Some(ResourcePolicyUpdate::Clear),
                    memory_max_bytes: Some(ResourcePolicyUpdate::Set(536_870_912)),
                    cpu_max_millicores: Some(ResourcePolicyUpdate::Set(1_500)),
                    cpu_weight: None,
                    tasks_max: None,
                },
            },
            DaemonMethod::WorkspaceLimitsSet,
            json!({
                "scope": {"kind": "allRepositories"},
                "workspace": "workspace",
                "patch": {
                    "memoryHighBytes": {"action": "clear"},
                    "memoryMaxBytes": {"action": "set", "value": 536870912},
                    "cpuMaxMillicores": {"action": "set", "value": 1500},
                },
            }),
        );
        assert_request(
            WorkspaceLimitsResetParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
            },
            DaemonMethod::WorkspaceLimitsReset,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
            }),
        );
        assert_request(
            TurnResultParams {
                operation_id: "send-1".to_owned(),
            },
            DaemonMethod::TurnResult,
            json!({"operationId": "send-1"}),
        );
        assert_request(
            WorkspaceAttachParams {
                client: None,
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
            },
            DaemonMethod::WorkspaceAttach,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
            }),
        );
        assert_request(
            WorkspaceAttachRenewParams {
                workspace_id: "workspace-1".to_owned(),
                lease_id: "lease-1".to_owned(),
            },
            DaemonMethod::WorkspaceAttachRenew,
            json!({"workspaceId": "workspace-1", "leaseId": "lease-1"}),
        );
        assert_request(
            WorkspaceAttachAdoptParams {
                workspace_id: "workspace-1".to_owned(),
                lease_id: "lease-1".to_owned(),
                thread_id: "thread-1".to_owned(),
            },
            DaemonMethod::WorkspaceAttachAdopt,
            json!({
                "workspaceId": "workspace-1",
                "leaseId": "lease-1",
                "threadId": "thread-1",
            }),
        );
        assert_request(
            WorkspaceAttachReleaseParams {
                workspace_id: "workspace-1".to_owned(),
                lease_id: "lease-1".to_owned(),
            },
            DaemonMethod::WorkspaceAttachRelease,
            json!({"workspaceId": "workspace-1", "leaseId": "lease-1"}),
        );
        assert_request(
            TurnStartParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
                message: "continue".to_owned(),
                operation_id: "send-1".to_owned(),
            },
            DaemonMethod::TurnStart,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
                "message": "continue",
                "operationId": "send-1",
            }),
        );
        assert_request(
            EventListParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
                after_sequence: 7,
            },
            DaemonMethod::EventList,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
                "afterSequence": 7,
            }),
        );
        assert_request(
            WorkspaceDiffParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "workspace".to_owned(),
                max_bytes: Some(4096),
            },
            DaemonMethod::WorkspaceDiff,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "workspace",
                "maxBytes": 4096,
            }),
        );
        assert_request(
            HomeDecisionLookupParams {
                decision_id: uuid::Uuid::nil(),
            },
            DaemonMethod::DecisionHomeLookup,
            json!({"decisionId": uuid::Uuid::nil()}),
        );
        assert_request(
            DecisionGetParams {
                decision_id: "decision-1".to_owned(),
            },
            DaemonMethod::DecisionGet,
            json!({"decisionId": "decision-1"}),
        );
        assert_request(
            DecisionRespondParams {
                decision_id: "decision-1".to_owned(),
                submission: DecisionSubmission::Choice { choice: 2 },
            },
            DaemonMethod::DecisionRespond,
            json!({
                "decisionId": "decision-1",
                "submission": {"type": "choice", "choice": 2},
            }),
        );
        assert_request(
            AuditRecordParams {
                source: "mcp".to_owned(),
                action: "workspaces.list".to_owned(),
                workspace_id: None,
                operation_id: Some("operation-1".to_owned()),
                outcome: AuditOutcome::Succeeded,
                details: json!({"repositoryPath": "/repo"}),
            },
            DaemonMethod::AuditRecord,
            json!({
                "source": "mcp",
                "action": "workspaces.list",
                "operationId": "operation-1",
                "outcome": "succeeded",
                "details": {"repositoryPath": "/repo"},
            }),
        );
    }

    #[test]
    fn workspace_creation_defaults_to_the_default_profile() {
        let params: WorkspaceCreateParams = serde_json::from_value(json!({
            "repositoryPath": "/repo",
            "name": "workspace",
            "context": {"kind": "fresh"},
            "worktree": {
                "kind": "newBranch",
                "base": {"kind": "revision", "revision": "HEAD"}
            },
            "changes": "reject",
            "operationId": "create-1",
        }))
        .unwrap();
        assert_eq!(params.profile, "default");
        assert_eq!(params.model, None);
        assert_eq!(params.context, WorkspaceContextRequest::Fresh);
    }

    #[test]
    fn workspace_change_policy_preserves_the_explicit_ignore_wire_value() {
        assert_eq!(
            serde_json::to_value(WorkspaceChangesRequest::Ignore).unwrap(),
            json!("ignore")
        );
        assert_eq!(
            serde_json::from_value::<WorkspaceChangesRequest>(json!("ignore")).unwrap(),
            WorkspaceChangesRequest::Ignore
        );
    }

    #[test]
    fn workspace_deletion_wire_never_defaults_to_destructive_effects() {
        let mut request = json!({"scope": {"kind": "allRepositories"}, "workspace": "id"});
        assert!(serde_json::from_value::<WorkspaceDeleteParams>(request.clone()).is_err());
        request["deleteThread"] = json!(false);
        assert!(serde_json::from_value::<WorkspaceDeleteParams>(request.clone()).is_err());
        request["deleteBranch"] = json!(false);
        let params: WorkspaceDeleteParams = serde_json::from_value(request).unwrap();
        assert!(!params.delete_thread && !params.delete_branch);
        assert!(!params.discard_changes && !params.discard_unretained_commits);

        let legacy_name = json!({
            "scope": {"kind": "allRepositories"},
            "workspace": "id",
            "deleteThread": false,
            "deleteBranch": false,
            "discardCommits": true,
        });
        assert!(serde_json::from_value::<WorkspaceDeleteParams>(legacy_name).is_err());

        let renamed = json!({
            "scope": {"kind": "allRepositories"},
            "workspace": "id",
            "deleteThread": false,
            "deleteBranch": false,
            "discardUnretainedCommits": true,
        });
        assert!(
            serde_json::from_value::<WorkspaceDeleteParams>(renamed)
                .unwrap()
                .discard_unretained_commits
        );
    }

    #[test]
    fn event_listing_defaults_the_cursor() {
        let params: EventListParams = serde_json::from_value(json!({
            "scope": {"kind": "repository", "path": "/repo"},
            "workspace": "workspace",
        }))
        .unwrap();

        assert_eq!(params.after_sequence, 0);
    }

    #[test]
    fn workspace_usage_requests_and_results_preserve_native_evidence() {
        assert_request(
            WorkspaceUsageListParams {
                scope: RepositoryScope::AllRepositories,
            },
            DaemonMethod::WorkspaceUsageList,
            json!({"scope": {"kind": "allRepositories"}}),
        );
        assert_request(
            WorkspaceUsageGetParams {
                scope: RepositoryScope::repository("/repo"),
                workspace: "usage".to_owned(),
            },
            DaemonMethod::WorkspaceUsageGet,
            json!({
                "scope": {"kind": "repository", "path": "/repo"},
                "workspace": "usage"
            }),
        );
        assert_response::<WorkspaceUsageGetParams>(json!({
            "workspace": workspace(),
            "repository": {"id": "repo-1", "displayName": "repo", "rootPath": "/repo"},
            "tokens": {
                "schemaVersion": 1,
                "threadId": "thread-1",
                "turnId": "turn-1",
                "total": {
                    "totalTokens": 175,
                    "inputTokens": 150,
                    "cachedInputTokens": 50,
                    "cacheWriteInputTokens": 0,
                    "outputTokens": 25,
                    "reasoningOutputTokens": 5
                },
                "last": {
                    "totalTokens": 100,
                    "inputTokens": 90,
                    "cachedInputTokens": 20,
                    "cacheWriteInputTokens": 0,
                    "outputTokens": 10,
                    "reasoningOutputTokens": 2
                },
                "modelContextWindow": 200000,
                "runtimeGeneration": "runtime-1",
                "observedAtMs": 1,
                "source": "threadTokenUsageUpdated",
                "isFresh": true
            },
            "cost": {
                "status": "available",
                "estimatedUsageCreditsMicros": 1250000,
                "estimatedUsageUsdMicros": 420000,
                "groups": [{
                    "model": "gpt-test",
                    "reasoningEffort": "high",
                    "estimatedUsageCreditsMicros": 1250000,
                    "inputTokens": 150,
                    "outputTokens": 25,
                    "totalTokens": 175
                }],
                "observedAtMs": 2
            }
        }));
    }

    #[test]
    fn account_quota_preserves_global_availability_and_native_windows() {
        assert_request(
            AccountQuotaGetParams {},
            DaemonMethod::AccountQuotaGet,
            json!({}),
        );
        assert_response::<AccountQuotaGetParams>(json!({
            "status": "available",
            "ordinaryUsageAllowed": true,
            "buckets": [{
                "limitId": "codex",
                "primary": {
                    "usedPercent": 16,
                    "windowDurationMins": 300,
                    "resetsAt": 10
                },
                "secondary": {
                    "usedPercent": 39,
                    "windowDurationMins": 10080,
                    "resetsAt": 11
                }
            }],
            "observedAtMs": 12
        }));
        assert_response::<AccountQuotaGetParams>(json!({
            "status": "unavailable",
            "reason": "unsupportedAuthentication",
            "checkedAtMs": 13
        }));
    }

    #[test]
    fn request_dtos_reject_unknown_fields() {
        let error = serde_json::from_value::<WorkspaceGetParams>(json!({
            "repositoryPath": "/repo",
            "workspace": "workspace",
            "goal": "retired",
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown field `goal`"));
    }

    #[test]
    fn model_response_preserves_catalog_fields() {
        assert_response::<ModelListParams>(json!([{
            "id": "gpt-test",
            "model": "gpt-test",
            "displayName": "GPT Test",
            "description": "Test model",
            "isDefault": true,
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [{
                "reasoningEffort": "medium",
                "description": "Balanced",
            }],
            "inputModalities": ["text", "image"],
            "supportsPersonality": true,
        }]));
    }

    #[test]
    fn turn_result_preserves_exact_output_correlation_fields() {
        assert_response::<TurnResultParams>(json!({
            "state": "finished",
            "codexTurnId": "codex-turn-1",
            "status": "completed",
            "response": "Done",
            "responseTruncated": false,
        }));
    }

    #[test]
    fn response_dtos_preserve_every_wrapper_wire_field() {
        assert_response::<HealthParams>(json!({"status": "ok"}));
        assert_response::<RepositoryRegisterParams>(json!({
            "id": "repo-1",
            "rootPath": "/repo",
            "gitCommonDir": "/repo/.git",
            "displayName": "repo",
            "isLinkedWorktree": false,
            "createdAtMs": 1,
            "updatedAtMs": 2,
        }));
        assert_response::<RepositoryListParams>(json!([{
            "id": "repo-1",
            "rootPath": "/repo",
            "displayName": "repo",
        }]));
        assert_response::<RepositoryResolveParams>(json!({
            "id": "repo-1",
            "rootPath": "/repo",
            "displayName": "repo",
        }));
        assert_response::<WorkspaceCreateParams>(json!({"workspace": workspace()}));
        let mut listed = workspace();
        listed.as_object_mut().unwrap().insert(
            "repository".to_owned(),
            json!({"id": "repo-1", "displayName": "repo", "rootPath": "/repo"}),
        );
        assert_response::<WorkspaceListParams>(json!([listed]));
        assert_workspace_status_response();
        assert_workspace_limits_response();
        assert_attach_responses();
        assert_response::<TurnStartParams>(json!({
            "workspace": workspace(),
            "turnId": "turn-1",
            "codexTurnId": "codex-turn-1",
        }));
        assert_response::<EventListParams>(json!({
            "workspace": workspace(),
            "events": [{
                "sequence": 3,
                "id": "event-3",
                "workspaceId": "workspace-1",
                "turnId": null,
                "kind": "agent.started",
                "source": "codex",
                "sourceMethod": "thread/start",
                "occurredAtMs": null,
                "recordedAtMs": 3,
                "payload": {"threadId": "thread-1"},
            }],
            "openDecisions": [],
            "nextSequence": 3,
        }));
        assert_response::<WorkspaceDiffParams>(json!({
            "patch": "diff --git a/a b/a\n",
            "patchTruncated": false,
            "untrackedPaths": ["new.txt"],
        }));
        let decision_result = json!({
            "decision": decision(),
            "workspace": workspace(),
            "repository": {"id": "repo-1", "displayName": "repo", "rootPath": "/repo"},
        });
        assert_response::<DecisionGetParams>(decision_result.clone());
        assert_response::<DecisionRespondParams>(decision_result);
        assert_response::<AuditRecordParams>(json!({
            "sequence": 4,
            "id": "audit-4",
            "source": "mcp",
            "action": "workspaces.list",
            "workspaceId": null,
            "operationId": null,
            "outcome": "succeeded",
            "details": {"repositoryPath": "/repo"},
            "occurredAtMs": 4,
        }));
        let endpoint = AppServerEndpoint {
            schema_version: 1,
            url: "ws://127.0.0.1:45123".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(endpoint).unwrap(),
            json!({"schemaVersion": 1, "url": "ws://127.0.0.1:45123"})
        );
    }

    #[test]
    fn repository_removal_preserves_its_exact_wire_contract() {
        assert_request(
            RepositoryRemoveParams {
                path: PathBuf::from("/repo"),
            },
            DaemonMethod::RepositoryRemove,
            json!({"path": "/repo"}),
        );
        assert_response::<RepositoryRemoveParams>(json!({
            "id": "repo-1",
            "rootPath": "/repo",
            "gitCommonDir": "/repo/.git",
            "displayName": "repo",
            "isLinkedWorktree": false,
            "createdAtMs": 1,
            "updatedAtMs": 2,
        }));
    }

    fn assert_workspace_limits_response() {
        assert_response::<WorkspaceLimitsGetParams>(json!({
            "workspace": workspace(),
            "policy": {
                "revision": 2,
                "policy": {
                    "schemaVersion": 1,
                    "memoryHighBytes": 268435456,
                    "memoryMaxBytes": 536870912,
                    "cpuMaxMillicores": 1500,
                    "cpuWeight": 200,
                    "tasksMax": 128,
                },
            },
            "controller": {
                "capabilities": {
                    "backend": "systemd_cgroup_v2",
                    "dynamicUpdates": true,
                    "memoryHigh": true,
                    "memoryMax": true,
                    "cpuMax": true,
                    "cpuWeight": true,
                    "tasksMax": true,
                },
                "runtimeState": "running",
                "appliedPolicy": {
                    "revision": 2,
                    "policy": {
                        "schemaVersion": 1,
                        "memoryHighBytes": 268435456,
                        "memoryMaxBytes": 536870912,
                        "cpuMaxMillicores": 1500,
                        "cpuWeight": 200,
                        "tasksMax": 128,
                    },
                },
            },
        }));
    }

    #[test]
    fn hook_response_dtos_preserve_every_wire_field() {
        let registry = json!({
            "hooks": [{
                "id": "review-notify",
                "event": "signal.emitted",
                "signal": "review.requested@1",
                "timeoutSeconds": 30,
                "maxAttempts": 3,
            }],
            "guards": [{
                "id": "protect-delete",
                "action": "workspace.delete",
                "timeoutSeconds": 5,
                "onError": "deny",
            }],
        });
        assert_response::<HookListParams>(registry.clone());
        assert_response::<HookReloadParams>(registry);
        assert_response::<HookDeliveryListParams>(json!([{
            "id": "delivery-1",
            "eventId": "event-1",
            "hookId": "review-notify",
            "event": "signal.emitted",
            "state": "succeeded",
            "attempts": 1,
            "createdAtMs": 1,
            "nextAttemptAtMs": null,
            "startedAtMs": 2,
            "finishedAtMs": 3,
            "lastError": null,
        }]));
    }

    fn assert_attach_responses() {
        assert_response::<WorkspaceAttachParams>(json!({
            "workspace": workspace(),
            "launch": {
                "kind": "resume",
                "threadId": "thread-1",
                "leaseId": "lease-1"
            },
            "executionEnvironment": {
                "environmentId": "coco-workspace",
                "cwd": "/worktrees/workspace",
                "runtimeWorkspaceRoots": ["/worktrees/workspace"]
            },
        }));
        assert_response::<WorkspaceAttachRenewParams>(json!({}));
        assert_response::<WorkspaceAttachAdoptParams>(json!({"state": "pending"}));
        assert_response::<WorkspaceAttachAdoptParams>(json!({
            "state": "bound",
            "workspace": workspace(),
        }));
        assert_response::<WorkspaceAttachReleaseParams>(json!({}));
    }

    fn assert_workspace_status_response() {
        assert_response::<WorkspaceGetParams>(json!({
            "workspace": workspace(),
            "git": {
                "observed": true,
                "canonicalPath": "/worktree",
                "branchName": "coco/workspace",
                "headSha": "head",
                "baseSha": "base",
                "dirty": true,
                "aheadBy": 1,
                "behindBy": 0,
                "baseRelation": "descendant",
                "bindingValid": true,
                "untrackedPaths": ["new.txt"],
            },
            "runtimeResources": {
                "backend": "exec_server",
                "state": "running",
                "scope": "process_tree",
                "processId": 42,
                "processCount": 3,
                "residentMemoryBytes": 25165824,
                "cpuPercent": 12.5,
                "sampledAtMs": 4
            },
            "activity": {
                "label": "Checking tests",
                "source": "reasoningSummary",
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-1",
                "truncated": false,
                "runtimeGeneration": "runtime-1",
                "observedAtMs": 5
            },
            "openDecisions": [],
            "nextSequence": 3,
        }));
    }

    fn assert_request<R>(request: R, expected_method: DaemonMethod, expected_params: Value)
    where
        R: DaemonRequest,
    {
        assert_eq!(R::METHOD, expected_method);
        assert_eq!(serde_json::to_value(request).unwrap(), expected_params);
    }

    fn assert_response<R>(expected: Value)
    where
        R: DaemonRequest,
    {
        let decoded: R::Response = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
    }

    fn workspace() -> Value {
        json!({
            "id": "workspace-1",
            "createOperationId": "create-1",
            "repositoryId": "repo-1",
            "name": "workspace",
            "contextMode": "fresh",
            "context": {"version": 1, "mode": "fresh", "baseRef": "HEAD"},
            "profile": {
                "name": "default",
                "sourcePath": null,
                "sourceHash": "profile-hash",
                "effectiveSettings": {},
            },
            "lifecycle": "ready",
            "availability": "open",
            "threadRuntime": {
                "status": {"type": "idle"},
                "model": "gpt-5.6-sol",
                "reasoningEffort": "max",
                "runtimeGeneration": "runtime-1",
                "observedAtMs": 2,
                "isFresh": true,
            },
            "phase": "idle",
            "waitReasons": [],
            "worktreeMode": "new_branch",
            "branchName": "coco/workspace",
            "baseSha": "base",
            "worktreePath": "/worktree",
            "codexThreadId": "thread-1",
            "parentThreadId": null,
            "activeTurnId": null,
            "lastErrorCode": null,
            "lastErrorMessage": null,
            "createdAtMs": 1,
            "updatedAtMs": 2,
            "completedAtMs": null,
            "threadArchived": false,
            "closedHeadSha": null,
            "closedAtMs": null,
        })
    }

    fn decision() -> Value {
        json!({
            "id": "decision-1",
            "workspaceId": "workspace-1",
            "turnId": "turn-1",
            "kind": "command_approval",
            "state": "pending",
            "prompt": {
                "type": "approval",
                "title": "Run command",
                "command": "git status",
                "changes": [],
                "options": [{"label": "Approve once"}],
            },
            "receivedAtMs": 3,
        })
    }
}
