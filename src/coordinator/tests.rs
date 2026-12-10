use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::process::Command;
use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;

use super::*;
use crate::codex::CodexEvent;
use crate::domain::activity::WorkspaceActivitySource;
use crate::domain::remote_worker::Route;
use crate::domain::runtime::{
    WorkspaceResourceCapabilities, WorkspaceResourceControllerBackend,
    WorkspaceResourceControllerStatus, WorkspaceResourcePolicySnapshot, WorkspaceRuntimeResources,
    WorkspaceRuntimeState,
};
use crate::domain::usage::{NativeThreadCostEstimate, NativeThreadCostGroup};
use crate::domain::{
    CodexModel, CodexReasoningEffort, CodexThreadStatus, ContextMode, DecisionKind, DecisionPrompt,
    DecisionState, Workspace, WorkspaceAvailability, WorkspaceLifecycle, WorkspacePhase,
    WorkspaceWaitReason,
};
use crate::hooks::HookRegistry;
use crate::protocol::{
    DecisionGetParams, DecisionRespondParams, DecisionSubmission, EventListParams,
    RepositoryRegisterParams, RepositoryScope, TurnResult, TurnResultParams, TurnStartParams,
    TurnTerminalStatus, WorkspaceAttachLaunch, WorkspaceAttachParams, WorkspaceAttachReleaseParams,
    WorkspaceBaseRequest, WorkspaceChangesRequest, WorkspaceCloseParams, WorkspaceContextRequest,
    WorkspaceContextSource, WorkspaceCreateParams, WorkspaceDeleteParams, WorkspaceDiffParams,
    WorkspaceGetParams, WorkspaceGitStatus, WorkspaceListParams, WorkspaceReopenParams,
    WorkspaceStatusResult, WorkspaceThreadDisposition, WorkspaceWorktreeRequest,
};
use crate::store::{OperationState, WorkspaceDeletionIntent};

mod branch_names;
mod clients;
mod context;
mod context_capture;
mod control;
mod creation;
mod decisions;
mod doctor;
mod events;
mod git_source;
mod git_tracking;
mod guards;
mod jump;
mod navigation;
mod operations;
mod quota;
mod recency;
mod repositories;
mod resources;
mod retirement;
mod retirement_confirmation;
mod retirement_deletion;
mod retirement_deletion_recovery;
mod retirement_dependencies;
mod retirement_home;
mod retirement_public;
mod retirement_safety;
mod runtime_stop;
mod setup;
mod statusline;
mod temporary;
mod transfer_source;
mod turn_control;
mod usage;
mod worker_assignment;
mod workspace;
mod workspace_transfers;

#[derive(Debug, Clone, PartialEq)]
enum WorkerCall {
    ControlConfig {
        cwd: PathBuf,
    },
    VerifyWorkerMcp {
        cwd: PathBuf,
        slots: Vec<String>,
    },
    Models,
    Read {
        thread_id: String,
    },
    FindMaterialized {
        thread_id: String,
        cwd: PathBuf,
    },
    Name {
        thread_id: String,
        name: String,
    },
    Locate {
        thread_id: String,
    },
    Descendants {
        thread_id: String,
    },
    BackgroundTerminals {
        thread_id: String,
    },
    Unsubscribe {
        thread_id: String,
    },
    Archive {
        thread_id: String,
    },
    Unarchive {
        thread_id: String,
    },
    DeleteThread {
        thread_id: String,
    },
    StopExecution {
        workspace_id: String,
    },
    StopLostExecution {
        workspace_id: String,
        attempt: crate::domain::remote_worker::Attempt,
        thread_id: Option<String>,
    },
    Resources {
        workspace_id: String,
    },
    Cost {
        thread_id: String,
    },
    AccountQuota,
    ConfigureResources {
        workspace_id: String,
        snapshot: WorkspaceResourcePolicySnapshot,
    },
    Thread {
        name: String,
        cwd: PathBuf,
        config: Value,
        model: Option<String>,
    },
    Resume {
        thread_id: String,
        cwd: PathBuf,
        config: Value,
        model: Option<String>,
    },
    Fork {
        name: String,
        source_thread_id: String,
        last_turn_id: Option<String>,
        cwd: PathBuf,
        config: Value,
        model: Option<String>,
    },
    Compact {
        thread_id: String,
    },
    Turn {
        thread_id: String,
        cwd: PathBuf,
        client_message_id: String,
        message: String,
        additional_context: Option<Value>,
    },
    Response {
        id: Value,
        result: Value,
    },
}

struct RemoteResourceRead {
    requested: tokio::sync::oneshot::Sender<Vec<(String, Route)>>,
    reply: tokio::sync::oneshot::Receiver<HashMap<String, WorkspaceRuntimeResources>>,
}

