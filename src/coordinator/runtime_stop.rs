//! Recover an abandoned executor without retiring its workspace.

use super::{Coordinator, CoordinatorError, WorkerError};
use crate::domain::remote_worker::Stage;
use crate::domain::transfer_stop::{ScopeObservation, SourceStop, StopBoundary};
use crate::domain::workspace_transfer::SourceTransferPhase;
use crate::domain::{CodexThreadStatus, Workspace, WorkspaceAvailability, WorkspaceLifecycle};
use crate::protocol::{
    HomeWorkspaceSelection, LifecycleParams, RepositoryScope, RuntimeStopParams, RuntimeStopResult,
    RuntimeStopState, RuntimeStopTarget,
};
use crate::store::WorkspaceTransferHold;

impl Coordinator {
    pub(crate) async fn stop_lost_runtime(
        &self,
        params: impl Into<LifecycleParams<RuntimeStopParams>>,
    ) -> Result<RuntimeStopResult, CoordinatorError> {
        let (params, selection) = params.into().split();
        let selection = selection.as_ref();
        let resolved = self.resolve_runtime_stop_target(&params, selection)?;
        let lock = self.repository_lock(&resolved.repository_id).await;
        let _guard = lock.lock().await;
        let workspace = self.resolve_runtime_stop_target(&params, selection)?;
        if workspace.id != resolved.id
            || workspace.repository_id != resolved.repository_id
            || workspace.availability == WorkspaceAvailability::Deleting
            || workspace.lifecycle != WorkspaceLifecycle::Ready
        {
            return Err(blocked(
                "runtime stop requires the same ready workspace outside deletion",
            ));
        }
        let Some(route) = self.store.remote_route(&workspace.id)? else {
            return self
                .stop_home_move_runtime(&workspace, params.expected)
                .await;
        };
        let attempt = route
            .attempt
            .ok_or_else(|| blocked("no remote attempt to stop"))?;
        let mut result = RuntimeStopResult {
            target: RuntimeStopTarget::Worker {
                workspace_id: workspace.id.clone(),
                generation: attempt.generation,
                ticket: attempt.ticket,
                stage: attempt.stage,
            },
            workspace_name: workspace.name.clone(),
            worker: Some(route.placement.name),
            state: RuntimeStopState::Preview,
        };
        let Some(expected) = params.expected else {
            return Ok(result);
        };
        let repeated_stop = matches!(
            &expected,
            RuntimeStopTarget::Worker { workspace_id, generation, ticket, stage }
                if workspace_id == &workspace.id
                    && *generation == attempt.generation
                    && *ticket == attempt.ticket
                    && stage.requires_stop()
                    && attempt.stage == Stage::Stopped
        );
        if expected != result.target && !repeated_stop {
            return Err(blocked(
                "the runtime changed; review the current generation",
            ));
        }
        if attempt.stage == Stage::Planned {
            // No possible Start was sent. Keep the same reservation identity
            // for a later send; do not claim a worker-confirmed stop.
            result.state = RuntimeStopState::NotDispatched;
            return Ok(result);
        }
        self.require_inactive_runtime_stop_target(&workspace)
            .await?;
        let cleared = self
            .worker
            .stop_lost_workspace_execution(
                &workspace.id,
                attempt,
                workspace.codex_thread_id.as_deref(),
            )
            .await?;
        result.state = if cleared {
            RuntimeStopState::Stopped
        } else {
            RuntimeStopState::StoppedCleanupPending
        };
        Ok(result)
    }

