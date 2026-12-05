//! Change the execution route without moving any workspace data.

use std::time::Duration;

use sha2::{Digest, Sha256};

use super::{Coordinator, CoordinatorError, NativeThread, context::captured_compaction_pending};
use crate::domain::remote_worker::{
    Assignment, ExecutionPlacement, HomeExecution, Installation, Stage,
};
use crate::domain::{
    CodexThreadStatus, ContextMode, Workspace, WorkspaceAvailability, WorkspaceLifecycle,
};
use crate::protocol::{
    WorkerAssignParams, WorkerAssignResult, WorkerAssignTarget, WorkerAssignmentReview,
    WorkerDestination,
};

// The pinned native server's default unload delay is 60 seconds.
const UNLOAD_DEADLINE: Duration = Duration::from_secs(75);

mod home;

impl Coordinator {
    pub(crate) fn try_worker_removal_guard(&self) -> Option<tokio::sync::RwLockWriteGuard<'_, ()>> {
        self.worker_placements.try_write().ok()
    }

    pub(super) async fn hold_worker_placement(
        &self,
        needed: bool,
    ) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        if needed {
            Some(self.worker_placements.read().await)
        } else {
            None
        }
    }

    pub(crate) async fn assign_worker(
        &self,
        params: WorkerAssignParams,
    ) -> Result<WorkerAssignResult, CoordinatorError> {
        if !self.worker.remote_placement_enabled() {
            return Err(blocked(
                "worker assignment requires experimental remote execution",
            ));
        }
        let _placement = self
            .hold_worker_placement(
                params.reviewed.is_some()
                    && !matches!(&params.destination, WorkerDestination::Home),
            )
            .await;
        let resolved = self.resolve_worker_assignment(&params.target, None)?;
        let lock = self.repository_lock(&resolved.repository_id).await;
        let guard = lock.lock().await;
        let workspace = self.resolve_worker_assignment(&params.target, None)?;
        if workspace.id != resolved.id {
            return Err(stale_review());
        }

        let old = self.store.worker_assignment(&workspace.id)?;
        let destination = self.resolve_worker_destination(params.destination)?;
        let (previous, stops_runtime) = describe_placement(&old.placement);
        let review = self.review_worker_assignment(&workspace, &old, destination.as_ref())?;
        let result = WorkerAssignResult {
            review,
            workspace_name: workspace.name.clone(),
            changes: previous != destination || home::has_pending_stop(&old.placement),
            previous_worker: previous.map(|worker| worker.name),
            worker: destination.as_ref().map(|worker| worker.name.clone()),
            has_conversation: workspace.codex_thread_id.is_some(),
            stops_runtime,
        };
        if let Some(reviewed) = params.reviewed.as_ref()
            && reviewed != &result.review
        {
            return Err(stale_review());
        }
        if !result.changes {
            return Ok(result);
        }
        self.check_worker_assignment(&workspace, &old, destination.as_ref())?;
        let Some(reviewed) = params.reviewed else {
            return Ok(result);
        };
        if let Some(native) = self.check_native_assignment(&workspace).await? {
            // A saved fork deliberately does not track the listener from
            // capture. Its best-effort release may not have been delivered.
            let possibly_subscribed_fork = workspace.context_mode == ContextMode::Fork
                && native.status != CodexThreadStatus::NotLoaded;
            if self.has_thread_subscription(&native.id) || possibly_subscribed_fork {
                self.worker.unsubscribe_thread(&native.id).await?;
                self.mark_thread_unsubscribed(&native.id);
            }
            // Unload is passive and can take a minute. Let other work proceed
            // and require a fresh exact observation before touching execution.
            drop(guard);
            self.wait_for_assignment_unload(&workspace, &native.id)
                .await?;
            let _guard = lock.lock().await;
            self.finish_assignment_after_unload(&params.target, &reviewed, destination.as_ref())
                .await?;
        } else {
            self.apply_worker_assignment(&workspace, old, destination.as_ref())
                .await?;
        }
        Ok(result)
    }

    fn resolve_worker_destination(
        &self,
        destination: WorkerDestination,
    ) -> Result<Option<Installation>, CoordinatorError> {
        match destination {
            WorkerDestination::Home => Ok(None),
            WorkerDestination::Worker { name } if name == "local" => {
                Err(blocked("use --on-home to run on this workspace's home"))
            }
            WorkerDestination::Worker { name } => self.worker.select_worker(&name).map(Some).ok_or_else(|| {
                blocked("choose a configured worker with a pinned installation; see coco worker list")
            }),
            WorkerDestination::Installation { id } => self.resolve_caller_worker(id).map(Some),
        }
    }

    pub(crate) fn resolve_caller_worker(
        &self,
        id: uuid::Uuid,
    ) -> Result<Installation, CoordinatorError> {
        if !self.worker.remote_placement_enabled() {
            return Err(blocked(
                "remote execution is not enabled on the workspace home",
            ));
        }
        if id.is_nil() {
            return Err(blocked("invalid caller worker installation"));
        }
        match self.worker.worker_installations_with_id(id).as_slice() {
            [worker] => Ok(worker.clone()),
            [] => Err(blocked(
                "this machine's worker is not configured on the workspace home; pin its installation there first",
            )),
            _ => Err(blocked(
                "this machine matches multiple configured worker names on the workspace home; choose one by name",
            )),
        }
    }

    fn resolve_worker_assignment(
        &self,
        target: &WorkerAssignTarget,
        pinned: Option<&str>,
    ) -> Result<Workspace, CoordinatorError> {
        match target {
            WorkerAssignTarget::Scoped { scope, workspace } => {
                self.resolve_workspace(scope, pinned.unwrap_or(workspace))
            }
            WorkerAssignTarget::Selected { selection } => self.resolve_home_selection(selection),
        }
    }

    async fn finish_assignment_after_unload(
        &self,
        target: &WorkerAssignTarget,
        reviewed: &WorkerAssignmentReview,
        destination: Option<&Installation>,
    ) -> Result<(), CoordinatorError> {
        let workspace = self.resolve_worker_assignment(target, Some(&reviewed.workspace_id))?;
        let old = self.store.worker_assignment(&workspace.id)?;
        if &self.review_worker_assignment(&workspace, &old, destination)? != reviewed {
            return Err(stale_review());
        }
        self.check_worker_assignment(&workspace, &old, destination)?;
        let native = self
            .check_native_assignment(&workspace)
            .await?
            .ok_or_else(stale_review)?;
        if native.status != CodexThreadStatus::NotLoaded
            || self.worker.native_thread_is_loaded(&native.id).await?
        {
            return Err(blocked(
                "Codex reopened the conversation while waiting; close it and retry",
            ));
        }
        self.apply_worker_assignment(&workspace, old, destination)
            .await
    }

    fn review_worker_assignment(
        &self,
        workspace: &Workspace,
        state: &Assignment,
        destination: Option<&Installation>,
    ) -> Result<WorkerAssignmentReview, CoordinatorError> {
        let evidence = serde_json::to_vec(&(
            &self.runtime_generation,
            &workspace.id,
            &workspace.codex_thread_id,
            &workspace.parent_thread_id,
            state,
            destination,
        ))
        .map_err(|_| blocked("could not review the workspace's worker assignment"))?;
        Ok(WorkerAssignmentReview {
            workspace_id: workspace.id.clone(),
            stamp: hex::encode(Sha256::digest(evidence)),
        })
    }

    fn check_worker_assignment(
        &self,
        workspace: &Workspace,
        old: &Assignment,
        destination: Option<&Installation>,
    ) -> Result<(), CoordinatorError> {
        if workspace.availability != WorkspaceAvailability::Open
            || workspace.lifecycle != WorkspaceLifecycle::Ready
        {
            return Err(blocked(
                "worker assignment requires a fully created, open workspace",
            ));
        }
        if workspace.temporary.is_some() || self.has_worker_mcp(workspace)? {
            return Err(blocked(
                "worker assignment requires a persistent workspace with ordinary MCP settings",
            ));
        }
        check_assignment_context(workspace)?;
        self.check_home_execution(&old.placement)?;
        if destination.is_some()
            && self.store.workspace_resource_policy(&workspace.id)?.policy != Default::default()
        {
            return Err(blocked(
                "reset workspace resource limits before assigning a worker, then configure them on the new assignment",
            ));
        }
        self.store
            .require_worker_assignment_quiescent(&workspace.id)?;
        self.reject_workspace_attachment(&workspace.id)
    }

    async fn check_native_assignment(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<NativeThread>, CoordinatorError> {
        let native = self.require_inactive_runtime_stop_target(workspace).await?;
        if let Some(native) = &native {
            if native.forked_from_id != workspace.parent_thread_id {
                return Err(blocked(
                    "Codex did not confirm the workspace's recorded conversation ancestry",
                ));
            }
            if !self
                .worker
                .list_thread_descendants(&native.id)
                .await?
                .is_empty()
            {
                return Err(blocked(
                    "worker assignment with native descendant threads is not supported yet",
                ));
            }
            if native.status != CodexThreadStatus::NotLoaded
                && self.worker.background_terminal_count(&native.id).await? != 0
            {
                return Err(blocked(
                    "stop the workspace's background terminals before changing execution",
                ));
            }
        }
        Ok(native)
    }

    async fn apply_worker_assignment(
        &self,
        workspace: &Workspace,
        mut old: Assignment,
        destination: Option<&Installation>,
    ) -> Result<(), CoordinatorError> {
        if let Some(destination) = destination {
            let cwd = workspace
                .worktree_path
                .as_deref()
                .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))?;
            let repo = self
                .store
                .repository_by_id(&workspace.repository_id)?
                .ok_or(CoordinatorError::IncompleteWorkspace("repository"))?;
            self.worker
                .check_worker_assignment_target(
                    &workspace.id,
                    destination,
                    cwd,
                    &repo.git_common_dir,
                )
                .await?;
        }
        self.fence_previous_placement(workspace, &mut old).await?;
        self.store
            .replace_worker_assignment(workspace, &old, destination)?;
        Ok(())
    }

    async fn fence_previous_placement(
        &self,
        workspace: &Workspace,
        old: &mut Assignment,
    ) -> Result<(), CoordinatorError> {
        match &mut old.placement {
            ExecutionPlacement::Home(_) => self.fence_home_execution(workspace, old).await,
            ExecutionPlacement::Worker(route) => {
                if let Some(attempt) = route
                    .attempt
                    .as_mut()
                    .filter(|attempt| attempt.stage.requires_stop())
                {
                    // Publish compares the exact stopped attempt in the database.
                    self.worker.stop_workspace_execution(&workspace.id).await?;
                    attempt.stage = Stage::Stopped;
                }
                Ok(())
            }
        }
    }

    async fn wait_for_assignment_unload(
        &self,
        workspace: &Workspace,
        thread: &str,
    ) -> Result<(), CoordinatorError> {
        tokio::time::timeout(UNLOAD_DEADLINE, async {
            loop {
                let native = self.read_bound_thread(workspace).await?;
                match native.status {
                    CodexThreadStatus::NotLoaded
                        if !self.worker.native_thread_is_loaded(thread).await? =>
                    {
                        return Ok(());
                    }
                    CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded => (),
                    _ => return Err(blocked("the workspace's Codex thread became active")),
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .map_err(|_| {
            blocked(
                "could not confirm the conversation was unloaded; close any other client and retry",
            )
        })?
    }
}

fn check_assignment_context(workspace: &Workspace) -> Result<(), CoordinatorError> {
    match (
        workspace.context_mode,
        workspace.codex_thread_id.as_deref(),
        workspace.parent_thread_id.as_deref(),
    ) {
        (ContextMode::Fresh, _, None) => Ok(()),
        (ContextMode::Fork, Some(thread), Some(source)) if thread != source => {
            if captured_compaction_pending(workspace) {
                return Err(blocked(
                    "finish the workspace's context compaction before changing execution",
                ));
            }
            Ok(())
        }
        (ContextMode::Fork, _, _) => Err(blocked(
            "worker assignment requires a saved fork with a recorded source conversation",
        )),
        _ => Err(blocked(
            "worker assignment requires fresh context or a saved ordinary fork",
        )),
    }
}

fn describe_placement(placement: &ExecutionPlacement) -> (Option<Installation>, bool) {
    match placement {
        ExecutionPlacement::Home(HomeExecution::Managed { stop, .. }) => {
            (None, stop.as_ref().is_none_or(|stop| !stop.confirmed))
        }
        ExecutionPlacement::Home(_) => (None, false),
        ExecutionPlacement::Worker(route) => (
            Some(Installation {
                name: route.placement.name.clone(),
                id: route.placement.worker,
            }),
            route
                .attempt
                .is_some_and(|attempt| attempt.stage.requires_stop()),
        ),
    }
}

fn stale_review() -> CoordinatorError {
    blocked("the workspace or worker assignment changed; review it again")
}

fn blocked(reason: &'static str) -> CoordinatorError {
    CoordinatorError::InvalidParams(reason.into())
}