#[derive(Default)]
struct FakeWorker {
    native_worker_slots: StdMutex<HashSet<String>>,
    assignment: worker_assignment::WorkerState,
    turn_control: turn_control::WorkerState,
    calls: StdMutex<Vec<WorkerCall>>,
    native_threads: StdMutex<BTreeMap<String, NativeThread>>,
    context_boundaries: StdMutex<BTreeMap<String, Option<String>>>,
    fail_fork: bool,
    fail_fork_after_creation: bool,
    fork_entered: Option<Arc<Notify>>,
    fork_release: Option<Arc<Notify>>,
    materialized_threads: StdMutex<HashSet<String>>,
    archived_threads: StdMutex<HashSet<String>>,
    descendants: StdMutex<BTreeMap<String, Vec<String>>>,
    background_terminals: StdMutex<BTreeMap<String, usize>>,
    runtime_resources: StdMutex<Option<WorkspaceRuntimeResources>>,
    remote_resource_read: StdMutex<Option<RemoteResourceRead>>,
    resource_delay: Option<std::time::Duration>,
    thread_costs: StdMutex<BTreeMap<String, NativeThreadCostEstimate>>,
    account_quota: StdMutex<Option<NativeAccountQuotaRead>>,
    resource_policies: StdMutex<BTreeMap<String, WorkspaceResourcePolicySnapshot>>,
    resource_limits_supported: bool,
    resource_runtime_running: StdMutex<bool>,
    fail_next_resource_policy: StdMutex<bool>,
    lost_stop_cleanup_pending: bool,
    transfer_stop: StdMutex<Option<workspace_transfers::StopFixture>>,
    remote_transfer_stop: StdMutex<Option<workspace_transfers::RemoteStopFixture>>,
    transfer_history: StdMutex<std::collections::VecDeque<Vec<u8>>>,
    transfer_fixture: bool,
    transfer_version: StdMutex<crate::domain::workspace_transfer::MoveCodexVersion>,
    transfer_adoptions: std::sync::atomic::AtomicUsize,
    failed_thread_reads: StdMutex<Vec<String>>,
    fail_thread_start: bool,
    fail_turn_start: bool,
    reject_next_turn_start: StdMutex<bool>,
    turn_start_entered: Option<Arc<Notify>>,
    turn_start_release: Option<Arc<Notify>>,
    thread_read_entered: Option<Arc<Notify>>,
    thread_read_release: Option<Arc<Notify>>,
    materialized_read_entered: Option<Arc<Notify>>,
    materialized_read_release: Option<Arc<Notify>>,
    fail_resume_thread: Option<String>,
    fail_compact: bool,
    fail_delete_thread: bool,
    fail_delete_thread_after_removal: bool,
    activate_on_unsubscribe: StdMutex<Option<String>>,
    resumed_thread_id: Option<String>,
    resumed_cwd: Option<PathBuf>,
    resumed_status: Option<CodexThreadStatus>,
}

impl FakeWorker {
    fn paused_fork(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            fork_entered: Some(entered),
            fork_release: Some(release),
            ..Self::default()
        }
    }

    fn failing_thread_start() -> Self {
        Self {
            fail_thread_start: true,
            ..Self::default()
        }
    }

    fn failing_turn_start() -> Self {
        Self {
            fail_turn_start: true,
            ..Self::default()
        }
    }

    fn paused_turn_start(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            turn_start_entered: Some(entered),
            turn_start_release: Some(release),
            ..Self::default()
        }
    }

    fn paused_thread_read(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            thread_read_entered: Some(entered),
            thread_read_release: Some(release),
            ..Self::default()
        }
    }

    fn paused_materialized_read(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            materialized_read_entered: Some(entered),
            materialized_read_release: Some(release),
            ..Self::default()
        }
    }

    fn failing_compact() -> Self {
        Self {
            fail_compact: true,
            ..Self::default()
        }
    }

    fn failing_delete_thread() -> Self {
        Self {
            fail_delete_thread: true,
            ..Self::default()
        }
    }

    fn ambiguously_deleted_thread() -> Self {
        Self {
            fail_delete_thread_after_removal: true,
            ..Self::default()
        }
    }

    fn with_resume_result(
        thread_id: Option<&str>,
        cwd: Option<PathBuf>,
        status: CodexThreadStatus,
    ) -> Self {
        Self {
            resumed_thread_id: thread_id.map(ToOwned::to_owned),
            resumed_cwd: cwd,
            resumed_status: Some(status),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<WorkerCall> {
        self.calls.lock().unwrap().clone()
    }

    fn remember_native_thread(&self, thread: NativeThread) {
        self.native_threads
            .lock()
            .unwrap()
            .insert(thread.id.clone(), thread);
    }

    fn remember_materialized_thread(&self, thread: NativeThread) {
        let thread_id = thread.id.clone();
        self.remember_native_thread(thread);
        self.materialized_threads.lock().unwrap().insert(thread_id);
    }

    fn remember_bound_thread(&self, workspace: &Workspace, status: CodexThreadStatus) {
        let thread_id = workspace.codex_thread_id.clone().unwrap();
        self.remember_native_thread(NativeThread {
            id: thread_id.clone(),
            recency_at_ms: None,
            cwd: workspace.worktree_path.clone().unwrap(),
            name: Some(workspace.name.clone()),
            status,
            model: None,
            reasoning_effort: None,
            forked_from_id: workspace.parent_thread_id.clone(),
        });
        self.materialized_threads.lock().unwrap().insert(thread_id);
    }

    fn set_native_status(&self, thread_id: &str, status: CodexThreadStatus) {
        self.native_threads
            .lock()
            .unwrap()
            .get_mut(thread_id)
            .expect("fake native thread was not registered")
            .status = status;
    }

    fn set_native_settings(&self, thread_id: &str, model: &str, reasoning_effort: &str) {
        let mut threads = self.native_threads.lock().unwrap();
        let thread = threads
            .get_mut(thread_id)
            .expect("fake native thread was not registered");
        thread.model = Some(model.to_owned());
        thread.reasoning_effort = Some(reasoning_effort.to_owned());
    }

    fn fail_thread_read(&self, thread_id: &str) {
        self.failed_thread_reads
            .lock()
            .unwrap()
            .push(thread_id.to_owned());
    }

    fn set_descendants(&self, thread_id: &str, descendants: &[&str]) {
        self.descendants.lock().unwrap().insert(
            thread_id.to_owned(),
            descendants
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
        );
    }

    fn set_background_terminals(&self, thread_id: &str, count: usize) {
        self.background_terminals
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), count);
    }

    fn set_runtime_resources(&self, resources: WorkspaceRuntimeResources) {
        *self.runtime_resources.lock().unwrap() = Some(resources);
    }

    fn set_thread_cost(&self, estimate: NativeThreadCostEstimate) {
        self.thread_costs
            .lock()
            .unwrap()
            .insert(estimate.thread_id.clone(), estimate);
    }

    fn set_account_quota(&self, quota: NativeAccountQuotaRead) {
        *self.account_quota.lock().unwrap() = Some(quota);
    }
}

