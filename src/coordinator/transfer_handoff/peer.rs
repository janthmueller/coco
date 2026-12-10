//! A forced SSH command can prepare a copy in one configured repository and
//! present proofs from one pinned coordinator. It is not a daemon RPC proxy.

use super::*;
use crate::domain::Repository;
use crate::domain::workspace_transfer::{PeerHello, TransferRepository};
use crate::protocol::{
    LocalTransferPeerAction as Action, LocalTransferPeerParams,
    LocalTransferTargetResult as Staged, MapTransferTarget, TransferPeerPreparation,
    TransferPeerResult as Reply,
};

impl Coordinator {
    pub(crate) async fn transfer_peer(
        &self,
        params: LocalTransferPeerParams,
    ) -> Result<Reply, CoordinatorError> {
        let keys = self
            .transfer_keys
            .as_ref()
            .ok_or_else(|| blocked("workspace handoff is not enabled"))?;
        keys.require_local_key().map_err(snapshot_error)?;
        let target = self.handoff_target()?;
        let local = self.existing_move_identity()?;
        let source = params.source_id;
        if !params.repository.is_absolute() || source.is_nil() || source == local {
            return Err(blocked(
                "an absolute target repository and distinct pinned source are required",
            ));
        }
        keys.require_peer(source).map_err(snapshot_error)?;
        let (repository, discovered) = self.registered_repository_for_path(&params.repository)?;
        if params.expected_repository.as_ref().is_some_and(|selected| {
            !selected.is_valid()
                || !selected.matches(&repository.id, &repository.root_path)
                || discovered.root_path != repository.root_path
        }) {
            return Err(blocked(
                "the SSH grant does not match the selected target repository",
            ));
        }
        match params.action {
            Action::Hello {
                nonce,
                expected_target,
                check_only,
                cancellation_only,
            } => {
                self.peer_hello(
                    keys,
                    target,
                    PeerHello {
                        nonce,
                        source,
                        target: local,
                        repository: params.expected_repository,
                        codex_version: Default::default(),
                        cancellation_only,
                    },
                    expected_target,
                    check_only,
                )
                .await
            }
            Action::Check { check } => {
                let git = self.git.clone();
                let name = check.workspace.clone();
                blocking(move || {
                    Ok(git.check_move_destination(&discovered, &check.workspace, &check.anchor)?)
                })
                .await?;
                if self
                    .store
                    .workspace_by_name(&repository.id, &name)?
                    .is_some()
                {
                    return Err(blocked(
                        "the destination repository already has a workspace with this name",
                    ));
                }
                Ok(Reply::Checked)
            }
            Action::Prepare { request, upload_id } => {
                self.prepare_peer_copy(keys, target, &repository, source, request, upload_id)
                    .await
            }
            Action::Activate { grant } => {
                require_sender(&grant.proof.identity, source, local, &repository)?;
                let proof = grant.proof.clone();
                let Outcome::Active { .. } = self
                    .activate_handoff_target(keys, grant, Some(&repository.id))
                    .await?
                else {
                    return Err(StoreError::WorkspaceTransferConflict.into());
                };
                let receipt = keys
                    .sign(proof, Purpose::Active)
                    .await
                    .map_err(snapshot_error)?;
                Ok(Reply::Active { receipt })
            }
            Action::Cancel { receipt } => {
                require_sender(&receipt.proof.identity, source, local, &repository)?;
                self.cancel_handoff_target(keys, receipt, Some(&repository.id))
                    .await?;
                Ok(Reply::Cancelled)
            }
        }
    }

    async fn peer_hello(
        &self,
        keys: &TransferKeys,
        target: &TargetImport,
        mut proof: PeerHello,
        expected_target: Option<Uuid>,
        check_only: bool,
    ) -> Result<Reply, CoordinatorError> {
        if proof.nonce.is_nil()
            || expected_target.is_some_and(|id| id != proof.target)
            || (proof.cancellation_only && (check_only || expected_target != Some(proof.target)))
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        if !proof.cancellation_only {
            proof.codex_version = self.worker.transfer_probe_version().await?;
            let directory = target.directory.clone();
            blocking(move || {
                if check_only {
                    crate::transfer_files::check_directory_layout(&directory)
                } else {
                    crate::transfer_files::prepare_directory(&directory)
                }
                .map_err(snapshot_error)
            })
            .await?;
        }
        let hello = keys.sign_peer_hello(proof).await.map_err(snapshot_error)?;
        Ok(Reply::Hello { hello })
    }

    async fn prepare_peer_copy(
        &self,
        keys: &TransferKeys,
        target: &TargetImport,
        repository: &Repository,
        source: Uuid,
        request: TransferPeerPreparation,
        upload: Uuid,
    ) -> Result<Reply, CoordinatorError> {
        let transfer = request.transfer_id;
        let digest = super::super::transfer_target::decode_digest(&request.sha256)?;
        let pin = TransferRepository {
            id: repository.id.clone(),
            path: repository.root_path.clone(),
        };
        self.receive_transfer_target(target, transfer, upload, digest, Some((source, pin)))
            .await?;
        if !matches!(
            self.stage_transfer_target(target, transfer, digest).await?,
            Staged::Verified { .. }
        ) {
            return Err(blocked(
                "target verification is incomplete; cancel before starting a new move",
            ));
        }
        match self
            .map_transfer_target(
                keys,
                MapTransferTarget {
                    transfer_id: transfer,
                    sha256: request.sha256,
                    repository: repository.root_path.clone(),
                    workspace: request.workspace,
                    anchor: request.anchor,
                    profile: "default".into(),
                    worker: "local".into(),
                },
                Some(&repository.id),
            )
            .await?
        {
            Outcome::Ready { receipt } => Ok(Reply::Ready { receipt }),
            Outcome::Incomplete { .. } => Err(blocked(
                "target worktree setup is incomplete; cancel before starting a new move",
            )),
            _ => Err(StoreError::WorkspaceTransferConflict.into()),
        }
    }
}

fn require_sender(
    identity: &crate::domain::workspace_transfer::TransferIdentity,
    source: Uuid,
    local: Uuid,
    repository: &Repository,
) -> Result<(), CoordinatorError> {
    if identity.source.coordinator != source
        || identity.target.coordinator != local
        || identity
            .target_repository
            .as_ref()
            .is_some_and(|pin| !pin.matches(&repository.id, &repository.root_path))
    {
        return Err(StoreError::WorkspaceTransferConflict.into());
    }
    Ok(())
}
