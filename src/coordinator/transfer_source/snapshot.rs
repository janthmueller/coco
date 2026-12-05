//! Private source spool, not an import format or a public export interface.

use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::coordinator::CoordinatorError;
use crate::domain::workspace_transfer::SnapshotDigest;
use crate::git::TransferGitState;

use crate::transfer_archive::{Header, MAX_ARCHIVE};
use crate::transfer_files::{prepare_directory, require_private_directory};

pub(super) fn persist(
    directory: &Path,
    header: &Header,
    git: &TransferGitState,
    pack: &[u8],
    rollout: &[u8],
) -> Result<SnapshotDigest, CoordinatorError> {
    write_snapshot(directory, header, git, pack, rollout)
        .map_err(CoordinatorError::TransferSnapshot)
}

fn write_snapshot(
    directory: &Path,
    header: &Header,
    git: &TransferGitState,
    pack: &[u8],
    rollout: &[u8],
) -> anyhow::Result<SnapshotDigest> {
    prepare_directory(directory)?;
    let mut staging = tempfile::Builder::new()
        .prefix(".source-")
        .tempfile_in(directory)?;
    let digest = write_private_copy(&mut staging, header, git, pack, rollout)?;
    // Never overwrite an existing copy, including after an old database is
    // restored. A crash after file publication but before the journal commit
    // is recoverable only if a new capture proves it is the same exact bytes.
    match staging.persist_noclobber(snapshot_path(directory, header.identity.id)) {
        Ok(_) => (),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            verify_snapshot(directory, header.identity.id, digest)?
        }
        Err(error) => return Err(error.into()),
    }
    File::open(directory)?.sync_all()?;
    Ok(digest)
}

pub(super) fn check_directory(directory: &Path) -> Result<(), CoordinatorError> {
    prepare_directory(directory).map_err(CoordinatorError::TransferSnapshot)
}

fn write_private_copy(
    staging: &mut tempfile::NamedTempFile,
    header: &Header,
    git: &TransferGitState,
    pack: &[u8],
    rollout: &[u8],
) -> anyhow::Result<SnapshotDigest> {
    let mut writer = Writer {
        file: staging.as_file_mut(),
        hash: Sha256::new(),
        bytes: 0,
    };
    writer.write(header.format())?;
    writer.component(&serde_json::to_vec(header)?)?;
    writer.component(pack)?;
    writer.component(&git.index)?;
    writer.component(rollout)?;
    writer.write(&(git.files.len() as u64).to_be_bytes())?;
    for (name, file) in &git.files {
        writer.component(name.as_bytes())?;
        if let Some(file) = file {
            writer.write(&[if file.executable { 2 } else { 1 }])?;
            writer.component(&file.bytes)?;
        } else {
            writer.write(&[0])?;
        }
    }
    let digest = writer.hash.finalize().into();
    staging.as_file().sync_all()?;
    Ok(digest)
}

pub(in crate::coordinator) fn verify(
    directory: &Path,
    transfer: Uuid,
    expected: SnapshotDigest,
) -> Result<(), CoordinatorError> {
    verify_snapshot(directory, transfer, expected).map_err(CoordinatorError::TransferSnapshot)
}

fn verify_snapshot(
    directory: &Path,
    transfer: Uuid,
    expected: SnapshotDigest,
) -> anyhow::Result<()> {
    require_private_directory(directory.parent().context("missing source spool parent")?)?;
    require_private_directory(directory)?;
    let mut file = crate::transfer_files::open(&snapshot_path(directory, transfer))?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    ensure!(
        metadata.permissions().mode() & 0o777 == 0o600,
        "source copy is not private"
    );
    ensure!(
        metadata.len() <= MAX_ARCHIVE,
        "source copy exceeds its size limit"
    );
    let mut hash = Sha256::new();
    let mut file = Read::by_ref(&mut file).take(MAX_ARCHIVE + 1);
    let mut buffer = [0_u8; 16 * 1024];
    let mut read = 0_u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        hash.update(&buffer[..n]);
    }
    ensure!(
        read == metadata.len(),
        "source copy changed while it was read"
    );
    let digest: SnapshotDigest = hash.finalize().into();
    ensure!(digest == expected, "source copy no longer matches its seal");
    Ok(())
}

fn snapshot_path(directory: &Path, transfer: Uuid) -> PathBuf {
    directory.join(format!("{}.source", transfer.simple()))
}

pub(super) fn read_for_cleanup(
    directory: &Path,
    transfer: Uuid,
    digest: SnapshotDigest,
) -> anyhow::Result<Vec<u8>> {
    require_private_directory(directory.parent().context("missing source spool parent")?)?;
    require_private_directory(directory)?;
    crate::transfer_archive::read_incoming(&snapshot_path(directory, transfer), digest)
}

pub(super) fn remove_retired_snapshot(
    directory: &Path,
    transfer: Uuid,
    digest: SnapshotDigest,
) -> anyhow::Result<()> {
    require_private_directory(directory.parent().context("missing source spool parent")?)?;
    require_private_directory(directory)?;
    let path = snapshot_path(directory, transfer);
    match path.symlink_metadata() {
        Ok(_) => {
            verify_snapshot(directory, transfer, digest)?;
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    File::open(directory)?.sync_all()?;
    Ok(())
}

struct Writer<'a> {
    file: &'a mut File,
    hash: Sha256,
    bytes: u64,
}

impl Writer<'_> {
    fn component(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.write(&(bytes.len() as u64).to_be_bytes())?;
        self.write(bytes)
    }

    fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        ensure!(
            self.bytes <= MAX_ARCHIVE,
            "local source copy exceeds its size limit"
        );
        self.file.write_all(bytes)?;
        self.hash.update(bytes);
        Ok(())
    }
}