#[async_trait]
impl WorkerRuntime for FakeWorker {
    fn remote_placement_enabled(&self) -> bool {
        self.assignment.enabled
    }

    fn home_execution_binding(&self) -> Option<String> {
        self.assignment
            .home_scope
            .lock()
            .unwrap()
            .as_ref()
            .map(|scope| scope.binding.to_owned())
    }

    async fn stop_held_home_scope(
        &self,
        workspace: &str,
        scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        use crate::domain::transfer_stop::ScopeObservation;

        if let Some(home) = self.assignment.home_scope.lock().unwrap().as_mut() {
            assert_eq!(scope, &home.scope);
            assert!(matches!(
                home.store.require_workspace_authority(workspace),
                Err(StoreError::HomeExecutionStopPending)
            ));
            home.stop_checks += 1;
            return Ok(home.observation);
        }
        let mut fixture = self.transfer_stop.lock().unwrap();
        let fixture = fixture.as_mut().expect("unexpected test home scope stop");
        assert_eq!(scope, &fixture.scope);
        assert!(matches!(
            fixture.store.require_workspace_authority(workspace),
            Err(StoreError::WorkspaceTransferHeld)
        ));
        assert!(
            fixture
                .store
                .pending_transfer_stops()
                .unwrap()
                .iter()
                .any(|intent| {
                    intent.workspace_id == workspace && intent.boundary == scope.clone().into()
                })
        );
        if fixture.observation == ScopeObservation::Running {
            fixture.dispatches += 1;
            fixture.observation = ScopeObservation::Stopped;
        }
        Ok(fixture.observation)
    }

    fn select_worker(&self, name: &str) -> Option<crate::domain::remote_worker::Installation> {
        self.assignment.workers.get(name).cloned()
    }

    fn worker_installations_with_id(
        &self,
        id: uuid::Uuid,
    ) -> Vec<crate::domain::remote_worker::Installation> {
        self.assignment
            .workers
            .values()
            .filter(|entry| entry.id == id)
            .cloned()
            .collect()
    }

    async fn check_worker_assignment_target(
        &self,
        _workspace: &str,
        installation: &crate::domain::remote_worker::Installation,
        _cwd: &Path,
        _common_dir: &Path,
    ) -> Result<(), WorkerError> {
        self.assignment
            .checked
            .lock()
            .unwrap()
            .push(installation.clone());
        if self.assignment.fail_target {
            return Err(WorkerError::RuntimeStopBlocked(
                "fixture target share unavailable",
            ));
        }
        Ok(())
    }

    async fn native_thread_is_loaded(&self, thread: &str) -> Result<bool, WorkerError> {
        let pause = self.assignment.pause_unload_check.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        if self.assignment.unload_unconfirmed {
            return Err(WorkerError::InvalidResponse("fixture has no loaded list"));
        }
        Ok(self
            .native_threads
            .lock()
            .unwrap()
            .get(thread)
            .is_some_and(|value| value.status != CodexThreadStatus::NotLoaded))
    }

    async fn prepare_workspace_execution(
        &self,
        _workspace_id: &str,
        cwd: &Path,
    ) -> Result<Option<WorkerExecutionEnvironment>, WorkerError> {
        Ok(self.assignment.enabled.then(|| WorkerExecutionEnvironment {
            environment_id: "assignment-fixture".into(),
            cwd: cwd.to_owned(),
            runtime_workspace_roots: vec![cwd.to_owned()],
        }))
    }

