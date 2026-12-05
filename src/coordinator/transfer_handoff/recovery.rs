use super::*;

impl Coordinator {
    pub(super) async fn recover_source_release(
        &self,
        keys: &TransferKeys,
        scope: &RepositoryScope,
        reference: &str,
        transfer: Uuid,
    ) -> Result<Outcome, CoordinatorError> {
        self.transfer_capture
            .as_ref()
            .ok_or_else(|| blocked("source transfer is not enabled"))?;
        let workspace = self.transfer_recovery_workspace(scope, reference)?;
        let proof = self
            .store
            .committed_release_proof(transfer, &workspace.id)?;
        if self.store.transfer_authority()? != proof.identity.source.coordinator {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        // The release is already irrevocable. There is no new stop, staging
        // read, or signature from the target needed to recover this grant.
        let grant = keys
            .sign(proof, Purpose::Released)
            .await
            .map_err(snapshot_error)?;
        Ok(Outcome::Released { grant })
    }

    pub(super) async fn recover_target_activation(
        &self,
        keys: &TransferKeys,
        scope: &RepositoryScope,
        reference: &str,
        transfer: Uuid,
    ) -> Result<Outcome, CoordinatorError> {
        self.handoff_target()?;
        let workspace = self.transfer_recovery_workspace(scope, reference)?;
        let saved = self
            .store
            .mapped_transfer(transfer)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        if saved.proof.identity.target.workspace != workspace.id
            || saved.mapping.repository_id != workspace.repository_id
            || self.store.transfer_authority()? != saved.proof.identity.target.coordinator
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        if saved.active {
            return Ok(Outcome::Active {
                workspace_id: workspace.id,
            });
        }
        let grant = saved.release_grant.ok_or_else(|| {
            blocked("target has no saved release grant; recover it from the source first")
        })?;
        // Reuse the complete signed activation path, including pin, binding,
        // disk, and native verification. Saved does not mean still trusted.
        self.activate_handoff_target(keys, grant, None).await
    }

    pub(super) fn transfer_recovery_workspace(
        &self,
        scope: &RepositoryScope,
        reference: &str,
    ) -> Result<crate::domain::Workspace, CoordinatorError> {
        if !matches!(scope, RepositoryScope::Repository { .. }) {
            return Err(blocked("transfer recovery requires repository scope"));
        }
        self.resolve_workspace(scope, reference)
    }
}
