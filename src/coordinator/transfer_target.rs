//! A target verification is a historical staging receipt, not activation.
//! No registered repository, live workspace or live Codex home is mutated.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

use super::{Coordinator, CoordinatorError};
use crate::domain::workspace_transfer::{SnapshotDigest, TransferIdentity};
use crate::protocol::{LocalTransferTargetParams as Request, LocalTransferTargetResult as Outcome};
use crate::store::{StoreError, TargetStage};
use crate::transfer_archive::{self, Archive};
use crate::transfer_files::prepare_directory;

mod incoming;
pub(super) mod staging;

pub(super) struct TargetImport {
    pub(super) directory: PathBuf,
    pub(super) budget: Arc<Mutex<()>>,
}

impl Coordinator {
    pub(crate) fn with_local_transfer_target(mut self, data: &Path) -> Self {
        self.transfer_target = Some(TargetImport {
            directory: data.join("workspace-transfers"),
            budget: Arc::new(Mutex::new(())),
        });
        self
    }

    pub(crate) async fn transfer_target(
        &self,
        request: Request,
    ) -> Result<Outcome, CoordinatorError> {
        let Some(target) = &self.transfer_target else {
            return Err(blocked("the local target transfer pilot is not enabled"));
        };
        match request {
            Request::Identity => {
                let directory = target.directory.clone();
                blocking(move || prepare_directory(&directory).map_err(snapshot_error)).await?;
                Ok(Outcome::Identity {
                    coordinator_id: self.store.transfer_authority()?,
                })
            }
            Request::Inspect { transfer_id } => {
                let saved = self.store.inspect_transfer_target(transfer_id)?;
                Ok(Outcome::Inspected {
                    phase: saved.phase,
                    workspace_id: saved.workspace,
                    sha256: hex::encode(saved.digest),
                    has_saved_grant: saved.has_saved_grant,
                })
            }
            Request::Receive {
                transfer_id,
                upload_id,
                sha256,
            } => {
                self.receive_transfer_target(
                    target,
                    transfer_id,
                    upload_id,
                    decode_digest(&sha256)?,
                    None,
                )
                .await
            }
            Request::Stage {
                transfer_id,
                sha256,
            } => {
                self.stage_transfer_target(target, transfer_id, decode_digest(&sha256)?)
                    .await
            }
        }
    }

    pub(super) async fn stage_transfer_target(
        &self,
        target: &TargetImport,
        transfer: Uuid,
        digest: SnapshotDigest,
    ) -> Result<Outcome, CoordinatorError> {
        let budget = Arc::clone(&target.budget).lock_owned().await;
        self.store.require_transfer_not_cancelled(transfer)?;
        let directory = target.directory.clone();
        let bytes = blocking(move || {
            prepare_directory(&directory).map_err(snapshot_error)?;
            let path = directory.join(format!("{}.incoming", transfer.simple()));
            transfer_archive::read_incoming(&path, digest).map_err(snapshot_error)
        })
        .await?;
        let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
        let identity = &archive.header.identity;
        if identity.id != transfer
            || identity.target.coordinator != self.store.transfer_authority()?
        {
            return Err(StoreError::WorkspaceTransferConflict.into());
        }
        let path = target
            .directory
            .join(format!("{}.target", transfer.simple()));
        match self.store.transfer_target_stage(identity, digest)? {
            Some(TargetStage::Verified { id, copy_digest }) => {
                blocking(move || staging::verify_copy(&path, copy_digest).map_err(snapshot_error))
                    .await?;
                return Ok(verified(identity, digest, id));
            }
            Some(TargetStage::Held) => {
                return Ok(Outcome::Incomplete {
                    workspace_id: identity.target.workspace.clone(),
                });
            }
            None => (),
        }
        if self.worker.transfer_probe_version().await? != identity.codex_version {
            return Err(blocked(
                "the destination has no verified Codex probe matching this move's release",
            ));
        }
        staging::reject_existing(&path)?;
        self.store.claim_transfer_target(identity, digest)?;
        let conversation = archive.header.conversation.clone();
        let staged = path.clone();
        let bytes = blocking(move || {
            let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
            staging::prepare(&staged, &archive).map_err(snapshot_error)?;
            Ok(bytes)
        })
        .await?;
        if let Some(conversation) = &conversation {
            self.worker
                .probe_transfer_history(&path, &path.join("worktree"), conversation)
                .await?;
        }
        let store = Arc::clone(&self.store);
        let git = self.git.clone();
        blocking(move || {
            let _budget = budget;
            let archive = Archive::parse(&bytes).map_err(snapshot_error)?;
            git.restore_transfer_git(&path.join("worktree"), &archive)?;
            let copy_digest = staging::seal(&path).map_err(snapshot_error)?;
            let identity = &archive.header.identity;
            let id = store.verify_transfer_target(identity, digest, copy_digest)?;
            Ok(verified(identity, digest, id))
        })
        .await
    }
}

pub(super) fn decode_digest(sha256: &str) -> Result<SnapshotDigest, CoordinatorError> {
    let mut digest = [0; 32];
    hex::decode_to_slice(sha256, &mut digest).map_err(|_| blocked("invalid snapshot SHA-256"))?;
    Ok(digest)
}

fn verified(identity: &TransferIdentity, digest: SnapshotDigest, verification_id: Uuid) -> Outcome {
    Outcome::Verified {
        workspace_id: identity.target.workspace.clone(),
        verification_id,
        sha256: hex::encode(digest),
    }
}

fn blocked(reason: &'static str) -> CoordinatorError {
    CoordinatorError::InvalidParams(reason.into())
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