    async fn control_mcp_servers(
        &self,
        cwd: &Path,
    ) -> Result<Vec<crate::domain::control::InheritedMcpServer>, WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::ControlConfig { cwd: cwd.into() });
        let mut names = self
            .native_worker_slots
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| crate::domain::control::InheritedMcpServer {
                name,
                transport: crate::domain::control::McpTransportKind::Stdio,
            })
            .collect())
    }
    async fn verify_worker_mcp_slots(
        &self,
        cwd: &Path,
        slots: &[String],
    ) -> Result<(), WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::VerifyWorkerMcp {
                cwd: cwd.into(),
                slots: slots.into(),
            });
        if slots
            .iter()
            .any(|slot| self.native_worker_slots.lock().unwrap().contains(slot))
        {
            return Err(WorkerError::InvalidResponse("native server collision"));
        }
        Ok(())
    }
    fn supports_exact_turn_interrupt(&self) -> bool {
        self.turn_control.supports_interrupt()
    }

    fn supports_best_effort_turn_interrupt(&self) -> bool {
        self.turn_control.supports_best_effort()
    }

    async fn interrupt_turn_best_effort(
        &self,
        thread: &str,
        turn: &str,
    ) -> Result<(), WorkerError> {
        self.turn_control.interrupt(thread, turn).await
    }

    async fn read_turn_outcome(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<NativeTurnOutcome, WorkerError> {
        self.turn_control.read(thread_id, turn_id).await
    }

    async fn interrupt_turn(&self, thread_id: &str, turn_id: &str) -> Result<(), WorkerError> {
        self.turn_control.interrupt(thread_id, turn_id).await
    }

    async fn last_completed_turn_id(&self, thread_id: &str) -> Result<Option<String>, WorkerError> {
        Ok(self
            .context_boundaries
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
            .unwrap_or_else(|| Some(format!("{thread_id}-completed"))))
    }

    async fn list_models(&self) -> Result<Vec<CodexModel>, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Models);
        Ok(vec![CodexModel {
            id: "gpt-test".to_owned(),
            model: "gpt-test".to_owned(),
            display_name: "GPT Test".to_owned(),
            description: "Test model".to_owned(),
            is_default: true,
            default_reasoning_effort: "medium".to_owned(),
            supported_reasoning_efforts: vec![CodexReasoningEffort {
                reasoning_effort: "medium".to_owned(),
                description: "Balanced".to_owned(),
            }],
            input_modalities: vec!["text".to_owned(), "image".to_owned()],
            supports_personality: true,
        }])
    }

    async fn read_account_quota(&self) -> Result<NativeAccountQuotaRead, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::AccountQuota);
        Ok(self
            .account_quota
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(NativeAccountQuotaRead::NotReported))
    }

    async fn read_thread(&self, thread_id: &str) -> Result<NativeThread, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Read {
            thread_id: thread_id.to_owned(),
        });
        if let Some(entered) = &self.thread_read_entered {
            entered.notify_one();
        }
        if let Some(release) = &self.thread_read_release {
            release.notified().await;
        }
        if self
            .failed_thread_reads
            .lock()
            .unwrap()
            .iter()
            .any(|failed| failed == thread_id)
        {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected thread read failure",
            )));
        }
        self.native_threads
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
            .ok_or_else(|| {
                WorkerError::InvalidThreadRead("fake native thread does not exist".to_owned())
            })
    }

    async fn read_thread_cost(
        &self,
        thread_id: &str,
    ) -> Result<Option<NativeThreadCostEstimate>, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Cost {
            thread_id: thread_id.to_owned(),
        });
        Ok(self.thread_costs.lock().unwrap().get(thread_id).cloned())
    }

    async fn find_materialized_thread(
        &self,
        thread_id: &str,
        cwd: &Path,
    ) -> Result<Option<NativeThread>, WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::FindMaterialized {
                thread_id: thread_id.to_owned(),
                cwd: cwd.to_owned(),
            });
        if let Some(entered) = &self.materialized_read_entered {
            entered.notify_one();
        }
        if let Some(release) = &self.materialized_read_release {
            release.notified().await;
        }
        if !self
            .materialized_threads
            .lock()
            .unwrap()
            .contains(thread_id)
        {
            return Ok(None);
        }
        self.native_threads
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                WorkerError::InvalidThreadRead(
                    "materialized fake native thread does not exist".to_owned(),
                )
            })
    }

    async fn set_thread_name(&self, thread_id: &str, name: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Name {
            thread_id: thread_id.to_owned(),
            name: name.to_owned(),
        });
        let mut threads = self.native_threads.lock().unwrap();
        let thread = threads.get_mut(thread_id).ok_or_else(|| {
            WorkerError::InvalidThreadRead("fake native thread does not exist".to_owned())
        })?;
        thread.name = Some(name.to_owned());
        Ok(())
    }

    async fn locate_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<LocatedNativeThread>, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Locate {
            thread_id: thread_id.to_owned(),
        });
        let thread = self.native_threads.lock().unwrap().get(thread_id).cloned();
        Ok(thread.map(|thread| LocatedNativeThread {
            archived: self.archived_threads.lock().unwrap().contains(thread_id),
            thread,
        }))
    }

    async fn list_thread_descendants(&self, thread_id: &str) -> Result<Vec<String>, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Descendants {
            thread_id: thread_id.to_owned(),
        });
        Ok(self
            .descendants
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn background_terminal_count(&self, thread_id: &str) -> Result<usize, WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::BackgroundTerminals {
                thread_id: thread_id.to_owned(),
            });
        Ok(*self
            .background_terminals
            .lock()
            .unwrap()
            .get(thread_id)
            .unwrap_or(&0))
    }

    async fn unsubscribe_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Unsubscribe {
            thread_id: thread_id.to_owned(),
        });
        if let Some(child) = self.activate_on_unsubscribe.lock().unwrap().take() {
            self.set_native_status(
                &child,
                CodexThreadStatus::Active {
                    active_flags: Vec::new(),
                },
            );
        }
        if self.assignment.enabled {
            self.set_native_status(thread_id, CodexThreadStatus::NotLoaded);
        }
        Ok(())
    }

    async fn archive_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Archive {
            thread_id: thread_id.to_owned(),
        });
        if !self.native_threads.lock().unwrap().contains_key(thread_id) {
            return Err(WorkerError::InvalidThreadRead(
                "fake native thread does not exist".to_owned(),
            ));
        }
        self.archived_threads
            .lock()
            .unwrap()
            .insert(thread_id.to_owned());
        Ok(())
    }

    async fn unarchive_thread(&self, thread_id: &str) -> Result<NativeThread, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Unarchive {
            thread_id: thread_id.to_owned(),
        });
        self.archived_threads.lock().unwrap().remove(thread_id);
        self.native_threads
            .lock()
            .unwrap()
            .get(thread_id)
            .cloned()
            .ok_or_else(|| {
                WorkerError::InvalidThreadRead("fake native thread does not exist".to_owned())
            })
    }

    async fn delete_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::DeleteThread {
            thread_id: thread_id.to_owned(),
        });
        if self.fail_delete_thread {
            return Err(WorkerError::InvalidThreadRead(
                "injected native thread deletion failure".to_owned(),
            ));
        }
        self.archived_threads.lock().unwrap().remove(thread_id);
        self.native_threads.lock().unwrap().remove(thread_id);
        if self.fail_delete_thread_after_removal {
            return Err(WorkerError::InvalidThreadRead(
                "injected ambiguous native thread deletion".to_owned(),
            ));
        }
        Ok(())
    }

    async fn stop_workspace_execution(&self, workspace_id: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::StopExecution {
            workspace_id: workspace_id.to_owned(),
        });
        *self.resource_runtime_running.lock().unwrap() = false;
        self.assignment.complete_stop(workspace_id)?;
        Ok(())
    }

    async fn stop_lost_workspace_execution(
        &self,
        workspace_id: &str,
        attempt: crate::domain::remote_worker::Attempt,
        thread_id: Option<&str>,
    ) -> Result<bool, WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::StopLostExecution {
                workspace_id: workspace_id.to_owned(),
                attempt,
                thread_id: thread_id.map(str::to_owned),
            });
        Ok(!self.lost_stop_cleanup_pending)
    }

    async fn capture_home_scope(
        &self,
        _workspace: &str,
        _cwd: &std::path::Path,
    ) -> Result<crate::domain::transfer_stop::ScopeIdentity, WorkerError> {
        if let Some(home) = self.assignment.home_scope.lock().unwrap().as_ref() {
            return Ok(home.scope.clone());
        }
        self.transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .map(|fixture| fixture.scope.clone())
            .ok_or(WorkerError::RuntimeStopBlocked(
                "no verified local transfer stop boundary",
            ))
    }

    async fn stop_owned_transfer_scope(
        &self,
        workspace: &str,
        scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<(), WorkerError> {
        let mut fixture = self.transfer_stop.lock().unwrap();
        let fixture = fixture.as_mut().expect("unexpected transfer stop dispatch");
        let pending = fixture.store.pending_transfer_stops().unwrap();
        assert_eq!(
            pending.len(),
            1,
            "journal must commit before the worker sees a stop"
        );
        assert_eq!(pending[0].workspace_id, workspace);
        assert_eq!(pending[0].boundary, scope.clone().into());
        fixture.dispatches += 1;
        Err(WorkerError::RuntimeStopUnconfirmed)
    }

    async fn observe_local_transfer_stop(
        &self,
        _workspace: &str,
        _scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        Ok(self.transfer_stop.lock().unwrap().as_ref().map_or(
            crate::domain::transfer_stop::ScopeObservation::Unconfirmed,
            |fixture| fixture.observation,
        ))
    }

    async fn stop_remote_transfer_execution(
        &self,
        workspace: &str,
        boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<(), WorkerError> {
        let mut fixture = self.remote_transfer_stop.lock().unwrap();
        let fixture = fixture
            .as_mut()
            .expect("unexpected remote transfer stop dispatch");
        assert_eq!(&fixture.boundary, boundary);
        let pending = fixture.store.pending_transfer_stops().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].workspace_id, workspace);
        assert_eq!(
            pending[0].boundary,
            crate::domain::transfer_stop::StopBoundary::Worker(boundary.clone())
        );
        fixture.dispatches += 1;
        Err(WorkerError::RuntimeStopUnconfirmed)
    }

    async fn observe_remote_transfer_stop(
        &self,
        _workspace: &str,
        boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        let fixture = self.remote_transfer_stop.lock().unwrap();
        let fixture = fixture
            .as_ref()
            .ok_or(WorkerError::RuntimeStopUnconfirmed)?;
        if &fixture.boundary != boundary {
            return Err(WorkerError::RuntimeStopUnconfirmed);
        }
        Ok(fixture.observation)
    }

    async fn transfer_history_size(
        &self,
        thread: &str,
        cwd: &Path,
        _codex_home: &Path,
    ) -> Result<u64, WorkerError> {
        let native = self.read_thread(thread).await?;
        assert_eq!(native.cwd, cwd);
        Ok(self
            .transfer_history
            .lock()
            .unwrap()
            .front()
            .map_or(b"fixture complete native history\n".len(), Vec::len) as u64)
    }

    async fn transfer_history(
        &self,
        thread: &str,
        cwd: &Path,
        _codex_home: &Path,
        require_unloaded: bool,
    ) -> Result<Option<crate::domain::workspace_transfer::TransferHistory>, WorkerError> {
        let native = self.read_thread(thread).await?;
        assert_eq!(native.cwd, cwd);
        if require_unloaded && native.status != CodexThreadStatus::NotLoaded {
            return Ok(None);
        }
        let bytes = self
            .transfer_history
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| b"fixture complete native history\n".to_vec());
        Ok(Some(crate::domain::workspace_transfer::TransferHistory {
            name: native.name,
            sessions_relative_path: format!("2026/11/24/rollout-fixture-{thread}.jsonl").into(),
            bytes,
            turns: crate::domain::workspace_transfer::NativeHistorySeal {
                count: 0,
                digest: [0; 32],
            },
        }))
    }

    fn transfer_version(&self) -> Option<crate::domain::workspace_transfer::MoveCodexVersion> {
        Some(*self.transfer_version.lock().unwrap())
    }

    async fn transfer_probe_version(
        &self,
    ) -> Result<crate::domain::workspace_transfer::MoveCodexVersion, WorkerError> {
        self.transfer_version()
            .filter(|_| self.transfer_fixture)
            .ok_or(WorkerError::RuntimeStopBlocked(
                "the fixture's native Move verifier is unavailable",
            ))
    }

    async fn probe_transfer_history(
        &self,
        stage: &Path,
        _cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
    ) -> Result<(), WorkerError> {
        let rollout = stage
            .join("codex-home/sessions")
            .join(&conversation.relative_path);
        let bytes = fs::read(rollout).map_err(WorkerError::runtime)?;
        if self.transfer_fixture && bytes == b"fixture complete native history\n" {
            Ok(())
        } else {
            Err(WorkerError::RuntimeStopBlocked(
                "unexpected fixture rollout",
            ))
        }
    }

    async fn check_handoff_history(
        &self,
        _home: &Path,
        _cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        rollout: &[u8],
        allow_adoption: bool,
    ) -> Result<(), WorkerError> {
        if self.transfer_fixture
            && rollout == b"fixture complete native history\n"
            && (allow_adoption
                || !self
                    .native_threads
                    .lock()
                    .unwrap()
                    .contains_key(&conversation.id))
        {
            Ok(())
        } else {
            Err(WorkerError::RuntimeStopBlocked(
                "unexpected fixture adoption",
            ))
        }
    }

    async fn adopt_handoff_history(
        &self,
        home: &Path,
        cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        rollout: &[u8],
    ) -> Result<(), WorkerError> {
        self.check_handoff_history(home, cwd, conversation, rollout, true)
            .await?;
        self.remember_native_thread(NativeThread {
            id: conversation.id.clone(),
            recency_at_ms: None,
            cwd: cwd.to_owned(),
            name: conversation.name.clone(),
            status: CodexThreadStatus::Idle,
            model: None,
            reasoning_effort: None,
            forked_from_id: None,
        });
        self.transfer_adoptions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn workspace_resources(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRuntimeResources>, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Resources {
            workspace_id: workspace_id.to_owned(),
        });
        if let Some(delay) = self.resource_delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self.runtime_resources.lock().unwrap().clone())
    }

    async fn observe_remote_resources(
        &self,
        targets: &[(String, Route)],
    ) -> HashMap<String, WorkspaceRuntimeResources> {
        let Some(read) = self.remote_resource_read.lock().unwrap().take() else {
            return HashMap::new();
        };
        read.requested.send(targets.to_vec()).unwrap();
        read.reply.await.unwrap()
    }

    fn workspace_resource_capabilities(&self) -> WorkspaceResourceCapabilities {
        if self.resource_limits_supported {
            WorkspaceResourceCapabilities {
                backend: WorkspaceResourceControllerBackend::SystemdCgroupV2,
                dynamic_updates: true,
                memory_high: true,
                memory_max: true,
                cpu_max: true,
                cpu_weight: true,
                tasks_max: true,
            }
        } else {
            WorkspaceResourceCapabilities::unavailable()
        }
    }

    async fn workspace_resource_policy_status(
        &self,
        _workspace_id: &str,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        Ok(WorkspaceResourceControllerStatus {
            capabilities: self.workspace_resource_capabilities(),
            runtime_state: if *self.resource_runtime_running.lock().unwrap() {
                WorkspaceRuntimeState::Running
            } else {
                WorkspaceRuntimeState::Inactive
            },
            applied_policy: None,
        })
    }

    async fn configure_workspace_resource_policy(
        &self,
        workspace_id: &str,
        snapshot: WorkspaceResourcePolicySnapshot,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::ConfigureResources {
                workspace_id: workspace_id.to_owned(),
                snapshot: snapshot.clone(),
            });
        if std::mem::take(&mut *self.fail_next_resource_policy.lock().unwrap()) {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected resource policy failure",
            )));
        }
        let unsupported = self
            .workspace_resource_capabilities()
            .unsupported_fields(&snapshot.policy);
        if !unsupported.is_empty() {
            return Err(WorkerError::ResourcePolicyUnsupported {
                fields: unsupported,
            });
        }
        self.resource_policies
            .lock()
            .unwrap()
            .insert(workspace_id.to_owned(), snapshot);
        self.workspace_resource_policy_status(workspace_id).await
    }

    async fn start_thread(
        &self,
        _workspace_id: &str,
        name: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        let effective_model = model.unwrap_or("gpt-test").to_owned();
        let mut calls = self.calls.lock().unwrap();
        calls.push(WorkerCall::Thread {
            name: name.to_owned(),
            cwd: cwd.to_owned(),
            config,
            model: model.map(ToOwned::to_owned),
        });
        if self.fail_thread_start {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected failure",
            )));
        }
        let sequence = calls
            .iter()
            .filter(|call| matches!(call, WorkerCall::Thread { .. }))
            .count();
        let id = if self.transfer_fixture {
            uuid::Uuid::new_v4().to_string()
        } else {
            format!("thread-{sequence}")
        };
        drop(calls);
        self.remember_native_thread(NativeThread {
            id: id.clone(),
            recency_at_ms: None,
            cwd: cwd.to_owned(),
            name: Some(name.to_owned()),
            status: CodexThreadStatus::Idle,
            model: None,
            reasoning_effort: None,
            forked_from_id: None,
        });
        Ok(StartedThread {
            id: id.clone(),
            status: CodexThreadStatus::Idle,
            cwd: cwd.to_owned(),
            response: json!({
                "thread": {"id": id, "status": {"type": "idle"}},
                "cwd": cwd,
                "model": effective_model,
                "modelProvider": "test-provider",
                "approvalPolicy": "on-request",
                "approvalsReviewer": "user",
                "sandbox": "workspace-write",
            }),
        })
    }

    async fn resume_thread(
        &self,
        _workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Resume {
            thread_id: thread_id.to_owned(),
            cwd: cwd.to_owned(),
            config,
            model: model.map(ToOwned::to_owned),
        });
        if self.fail_resume_thread.as_deref() == Some(thread_id) {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected resume failure",
            )));
        }
        let resumed_thread_id = self
            .resumed_thread_id
            .as_deref()
            .unwrap_or(thread_id)
            .to_owned();
        let resumed_cwd = self.resumed_cwd.as_deref().unwrap_or(cwd).to_owned();
        let resumed_status = self
            .resumed_status
            .clone()
            .unwrap_or(CodexThreadStatus::Idle);
        let forked_from_id = self
            .native_threads
            .lock()
            .unwrap()
            .get(&resumed_thread_id)
            .and_then(|thread| thread.forked_from_id.clone());
        self.remember_native_thread(NativeThread {
            id: resumed_thread_id.clone(),
            recency_at_ms: None,
            cwd: resumed_cwd.clone(),
            name: None,
            status: resumed_status.clone(),
            model: None,
            reasoning_effort: None,
            forked_from_id,
        });
        self.materialized_threads
            .lock()
            .unwrap()
            .insert(resumed_thread_id.clone());
        Ok(StartedThread {
            id: resumed_thread_id,
            status: resumed_status,
            cwd: resumed_cwd,
            response: json!({
                "thread": {"id": thread_id, "status": {"type": "idle"}},
                "cwd": cwd,
            }),
        })
    }

    async fn fork_thread(
        &self,
        target: ForkThreadTarget<'_>,
        source_thread_id: &str,
        last_turn_id: Option<&str>,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        let ForkThreadTarget { name, cwd, .. } = target;
        let effective_model = model.unwrap_or("gpt-test").to_owned();
        let sequence = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(WorkerCall::Fork {
                name: name.to_owned(),
                source_thread_id: source_thread_id.to_owned(),
                last_turn_id: last_turn_id.map(ToOwned::to_owned),
                cwd: cwd.to_owned(),
                config,
                model: model.map(ToOwned::to_owned),
            });
            calls
                .iter()
                .filter(|call| matches!(call, WorkerCall::Fork { .. }))
                .count()
        };
        let id = format!("fork-thread-{sequence}");
        if self.fail_fork {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected fork failure",
            )));
        }
        self.remember_native_thread(NativeThread {
            id: id.clone(),
            recency_at_ms: None,
            cwd: cwd.to_owned(),
            name: Some(name.to_owned()),
            status: CodexThreadStatus::Idle,
            model: None,
            reasoning_effort: None,
            forked_from_id: Some(source_thread_id.to_owned()),
        });
        self.materialized_threads.lock().unwrap().insert(id.clone());
        if let Some(entered) = &self.fork_entered {
            entered.notify_one();
        }
        if let Some(release) = &self.fork_release {
            release.notified().await;
        }
        if self.fail_fork_after_creation {
            return Err(WorkerError::runtime(std::io::Error::other(
                "native fork was accepted but its reply was lost",
            )));
        }
        Ok(StartedThread {
            id: id.clone(),
            status: CodexThreadStatus::Idle,
            cwd: cwd.to_owned(),
            response: json!({
                "thread": {"id": id, "status": {"type": "idle"}},
                "cwd": cwd,
                "model": effective_model,
                "modelProvider": "test-provider",
                "approvalPolicy": "on-request",
                "approvalsReviewer": "user",
                "sandbox": "workspace-write",
            }),
        })
    }

    async fn compact_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.calls.lock().unwrap().push(WorkerCall::Compact {
            thread_id: thread_id.to_owned(),
        });
        if self.fail_compact {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected compaction failure",
            )));
        }
        Ok(())
    }

    async fn start_turn(
        &self,
        _workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        client_message_id: &str,
        message: &str,
        additional_context: Option<Value>,
    ) -> Result<StartedTurn, WorkerError> {
        let sequence = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(WorkerCall::Turn {
                thread_id: thread_id.to_owned(),
                cwd: cwd.to_owned(),
                client_message_id: client_message_id.to_owned(),
                message: message.to_owned(),
                additional_context,
            });
            calls
                .iter()
                .filter(|call| matches!(call, WorkerCall::Turn { .. }))
                .count()
        };
        if let Some(entered) = &self.turn_start_entered {
            entered.notify_one();
        }
        if let Some(release) = &self.turn_start_release {
            release.notified().await;
        }
        if self.fail_turn_start {
            return Err(WorkerError::runtime(std::io::Error::other(
                "injected ambiguous turn failure",
            )));
        }
        if std::mem::take(&mut *self.reject_next_turn_start.lock().unwrap()) {
            return Err(WorkerError::TurnRejected(Box::new(std::io::Error::other(
                "injected known rejection before starting a turn",
            ))));
        }
        self.set_native_status(
            thread_id,
            CodexThreadStatus::Active {
                active_flags: Vec::new(),
            },
        );
        self.materialized_threads
            .lock()
            .unwrap()
            .insert(thread_id.to_owned());
        Ok(StartedTurn {
            id: format!("turn-{sequence}"),
        })
    }

    async fn respond_to_request(&self, id: Value, result: Value) -> Result<(), WorkerError> {
        self.calls
            .lock()
            .unwrap()
            .push(WorkerCall::Response { id, result });
        Ok(())
    }
}

