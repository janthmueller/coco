use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use anyhow::{Context, ensure};
use sha2::{Digest as _, Sha256};

use super::snapshot_error;
use crate::coordinator::CoordinatorError;
use crate::domain::workspace_transfer::{ArchivedConversation, SnapshotDigest};
use crate::transfer_archive::{Archive, MAX_ARCHIVE};

/// This directory is never moved after Codex is asked to bind to its cwd.
/// A partial directory is intentionally left held, not reused or removed.
pub(super) fn prepare(path: &Path, archive: &Archive<'_>) -> anyhow::Result<()> {
    private_directory(path)?;
    private_directory(&path.join("worktree"))?;
    if let Some(conversation) = &archive.header.conversation {
        prepare_probe(path, conversation, archive.rollout)?;
    }
    Ok(())
}

pub(in crate::coordinator) fn prepare_probe(
    path: &Path,
    conversation: &ArchivedConversation,
    bytes: &[u8],
) -> anyhow::Result<()> {
    private_directory(&path.join("probe-home"))?;
    let codex = path.join("codex-home");
    private_directory(&codex)?;
    let rollout = codex.join("sessions").join(&conversation.relative_path);
    fs::create_dir_all(rollout.parent().context("missing native rollout parent")?)?;
    write_private(&rollout, bytes)?;
    Ok(())
}

pub(super) fn reject_existing(path: &Path) -> Result<(), CoordinatorError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(snapshot_error(anyhow::anyhow!(
            "the target staging directory already exists"
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(snapshot_error(error.into())),
    }
}

pub(super) fn seal(path: &Path) -> anyhow::Result<SnapshotDigest> {
    // Both verifier processes have stopped. These exact directories were
    // newly created for the probe, not supplied by the source.
    remove_probe_scratch(&path.join("probe-home"))?;
    remove_probe_scratch(&path.join("codex-home/tmp"))?;
    let digest = copy_digest(path, true)?;
    File::open(path.parent().context("missing target spool parent")?)?.sync_all()?;
    Ok(digest)
}

fn remove_probe_scratch(path: &Path) -> anyhow::Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(fs::remove_dir_all(path)?),
        Ok(_) => anyhow::bail!("the probe scratch path was replaced"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(in crate::coordinator) fn verify_copy(
    path: &Path,
    expected: SnapshotDigest,
) -> anyhow::Result<()> {
    ensure!(
        copy_digest(path, false)? == expected,
        "the isolated target copy has changed"
    );
    Ok(())
}

fn copy_digest(path: &Path, sync: bool) -> anyhow::Result<SnapshotDigest> {
    let mut digest = CopyDigest {
        hash: Sha256::new(),
        // The isolated checkout also contains Git and probe metadata.
        bytes_left: MAX_ARCHIVE + 64 * 1024 * 1024,
        entries_left: 16_384,
        sync,
    };
    let metadata = path.symlink_metadata()?;
    ensure!(metadata.is_dir(), "target copy is not a real directory");
    digest.walk(path, Path::new(""), 0)?;
    Ok(digest.hash.finalize().into())
}

struct CopyDigest {
    hash: Sha256,
    bytes_left: u64,
    entries_left: usize,
    sync: bool,
}

impl CopyDigest {
    fn walk(&mut self, root: &Path, relative: &Path, depth: usize) -> anyhow::Result<()> {
        ensure!(
            depth <= 80 && self.entries_left > 0,
            "target copy exceeded entry limit"
        );
        self.entries_left -= 1;
        let path = root.join(relative);
        let meta = path.symlink_metadata()?;
        let name = relative.as_os_str().as_encoded_bytes();
        self.hash.update((name.len() as u64).to_be_bytes());
        self.hash.update(name);
        self.hash.update([u8::from(meta.is_dir())]);
        #[cfg(unix)]
        self.hash.update(meta.permissions().mode().to_be_bytes());
        if !meta.is_dir() {
            ensure!(
                meta.is_file(),
                "target contains a non-regular entry at {}",
                relative.display()
            );
            return self.file(&path);
        }
        let mut children = fs::read_dir(&path)?
            .take(self.entries_left + 1)
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        ensure!(
            children.len() <= self.entries_left,
            "target copy exceeded entry limit"
        );
        children.sort_unstable();
        for name in children {
            self.walk(root, &relative.join(name), depth + 1)?;
        }
        if self.sync {
            File::open(path)?.sync_all()?;
        }
        Ok(())
    }

    fn file(&mut self, path: &Path) -> anyhow::Result<()> {
        let mut file = crate::transfer_files::open(path)?;
        let length = file.metadata()?.len();
        ensure!(length <= self.bytes_left, "target copy exceeded byte limit");
        self.hash.update(length.to_be_bytes());
        let mut count = 0;
        let mut buffer = [0; 8192];
        let mut input = (&mut file).take(length + 1);
        loop {
            let bytes = input.read(&mut buffer)?;
            if bytes == 0 {
                break;
            }
            count += bytes as u64;
            self.hash.update(&buffer[..bytes]);
        }
        ensure!(count == length, "target copy changed during verification");
        self.bytes_left -= count;
        if self.sync {
            file.sync_all()?;
        }
        Ok(())
    }
}

fn private_directory(path: &Path) -> io::Result<()> {
    let mut create = DirBuilder::new();
    #[cfg(unix)]
    create.mode(0o700);
    create.create(path)
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)?.write_all(data)
}
