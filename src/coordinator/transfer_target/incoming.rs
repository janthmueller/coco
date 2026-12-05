//! An uploaded file is just transport scratch, never a staged workspace.

use std::fs::File;
use std::io::{self, Write as _};

use anyhow::{Result, ensure};

use super::*;
use crate::domain::workspace_transfer::TransferRepository;

type Peer = (Uuid, TransferRepository);

impl Coordinator {
    pub(in crate::coordinator) async fn receive_transfer_target(
        &self,
        target: &TargetImport,
        transfer: Uuid,
        upload: Uuid,
        digest: SnapshotDigest,
        peer: Option<Peer>,
    ) -> std::result::Result<Outcome, CoordinatorError> {
        if transfer.is_nil() || upload.is_nil() {
            return Err(blocked("transfer and upload IDs must be nonempty"));
        }
        let budget = Arc::clone(&target.budget).lock_owned().await;
        self.store.require_transfer_not_cancelled(transfer)?;
        let authority = self.store.transfer_authority()?;
        let directory = target.directory.clone();
        let workspace_id = blocking(move || {
            // Cancellation of the requester cannot race a second publisher.
            let _budget = budget;
            receive(
                &directory,
                transfer,
                upload,
                digest,
                authority,
                peer.as_ref(),
            )
            .map_err(snapshot_error)
        })
        .await?;
        Ok(Outcome::Received {
            workspace_id,
            sha256: hex::encode(digest),
        })
    }
}

fn receive(
    directory: &Path,
    transfer: Uuid,
    upload: Uuid,
    digest: SnapshotDigest,
    authority: Uuid,
    peer: Option<&Peer>,
) -> Result<String> {
    prepare_directory(directory)?;
    let incoming = directory.join(format!("{}.incoming", transfer.simple()));
    match incoming.symlink_metadata() {
        Ok(_) => return observe_published(&incoming, transfer, digest, authority, peer),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let candidate = directory.join(format!("{}.upload-{}", transfer.simple(), upload.simple()));
    let bytes = transfer_archive::read_incoming(&candidate, digest)?;
    let workspace = bound_workspace(&bytes, transfer, authority, peer)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".incoming-")
        .tempfile_in(directory)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(&incoming) {
        Ok(_) => File::open(directory)?.sync_all()?,
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            drop(bytes);
            return observe_published(&incoming, transfer, digest, authority, peer);
        }
        Err(error) => return Err(error.into()),
    }
    Ok(workspace)
}

fn observe_published(
    path: &Path,
    transfer: Uuid,
    digest: SnapshotDigest,
    authority: Uuid,
    peer: Option<&Peer>,
) -> Result<String> {
    let bytes = transfer_archive::read_incoming(path, digest)?;
    let workspace = bound_workspace(&bytes, transfer, authority, peer)?;
    crate::transfer_files::open(path)?.sync_all()?;
    File::open(path.parent().expect("private incoming path has a parent"))?.sync_all()?;
    Ok(workspace)
}

fn bound_workspace(
    bytes: &[u8],
    transfer: Uuid,
    authority: Uuid,
    peer: Option<&Peer>,
) -> Result<String> {
    let identity = Archive::parse(bytes)?.header.identity;
    ensure!(
        identity.id == transfer
            && identity.target.coordinator == authority
            && peer.is_none_or(
                |(source, repository)| identity.source.coordinator == *source
                    && identity
                        .target_repository
                        .as_ref()
                        .is_none_or(|expected| expected == repository)
            ),
        "uploaded copy belongs to another transfer, coordinator or target repository"
    );
    Ok(identity.target.workspace)
}