struct Fixture {
    _temp: TempDir,
    source: PathBuf,
    worktrees: PathBuf,
    codex_home: PathBuf,
    store: Arc<Store>,
    worker: Arc<FakeWorker>,
    coordinator: Coordinator,
}

impl Fixture {
    fn new(worker: FakeWorker) -> Self {
        Self::new_with_hooks(worker, HookRegistry::empty())
    }

    fn new_with_hooks(worker: FakeWorker, hooks: HookRegistry) -> Self {
        Self::new_with_storage(worker, hooks, false)
    }

    fn new_persistent(worker: FakeWorker) -> Self {
        Self::new_with_storage(worker, HookRegistry::empty(), true)
    }

    fn new_with_storage(worker: FakeWorker, hooks: HookRegistry, persistent: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        run_git(
            temp.path(),
            &["init", "--initial-branch=main", source.to_str().unwrap()],
        );
        run_git(&source, &["config", "user.name", "CoCo Tests"]);
        run_git(&source, &["config", "user.email", "coco@example.invalid"]);
        fs::write(source.join("README.md"), "fixture\n").unwrap();
        run_git(&source, &["add", "README.md"]);
        run_git(&source, &["commit", "-m", "fixture"]);

        let worktrees = temp.path().join("worktrees");
        let codex_home = temp.path().join("codex-home");
        let store = Arc::new(if persistent {
            Store::open(temp.path().join("coordinator.db")).unwrap()
        } else {
            Store::in_memory().unwrap()
        });
        let worker = Arc::new(worker);
        let coordinator = Coordinator::new(
            Arc::clone(&store),
            Git::default(),
            worker.clone(),
            worktrees.clone(),
            codex_home.clone(),
            Arc::new(hooks),
            "runtime-test".to_owned(),
        );
        Self {
            _temp: temp,
            source,
            worktrees,
            codex_home,
            store,
            worker,
            coordinator,
        }
    }