    /// Called under the repository lock. Only an existing source hold can
    /// authorize a second, explicitly reviewed stop of the same Home scope.
    async fn stop_home_move_runtime(
        &self,
        workspace: &Workspace,
        expected: Option<RuntimeStopTarget>,
    ) -> Result<RuntimeStopResult, CoordinatorError> {
        let Some(WorkspaceTransferHold::Unconfirmed(transfer_id)) =
            self.store.workspace_transfer_hold(&workspace.id)?
        else {
            return Err(blocked(
                "runtime stop requires a worker or a pending move on this home",
            ));
        };
        let (phase, _, _) = self
            .store
            .inspect_transfer_source(transfer_id, &workspace.id)?;
        if workspace.availability != WorkspaceAvailability::Open
            || !matches!(
                phase,
                SourceTransferPhase::StopPending | SourceTransferPhase::StopConfirmed
            )
        {
            return Err(blocked("the move is not waiting for a home executor stop"));
        }
        let (intent, pending) = match self.store.source_stop(transfer_id, &workspace.id)? {
            SourceStop::Pending(intent) => (intent, true),
            SourceStop::Confirmed(intent) => (intent, false),
            SourceStop::Held => return Err(blocked("the move has not requested a stop")),
        };
        let StopBoundary::Home(scope) = &intent.boundary else {
            return Err(blocked("the move has no recorded home executor to stop"));
        };
        let mut result = RuntimeStopResult {
            target: RuntimeStopTarget::HomeMove {
                workspace_id: workspace.id.clone(),
                transfer_id,
                stop_id: intent.stop_id,
            },
            workspace_name: workspace.name.clone(),
            worker: None,
            state: RuntimeStopState::Preview,
        };
        let Some(expected) = expected else {
            return Ok(result);
        };
        if expected != result.target {
            return Err(blocked(
                "the move or its stop changed; review the target again",
            ));
        }
        self.require_inactive_runtime_stop_target(workspace).await?;
        let observed = if pending {
            self.worker
                .stop_held_home_scope(&workspace.id, scope)
                .await?
        } else {
            self.observe_transfer_boundary(&intent).await?
        };
        if observed != ScopeObservation::Stopped {
            return Err(WorkerError::RuntimeStopBlocked(
                "the original home executor's stop is unconfirmed; the move remains pending",
            )
            .into());
        }
        self.store.confirm_transfer_stop(&intent)?;
        result.state = RuntimeStopState::Stopped;
        Ok(result)
    }

    fn resolve_runtime_stop_target(
        &self,
        params: &RuntimeStopParams,
        selection: Option<&HomeWorkspaceSelection>,
    ) -> Result<Workspace, CoordinatorError> {
        if let (RepositoryScope::AllRepositories, Some(selection)) = (&params.scope, selection) {
            // The Home pin already identifies one workspace and its stored
            // repository. A missing checkout must not block worker recovery.
            let workspace = self.resolve_lifecycle_selection(&params.workspace, selection)?;
            self.repository_by_id(&workspace.repository_id)?;
            return Ok(workspace);
        }
        self.resolve_lifecycle_target(&params.scope, &params.workspace, selection)
    }

    pub(super) async fn require_inactive_runtime_stop_target(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<super::NativeThread>, CoordinatorError> {
        self.reject_workspace_attachment(&workspace.id)?;
        if workspace.active_turn_id.is_some()
            || self.runtime_turn_for_workspace(workspace).is_some()
        {
            return Err(blocked("workspace has an active or uncertain turn"));
        }
        if !self.open_decisions_for_workspace(&workspace.id).is_empty() {
            return Err(blocked("workspace has a pending approval or user question"));
        }
        if workspace.codex_thread_id.is_some() {
            let native = self.read_bound_thread(workspace).await?;
            if !matches!(
                native.status,
                CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded
            ) {
                return Err(blocked("the bound Codex thread is not idle or unloaded"));
            }
            return Ok(Some(native));
        }
        Ok(None)
    }

    pub(super) async fn require_cleared_stopped_runtime(
        &self,
        workspace: &Workspace,
        native: &super::NativeThread,
    ) -> Result<(), CoordinatorError> {
        if native.status != CodexThreadStatus::NotLoaded
            && self
                .store
                .remote_route(&workspace.id)?
                .and_then(|route| route.attempt)
                .is_some_and(|attempt| attempt.stage == Stage::Stopped)
            && self.worker.background_terminal_count(&native.id).await? != 0
        {
            return Err(blocked(
                "the previous worker stopped, but Codex terminal state remains; retry runtime stop",
            ));
        }
        Ok(())
    }
}

fn blocked(message: &'static str) -> CoordinatorError {
    CoordinatorError::InvalidParams(message.to_owned())
}
