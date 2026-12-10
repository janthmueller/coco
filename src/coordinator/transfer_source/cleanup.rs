//! Dispose only the exact source retained by a confirmed transfer.
//! Each absent artifact is accepted on replay only after a durable intent.

use serde_json::json;

use super::*;
use crate::domain::Repository;
use crate::domain::hooks::GuardAction;
use crate::domain::retirement::{WorkspaceRetirementPlan, WorkspaceThreadDisposition};
use crate::domain::transfer_stop::FileIdentity;
use crate::git::{GitRepository, WorktreeRetirementObservation};
use crate::store::{SourceCleanup, SourceCleanupBinding};
use crate::transfer_archive::Archive;

impl Coordinator {
    pub(super) async fn cleanup_moved_source(
        &self,
        request: LocalTransferSourceParams,
        capture: &SourceCapture,
    ) -> Result<Outcome, CoordinatorError> {
        let RepositoryScope::Repository { path } = request.scope else {
            return Err(blocked("source cleanup requires repository scope"));
        };
        let (registered, repository) = self.registered_repository_for_path(&path)?;
        let _budget = capture.gate.lock().await;
        let lock = self.repository_lock(&registered.id).await;
        let _repository = lock.lock().await;
        let Some(saved) =
            self.store
                .source_cleanup(request.transfer_id, &registered.id, &request.workspace)?
        else {
            return Ok(Outcome::AwaitingActivation);
        };
        let digest = saved.proof.digest;
        if !saved.removed {
            let _dependencies = self.context_dependencies.lock().await;
            self.remove_moved_source(&registered, &repository, saved, &capture.directory)
                .await?;
        }
        let directory = capture.directory.clone();
        blocking(move || {
            snapshot::remove_retired_snapshot(&directory, request.transfer_id, digest)
                .map_err(CoordinatorError::TransferSnapshot)
        })
        .await?;
        Ok(Outcome::Cleaned)
    }

    async fn remove_moved_source(
        &self,
        registered: &Repository,
        repository: &GitRepository,
        saved: SourceCleanup,
        directory: &Path,
    ) -> Result<(), CoordinatorError> {
        let proof = saved.proof;
        let transfer = proof.identity.id;
        let id = &proof.identity.source.workspace;
        let workspace = self
            .store
            .workspace_by_id(id)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let stop = self.store.acknowledged_source_stop(transfer, id)?;
        self.require_observed_source_stop(&stop).await?;
        let spool = directory.to_owned();
        let digest = proof.digest;
        let bytes = blocking(move || {
            snapshot::read_for_cleanup(&spool, transfer, digest)
                .map_err(CoordinatorError::TransferSnapshot)
        })
        .await?;
        let archive = Archive::parse(&bytes).map_err(CoordinatorError::TransferSnapshot)?;
        let cwd = worktree(&workspace)?;
        if archive.header.identity != proof.identity
            || archive.header.stop_id != stop.stop_id
            || archive.header.source_cwd() != Some(cwd)
            || workspace.codex_thread_id.as_deref() != archive.header.thread_id()
            || workspace.worktree_mode != archive.header.worktree_mode
            || workspace.branch_name != archive.header.branch
            || workspace.repository_id != registered.id
            || repository.git_common_dir != registered.git_common_dir
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        self.require_move_version(archive.header.identity.codex_version)?;
        self.validate_cleanup_location(repository, &workspace)?;
        let mut dependents = Vec::new();
        self.append_context_reference_blockers(&workspace, true, &mut dependents)?;
        if let Some(thread) = &workspace.codex_thread_id
            && self.store.list_workspaces(None)?.iter().any(|other| {
                other.id != workspace.id && other.codex_thread_id.as_ref() == Some(thread)
            })
        {
            dependents.push("another workspace is bound to this Codex conversation".into());
        }
        if !dependents.is_empty() {
            return Err(CoordinatorError::WorkspaceRetirementBlocked(dependents));
        }
        let started = saved.binding.is_some();
        let (binding, path) = self.cleanup_binding(&archive, cwd, saved.binding)?;
        let rollout = path.as_deref().zip(binding.rollout);
        let git = self.cleanup_worktree(repository, cwd, &archive, binding.worktree, started)?;
        let native = self
            .check_cleanup_history(&workspace, &archive, rollout, started)
            .await?;
        self.check_cleanup_guards(registered, &workspace, &archive, git.as_ref(), native)
            .await?;
        // Guards run user programs. Re-observe the content, not just the plan.
        self.require_observed_source_stop(&stop).await?;
        let native_after = self
            .check_cleanup_history(&workspace, &archive, rollout, started)
            .await?;
        let git_after =
            self.cleanup_worktree(repository, cwd, &archive, binding.worktree, started)?;
        if native != native_after || git.is_some() != git_after.is_some() {
            return Err(blocked("the source changed during cleanup review"));
        }
        self.store
            .begin_source_cleanup(&proof, &workspace, &binding)?;
        if let Some(observation) = git_after {
            // Dirty files are removable only because their exact bytes and
            // index are in the acknowledged copy, not by a generic force grant.
            self.git
                .remove_worktree(repository, &observation.binding, true)?;
        }
        require_absent_worktree(&self.git, repository, cwd)?;
        if let (Some((path, _)), Some(thread)) = (rollout, archive.header.thread_id())
            && self
                .check_cleanup_history(&workspace, &archive, rollout, true)
                .await?
        {
            self.require_observed_source_stop(&stop).await?;
            let result = self.worker.delete_thread(thread).await;
            if self.worker.locate_thread(thread).await?.is_some()
                || identity(path, false)?.is_some()
            {
                result?;
                return Err(blocked(
                    "Codex has not confirmed source conversation removal",
                ));
            }
            self.mark_thread_unsubscribed(thread);
        }
        require_absent_worktree(&self.git, repository, cwd)?;
        self.store.finish_source_cleanup(&proof, &workspace)?;
        Ok(())
    }