    async fn register(&self) -> Repository {
        self.coordinator
            .register_repository(RepositoryRegisterParams {
                path: self.source.clone(),
            })
            .await
            .unwrap()
    }

    async fn attach(&self, workspace: &Workspace) -> Workspace {
        self.coordinator
            .attach_workspace(WorkspaceAttachParams {
                client: None,
                scope: RepositoryScope::repository(self.source.clone()),
                workspace: workspace.id.clone(),
            })
            .await
            .unwrap()
            .workspace
    }

    async fn create_and_materialize(&self, params: WorkspaceCreateParams) -> Workspace {
        let prepared = self
            .coordinator
            .create_workspace(params)
            .await
            .unwrap()
            .workspace;
        self.coordinator
            .materialize_workspace_thread(prepared)
            .await
            .unwrap()
    }

    fn create_params(&self) -> WorkspaceCreateParams {
        fresh_create_params(self.source.clone(), "first-workspace", "create-operation-1")
    }

    fn fork_params(&self, source: &Workspace, name: &str, compact: bool) -> WorkspaceCreateParams {
        WorkspaceCreateParams {
            repository_path: self.source.clone(),
            worker: None,
            expected_base_sha: None,
            temporary: None,
            name: name.to_owned(),
            context: WorkspaceContextRequest::Fork {
                source: WorkspaceContextSource::Workspace {
                    workspace: source.name.clone(),
                },
                compact,
            },
            worktree: WorkspaceWorktreeRequest::NewBranch {
                branch: None,
                base: WorkspaceBaseRequest::Workspace {
                    workspace: source.name.clone(),
                },
            },
            changes: WorkspaceChangesRequest::Reject,
            profile: "default".to_owned(),
            model: None,
            operation_id: format!("create-{name}"),
        }
    }

