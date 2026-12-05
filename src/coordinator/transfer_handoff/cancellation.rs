use super::*;
use crate::domain::workspace_transfer::SignedCancellation;

impl Coordinator {
    pub(super) async fn recover_source_cancellation(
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
            .committed_cancellation_proof(transfer, &workspace.id)?;
        if proof.identity.source.coordinator != self.store.transfer_authority()? {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        // As with a release, a retried reply must be derived from durable
        // state, not a caller's claim or a missing connection.
        let receipt = keys
            .sign_cancellation(proof)
            .await
            .map_err(snapshot_error)?;
        Ok(Outcome::Cancelled { receipt })
    }

    pub(super) async fn cancel_handoff_target(
        &self,
        keys: &TransferKeys,
        receipt: SignedCancellation,
        repository_id: Option<&str>,
    ) -> Result<Outcome, CoordinatorError> {
        let target = self.handoff_target()?;
        keys.verify_cancellation(&receipt)
            .await
            .map_err(snapshot_error)?;
        let _budget = Arc::clone(&target.budget).lock_owned().await;
        let identity = &receipt.proof.identity;
        let _repository = match self.store.mapped_transfer(identity.id)? {
            Some(saved) => {
                if repository_id.is_some_and(|id| saved.mapping.repository_id != id) {
                    return Err(StoreError::WorkspaceTransferConflict.into());
                }
                Some(
                    self.repository_lock(&saved.mapping.repository_id)
                        .await
                        .lock_owned()
                        .await,
                )
            }
            None => None,
        };
        let path = self.store.cancel_transfer_target(&receipt.proof)?;
        Ok(Outcome::TargetCancelled {
            workspace_id: identity.target.workspace.clone(),
            retained_worktree_path: path,
        })
    }
}
