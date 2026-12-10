//! Private two-phase handoff. A peer signature is necessary but cannot
//! bypass the exact local journal, stop, mapping, or native proof.

use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use super::{Coordinator, CoordinatorError};
use super::{
    transfer_source::snapshot,
    transfer_target::{TargetImport, staging},
};
use crate::domain::transfer_stop::SourceStop;
use crate::domain::workspace_transfer::{
    HandoffProof, MoveCodexVersion, SignedHandoff, SnapshotDigest,
};
use crate::protocol::{
    LocalTransferHandoffParams as Request, LocalTransferHandoffResult as Outcome, RepositoryScope,
};
use crate::store::{StoreError, TargetStage};
use crate::transfer_archive::{self, Archive};
use crate::transfer_keys::{Purpose, TransferKeys};

mod cancellation;
mod mapping;
mod peer;
mod recovery;

impl Coordinator {
    pub(crate) fn with_local_transfer_handoff(mut self, data: &Path) -> Self {
        self.transfer_keys = Some(TransferKeys::new(data));
        self
    }

    pub(crate) async fn transfer_handoff(
        &self,
        request: Request,
    ) -> Result<Outcome, CoordinatorError> {
        let keys = self
            .transfer_keys
            .as_ref()
            .ok_or_else(|| blocked("workspace handoff pilot is not enabled"))?;
        keys.require_local_key().map_err(snapshot_error)?;
        match request {
            Request::Identity => Ok(Outcome::Identity {
                coordinator_id: self.existing_move_identity()?,
            }),
            Request::PublicKey => Ok(Outcome::PublicKey {
                coordinator_id: self.store.transfer_authority()?,
                public_key: keys.public_signing_key().await.map_err(snapshot_error)?,
            }),
            Request::InspectPublicKey => Ok(Outcome::PublicKey {
                coordinator_id: self.existing_move_identity()?,
                public_key: keys.public_signing_key().await.map_err(snapshot_error)?,
            }),
            Request::VerifyPeer { hello } => {
                let local = self.existing_move_identity()?;
                if self.transfer_capture.is_none()
                    || hello.proof.source != local
                    || hello.proof.target.is_nil()
                    || hello.proof.target == local
                    || hello.proof.nonce.is_nil()
                {
                    return Err(StoreError::WorkspaceTransferConflict.into());
                }
                keys.verify_peer_hello(&hello)
                    .await
                    .map_err(snapshot_error)?;
                if !hello.proof.cancellation_only {
                    self.require_matching_peer_release(hello.proof.codex_version)?;
                }
                Ok(Outcome::PeerVerified)
            }
            Request::Map { request } => self.map_transfer_target(keys, request, None).await,
            Request::Release { scope, ready } => {
                self.release_handoff_source(keys, &scope, ready).await
            }
            Request::Activate { grant } => self.activate_handoff_target(keys, grant, None).await,
            Request::ConfirmActivation { scope, receipt } => {
                self.confirm_source_activation(keys, &scope, &receipt).await
            }
            Request::RecoverRelease {
                scope,
                workspace,
                transfer_id,
            } => {
                self.recover_source_release(keys, &scope, &workspace, transfer_id)
                    .await
            }
            Request::RecoverActivation {
                scope,
                workspace,
                transfer_id,
            } => {
                self.recover_target_activation(keys, &scope, &workspace, transfer_id)
                    .await
            }
            Request::RecoverCancellation {
                scope,
                workspace,
                transfer_id,
            } => {
                self.recover_source_cancellation(keys, &scope, &workspace, transfer_id)
                    .await
            }
            Request::CancelTarget { receipt } => {
                self.cancel_handoff_target(keys, receipt, None).await
            }
        }
    }

    fn require_matching_peer_release(
        &self,
        destination: MoveCodexVersion,
    ) -> Result<(), CoordinatorError> {
        let source = self.worker.transfer_version();
        if source == Some(destination) {
            return Ok(());
        }
        let source = source.map_or("unverified", MoveCodexVersion::release);
        Err(CoordinatorError::InvalidParams(format!(
            "Move requires the same verified Codex release on both homes (source: {source}, destination: {})",
            destination.release(),
        )))
    }

    fn existing_move_identity(&self) -> Result<Uuid, CoordinatorError> {
        self.store.existing_transfer_authority()?.ok_or_else(|| {
            blocked("initialize this home's move identity with `coco move-peer identity`")
        })
    }

    async fn confirm_source_activation(
        &self,
        keys: &TransferKeys,
        scope: &RepositoryScope,
        receipt: &SignedHandoff,
    ) -> Result<Outcome, CoordinatorError> {
        if !matches!(scope, RepositoryScope::Repository { .. }) {
            return Err(blocked(
                "source activation confirmation requires repository scope",
            ));
        }
        let workspace_id = &receipt.proof.identity.source.workspace;
        self.resolve_workspace(scope, workspace_id)?;
        keys.verify(receipt, Purpose::Active)
            .await
            .map_err(snapshot_error)?;
        self.store.record_source_activation(receipt)?;
        Ok(Outcome::ActivationConfirmed)
    }

