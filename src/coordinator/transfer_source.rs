//! Internal, local-only preparation of a stopped transfer source. There is
//! no target admission, remote peer authentication, or ownership release.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

use super::{Coordinator, CoordinatorError};
use crate::domain::transfer_stop::{
    ScopeObservation, SourceStop, StopBoundary, TransferStopIntent,
};
use crate::domain::workspace_transfer::{
    ArchivedConversation, MoveCodexVersion, SourceTransferPhase, TransferDestination,
    TransferHistory,
};
use crate::domain::{CodexThreadStatus, ContextMode, Workspace};
use crate::git::TransferGitState;
use crate::protocol::{
    LocalTransferSourceAction as Action, LocalTransferSourceParams,
    LocalTransferSourceResult as Outcome, RepositoryScope,
};
use crate::store::StoreError;

mod cleanup;
pub(super) mod snapshot;

pub(super) struct SourceCapture {
    pub(super) directory: PathBuf,
    gate: Arc<Mutex<()>>,
}

#[derive(Clone, Copy)]
enum Capture {
    Reserve,
    Seal,
}

impl Coordinator {
    pub(crate) fn with_local_transfer_capture(mut self, data: &Path) -> Self {
        self.transfer_capture = Some(SourceCapture {
            directory: data.join("workspace-transfers"),
            gate: Arc::new(Mutex::new(())),
        });
        self
    }

    pub(super) fn require_move_version(
        &self,
        expected: MoveCodexVersion,
    ) -> Result<(), CoordinatorError> {
        if self.worker.transfer_version() != Some(expected) {
            return Err(CoordinatorError::InvalidParams(format!(
                "Move requires the same verified Codex release on both homes: use Codex {} for this move",
                expected.release()
            )));
        }
        Ok(())
    }

    pub(crate) async fn transfer_source(
        &self,
        request: LocalTransferSourceParams,
    ) -> Result<Outcome, CoordinatorError> {
        let Some(capture) = &self.transfer_capture else {
            return Err(blocked("the local source transfer pilot is not enabled"));
        };
        if !matches!(request.scope, RepositoryScope::Repository { .. }) {
            return Err(blocked("transfer source requires a repository scope"));
        }
        if matches!(request.action, Action::Cleanup) {
            return self.cleanup_moved_source(request, capture).await;
        }
        let workspace = self.resolve_transfer_workspace(&request.scope, &request.workspace)?;
        if matches!(request.action, Action::Describe) {
            return Ok(Outcome::Described {
                workspace_id: workspace.id,
                name: workspace.name,
                base_sha: workspace.base_sha,
            });
        }
        if matches!(request.action, Action::Inspect) {
            let (phase, digest, identity) = self
                .store
                .inspect_transfer_source(request.transfer_id, &workspace.id)?;
            return Ok(Outcome::Inspected {
                phase,
                sha256: digest.map(hex::encode),
                identity,
            });
        }
        // Bound memory across repositories, and lock the exact workspace against
        // opening, leases, turn admission and other transfer actions.
        let budget = Arc::clone(&capture.gate).lock_owned().await;
        let lock = self
            .repository_lock(&workspace.repository_id)
            .await
            .lock_owned()
            .await;
        let workspace = self.resolve_transfer_workspace(&request.scope, &workspace.id)?;
        match request.action {
            Action::Describe | Action::Inspect | Action::Cleanup => {
                unreachable!("handled before acquiring mutation locks")
            }
            Action::Check { anchor } => {
                if !request.transfer_id.is_nil() {
                    return Err(blocked("a move check cannot use a transfer ID"));
                }
                self.check_source(&workspace, anchor, &capture.directory)
                    .await
            }
            Action::Reserve { destination } => {
                self.reserve_source(
                    request.transfer_id,
                    &workspace,
                    destination,
                    &capture.directory,
                )
                .await
            }
            Action::Cancel => self.cancel_source(request.transfer_id, &workspace).await,
            Action::Seal => {
                let guards = (budget, lock);
                self.seal_source(request.transfer_id, workspace, &capture.directory, guards)
                    .await
            }
        }
    }

