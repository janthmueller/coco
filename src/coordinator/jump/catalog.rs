use std::time::Duration;

use futures_util::{StreamExt, stream};
use uuid::Uuid;

use crate::domain::{WorkspaceAvailability, WorkspaceLifecycle, WorkspacePhase};
use crate::protocol::{
    HomeCatalogView, HomeJumpCandidate, HomeJumpCatalog, HomeJumpCatalogParams, HomeJumpQuery,
    HomePickerDetails, MAX_HOME_JUMP_ROWS,
};

use super::{Coordinator, CoordinatorError, Workspace};

const RECENCY_BUDGET: Duration = Duration::from_secs(1);
const MAX_RECENCY_READS: usize = 4;

impl Coordinator {
    pub(crate) async fn home_jump_catalog(
        &self,
        params: HomeJumpCatalogParams,
    ) -> Result<HomeJumpCatalog, CoordinatorError> {
        if params.view == HomeCatalogView::Status && matches!(params.query, HomeJumpQuery::All) {
            return Err(CoordinatorError::InvalidParams(
                "status discovery needs an exact workspace name or ID".to_owned(),
            ));
        }
        let repository = params
            .repository_path
            .as_ref()
            .map(|path| {
                if !path.is_absolute() {
                    return Err(CoordinatorError::InvalidParams(
                        "use an absolute repository path on the workspace home".to_owned(),
                    ));
                }
                self.registered_repository_for_path(path)
                    .map(|(repo, _)| repo)
            })
            .transpose()?;
        let repository_id = repository.as_ref().map(|repo| repo.id.as_str());
        let mut workspaces = self.home_jump_matches(&params.query, repository_id)?;
        if params.view != HomeCatalogView::Status {
            let holds = self.store.workspace_transfer_holds()?;
            workspaces.retain(|workspace| {
                is_candidate(workspace, params.view) && !holds.contains_key(&workspace.id)
            });
        }
        if workspaces.len() > MAX_HOME_JUMP_ROWS {
            return Err(CoordinatorError::InvalidParams(
                "too many matches in the home catalog; use a workspace ID or a narrower scope"
                    .to_owned(),
            ));
        }

        let mut candidates = Vec::with_capacity(workspaces.len());
        for workspace in &workspaces {
            let workspace_id = Uuid::try_parse(&workspace.id).map_err(|_| {
                CoordinatorError::InvalidParams("invalid workspace ID in home catalog".to_owned())
            })?;
            candidates.push(HomeJumpCandidate {
                workspace_id,
                name: workspace.name.clone(),
                repository_path: self.repository_by_id(&workspace.repository_id)?.root_path,
                recency_at_ms: None,
                picker: (params.view != HomeCatalogView::Status).then(|| HomePickerDetails {
                    phase: saved_phase(workspace, &self.runtime_generation),
                    branch_name: workspace.branch_name.clone(),
                    worktree_mode: workspace.worktree_mode,
                }),
            });
        }
        if params.include_recency && matches!(params.query, HomeJumpQuery::All) {
            self.enrich_home_picker_recency(&workspaces, &mut candidates)
                .await;
        }
        Ok(HomeJumpCatalog {
            generation: self.runtime_generation.clone(),
            workspaces: candidates,
        })
    }

    fn home_jump_matches(
        &self,
        query: &HomeJumpQuery,
        repository_id: Option<&str>,
    ) -> Result<Vec<Workspace>, CoordinatorError> {
        let mut workspaces = match query {
            HomeJumpQuery::All => return Ok(self.store.list_workspaces(repository_id)?),
            HomeJumpQuery::Name { name } => {
                super::validate_non_empty("workspace name", name)?;
                self.store.workspaces_by_name(name)?
            }
            HomeJumpQuery::Id { workspace_id } => self
                .store
                .workspace_by_id(&workspace_id.to_string())?
                .into_iter()
                .collect(),
        };
        if let Some(repository_id) = repository_id {
            workspaces.retain(|workspace| workspace.repository_id == repository_id);
        }
        Ok(workspaces)
    }

    async fn enrich_home_picker_recency(
        &self,
        workspaces: &[Workspace],
        candidates: &mut [HomeJumpCandidate],
    ) {
        let mut reads = Vec::new();
        for (index, workspace) in workspaces.iter().enumerate() {
            if workspace.codex_thread_id.is_none() {
                continue;
            }
            reads.push(async move {
                let time = self
                    .read_bound_thread(workspace)
                    .await
                    .ok()
                    .and_then(|thread| thread.recency_at_ms);
                (index, time)
            });
        }
        let mut reads = stream::iter(reads).buffer_unordered(MAX_RECENCY_READS);
        let _ = tokio::time::timeout(RECENCY_BUDGET, async {
            while let Some((index, time)) = reads.next().await {
                candidates[index].recency_at_ms = time;
            }
        })
        .await;
    }
}

fn is_candidate(workspace: &Workspace, view: HomeCatalogView) -> bool {
    match view {
        HomeCatalogView::Jump => {
            workspace.availability == WorkspaceAvailability::Open
                && workspace.worktree_path.is_some()
                && (workspace.lifecycle == WorkspaceLifecycle::Ready
                    || workspace.codex_thread_id.is_some())
        }
        HomeCatalogView::Close => {
            workspace.availability == WorkspaceAvailability::Open
                && workspace.lifecycle == WorkspaceLifecycle::Ready
        }
        HomeCatalogView::Reopen => workspace.availability == WorkspaceAvailability::Closed,
        HomeCatalogView::Delete => matches!(
            workspace.availability,
            WorkspaceAvailability::Open | WorkspaceAvailability::Closed
        ),
        HomeCatalogView::Status => true,
    }
}

fn saved_phase(workspace: &Workspace, generation: &str) -> Option<WorkspacePhase> {
    // Lifecycle-only phases need no native observation. When the phase comes
    // from Codex, leave it unknown unless the home has current evidence.
    let phase_needs_thread =
        workspace.lifecycle == WorkspaceLifecycle::Ready && workspace.codex_thread_id.is_some();
    (!phase_needs_thread
        || workspace
            .thread_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_fresh && runtime.runtime_generation == generation))
    .then_some(workspace.phase)
}
