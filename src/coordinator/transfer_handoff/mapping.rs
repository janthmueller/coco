use super::*;
use crate::domain::Repository;
use crate::domain::workspace_transfer::{TargetMapping, TransferRepository};
use crate::git::{GitRepository, WorktreePlan, WorktreeTarget};
use crate::profile::load_profile;
use crate::protocol::MapTransferTarget;

impl Coordinator {
    pub(super) async fn map_transfer_target(
        &self,
        keys: &TransferKeys,
        request: MapTransferTarget,
        repository_id: Option<&str>,
    ) -> Result<Outcome, CoordinatorError> {
        let target = self.handoff_target()?;
        if request.worker != "local" || request.profile != "default" {
            return Err(blocked(
                "the handoff pilot requires explicit local/default target settings",
            ));
        }
        let mut digest = [0; 32];
        hex::decode_to_slice(request.sha256, &mut digest)
            .map_err(|_| blocked("invalid snapshot SHA-256"))?;
        let _budget = Arc::clone(&target.budget).lock_owned().await;
        let bytes = self
            .read_handoff_copy(target, request.transfer_id, digest)
            .await?;
        let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
        let (registered, _) = self.registered_repository_for_path(&request.repository)?;
        let lock = self.repository_lock(&registered.id).await;
        let _guard = lock.lock().await;
        let (registered, repository) = self.mapping_repository(
            &registered.root_path,
            repository_id,
            archive.header.identity.target_repository.as_ref(),
        )?;
        if let Some(mapped) = self.store.mapped_transfer(request.transfer_id)? {
            if mapped.mapping.repository_id != repository.id
                || mapped.mapping.name != request.workspace
                || mapped.mapping.anchor != request.anchor
                || mapped.mapping.thread_id.as_deref() != archive.header.thread_id()
                || mapped.proof.digest != digest
                || !matches_archive(&mapped.proof, &archive)
            {
                return Err(StoreError::WorkspaceTransferConflict.into());
            }
            if !mapped.prepared {
                return Ok(Outcome::Incomplete {
                    workspace_id: mapped.proof.identity.target.workspace,
                });
            }
            self.verify_mapping_replay(
                &repository,
                &mapped.mapping.cwd,
                &archive,
                mapped.adoption_started,
            )
            .await?;
            return ready(keys, mapped.proof).await;
        }

        let Some(TargetStage::Verified { id, .. }) = self
            .store
            .transfer_target_stage(&archive.header.identity, digest)?
        else {
            return Err(StoreError::WorkspaceTransferConflict.into());
        };
        let quarantine = target
            .directory
            .join(format!("{}.target", request.transfer_id.simple()));
        self.git.check_transfer_anchor(
            &repository,
            &quarantine.join("worktree"),
            &request.anchor,
            &archive.header.head,
        )?;
        let plan = self.git.plan_worktree(
            &repository,
            self.worktrees_dir
                .join(".transfers")
                .join(request.transfer_id.simple().to_string()),
            &request.workspace,
            WorktreeTarget::Detached,
            &archive.header.head,
        )?;
        let proof = HandoffProof {
            identity: archive.header.identity.clone(),
            digest,
            verification_id: id,
            mapping_id: Uuid::new_v4(),
        };
        let mapping = TargetMapping {
            id: proof.mapping_id,
            repository_id: registered.id,
            name: request.workspace,
            anchor: request.anchor,
            head: plan.base_sha.clone(),
            cwd: plan.path.clone(),
            thread_id: archive.header.thread_id().map(ToOwned::to_owned),
        };
        let profile = load_profile(&request.profile, &self.codex_home)?;
        self.store
            .claim_target_mapping(&proof, &mapping, &profile.snapshot)?;
        self.prepare_real_mapping(target, &repository, &plan, &archive)
            .await?;
        self.store.ready_target_mapping(&proof)?;
        ready(keys, proof).await
    }

    fn mapping_repository(
        &self,
        path: &Path,
        repository_id: Option<&str>,
        pin: Option<&TransferRepository>,
    ) -> Result<(Repository, GitRepository), CoordinatorError> {
        let (registered, repository) = self.registered_repository_for_path(path)?;
        if repository_id.is_some_and(|id| registered.id != id)
            || pin.is_some_and(|pin| {
                !pin.matches(&registered.id, &registered.root_path)
                    || registered.root_path != repository.root_path
            })
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        Ok((registered, repository))
    }

    async fn verify_mapping_replay(
        &self,
        repository: &GitRepository,
        path: &Path,
        archive: &Archive<'_>,
        adoption_started: bool,
    ) -> Result<(), CoordinatorError> {
        self.git.verify_mapped_transfer(repository, path, archive)?;
        if let Some(history) = &archive.header.conversation {
            self.worker
                .check_handoff_history(
                    &self.codex_home,
                    path,
                    history,
                    archive.rollout,
                    adoption_started,
                )
                .await?;
        }
        Ok(())
    }

    async fn prepare_real_mapping(
        &self,
        target: &TargetImport,
        repository: &GitRepository,
        plan: &WorktreePlan,
        archive: &Archive<'_>,
    ) -> Result<(), CoordinatorError> {
        self.git
            .prepare_linked_transfer(repository, plan, archive)?;
        if let Some(history) = &archive.header.conversation {
            let probe = tempfile::Builder::new()
                .prefix(".map-probe-")
                .tempdir_in(&target.directory)
                .map_err(|error| snapshot_error(error.into()))?;
            staging::prepare_probe(probe.path(), history, archive.rollout)
                .map_err(snapshot_error)?;
            self.worker
                .probe_transfer_history(probe.path(), &plan.path, history)
                .await?;
        }
        self.git
            .write_linked_transfer(repository, &plan.path, archive)?;
        if let Some(history) = &archive.header.conversation {
            self.worker
                .check_handoff_history(
                    &self.codex_home,
                    &plan.path,
                    history,
                    archive.rollout,
                    false,
                )
                .await?;
        }
        Ok(())
    }

    pub(super) fn mapped_repository(
        &self,
        mapping: &TargetMapping,
    ) -> Result<GitRepository, CoordinatorError> {
        let registered = self
            .store
            .repository_by_id(&mapping.repository_id)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let (registered, discovered) =
            self.registered_repository_for_path(&registered.root_path)?;
        if registered.id != mapping.repository_id {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        Ok(discovered)
    }
}

async fn ready(keys: &TransferKeys, proof: HandoffProof) -> Result<Outcome, CoordinatorError> {
    let receipt = keys
        .sign(proof, Purpose::Ready)
        .await
        .map_err(snapshot_error)?;
    Ok(Outcome::Ready { receipt })
}