    fn resolve_transfer_workspace(
        &self,
        scope: &RepositoryScope,
        reference: &str,
    ) -> Result<Workspace, CoordinatorError> {
        let workspace = self.resolve_workspace(scope, reference)?;
        // A picker or existing transfer pins an ID. If it disappears, never
        // resolve its old UUID as another workspace's name.
        if Uuid::try_parse(reference).is_ok_and(|id| workspace.id != id.to_string()) {
            return Err(CoordinatorError::WorkspaceNotFound {
                reference: reference.to_owned(),
                candidates: Vec::new(),
            });
        }
        Ok(workspace)
    }

    async fn cancel_source(
        &self,
        transfer: Uuid,
        workspace: &Workspace,
    ) -> Result<Outcome, CoordinatorError> {
        use SourceTransferPhase as Phase;
        match self
            .store
            .inspect_transfer_source(transfer, &workspace.id)?
            .0
        {
            Phase::Reserved => self.store.cancel_transfer_source(transfer, &workspace.id)?,
            Phase::Cancelled => (),
            Phase::Released => {
                return Err(blocked(
                    "source was released; recover its grant on the target instead",
                ));
            }
            Phase::StopPending | Phase::StopConfirmed | Phase::Sealed => {
                let (SourceStop::Pending(intent) | SourceStop::Confirmed(intent)) =
                    self.store.source_stop(transfer, &workspace.id)?
                else {
                    return Err(StoreError::WorkspaceTransferConflict.into());
                };
                self.verify_transfer_native(workspace).await?;
                self.require_observed_source_stop(&intent).await?;
                self.store.confirm_transfer_stop(&intent)?;
                self.store.cancel_stopped_transfer_source(&intent)?;
            }
        }
        Ok(Outcome::Cancelled)
    }

    async fn reserve_source(
        &self,
        transfer: Uuid,
        workspace: &Workspace,
        destination: TransferDestination,
        directory: &Path,
    ) -> Result<Outcome, CoordinatorError> {
        self.require_move_version(destination.codex_version)?;
        if let Some(reserved) =
            self.store
                .has_source_reservation(transfer, &workspace.id, &destination)?
        {
            return Ok(reservation(reserved));
        }
        self.store.require_workspace_authority(&workspace.id)?;
        let (native, _) = self.check_source_runtime(workspace).await?;
        if let Some(native) = native {
            self.worker
                .transfer_history(&native.id, worktree(workspace)?, &self.codex_home, false)
                .await?
                .ok_or_else(|| blocked("the source conversation has no supported rollout"))?;
        }
        self.capture_git(workspace, Capture::Reserve).await?;
        let directory = directory.to_owned();
        blocking(move || snapshot::check_directory(&directory)).await?;
        let _dependencies = self.context_dependencies.lock().await;
        self.check_source_dependencies(workspace)?;
        let (_, boundary) = self.check_source_runtime(workspace).await?;
        Ok(reservation(self.store.reserve_transfer_source(
            transfer,
            workspace,
            destination,
            Some(&boundary),
        )?))
    }

    async fn check_source(
        &self,
        workspace: &Workspace,
        anchor: Option<String>,
        directory: &Path,
    ) -> Result<Outcome, CoordinatorError> {
        self.store.require_workspace_authority(&workspace.id)?;
        let (native, _) = self.check_source_runtime(workspace).await?;
        self.store.check_transfer_source_quiescence(&workspace.id)?;
        {
            let _dependencies = self.context_dependencies.lock().await;
            self.check_source_dependencies(workspace)?;
        }
        let anchor = anchor
            .or_else(|| workspace.base_sha.clone())
            .ok_or_else(|| blocked("choose a shared Git commit with --anchor"))?;
        let repository = self
            .store
            .repository_by_id(&workspace.repository_id)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let cwd = worktree(workspace)?.to_owned();
        let conversation_bytes = if let Some(native) = native {
            Some(
                self.worker
                    .transfer_history_size(&native.id, &cwd, &self.codex_home)
                    .await?,
            )
        } else {
            None
        };
        let mode = workspace.worktree_mode;
        let branch = workspace.branch_name.clone();
        let directory = directory.to_owned();
        let git = self.git.clone();
        let anchor = blocking(move || {
            crate::transfer_files::check_directory_layout(&directory)
                .map_err(CoordinatorError::TransferSnapshot)?;
            let discovered = git.discover(&repository.root_path)?;
            if discovered.git_common_dir != repository.git_common_dir {
                return Err(blocked("the source repository binding changed"));
            }
            git.check_move_source_checkout(&discovered, &cwd, mode, branch.as_deref(), &anchor)?;
            Ok(anchor)
        })
        .await?;
        Ok(Outcome::Checked {
            name: workspace.name.clone(),
            anchor,
            conversation_bytes,
        })
    }

