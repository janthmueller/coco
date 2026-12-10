use std::time::Duration;

use tracing::warn;

use super::{Coordinator, CoordinatorError};
use crate::domain::remote_worker::Stage;
use crate::domain::transfer_stop::{
    ScopeObservation, SourceStop, StopBoundary, TransferStopIntent, WorkerStopBoundary,
};
use crate::domain::{Workspace, WorkspaceAvailability, WorkspaceLifecycle};
use crate::protocol::{LocalTransferStopParams, LocalTransferStopResult};
use crate::store::StoreError;

impl Coordinator {
    /// Private local step for a hold owned by the transfer orchestrator.
    /// A caller cannot create a hold or supply the runtime identity/receipt.
    pub(crate) async fn stop_transfer_source(
        &self,
        params: LocalTransferStopParams,
    ) -> Result<LocalTransferStopResult, CoordinatorError> {
        let resolved = self.resolve_workspace(&params.scope, &params.workspace)?;
        let lock = self.repository_lock(&resolved.repository_id).await;
        let _guard = lock.lock().await;
        // Pin the immutable ID under the same lock as send/attach.
        let workspace = self.resolve_workspace(&params.scope, &resolved.id)?;
        match self.store.source_stop(params.transfer_id, &workspace.id)? {
            SourceStop::Pending(intent) | SourceStop::Confirmed(intent) => {
                self.observe_transfer_stop(&intent).await
            }
            SourceStop::Held => {
                self.dispatch_transfer_stop(params.transfer_id, &workspace)
                    .await
            }
        }
    }

    async fn dispatch_transfer_stop(
        &self,
        transfer: uuid::Uuid,
        workspace: &Workspace,
    ) -> Result<LocalTransferStopResult, CoordinatorError> {
        let (_, _, identity) = self
            .store
            .inspect_transfer_source(transfer, &workspace.id)?;
        self.require_move_version(identity.codex_version)?;
        if workspace.availability != WorkspaceAvailability::Open
            || workspace.lifecycle != WorkspaceLifecycle::Ready
        {
            return Err(CoordinatorError::InvalidWorkspaceState {
                expected: "ready and open",
                actual: workspace.phase,
            });
        }
        let (_, boundary) = self.check_source_runtime(workspace).await?;
        let intent = match boundary {
            StopBoundary::Home(scope) => {
                self.store
                    .begin_local_transfer_stop(transfer, &workspace.id, scope)?
            }
            StopBoundary::Worker(_) | StopBoundary::Unused(_) => {
                self.store
                    .begin_transfer_stop(transfer, &workspace.id, boundary)?
            }
        };
        let dispatched = match &intent.boundary {
            StopBoundary::Home(scope) => {
                self.worker
                    .stop_owned_transfer_scope(&workspace.id, scope)
                    .await
            }
            StopBoundary::Worker(worker) if worker.attempt.stage == Stage::Stopped => Ok(()),
            StopBoundary::Unused(_) => Ok(()),
            StopBoundary::Worker(worker) => {
                self.worker
                    .stop_remote_transfer_execution(&workspace.id, worker)
                    .await
            }
        };
        if let Err(error) = dispatched {
            // The command can have stopped it despite a missing reply. No
            // retry; only the following independent observation can confirm.
            warn!(%error, "transfer stop command did not confirm its outcome");
        }
        self.observe_transfer_stop(&intent).await
    }

    async fn observe_transfer_stop(
        &self,
        intent: &TransferStopIntent,
    ) -> Result<LocalTransferStopResult, CoordinatorError> {
        match self.observe_transfer_boundary(intent).await {
            Ok(ScopeObservation::Stopped) => {
                self.store.confirm_transfer_stop(intent)?;
                Ok(LocalTransferStopResult::Confirmed)
            }
            Ok(_) => Ok(LocalTransferStopResult::Pending),
            Err(error) => {
                warn!(%error, "transfer stop evidence unavailable");
                Ok(LocalTransferStopResult::Pending)
            }
        }
    }

    pub(super) async fn observe_transfer_boundary(
        &self,
        intent: &TransferStopIntent,
    ) -> Result<ScopeObservation, CoordinatorError> {
        match &intent.boundary {
            StopBoundary::Home(scope) => Ok(self
                .worker
                .observe_local_transfer_stop(&intent.workspace_id, scope)
                .await?),
            StopBoundary::Worker(worker) => Ok(self
                .worker
                .observe_remote_transfer_stop(&intent.workspace_id, worker)
                .await?),
            StopBoundary::Unused(expected) => Ok(
                if self
                    .store
                    .unused_transfer_boundary(&intent.workspace_id)?
                    .as_ref()
                    == Some(expected)
                {
                    ScopeObservation::Stopped
                } else {
                    ScopeObservation::Unconfirmed
                },
            ),
        }
    }

    pub(super) async fn capture_transfer_boundary(
        &self,
        workspace: &Workspace,
    ) -> Result<StopBoundary, CoordinatorError> {
        let cwd = workspace
            .worktree_path
            .as_deref()
            .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))?;
        let route = self.store.remote_route(&workspace.id)?;
        if let Some(route) = &route {
            let registered = self
                .store
                .repository_by_id(&workspace.repository_id)?
                .ok_or(StoreError::WorkspaceTransferConflict)?;
            if route.placement.worktree != cwd
                || route.placement.common_dir != registered.git_common_dir
                || self.store.existing_transfer_authority()? != Some(route.placement.coordinator)
            {
                return Err(StoreError::WorkspaceTransferConflict.into());
            }
        }
        if let Some(boundary) = self.store.unused_transfer_boundary(&workspace.id)? {
            return Ok(StopBoundary::Unused(boundary));
        }
        let Some(route) = route else {
            return Ok(self
                .worker
                .capture_home_scope(&workspace.id, cwd)
                .await?
                .into());
        };
        let bound = WorkerStopBoundary::dispatched(route).ok_or_else(|| {
            CoordinatorError::InvalidParams(
                "move could not prove that the assigned Worker executor never started".to_owned(),
            )
        })?;
        if !matches!(
            self.worker
                .observe_remote_transfer_stop(&workspace.id, &bound)
                .await?,
            ScopeObservation::Running | ScopeObservation::Stopped
        ) {
            return Err(CoordinatorError::InvalidParams(
                "the exact Worker executor cannot be verified for move".to_owned(),
            ));
        }
        Ok(StopBoundary::Worker(bound))
    }

    /// Startup calls this before serving requests. Recovery is read-only at
    /// the runtime boundary; a live/replaced scope never receives a stop.
    pub(crate) async fn recover_transfer_stops(&self) {
        let recovered = tokio::time::timeout(Duration::from_secs(5), async {
            for intent in self.store.pending_transfer_stops()? {
                self.observe_transfer_stop(&intent).await?;
            }
            Ok::<_, CoordinatorError>(())
        })
        .await;
        match recovered {
            Ok(Ok(())) => (),
            Ok(Err(error)) => warn!(%error, "could not recover transfer stops"),
            Err(_) => warn!("transfer stop recovery deferred; unresolved sources stay held"),
        }
    }
}
