use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::codex::{CodexClient, CodexError};
use crate::coordinator::{
    ExpectedWorkerCheckout, ForkThreadTarget, LocatedNativeThread, NativeAccountQuota,
    NativeAccountQuotaBucket, NativeAccountQuotaRead, NativeAccountQuotaWindow, NativeThread,
    NativeTurnOutcome, StartedThread, StartedTurn, WorkerCheckoutProbe, WorkerError,
    WorkerExecutionEnvironment, WorkerRuntime,
};
use crate::domain::control::InheritedMcpServer;
use crate::domain::remote_worker::{Placement, Route, WorkspaceRoute};
use crate::domain::runtime::{
    WorkspaceExecutorStatus, WorkspaceResourceCapabilities, WorkspaceResourceControllerStatus,
    WorkspaceResourcePolicySnapshot, WorkspaceRuntimeResources, WorkspaceRuntimeState,
};
use crate::domain::usage::{NativeThreadCostEstimate, NativeThreadCostGroup};
use crate::domain::{CodexModel, CodexThreadStatus};

use super::execution::WorkspaceExecutors;
use super::workers::runtime::RemoteExecutors;

mod context;
mod control;
mod remote;
mod setup;
mod transfer;
mod turn_control;

const MODEL_PAGE_LIMIT: u32 = 100;
const MAX_MODEL_PAGES: usize = 100;
const THREAD_PAGE_LIMIT: u32 = 100;
const MAX_THREAD_PAGES: usize = 100;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPage {
    data: Vec<CodexModel>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadPage {
    data: Vec<ThreadIdentity>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ThreadIdentity {
    id: String,
}

#[derive(Debug, Deserialize)]
struct CollectionPage {
    data: Vec<Value>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ThreadReadResponse {
    thread: ThreadReadWire,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountUsageResponse {
    #[serde(default)]
    thread_usage: Option<ThreadUsageWire>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountRateLimitsResponseWire {
    #[serde(default)]
    ordinary_usage_allowed: Option<bool>,
    rate_limits: RateLimitSnapshotWire,
    #[serde(default)]
    rate_limits_by_limit_id: Option<BTreeMap<String, RateLimitSnapshotWire>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitSnapshotWire {
    #[serde(default)]
    limit_id: Option<String>,
    #[serde(default)]
    limit_name: Option<String>,
    #[serde(default)]
    normal_model_slug: Option<String>,
    #[serde(default)]
    primary: Option<RateLimitWindowWire>,
    #[serde(default)]
    secondary: Option<RateLimitWindowWire>,
    #[serde(default)]
    rate_limit_reached_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitWindowWire {
    used_percent: i32,
    #[serde(default)]
    window_duration_mins: Option<i64>,
    #[serde(default)]
    resets_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadUsageWire {
    thread_id: String,
    estimated_usage_credits_micros: u64,
    #[serde(default)]
    estimated_usage_usd_micros: Option<u64>,
    #[serde(default)]
    native_usage_usd_micros: Option<i64>,
    groups: Vec<ThreadUsageGroupWire>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadUsageGroupWire {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    speed: Option<String>,
    estimated_usage_credits_micros: u64,
    #[serde(default)]
    net_new_input_tokens: Option<u64>,
    #[serde(default)]
    cached_input_tokens: Option<u64>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadReadWire {
    id: String,
    // Optional presentation metadata must not invalidate the thread's status.
    #[serde(default)]
    recency_at: Value,
    cwd: PathBuf,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    name: Option<String>,
    status: CodexThreadStatus,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    forked_from_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct CodexWorker {
    client: CodexClient,
    workspace_executors: Option<WorkspaceExecutors>,
    remote: Option<RemoteExecutors>,
    transfer_probe_binary: Option<PathBuf>,
}

impl CodexWorker {
    pub(super) fn new(
        client: CodexClient,
        workspace_executors: Option<WorkspaceExecutors>,
    ) -> Self {
        Self {
            client,
            workspace_executors,
            remote: None,
            transfer_probe_binary: None,
        }
    }

    pub(super) fn with_remote(mut self, remote: RemoteExecutors) -> Self {
        self.remote = Some(remote);
        self
    }

    pub(super) fn with_transfer_probe_binary(mut self, binary: &Path) -> Self {
        self.transfer_probe_binary = crate::paths::resolve_executable(binary);
        self
    }

    fn has_remote(&self, workspace: &str) -> Result<bool, WorkerError> {
        self.remote
            .as_ref()
            .map(|runtime| runtime.placed(workspace))
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(remote_error)
    }

    async fn workspace_environment(
        &self,
        workspace_id: &str,
        cwd: &Path,
    ) -> Result<Option<WorkerExecutionEnvironment>, WorkerError> {
        let mut revision = None;
        if let Some(remote) = &self.remote {
            if let Some(environment) = remote
                .ensure(workspace_id, cwd)
                .await
                .map_err(remote_error)?
            {
                return Ok(Some(environment));
            }
            revision = remote
                .admit_home_execution(workspace_id, self.home_execution_binding().as_deref())
                .map_err(remote_error)?;
        }
        let Some(executors) = self.workspace_executors.as_ref() else {
            if self.explicit_environments() {
                return Ok(Some(WorkerExecutionEnvironment {
                    environment_id: "local".to_owned(),
                    cwd: cwd.to_owned(),
                    runtime_workspace_roots: vec![cwd.to_owned()],
                }));
            }
            return Ok(None);
        };
        executors
            .ensure_for_placement(workspace_id, cwd, revision)
            .await
            .map(Some)
            .map_err(WorkerError::runtime)
    }
}

#[async_trait]
impl WorkerRuntime for CodexWorker {
    fn select_worker(&self, name: &str) -> Option<crate::domain::remote_worker::Installation> {
        self.remote.as_ref()?.select(name)
    }

    fn worker_installations_with_id(
        &self,
        id: uuid::Uuid,
    ) -> Vec<crate::domain::remote_worker::Installation> {
        self.remote
            .as_ref()
            .map_or_else(Vec::new, |remote| remote.installations_with_id(id))
    }

    async fn check_worker_assignment_target(
        &self,
        workspace: &str,
        installation: &crate::domain::remote_worker::Installation,
        cwd: &Path,
        common_dir: &Path,
    ) -> Result<(), WorkerError> {
        let runtime = self.remote.as_ref().ok_or(WorkerError::RuntimeStopBlocked(
            "worker assignment is not available",
        ))?;
        runtime
            .check_assignment_target(workspace, installation, cwd, common_dir)
            .await
            .map_err(remote_error)
    }

    async fn native_thread_is_loaded(&self, thread: &str) -> Result<bool, WorkerError> {
        self.read_native_thread_loaded(thread).await
    }

    async fn control_mcp_servers(
        &self,
        cwd: &Path,
    ) -> Result<Vec<InheritedMcpServer>, WorkerError> {
        self.read_control_mcp_servers(cwd).await
    }

    async fn verify_worker_mcp_slots(
        &self,
        cwd: &Path,
        slots: &[String],
    ) -> Result<(), WorkerError> {
        self.check_worker_mcp_slots(cwd, slots).await
    }
    async fn last_completed_turn_id(&self, thread_id: &str) -> Result<Option<String>, WorkerError> {
        self.read_last_completed_turn_id(thread_id).await
    }

    async fn read_turn_outcome(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<NativeTurnOutcome, WorkerError> {
        self.lookup_turn_outcome(thread_id, turn_id).await
    }

    fn supports_best_effort_turn_interrupt(&self) -> bool {
        turn_control::supports_native_interrupt(self.client.server_version())
    }

    async fn interrupt_turn_best_effort(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<(), WorkerError> {
        self.request_best_effort_interrupt(thread_id, turn_id).await
    }

    async fn list_models(&self) -> Result<Vec<CodexModel>, WorkerError> {
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..MAX_MODEL_PAGES {
            let mut params = json!({
                "limit": MODEL_PAGE_LIMIT,
                "includeHidden": false,
            });
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = Value::String(cursor.to_owned());
            }
            let response = self
                .client
                .request("model/list", params)
                .await
                .map_err(WorkerError::runtime)?;
            let page = serde_json::from_value::<ModelPage>(response)
                .map_err(|error| WorkerError::InvalidModelCatalog(error.to_string()))?;
            models.extend(page.data);
            let Some(next_cursor) = page.next_cursor else {
                return Ok(models);
            };
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(WorkerError::InvalidModelCatalog(
                    "the App Server repeated a pagination cursor".to_owned(),
                ));
            }
            cursor = Some(next_cursor);
        }
        Err(WorkerError::InvalidModelCatalog(format!(
            "the catalog exceeded {MAX_MODEL_PAGES} pages"
        )))
    }

    async fn read_account_quota(&self) -> Result<NativeAccountQuotaRead, WorkerError> {
        let result = self
            .client
            .request(
                "account/rateLimits/read",
                json!({"excludeResetCreditDetails": true}),
            )
            .await;
        let result = if result
            .as_ref()
            .is_err_and(is_legacy_account_quota_params_error)
        {
            self.client
                .request("account/rateLimits/read", Value::Null)
                .await
        } else {
            result
        };
        match result {
            Ok(response) => decode_account_quota_response(response),
            Err(error) if is_account_quota_auth_error(&error) => {
                Ok(NativeAccountQuotaRead::UnsupportedAuthentication)
            }
            Err(CodexError::Rpc { code: -32601, .. }) => {
                Ok(NativeAccountQuotaRead::UnsupportedServer)
            }
            Err(error) => Err(WorkerError::runtime(error)),
        }
    }

    async fn read_thread(&self, thread_id: &str) -> Result<NativeThread, WorkerError> {
        let response = self
            .client
            .request(
                "thread/read",
                json!({
                    "threadId": thread_id,
                    "includeTurns": false,
                }),
            )
            .await
            .map_err(WorkerError::runtime)?;
        decode_thread_read_response(response)
    }

    async fn read_thread_cost(
        &self,
        thread_id: &str,
    ) -> Result<Option<NativeThreadCostEstimate>, WorkerError> {
        let response = self
            .client
            .request("account/usage/read", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        decode_thread_cost_response(response, thread_id)
    }

    async fn find_materialized_thread(
        &self,
        thread_id: &str,
        _cwd: &Path,
    ) -> Result<Option<NativeThread>, WorkerError> {
        let response = match self
            .client
            .request(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": false}),
            )
            .await
        {
            Ok(response) => response,
            // Native Codex can create the rollout before writing its metadata.
            // Only fresh-candidate adoption may treat that exact condition as
            // pending; retirement must still fail closed on unreadable history.
            Err(error) if is_empty_rollout_read(&error, thread_id) => return Ok(None),
            Err(error) => return Err(WorkerError::runtime(error)),
        };
        let response = serde_json::from_value::<ThreadReadResponse>(response)
            .map_err(|error| WorkerError::InvalidThreadRead(error.to_string()))?;
        let Some(rollout_path) = response
            .thread
            .path
            .as_ref()
            .filter(|path| !path.as_os_str().is_empty())
        else {
            return Ok(None);
        };
        match tokio::fs::metadata(rollout_path).await {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(WorkerError::runtime(error)),
        }
        decode_thread_wire(response.thread).map(Some)
    }

    async fn set_thread_name(&self, thread_id: &str, name: &str) -> Result<(), WorkerError> {
        self.set_thread_name_request(thread_id, name).await
    }

    async fn locate_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<LocatedNativeThread>, WorkerError> {
        let response = match self
            .client
            .request(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": false}),
            )
            .await
        {
            Ok(response) => response,
            Err(error) if is_missing_thread_read(&error, thread_id) => return Ok(None),
            Err(error) => return Err(WorkerError::runtime(error)),
        };
        decode_located_thread_response(response).map(Some)
    }

    async fn list_thread_descendants(&self, thread_id: &str) -> Result<Vec<String>, WorkerError> {
        let mut descendants = Vec::new();
        for archived in [false, true] {
            let mut cursor: Option<String> = None;
            let mut seen_cursors = HashSet::new();
            let mut exhausted = false;
            for _ in 0..MAX_THREAD_PAGES {
                let mut params = json!({
                    "limit": THREAD_PAGE_LIMIT,
                    "archived": archived,
                    "ancestorThreadId": thread_id,
                });
                if let Some(cursor) = cursor.as_deref() {
                    params["cursor"] = Value::String(cursor.to_owned());
                }
                let response = self
                    .client
                    .request("thread/list", params)
                    .await
                    .map_err(WorkerError::runtime)?;
                let page = serde_json::from_value::<ThreadPage>(response)
                    .map_err(|error| WorkerError::InvalidThreadRead(error.to_string()))?;
                descendants.extend(page.data.into_iter().map(|thread| thread.id));
                let Some(next_cursor) = page.next_cursor else {
                    exhausted = true;
                    break;
                };
                if !seen_cursors.insert(next_cursor.clone()) {
                    return Err(WorkerError::InvalidThreadRead(
                        "thread/list repeated a pagination cursor".to_owned(),
                    ));
                }
                cursor = Some(next_cursor);
            }
            if !exhausted {
                return Err(WorkerError::InvalidThreadRead(format!(
                    "thread/list exceeded {MAX_THREAD_PAGES} pages"
                )));
            }
        }
        descendants.sort_unstable();
        descendants.dedup();
        Ok(descendants)
    }

    async fn background_terminal_count(&self, thread_id: &str) -> Result<usize, WorkerError> {
        let mut count = 0;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..MAX_THREAD_PAGES {
            let mut params = json!({
                "threadId": thread_id,
                "limit": THREAD_PAGE_LIMIT,
            });
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = Value::String(cursor.to_owned());
            }
            let response = self
                .client
                .request("thread/backgroundTerminals/list", params)
                .await
                .map_err(WorkerError::runtime)?;
            let page = serde_json::from_value::<CollectionPage>(response)
                .map_err(|error| WorkerError::InvalidThreadRead(error.to_string()))?;
            count += page.data.len();
            let Some(next_cursor) = page.next_cursor else {
                return Ok(count);
            };
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(WorkerError::InvalidThreadRead(
                    "background-terminal list repeated a pagination cursor".to_owned(),
                ));
            }
            cursor = Some(next_cursor);
        }
        Err(WorkerError::InvalidThreadRead(format!(
            "background-terminal list exceeded {MAX_THREAD_PAGES} pages"
        )))
    }

    async fn unsubscribe_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.client
            .request("thread/unsubscribe", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        Ok(())
    }

    async fn archive_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.client
            .request("thread/archive", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        Ok(())
    }

    async fn unarchive_thread(&self, thread_id: &str) -> Result<NativeThread, WorkerError> {
        let response = self
            .client
            .request("thread/unarchive", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        decode_thread_read_response(response)
    }

    async fn delete_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.client
            .request("thread/delete", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        Ok(())
    }

    async fn prepare_workspace_execution(
        &self,
        workspace_id: &str,
        cwd: &Path,
    ) -> Result<Option<WorkerExecutionEnvironment>, WorkerError> {
        self.workspace_environment(workspace_id, cwd).await
    }

    fn observe_workspace_executor(
        &self,
        workspace_id: &str,
        route: &WorkspaceRoute,
    ) -> Option<WorkspaceExecutorStatus> {
        Some(match route {
            WorkspaceRoute::Home => self
                .workspace_executors
                .as_ref()
                .map_or(WorkspaceExecutorStatus::Shared, |executors| {
                    executors.observe_executor(workspace_id)
                }),
            WorkspaceRoute::Worker(route) => self
                .remote
                .as_ref()
                .map_or(WorkspaceExecutorStatus::Unknown, |remote| {
                    remote.observe_executor(workspace_id, route)
                }),
        })
    }

    fn remote_placement_enabled(&self) -> bool {
        self.explicit_environments()
    }

    fn home_execution_binding(&self) -> Option<String> {
        if !self.explicit_environments() {
            return None;
        }
        self.workspace_executors.as_ref()?.home_binding()
    }

    async fn stop_held_home_scope(
        &self,
        workspace: &str,
        scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        use crate::domain::transfer_stop::ScopeObservation;
        match &self.workspace_executors {
            Some(executors) if !self.has_remote(workspace)? => executors
                .stop_held_home_scope(workspace, scope)
                .await
                .map_err(WorkerError::runtime),
            _ => Ok(ScopeObservation::Unconfirmed),
        }
    }

    async fn remote_environment_ready(
        &self,
        workspace_id: &str,
        environment_id: &str,
    ) -> Result<bool, WorkerError> {
        match &self.remote {
            Some(remote) => remote
                .ready(workspace_id, environment_id)
                .await
                .map_err(remote_error),
            None => Ok(false),
        }
    }

    async fn stop_workspace_execution(&self, workspace_id: &str) -> Result<(), WorkerError> {
        if let Some(remote) = &self.remote
            && remote.stop(workspace_id).await.map_err(remote_error)?
        {
            return Ok(());
        }
        let Some(executors) = self.workspace_executors.as_ref() else {
            return Ok(());
        };
        executors
            .stop(workspace_id)
            .await
            .map_err(WorkerError::runtime)
    }

    async fn diagnose_worker_checkout(
        &self,
        placement: &Placement,
        checkout: Option<ExpectedWorkerCheckout<'_>>,
    ) -> WorkerCheckoutProbe {
        match &self.remote {
            Some(remote) => remote.diagnose_checkout(placement, checkout).await,
            None => WorkerCheckoutProbe::Unconfirmed,
        }
    }

    async fn stop_lost_workspace_execution(
        &self,
        workspace_id: &str,
        attempt: crate::domain::remote_worker::Attempt,
        thread_id: Option<&str>,
    ) -> Result<bool, WorkerError> {
        let remote = self.remote.as_ref().ok_or(WorkerError::RuntimeStopBlocked(
            "experimental remote placement must be enabled",
        ))?;
        let environment = remote.stop_lost(workspace_id, attempt).await?;
        let Some(thread_id) = thread_id else {
            return Ok(true);
        };
        match self
            .clear_stopped_remote_terminals(thread_id, &environment)
            .await
        {
            Ok(()) => Ok(true),
            Err(error) => {
                tracing::warn!(workspace_id, %error, "worker stopped but stale terminal cleanup is unconfirmed");
                Ok(false)
            }
        }
    }

    async fn capture_home_scope(
        &self,
        workspace: &str,
        cwd: &Path,
    ) -> Result<crate::domain::transfer_stop::ScopeIdentity, WorkerError> {
        if self.has_remote(workspace)? {
            return Err(WorkerError::RuntimeStopBlocked(
                "a home scope cannot address a separate worker",
            ));
        }
        self.workspace_executors
            .as_ref()
            .ok_or(WorkerError::RuntimeStopBlocked(
                "local contained executor mode is required",
            ))?
            .capture_transfer_stop(workspace, cwd)
            .await
            .map_err(WorkerError::runtime)
    }

    async fn stop_owned_transfer_scope(
        &self,
        workspace: &str,
        scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<(), WorkerError> {
        if self.has_remote(workspace)? {
            return Err(WorkerError::RuntimeStopBlocked(
                "a local transfer stop cannot address a remote worker",
            ));
        }
        self.workspace_executors
            .as_ref()
            .ok_or(WorkerError::RuntimeStopBlocked(
                "local contained executor mode is required",
            ))?
            .stop_owned_transfer_scope(workspace, scope)
            .await
            .map_err(WorkerError::runtime)
    }

    async fn observe_local_transfer_stop(
        &self,
        workspace: &str,
        scope: &crate::domain::transfer_stop::ScopeIdentity,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        use crate::domain::transfer_stop::ScopeObservation;
        match &self.workspace_executors {
            Some(executors) if !self.has_remote(workspace)? => executors
                .observe_transfer_stop(workspace, scope)
                .await
                .map_err(WorkerError::runtime),
            _ => Ok(ScopeObservation::Unconfirmed),
        }
    }

    async fn stop_remote_transfer_execution(
        &self,
        workspace: &str,
        boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<(), WorkerError> {
        self.remote
            .as_ref()
            .ok_or(WorkerError::RuntimeStopBlocked(
                "remote execution is not enabled",
            ))?
            .stop_for_transfer(workspace, boundary)
            .await
            .map_err(remote_error)
    }

    async fn observe_remote_transfer_stop(
        &self,
        workspace: &str,
        boundary: &crate::domain::transfer_stop::WorkerStopBoundary,
    ) -> Result<crate::domain::transfer_stop::ScopeObservation, WorkerError> {
        self.remote
            .as_ref()
            .ok_or(WorkerError::RuntimeStopBlocked(
                "remote execution is not enabled",
            ))?
            .observe_transfer_stop(workspace, boundary)
            .await
            .map_err(remote_error)
    }

    async fn transfer_history_size(
        &self,
        thread: &str,
        cwd: &Path,
        codex_home: &Path,
    ) -> Result<u64, WorkerError> {
        self.inspect_transfer_history_size(thread, cwd, codex_home)
            .await
    }

    async fn transfer_history(
        &self,
        thread: &str,
        cwd: &Path,
        codex_home: &Path,
        require_unloaded: bool,
    ) -> Result<Option<crate::domain::workspace_transfer::TransferHistory>, WorkerError> {
        self.read_transfer_history(thread, cwd, codex_home, require_unloaded)
            .await
    }

    fn transfer_version(&self) -> Option<crate::domain::workspace_transfer::MoveCodexVersion> {
        crate::domain::workspace_transfer::MoveCodexVersion::from_server(
            self.client.server_version(),
        )
    }

    async fn transfer_probe_version(
        &self,
    ) -> Result<crate::domain::workspace_transfer::MoveCodexVersion, WorkerError> {
        self.checked_native_transfer_probe_version().await
    }

    async fn probe_transfer_history(
        &self,
        stage: &Path,
        cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
    ) -> Result<(), WorkerError> {
        self.probe_native_transfer_history(stage, cwd, conversation)
            .await
    }

    async fn check_handoff_history(
        &self,
        home: &Path,
        cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        rollout: &[u8],
        allow_adoption: bool,
    ) -> Result<(), WorkerError> {
        self.check_native_handoff(home, cwd, conversation, rollout, allow_adoption)
            .await
    }

    async fn adopt_handoff_history(
        &self,
        home: &Path,
        cwd: &Path,
        conversation: &crate::domain::workspace_transfer::ArchivedConversation,
        rollout: &[u8],
    ) -> Result<(), WorkerError> {
        self.adopt_native_handoff(home, cwd, conversation, rollout)
            .await
    }

    async fn workspace_resources(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRuntimeResources>, WorkerError> {
        if self.has_remote(workspace_id)? {
            return Ok(None);
        }
        let Some(executors) = self.workspace_executors.as_ref() else {
            return Ok(None);
        };
        executors
            .resources(workspace_id)
            .await
            .map(Some)
            .map_err(WorkerError::runtime)
    }

    async fn observe_remote_resources(
        &self,
        targets: &[(String, Route)],
    ) -> std::collections::HashMap<String, WorkspaceRuntimeResources> {
        match &self.remote {
            Some(runtime) => runtime.observe_resources(targets).await,
            None => Default::default(),
        }
    }

    fn workspace_resource_capabilities(&self) -> WorkspaceResourceCapabilities {
        self.workspace_executors.as_ref().map_or_else(
            WorkspaceResourceCapabilities::unavailable,
            WorkspaceExecutors::resource_capabilities,
        )
    }

    async fn workspace_resource_policy_status(
        &self,
        workspace_id: &str,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        if let Some(remote) = &self.remote
            && remote.placed(workspace_id).map_err(remote_error)?
        {
            return remote
                .resource_policy_status(workspace_id)
                .await
                .map_err(remote_error);
        }
        let Some(executors) = self.workspace_executors.as_ref() else {
            return Ok(WorkspaceResourceControllerStatus {
                capabilities: WorkspaceResourceCapabilities::unavailable(),
                runtime_state: WorkspaceRuntimeState::Inactive,
                applied_policy: None,
            });
        };
        executors
            .resource_policy_status(workspace_id)
            .await
            .map_err(WorkerError::runtime)
    }

    async fn configure_workspace_resource_policy(
        &self,
        workspace_id: &str,
        snapshot: WorkspaceResourcePolicySnapshot,
    ) -> Result<WorkspaceResourceControllerStatus, WorkerError> {
        if self.has_remote(workspace_id)? {
            let fields =
                WorkspaceResourceCapabilities::unavailable().unsupported_fields(&snapshot.policy);
            if !fields.is_empty() {
                return Err(WorkerError::ResourcePolicyUnsupported { fields });
            }
            return self.workspace_resource_policy_status(workspace_id).await;
        }
        let Some(executors) = self.workspace_executors.as_ref() else {
            let unsupported =
                WorkspaceResourceCapabilities::unavailable().unsupported_fields(&snapshot.policy);
            if unsupported.is_empty() {
                return self.workspace_resource_policy_status(workspace_id).await;
            }
            return Err(WorkerError::ResourcePolicyUnsupported {
                fields: unsupported,
            });
        };
        executors
            .configure_resource_policy(workspace_id, snapshot)
            .await
            .map_err(WorkerError::runtime)
    }

    async fn start_thread(
        &self,
        workspace_id: &str,
        name: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        let exact_placement =
            self.has_remote(workspace_id)? || self.home_execution_binding().is_some();
        let config = if exact_placement {
            remote::constrain_native_config(config)?
        } else {
            config
        };
        let environment = self.workspace_environment(workspace_id, cwd).await?;
        let expected = if exact_placement {
            Some(environment.as_ref().ok_or(WorkerError::InvalidResponse(
                "workspace execution environment",
            ))?)
        } else {
            None
        };
        let params = with_environment(
            with_model(
                json!({
                    "cwd": cwd,
                    "config": config,
                    "ephemeral": false,
                }),
                model,
            ),
            environment.as_ref(),
        );
        let response = self
            .client
            .request("thread/start", params)
            .await
            .map_err(WorkerError::runtime)?;
        if let Some(expected) = expected {
            remote::verify_selection(&response, expected)?;
        }
        let started = decode_thread_response(response, cwd)?;
        self.set_thread_name_request(&started.id, name).await?;
        Ok(started)
    }

    async fn fork_thread(
        &self,
        target: ForkThreadTarget<'_>,
        source_thread_id: &str,
        last_turn_id: Option<&str>,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        // A fork can initialize native MCP on the Home, but does not execute
        // a turn or select a workspace executor. Select it on activation.
        let placed = self.has_remote(target.workspace_id)?;
        let config = if placed {
            remote::constrain_native_config(config)?
        } else {
            config
        };
        let (mut params, approval_policy) = with_profile_approval(with_model(
            json!({
                "threadId": source_thread_id,
                "cwd": target.cwd,
                "config": config,
                "ephemeral": false,
                "excludeTurns": true,
                "deferGoalContinuation": true,
            }),
            model,
        ));
        if let Some(last_turn_id) = last_turn_id {
            params["lastTurnId"] = json!(last_turn_id);
        }
        let response = self
            .client
            .request("thread/fork", params)
            .await
            .map_err(|error| context::fork_error(error, last_turn_id.is_some()))?;
        let started = decode_thread_response(response, target.cwd)?;
        if started.id == source_thread_id {
            return Err(WorkerError::InvalidThreadRead(
                "Codex returned the source thread instead of a fork".into(),
            ));
        }
        if placed {
            remote::verify_passive_fork(&started, source_thread_id)?;
        }
        self.require_profile_approval(&started, approval_policy.as_ref())
            .await?;
        // The persistent fork already exists. A cosmetic naming failure must
        // not turn its acknowledged ID into an unconfirmed capture.
        if self
            .set_thread_name_request(&started.id, target.name)
            .await
            .is_err()
        {
            tracing::warn!(thread_id = %started.id, "captured thread display name could not be set");
        }
        Ok(started)
    }

    async fn compact_thread(&self, thread_id: &str) -> Result<(), WorkerError> {
        self.client
            .request("thread/compact/start", json!({"threadId": thread_id}))
            .await
            .map_err(WorkerError::runtime)?;
        Ok(())
    }

    async fn resume_thread(
        &self,
        workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        config: Value,
        model: Option<&str>,
    ) -> Result<StartedThread, WorkerError> {
        let exact_placement =
            self.has_remote(workspace_id)? || self.home_execution_binding().is_some();
        let config = if exact_placement {
            remote::constrain_native_config(config)?
        } else {
            config
        };
        if exact_placement {
            self.check_placement_resume_target(thread_id, cwd).await?;
        }
        let environment = self.workspace_environment(workspace_id, cwd).await?;
        if exact_placement && environment.is_none() {
            return Err(WorkerError::InvalidResponse(
                "workspace execution environment",
            ));
        }
        let params = with_model(
            json!({
                "threadId": thread_id,
                "cwd": cwd,
                "config": config,
                "excludeTurns": true,
            }),
            model,
        );
        let (params, approval_policy) = if exact_placement {
            with_profile_approval(params)
        } else {
            (params, None)
        };
        let response = self
            .client
            .request("thread/resume", params)
            .await
            .map_err(WorkerError::runtime)?;
        let resumed = decode_thread_response(response, cwd)?;
        if resumed.id != thread_id {
            return Err(WorkerError::ThreadIdMismatch {
                expected: thread_id.to_owned(),
                actual: resumed.id,
            });
        }
        if exact_placement && resumed.status != CodexThreadStatus::Idle {
            return Err(remote::unexpected_resume_status());
        }
        self.require_profile_approval(&resumed, approval_policy.as_ref())
            .await?;
        if self.explicit_environments() {
            self.client
                .request(
                    "thread/settings/update",
                    with_environment(json!({"threadId": thread_id}), environment.as_ref()),
                )
                .await
                .map_err(WorkerError::runtime)?;
        }
        if exact_placement {
            let environment = environment.as_ref().ok_or(WorkerError::InvalidResponse(
                "workspace execution environment",
            ))?;
            self.verify_placement_selection(thread_id, environment)
                .await?;
        }
        Ok(resumed)
    }

    async fn start_turn(
        &self,
        workspace_id: &str,
        thread_id: &str,
        cwd: &Path,
        client_message_id: &str,
        message: &str,
        additional_context: Option<Value>,
    ) -> Result<StartedTurn, WorkerError> {
        let environment = self.workspace_environment(workspace_id, cwd).await?;
        let mut params = with_environment(
            json!({
                "threadId": thread_id,
                "cwd": cwd,
                "clientUserMessageId": client_message_id,
                "input": [{"type": "text", "text": message}],
            }),
            environment.as_ref(),
        );
        if let Some(additional_context) = additional_context {
            params["additionalContext"] = additional_context;
        }
        let response = self
            .client
            .request("turn/start", params)
            .await
            .map_err(classify_turn_start_error)?;
        let id = response
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .ok_or(WorkerError::InvalidResponse("turn.id"))?
            .to_owned();
        Ok(StartedTurn { id })
    }

    async fn respond_to_request(&self, id: Value, result: Value) -> Result<(), WorkerError> {
        self.client
            .respond(id, result)
            .await
            .map_err(WorkerError::runtime)
    }
}

fn classify_turn_start_error(error: CodexError) -> WorkerError {
    if error.is_model_provider_mismatch() {
        WorkerError::TurnRejected(Box::new(error))
    } else {
        WorkerError::runtime(error)
    }
}

fn with_model(mut params: Value, model: Option<&str>) -> Value {
    if let Some(model) = model {
        params["model"] = Value::String(model.to_owned());
    }
    params
}

fn with_profile_approval(mut params: Value) -> (Value, Option<Value>) {
    let Some(policy) = params.pointer("/config/approval_policy") else {
        return (params, None);
    };
    // Native fork inheritance checks the typed parameter, not the config
    // overlay. Normalize the native config alias and optional defaults to
    // their wire form so the effective reply can be compared exactly.
    let mut policy = if policy.as_str() == Some("on-failure") {
        json!("on-request")
    } else {
        policy.clone()
    };
    if let Some(fields) = policy.get_mut("granular").and_then(Value::as_object_mut) {
        for field in ["skill_approval", "request_permissions"] {
            fields.entry(field).or_insert(Value::Bool(false));
        }
    }
    params["approvalPolicy"] = policy.clone();
    (params, Some(policy))
}

fn remote_error(error: anyhow::Error) -> WorkerError {
    super::workers::runtime::public_error(error)
}

fn with_environment(mut params: Value, environment: Option<&WorkerExecutionEnvironment>) -> Value {
    if let Some(environment) = environment {
        params["environments"] = json!([{
            "environmentId": environment.environment_id,
            "cwd": environment.cwd,
            "runtimeWorkspaceRoots": environment.runtime_workspace_roots,
        }]);
    }
    params
}

impl CodexWorker {
    fn explicit_environments(&self) -> bool {
        self.remote.as_ref().is_some_and(RemoteExecutors::enabled)
    }

    async fn require_profile_approval(
        &self,
        thread: &StartedThread,
        expected: Option<&Value>,
    ) -> Result<(), WorkerError> {
        if expected.is_none_or(|policy| thread.response.get("approvalPolicy") == Some(policy)) {
            return Ok(());
        }
        // Release only this connection's listener on the verified thread.
        // Do not bind a mismatched child or retain an unconfirmed resume.
        if self.unsubscribe_thread(&thread.id).await.is_err() {
            tracing::warn!(thread_id = %thread.id, "could not release thread with unconfirmed approval policy");
        }
        Err(WorkerError::ApprovalPolicyUnconfirmed)
    }

    async fn set_thread_name_request(
        &self,
        thread_id: &str,
        name: &str,
    ) -> Result<(), WorkerError> {
        self.client
            .request(
                "thread/name/set",
                json!({
                    "threadId": thread_id,
                    "name": name,
                }),
            )
            .await
            .map_err(WorkerError::runtime)?;
        Ok(())
    }
}

fn decode_thread_response(
    response: Value,
    expected_cwd: &Path,
) -> Result<StartedThread, WorkerError> {
    let id = response
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or(WorkerError::InvalidResponse("thread.id"))?
        .to_owned();
    let status = response
        .pointer("/thread/status")
        .cloned()
        .ok_or(WorkerError::InvalidResponse("thread.status"))
        .and_then(|status| {
            serde_json::from_value::<CodexThreadStatus>(status)
                .map(CodexThreadStatus::canonicalized)
                .map_err(|error| WorkerError::InvalidThreadStatus(error.to_string()))
        })?;
    let cwd = response
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or(WorkerError::InvalidResponse("cwd"))
        .map(PathBuf::from)?;
    if cwd != expected_cwd {
        return Err(WorkerError::CwdMismatch {
            expected: expected_cwd.to_owned(),
            actual: cwd,
        });
    }
    Ok(StartedThread {
        id,
        status,
        cwd,
        response,
    })
}

fn decode_thread_read_response(response: Value) -> Result<NativeThread, WorkerError> {
    let response = serde_json::from_value::<ThreadReadResponse>(response)
        .map_err(|error| WorkerError::InvalidThreadRead(error.to_string()))?;
    decode_thread_wire(response.thread)
}

fn decode_thread_cost_response(
    response: Value,
    expected_thread_id: &str,
) -> Result<Option<NativeThreadCostEstimate>, WorkerError> {
    let response = serde_json::from_value::<AccountUsageResponse>(response)
        .map_err(|error| WorkerError::InvalidThreadUsage(error.to_string()))?;
    let Some(usage) = response.thread_usage else {
        return Ok(None);
    };
    if usage.thread_id != expected_thread_id {
        return Err(WorkerError::ThreadIdMismatch {
            expected: expected_thread_id.to_owned(),
            actual: usage.thread_id,
        });
    }
    Ok(Some(NativeThreadCostEstimate {
        thread_id: expected_thread_id.to_owned(),
        estimated_usage_credits_micros: usage.estimated_usage_credits_micros,
        estimated_usage_usd_micros: usage.estimated_usage_usd_micros,
        native_usage_usd_micros: usage.native_usage_usd_micros,
        groups: usage
            .groups
            .into_iter()
            .map(|group| NativeThreadCostGroup {
                model: group.model,
                reasoning_effort: group.reasoning_effort,
                speed: group.speed,
                estimated_usage_credits_micros: group.estimated_usage_credits_micros,
                net_new_input_tokens: group.net_new_input_tokens,
                cached_input_tokens: group.cached_input_tokens,
                input_tokens: group.input_tokens,
                output_tokens: group.output_tokens,
                total_tokens: group.total_tokens,
            })
            .collect(),
    }))
}

fn decode_account_quota_response(response: Value) -> Result<NativeAccountQuotaRead, WorkerError> {
    let response = serde_json::from_value::<AccountRateLimitsResponseWire>(response)
        .map_err(|error| WorkerError::InvalidAccountQuota(error.to_string()))?;
    let mut snapshots = response
        .rate_limits_by_limit_id
        .filter(|snapshots| !snapshots.is_empty())
        .map(|snapshots| snapshots.into_iter().collect::<Vec<_>>())
        .unwrap_or_else(|| {
            let limit_id = response
                .rate_limits
                .limit_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "codex".to_owned());
            vec![(limit_id, response.rate_limits)]
        });
    snapshots.sort_by(|(left, _), (right, _)| {
        (left != "codex")
            .cmp(&(right != "codex"))
            .then_with(|| left.cmp(right))
    });
    let buckets = snapshots
        .into_iter()
        .map(|(map_limit_id, snapshot)| NativeAccountQuotaBucket {
            limit_id: snapshot
                .limit_id
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(map_limit_id),
            limit_name: snapshot.limit_name,
            normal_model_slug: snapshot.normal_model_slug,
            primary: snapshot.primary.map(native_account_quota_window),
            secondary: snapshot.secondary.map(native_account_quota_window),
            rate_limit_reached_type: snapshot.rate_limit_reached_type,
        })
        .collect::<Vec<_>>();
    if response.ordinary_usage_allowed.is_none()
        && buckets
            .iter()
            .all(|bucket| bucket.primary.is_none() && bucket.secondary.is_none())
    {
        return Ok(NativeAccountQuotaRead::NotReported);
    }
    Ok(NativeAccountQuotaRead::Available(NativeAccountQuota {
        ordinary_usage_allowed: response.ordinary_usage_allowed,
        buckets,
    }))
}

fn native_account_quota_window(window: RateLimitWindowWire) -> NativeAccountQuotaWindow {
    NativeAccountQuotaWindow {
        used_percent: window.used_percent,
        window_duration_mins: window.window_duration_mins,
        resets_at: window.resets_at,
    }
}

fn is_legacy_account_quota_params_error(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::Rpc {
            code: -32600 | -32602,
            ..
        }
    )
}

fn is_account_quota_auth_error(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::Rpc { message, .. }
            if message
                .to_ascii_lowercase()
                .contains("authentication required to read rate limits")
    )
}

fn decode_located_thread_response(response: Value) -> Result<LocatedNativeThread, WorkerError> {
    let response = serde_json::from_value::<ThreadReadResponse>(response)
        .map_err(|error| WorkerError::InvalidThreadRead(error.to_string()))?;
    let archived = response
        .thread
        .path
        .as_deref()
        .map(rollout_path_is_archived)
        .ok_or_else(|| {
            WorkerError::InvalidThreadRead(
                "thread/read did not expose a rollout path for archive-state verification"
                    .to_owned(),
            )
        })?;
    Ok(LocatedNativeThread {
        thread: decode_thread_wire(response.thread)?,
        archived,
    })
}

fn rollout_path_is_archived(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "archived_sessions")
}

fn is_missing_thread_read(error: &CodexError, thread_id: &str) -> bool {
    matches!(
        error,
        CodexError::Rpc { message, .. }
            if message == &format!("thread not loaded: {thread_id}")
    )
}

fn is_empty_rollout_read(error: &CodexError, thread_id: &str) -> bool {
    let CodexError::Rpc {
        code: -32603,
        message,
        data: None,
    } = error
    else {
        return false;
    };
    let Some((metadata_path, empty_path)) = message
        .strip_prefix(
            "failed to read thread: thread-store internal error: failed to read session metadata ",
        )
        .and_then(|message| message.rsplit_once(": rollout at "))
        .and_then(|(metadata, rollout)| {
            rollout
                .strip_suffix(" is empty")
                .map(|path| (metadata, path))
        })
    else {
        return false;
    };
    let path = Path::new(metadata_path);
    metadata_path == empty_path
        && path.is_absolute()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("rollout-") && name.ends_with(&format!("-{thread_id}.jsonl"))
            })
}

fn decode_thread_wire(thread: ThreadReadWire) -> Result<NativeThread, WorkerError> {
    Ok(NativeThread {
        id: thread.id,
        recency_at_ms: thread
            .recency_at
            .as_i64()
            .filter(|seconds| *seconds >= 0)
            .and_then(|seconds| seconds.checked_mul(1_000))
            .filter(|millis| chrono::DateTime::from_timestamp_millis(*millis).is_some()),
        cwd: thread.cwd,
        name: thread.name,
        status: thread.status.canonicalized(),
        model: thread.model,
        reasoning_effort: thread.reasoning_effort,
        forked_from_id: thread.forked_from_id,
    })
}

#[cfg(test)]
mod tests {
    mod materialization;
    mod recency;

    use std::path::PathBuf;

    use serde_json::json;

    use super::{
        classify_turn_start_error, decode_account_quota_response, decode_located_thread_response,
        decode_thread_cost_response, decode_thread_read_response, with_environment,
    };
    use crate::codex::CodexError;
    use crate::coordinator::{NativeAccountQuotaRead, WorkerError, WorkerExecutionEnvironment};
    use crate::domain::CodexThreadStatus;

    #[test]
    fn only_a_structured_provider_rejection_proves_that_no_turn_started() {
        for (code, data, rejected) in [
            (-32600, Some(json!({"type": "modelProviderMismatch"})), true),
            (
                -32603,
                Some(json!({"type": "modelProviderMismatch"})),
                false,
            ),
            (-32600, None, false),
            (-32600, Some(json!({"type": "anotherError"})), false),
            (-32600, Some(json!({"type": 42})), false),
            (-32600, Some(json!({"reason": "serverShuttingDown"})), false),
        ] {
            let error = classify_turn_start_error(CodexError::Rpc {
                code,
                data,
                message: "modelProviderMismatch text alone is not proof".to_owned(),
            });
            assert_eq!(matches!(error, WorkerError::TurnRejected(_)), rejected);
        }
        assert!(matches!(
            classify_turn_start_error(CodexError::Closed {
                reason: "lost response".to_owned(),
                stderr: String::new(),
            }),
            WorkerError::Runtime(_)
        ));
    }

    #[test]
    fn selects_one_workspace_environment_without_replacing_other_params() {
        let environment = WorkerExecutionEnvironment {
            environment_id: "coco-runtime".to_owned(),
            cwd: PathBuf::from("/worktree"),
            runtime_workspace_roots: vec![PathBuf::from("/worktree")],
        };
        let params = with_environment(
            json!({"threadId": "thread-1", "input": []}),
            Some(&environment),
        );

        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(
            params["environments"],
            json!([{
                "environmentId": "coco-runtime",
                "cwd": "/worktree",
                "runtimeWorkspaceRoots": ["/worktree"]
            }])
        );
    }

    #[test]
    fn decodes_only_the_stable_thread_metadata_projection() {
        let response = json!({
            "thread": {
                "id": "thread-child",
                "cwd": "/worktrees/fix-login",
                "name": "fix/login",
                "status": {
                    "type": "active",
                    "activeFlags": ["waitingOnUserInput", "waitingOnApproval", "waitingOnApproval"]
                },
                "model": "gpt-5.6-sol",
                "reasoningEffort": "max",
                "forkedFromId": "thread-parent",
                "turns": [
                    {
                        "id": "turn-1",
                        "status": "completed",
                        "items": [
                            {"id": "user-1", "type": "userMessage", "content": []},
                            {"id": "agent-1", "type": "agentMessage", "text": "first"},
                            {"id": "agent-2", "type": "agentMessage", "text": "last"}
                        ]
                    },
                    {
                        "id": "turn-2",
                        "status": "futureStatus",
                        "items": []
                    }
                ]
            }
        });

        let thread = decode_thread_read_response(response).unwrap();
        assert_eq!(thread.id, "thread-child");
        assert_eq!(thread.cwd, PathBuf::from("/worktrees/fix-login"));
        assert_eq!(thread.name.as_deref(), Some("fix/login"));
        assert_eq!(thread.forked_from_id.as_deref(), Some("thread-parent"));
        assert_eq!(thread.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(
            thread.status,
            CodexThreadStatus::Active {
                active_flags: vec![
                    "waitingOnApproval".to_owned(),
                    "waitingOnUserInput".to_owned(),
                ]
            }
        );
    }

    #[test]
    fn accepts_a_metadata_response_with_empty_native_history() {
        let response = json!({
            "thread": {
                "id": "thread-1",
                "cwd": "/worktree",
                "status": {"type": "idle"},
                "turns": []
            }
        });
        let thread = decode_thread_read_response(response).unwrap();
        assert_eq!(thread.status, CodexThreadStatus::Idle);
        assert_eq!(thread.model, None);
        assert_eq!(thread.reasoning_effort, None);
    }

    #[test]
    fn rejects_a_response_without_required_native_thread_fields() {
        let error = decode_thread_read_response(json!({
            "thread": {"id": "thread-1", "turns": []}
        }))
        .unwrap_err();
        assert!(error.to_string().contains("invalid thread read response"));
    }

    #[test]
    fn locates_active_and_archived_threads_from_the_exact_read_path() {
        for (path, archived) in [
            ("/codex/sessions/2026/09/rollout.jsonl", false),
            (
                "/codex/archived_sessions/rollout-2026-09-thread.jsonl",
                true,
            ),
        ] {
            let located = decode_located_thread_response(json!({
                "thread": {
                    "id": "thread-1",
                    "cwd": "/worktree",
                    "path": path,
                    "status": {"type": "notLoaded"}
                }
            }))
            .unwrap();
            assert_eq!(located.thread.id, "thread-1");
            assert_eq!(located.archived, archived);
        }
    }

    #[test]
    fn refuses_to_guess_archive_state_without_a_rollout_path() {
        let error = decode_located_thread_response(json!({
            "thread": {
                "id": "thread-1",
                "cwd": "/worktree",
                "path": null,
                "status": {"type": "notLoaded"}
            }
        }))
        .unwrap_err();
        assert!(error.to_string().contains("rollout path"));
    }

    #[test]
    fn decodes_optional_native_thread_cost_without_account_wide_fields() {
        let estimate = decode_thread_cost_response(
            json!({
                "summary": {"lifetimeTokens": 99},
                "dailyUsageBuckets": [],
                "threadUsage": {
                    "threadId": "thread-1",
                    "estimatedUsageCreditsMicros": 1_250_000,
                    "estimatedUsageUsdMicros": 420_000,
                    "groups": [{
                        "model": "gpt-test",
                        "reasoningEffort": "high",
                        "speed": "fast",
                        "estimatedUsageCreditsMicros": 1_250_000,
                        "netNewInputTokens": 100,
                        "cachedInputTokens": 50,
                        "inputTokens": 150,
                        "outputTokens": 25,
                        "totalTokens": 175
                    }]
                }
            }),
            "thread-1",
        )
        .unwrap()
        .unwrap();
        assert_eq!(estimate.estimated_usage_credits_micros, 1_250_000);
        assert_eq!(estimate.estimated_usage_usd_micros, Some(420_000));
        assert_eq!(estimate.native_usage_usd_micros, None);
        assert_eq!(estimate.groups[0].total_tokens, Some(175));

        assert_eq!(
            decode_thread_cost_response(json!({"summary": {}, "threadUsage": null}), "thread-1")
                .unwrap(),
            None
        );
    }

    #[test]
    fn rejects_a_cost_result_for_another_thread() {
        let error = decode_thread_cost_response(
            json!({
                "summary": {},
                "threadUsage": {
                    "threadId": "thread-other",
                    "estimatedUsageCreditsMicros": 0,
                    "groups": []
                }
            }),
            "thread-1",
        )
        .unwrap_err();
        assert!(error.to_string().contains("thread ID mismatch"));
    }

    #[test]
    fn preserves_reported_dollars_separately_from_estimates_and_unknown_values() {
        for (amount, expected) in [
            (json!(null), None),
            (json!(0), Some(0)),
            (json!(312_345), Some(312_345)),
            (json!(-312_345), Some(-312_345)),
            (json!(i64::MIN), Some(i64::MIN)),
            (json!(i64::MAX), Some(i64::MAX)),
        ] {
            let cost = decode_thread_cost_response(
                json!({"threadUsage": {
                    "threadId": "thread-1", "estimatedUsageCreditsMicros": 10,
                    "estimatedUsageUsdMicros": 20, "nativeUsageUsdMicros": amount,
                    "groups": []
                }}),
                "thread-1",
            )
            .unwrap()
            .unwrap();
            assert_eq!(cost.native_usage_usd_micros, expected);
            assert_eq!(cost.estimated_usage_usd_micros, Some(20));
            assert_eq!(cost.estimated_usage_credits_micros, 10);
        }
    }

    #[test]
    fn rejects_reported_dollars_outside_the_native_integer_contract() {
        for amount in [json!(u64::MAX), json!(1.5), json!("0.25")] {
            let result = decode_thread_cost_response(
                json!({"threadUsage": {
                    "threadId": "thread-1", "estimatedUsageCreditsMicros": 10,
                    "nativeUsageUsdMicros": amount, "groups": []
                }}),
                "thread-1",
            );
            assert!(matches!(
                result,
                Err(crate::coordinator::WorkerError::InvalidThreadUsage(_))
            ));
        }
    }

    #[test]
    fn decodes_all_account_quota_buckets_with_codex_first() {
        let quota = decode_account_quota_response(json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "limitId": "legacy",
                "primary": {"usedPercent": 99}
            },
            "rateLimitsByLimitId": {
                "other": {
                    "limitName": "gpt-other",
                    "primary": {
                        "usedPercent": 25,
                        "windowDurationMins": 1440,
                        "resetsAt": 12
                    }
                },
                "codex": {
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
                    },
                    "rateLimitReachedType": "weekly"
                }
            }
        }))
        .unwrap();
        let NativeAccountQuotaRead::Available(quota) = quota else {
            panic!("account quota was not available");
        };
        assert_eq!(quota.ordinary_usage_allowed, Some(true));
        assert_eq!(quota.buckets.len(), 2);
        assert_eq!(quota.buckets[0].limit_id, "codex");
        assert_eq!(quota.buckets[0].primary.as_ref().unwrap().used_percent, 16);
        assert_eq!(
            quota.buckets[0]
                .secondary
                .as_ref()
                .unwrap()
                .window_duration_mins,
            Some(10_080)
        );
        assert_eq!(quota.buckets[1].limit_id, "other");
    }

    #[test]
    fn falls_back_to_the_legacy_account_quota_bucket() {
        let quota = decode_account_quota_response(json!({
            "ordinaryUsageAllowed": null,
            "rateLimits": {
                "primary": {"usedPercent": 50, "windowDurationMins": 300}
            },
            "rateLimitsByLimitId": null
        }))
        .unwrap();
        let NativeAccountQuotaRead::Available(quota) = quota else {
            panic!("legacy account quota was not available");
        };
        assert_eq!(quota.buckets[0].limit_id, "codex");
        assert_eq!(quota.buckets[0].primary.as_ref().unwrap().used_percent, 50);
    }

    #[test]
    fn empty_account_quota_is_explicitly_not_reported() {
        assert_eq!(
            decode_account_quota_response(json!({
                "ordinaryUsageAllowed": null,
                "rateLimits": {}
            }))
            .unwrap(),
            NativeAccountQuotaRead::NotReported
        );
    }
}