    pub(super) async fn check_source_runtime(
        &self,
        workspace: &Workspace,
    ) -> Result<(Option<super::NativeThread>, StopBoundary), CoordinatorError> {
        if workspace.temporary.is_some() {
            return Err(blocked("move requires a persistent workspace"));
        }
        let native = self.verify_transfer_native(workspace).await?;
        let boundary = self.capture_transfer_boundary(workspace).await?;
        if matches!(boundary, StopBoundary::Unused(_)) {
            self.require_unused_move_settings(workspace)?;
        } else if native.is_none() {
            return Err(blocked(
                "move without a conversation requires proof of no previous execution",
            ));
        }
        Ok((native, boundary))
    }

    fn require_unused_move_settings(&self, workspace: &Workspace) -> Result<(), CoordinatorError> {
        if workspace.profile.name != "default" || workspace.profile.model_override.is_some() {
            return Err(blocked(
                "move before first execution requires the default profile and model",
            ));
        }
        if self.store.worker_mcp_reference(&workspace.id)?.is_some()
            || !self
                .store
                .workspace_resource_policy(&workspace.id)?
                .policy
                .is_empty()
        {
            return Err(blocked(
                "move before first execution cannot carry workspace MCP bindings or resource limits",
            ));
        }
        Ok(())
    }

    fn check_source_dependencies(&self, workspace: &Workspace) -> Result<(), CoordinatorError> {
        let mut dependents = Vec::new();
        self.append_context_reference_blockers(workspace, true, &mut dependents)?;
        if !dependents.is_empty() {
            return Err(blocked(
                "another workspace depends on this source conversation",
            ));
        }
        Ok(())
    }