    fn cleanup_binding(
        &self,
        archive: &Archive<'_>,
        cwd: &Path,
        prior: Option<SourceCleanupBinding>,
    ) -> Result<(SourceCleanupBinding, Option<PathBuf>), CoordinatorError> {
        let codex_home = archive
            .header
            .conversation
            .as_ref()
            .map(|_| self.codex_home.canonicalize().map_err(io_error))
            .transpose()?;
        let path = codex_home
            .as_ref()
            .zip(archive.header.conversation.as_ref())
            .map(|(home, native)| home.join("sessions").join(&native.relative_path));
        let binding = match prior {
            Some(binding)
                if binding.codex_home == codex_home
                    && binding.rollout.is_some() == path.is_some() =>
            {
                binding
            }
            Some(_) => return Err(blocked("the source Codex binding changed during cleanup")),
            None => SourceCleanupBinding {
                codex_home,
                worktree: identity(cwd, true)?
                    .ok_or_else(|| blocked("source worktree is missing"))?,
                rollout: path
                    .as_deref()
                    .map(|path| {
                        identity(path, false)?.ok_or_else(|| blocked("source rollout is missing"))
                    })
                    .transpose()?,
            },
        };
        Ok((binding, path))
    }

    fn validate_cleanup_location(
        &self,
        repository: &GitRepository,
        workspace: &Workspace,
    ) -> Result<(), CoordinatorError> {
        let cwd = worktree(workspace)?;
        let root = &self.worktrees_dir;
        let result =
            self.git
                .validate_managed_worktree_path(repository, root, &workspace.name, cwd);
        if result.is_ok() {
            return Ok(());
        }
        if let Some(import) = workspace.context["transferId"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
            && let Some(mapping) = self.store.mapped_transfer(import)?
            && mapping.active
            && mapping.mapping.repository_id == workspace.repository_id
            && mapping.proof.identity.target.workspace == workspace.id
        {
            let root = root.join(".transfers").join(import.simple().to_string());
            self.git
                .validate_managed_worktree_path(repository, &root, &workspace.name, cwd)?;
            return Ok(());
        }
        result.map_err(CoordinatorError::from)
    }

    fn cleanup_worktree(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        archive: &Archive<'_>,
        pinned: FileIdentity,
        started: bool,
    ) -> Result<Option<WorktreeRetirementObservation>, CoordinatorError> {
        match identity(cwd, true)? {
            Some(actual) if actual == pinned => {
                let observed = self.git.inspect_source_cleanup(repository, cwd, archive)?;
                if identity(cwd, true)? != Some(pinned) {
                    return Err(blocked(
                        "source worktree changed while it was being checked",
                    ));
                }
                Ok(Some(observed))
            }
            None if started => {
                require_absent_worktree(&self.git, repository, cwd)?;
                Ok(None)
            }
            _ => Err(blocked("the source worktree is missing or was replaced")),
        }
    }

    async fn check_cleanup_history(
        &self,
        workspace: &Workspace,
        archive: &Archive<'_>,
        rollout: Option<(&Path, FileIdentity)>,
        started: bool,
    ) -> Result<bool, CoordinatorError> {
        let (saved, path, pinned) = match (&archive.header.conversation, rollout) {
            (None, None) if workspace.codex_thread_id.is_none() => return Ok(false),
            (Some(saved), Some((path, pinned))) => (saved, path, pinned),
            _ => return Err(StoreError::WorkspaceTransferConflict.into()),
        };
        let file = identity(path, false)?;
        let located = self.worker.locate_thread(&saved.id).await?;
        if located.is_none() && file.is_none() && started {
            return Ok(false);
        }
        if file != Some(pinned) || located.is_none_or(|located| located.archived) {
            return Err(blocked(
                "source conversation is missing, archived or replaced",
            ));
        }
        self.verify_transfer_native(workspace).await?;
        let Some(history) = self.capture_history(workspace, &saved.id).await? else {
            return Err(blocked("source conversation is still loaded"));
        };
        if history.name != saved.name
            || history.turns != saved.turns
            || history.sessions_relative_path != saved.relative_path
            || history.bytes != archive.rollout
            || identity(path, false)? != Some(pinned)
        {
            return Err(blocked("source conversation changed after transfer"));
        }
        Ok(true)
    }

    async fn check_cleanup_guards(
        &self,
        repository: &Repository,
        workspace: &Workspace,
        archive: &Archive<'_>,
        git: Option<&WorktreeRetirementObservation>,
        native: bool,
    ) -> Result<(), CoordinatorError> {
        let plan = WorkspaceRetirementPlan {
            workspace_id: workspace.id.clone(),
            workspace_name: workspace.name.clone(),
            worktree_path: worktree(workspace)?.to_owned(),
            remove_worktree: git.is_some(),
            head_sha: Some(archive.header.head.clone()),
            branch_name: workspace.branch_name.clone(),
            thread_id: workspace.codex_thread_id.clone(),
            thread_disposition: if native {
                WorkspaceThreadDisposition::Delete
            } else {
                WorkspaceThreadDisposition::Retain
            },
            delete_branch: false,
            tracked_changes: git.is_some_and(|git| git.tracked_changes),
            untracked_file_count: git.map_or(0, |git| git.untracked_file_count),
            ignored_file_count: 0,
            detached_commits: false,
            unretained_commit_count: 0,
            descendant_thread_count: 0,
            blockers: Vec::new(),
        };
        let input = json!({
            "plan": plan, "transferId": archive.header.identity.id, "deleting": true,
            "archiveThread": false, "deleteThread": native, "deleteBranch": false,
            "discardChanges": false, "discardUnretainedCommits": false
        });
        if git.is_some() {
            self.hooks
                .check_guards(
                    GuardAction::WorkspaceClose,
                    repository,
                    workspace,
                    input.clone(),
                )
                .await?;
        }
        self.hooks
            .check_guards(GuardAction::WorkspaceDelete, repository, workspace, input)
            .await?;
        Ok(())
    }
}

fn require_absent_worktree(
    git: &crate::git::Git,
    repository: &GitRepository,
    cwd: &Path,
) -> Result<(), CoordinatorError> {
    if identity(cwd, true)?.is_some() || git.worktree_is_registered(repository, cwd)? {
        return Err(blocked(
            "the source worktree or its Git registration is still present",
        ));
    }
    Ok(())
}

fn identity(path: &Path, directory: bool) -> Result<Option<FileIdentity>, CoordinatorError> {
    match path.symlink_metadata() {
        Ok(metadata)
            if if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            } =>
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                Ok(Some(FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                }))
            }
            #[cfg(not(unix))]
            Err(blocked("filesystem identity is not supported on this host"))
        }
        Ok(_) => Err(blocked(
            "the source path is not the expected directory or regular file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

fn io_error(error: std::io::Error) -> CoordinatorError {
    CoordinatorError::TransferSnapshot(error.into())
}