    async fn release_handoff_source(
        &self,
        keys: &TransferKeys,
        scope: &RepositoryScope,
        ready: SignedHandoff,
    ) -> Result<Outcome, CoordinatorError> {
        if !matches!(scope, RepositoryScope::Repository { .. }) {
            return Err(blocked("source release requires repository scope"));
        }
        let capture = self
            .transfer_capture
            .as_ref()
            .ok_or_else(|| blocked("source transfer pilot is not enabled"))?;
        keys.verify(&ready, Purpose::Ready)
            .await
            .map_err(snapshot_error)?;
        let proof = ready.proof;
        let workspace_id = &proof.identity.source.workspace;
        let workspace = self.resolve_workspace(scope, workspace_id)?;
        let lock = self.repository_lock(&workspace.repository_id).await;
        let _guard = lock.lock().await;
        if self.resolve_workspace(scope, workspace_id)?.id != *workspace_id
            || self.store.transfer_authority()? != proof.identity.source.coordinator
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        let released = self.store.source_was_released(&proof)?;
        // Compute before committing, but never deliver a grant before the
        // source's irreversible durable transition. Exact replays are stable.
        let grant = keys
            .sign(proof.clone(), Purpose::Released)
            .await
            .map_err(snapshot_error)?;
        if !released {
            self.require_move_version(proof.identity.codex_version)?;
            let SourceStop::Confirmed(intent) =
                self.store.source_stop(proof.identity.id, workspace_id)?
            else {
                return Err(StoreError::WorkspaceTransferConflict.into());
            };
            let directory = capture.directory.clone();
            let (transfer, digest) = (proof.identity.id, proof.digest);
            blocking(move || snapshot::verify(&directory, transfer, digest)).await?;
            self.require_observed_source_stop(&intent).await?;
            self.store.record_source_release(&proof, intent.stop_id)?;
        }
        Ok(Outcome::Released { grant })
    }

    async fn activate_handoff_target(
        &self,
        keys: &TransferKeys,
        grant: SignedHandoff,
        repository_id: Option<&str>,
    ) -> Result<Outcome, CoordinatorError> {
        let target = self.handoff_target()?;
        keys.verify(&grant, Purpose::Released)
            .await
            .map_err(snapshot_error)?;
        let proof = &grant.proof;
        let _budget = Arc::clone(&target.budget).lock_owned().await;
        let mapped = self
            .store
            .mapped_transfer(proof.identity.id)?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        if &mapped.proof != proof
            || !mapped.prepared
            || repository_id.is_some_and(|id| mapped.mapping.repository_id != id)
            || self.store.transfer_authority()? != proof.identity.target.coordinator
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        let active = Outcome::Active {
            workspace_id: proof.identity.target.workspace.clone(),
        };
        if mapped.active {
            return Ok(active);
        }
        let lock = self.repository_lock(&mapped.mapping.repository_id).await;
        let _guard = lock.lock().await;
        let repository = self.mapped_repository(&mapped.mapping)?;
        let bytes = self
            .read_handoff_copy(target, proof.identity.id, proof.digest)
            .await?;
        let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
        if mapped.mapping.thread_id.as_deref() != archive.header.thread_id() {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        let cwd = &mapped.mapping.cwd;
        self.git
            .verify_mapped_transfer(&repository, cwd, &archive)?;
        if let Some(history) = &archive.header.conversation {
            self.worker
                .check_handoff_history(
                    &self.codex_home,
                    cwd,
                    history,
                    archive.rollout,
                    mapped.adoption_started,
                )
                .await?;
        }
        self.store.begin_target_adoption(&grant)?;
        if let Some(history) = &archive.header.conversation {
            self.worker
                .adopt_handoff_history(&self.codex_home, cwd, history, archive.rollout)
                .await?;
        }
        self.git
            .verify_mapped_transfer(&repository, cwd, &archive)?;
        self.store.activate_mapped_target(proof)?;
        Ok(active)
    }

    fn handoff_target(&self) -> Result<&TargetImport, CoordinatorError> {
        self.transfer_target
            .as_ref()
            .ok_or_else(|| blocked("target transfer pilot is not enabled"))
    }

    async fn read_handoff_copy(
        &self,
        target: &TargetImport,
        transfer: Uuid,
        digest: SnapshotDigest,
    ) -> Result<Vec<u8>, CoordinatorError> {
        self.store.require_transfer_not_cancelled(transfer)?;
        let incoming = target
            .directory
            .join(format!("{}.incoming", transfer.simple()));
        let staged = target
            .directory
            .join(format!("{}.target", transfer.simple()));
        let bytes = blocking(move || {
            transfer_archive::read_incoming(&incoming, digest).map_err(snapshot_error)
        })
        .await?;
        let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
        let identity = &archive.header.identity;
        if identity.id != transfer
            || identity.target.coordinator != self.store.transfer_authority()?
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        self.require_move_version(identity.codex_version)?;
        let Some(TargetStage::Verified { copy_digest, .. }) =
            self.store.transfer_target_stage(identity, digest)?
        else {
            return Err(StoreError::WorkspaceTransferConflict.into());
        };
        blocking(move || staging::verify_copy(&staged, copy_digest).map_err(snapshot_error))
            .await?;
        Ok(bytes)
    }
}

fn matches_archive(proof: &HandoffProof, archive: &Archive<'_>) -> bool {
    proof.identity == archive.header.identity
}

fn blocked(reason: &'static str) -> CoordinatorError {
    CoordinatorError::InvalidParams(reason.to_owned())
}

fn snapshot_error(error: anyhow::Error) -> CoordinatorError {
    CoordinatorError::TransferSnapshot(error)
}

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, CoordinatorError> + Send + 'static,
) -> Result<T, CoordinatorError> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|error| snapshot_error(error.into()))?
}