    async fn verify_transfer_native(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<super::NativeThread>, CoordinatorError> {
        let Some(native) = self.require_inactive_runtime_stop_target(workspace).await? else {
            if workspace.context_mode != ContextMode::Fresh || workspace.parent_thread_id.is_some()
            {
                return Err(blocked(
                    "move requires fresh context or a supported persisted conversation",
                ));
            }
            return Ok(None);
        };
        if workspace.parent_thread_id.is_some()
            || native.forked_from_id.is_some()
            || !self
                .worker
                .list_thread_descendants(&native.id)
                .await?
                .is_empty()
        {
            return Err(blocked(
                "native fork ancestry and descendants are not supported by this capture",
            ));
        }
        if native.status != CodexThreadStatus::NotLoaded
            && self.worker.background_terminal_count(&native.id).await? != 0
        {
            return Err(blocked("the source still has a native background terminal"));
        }
        Ok(Some(native))
    }

    async fn seal_source(
        &self,
        transfer: Uuid,
        workspace: Workspace,
        directory: &Path,
        guards: (
            tokio::sync::OwnedMutexGuard<()>,
            tokio::sync::OwnedMutexGuard<()>,
        ),
    ) -> Result<Outcome, CoordinatorError> {
        let SourceStop::Confirmed(intent) = self.store.source_stop(transfer, &workspace.id)? else {
            return Err(blocked("source stop must be confirmed before capture"));
        };
        self.require_observed_source_stop(&intent).await?;
        let (identity, digest) = self.store.source_seal_inputs(&intent)?;
        self.require_move_version(identity.codex_version)?;
        if let Some(digest) = digest {
            let directory = directory.to_owned();
            blocking(move || snapshot::verify(&directory, transfer, digest)).await?;
            return Ok(sealed(digest));
        }
        let native = self.verify_transfer_native(&workspace).await?;
        let history = if let Some(native) = &native {
            let Some(history) = self.capture_history(&workspace, &native.id).await? else {
                if self.has_thread_subscription(&native.id) {
                    self.worker.unsubscribe_thread(&native.id).await?;
                    self.mark_thread_unsubscribed(&native.id);
                }
                return Ok(Outcome::WaitingForNativeUnload);
            };
            Some(history)
        } else {
            if !matches!(intent.boundary, StopBoundary::Unused(_)) {
                return Err(StoreError::WorkspaceTransferConflict.into());
            }
            None
        };
        let (git, pack) = self.capture_git(&workspace, Capture::Seal).await?;
        let observed_history = match &native {
            Some(native) => self.capture_history(&workspace, &native.id).await?,
            None => None,
        };
        if observed_history != history {
            return Err(blocked(
                "the source changed while its snapshot was being read",
            ));
        }
        drop(observed_history);
        self.require_observed_source_stop(&intent).await?;
        let store = Arc::clone(&self.store);
        let directory = directory.to_owned();
        blocking(move || {
            // A disconnected requester cannot release either lock before the
            // private file and the journal decision have finished.
            let _guards = guards;
            let conversation =
                native
                    .zip(history.as_ref())
                    .map(|(native, history)| ArchivedConversation {
                        id: native.id,
                        name: history.name.clone(),
                        source_cwd: git.binding.path.clone(),
                        relative_path: history.sessions_relative_path.clone(),
                        turns: history.turns.clone(),
                    });
            let prepared_cwd = conversation.is_none().then(|| git.binding.path.clone());
            let header = crate::transfer_archive::Header {
                identity,
                stop_id: intent.stop_id,
                head: git.binding.head_sha.clone(),
                worktree_mode: git.binding.mode,
                branch: git.binding.branch_name.clone(),
                conversation,
                prepared_cwd,
            };
            let rollout = history
                .as_ref()
                .map_or(&[][..], |history| history.bytes.as_slice());
            let digest = snapshot::persist(&directory, &header, &git, &pack, rollout)?;
            store.seal_local_transfer_source(&intent, digest)?;
            Ok(sealed(digest))
        })
        .await
    }

    async fn capture_history(
        &self,
        workspace: &Workspace,
        thread: &str,
    ) -> Result<Option<TransferHistory>, CoordinatorError> {
        Ok(self
            .worker
            .transfer_history(thread, worktree(workspace)?, &self.codex_home, true)
            .await?)
    }

    pub(super) async fn require_observed_source_stop(
        &self,
        intent: &TransferStopIntent,
    ) -> Result<(), CoordinatorError> {
        if self.observe_transfer_boundary(intent).await? != ScopeObservation::Stopped {
            return Err(blocked("the exact source stop is no longer verifiable"));
        }
        Ok(())
    }

    async fn capture_git(
        &self,
        workspace: &Workspace,
        capture: Capture,
    ) -> Result<(TransferGitState, Vec<u8>), CoordinatorError> {
        let repository = self
            .store
            .repository_by_id(&workspace.repository_id)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let git = self.git.clone();
        let cwd = worktree(workspace)?.to_owned();
        let mode = workspace.worktree_mode;
        let branch = workspace.branch_name.clone();
        blocking(move || {
            let discovered = git.discover(&repository.root_path)?;
            if discovered.git_common_dir != repository.git_common_dir {
                return Err(blocked("the source repository binding changed"));
            }
            let state = git.inspect_transfer_git(&discovered, &cwd, mode, branch.as_deref())?;
            let pack = match capture {
                Capture::Reserve => {
                    git.require_no_ignored_move_files(&state.binding.path)?;
                    git.pack_transfer_git(&state)?
                }
                Capture::Seal => {
                    let pack = git.pack_transfer_git(&state)?;
                    git.verify_transfer_git(&discovered, &state)?;
                    pack
                }
            };
            Ok((state, pack))
        })
        .await
    }
}

fn worktree(workspace: &Workspace) -> Result<&Path, CoordinatorError> {
    workspace
        .worktree_path
        .as_deref()
        .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))
}

fn sealed(digest: [u8; 32]) -> Outcome {
    Outcome::Sealed {
        sha256: hex::encode(digest),
    }
}

fn reservation(reserved: bool) -> Outcome {
    if reserved {
        Outcome::Reserved
    } else {
        Outcome::Cancelled
    }
}

fn blocked(message: &'static str) -> CoordinatorError {
    CoordinatorError::InvalidParams(message.to_owned())
}

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, CoordinatorError> + Send + 'static,
) -> Result<T, CoordinatorError> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|error| CoordinatorError::TransferSnapshot(error.into()))?
}