    fn recovery_coordinator(
        &self,
        worker: Arc<FakeWorker>,
        runtime_generation: &str,
    ) -> Coordinator {
        Coordinator::new(
            Arc::clone(&self.store),
            Git::default(),
            worker,
            self.worktrees.clone(),
            self.codex_home.clone(),
            Arc::new(HookRegistry::empty()),
            runtime_generation.to_owned(),
        )
    }
}

fn fresh_create_params(
    repository_path: PathBuf,
    name: &str,
    operation_id: &str,
) -> WorkspaceCreateParams {
    WorkspaceCreateParams {
        repository_path,
        worker: None,
        expected_base_sha: None,
        temporary: None,
        name: name.to_owned(),
        context: WorkspaceContextRequest::Fresh,
        worktree: WorkspaceWorktreeRequest::NewBranch {
            branch: None,
            base: WorkspaceBaseRequest::Revision {
                revision: "HEAD".to_owned(),
            },
        },
        changes: WorkspaceChangesRequest::Reject,
        profile: "default".to_owned(),
        model: None,
        operation_id: operation_id.to_owned(),
    }
}

fn initialize_repository(path: &Path) {
    run_git(
        path.parent().unwrap(),
        &["init", "--initial-branch=main", path.to_str().unwrap()],
    );
    run_git(path, &["config", "user.name", "CoCo Tests"]);
    run_git(path, &["config", "user.email", "coco@example.invalid"]);
    fs::write(path.join("README.md"), "fixture\n").unwrap();
    run_git(path, &["add", "README.md"]);
    run_git(path, &["commit", "-m", "fixture"]);
}

fn run_git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}
