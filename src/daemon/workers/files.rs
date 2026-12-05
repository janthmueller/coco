//! Private coordinator bearer files and owned, short-lived share witnesses.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use crate::capability::new_capability_token;
use crate::daemon::worker_agent::witness::Witness;
use crate::domain::remote_worker::{Attempt, Stage};

use super::super::worker_agent::contract::SharedPaths;

pub(super) fn bearer(root: &Path, attempt: Attempt) -> Result<String> {
    let directory = root.join("worker-credentials");
    if attempt.stage == Stage::Planned {
        private_dir(&directory)?;
    }
    require_dir(&directory)?;
    let path = directory.join(format!("{}.token", attempt.ticket.simple()));
    if attempt.stage == Stage::Planned && !path.try_exists()? {
        let value = new_capability_token();
        create(&path, value.as_bytes())?;
        File::open(&directory)?.sync_all()?;
    }
    let value = read_private(&path, 64).context("missing or invalid worker capability file")?;
    ensure!(
        value.len() == 64 && value.iter().all(u8::is_ascii_hexdigit),
        "invalid worker capability file"
    );
    Ok(String::from_utf8(value)?)
}

#[derive(Clone)]
pub(super) struct ShareEvidence {
    pub(super) paths: SharedPaths,
    pub(super) worker: Uuid,
    pub(super) nonce: Uuid,
}

pub(super) fn clear_bearer(root: &Path, attempt: Attempt) {
    let directory = root.join("worker-credentials");
    if require_dir(&directory).is_ok() {
        let path = directory.join(format!("{}.token", attempt.ticket.simple()));
        if read_private(&path, 64).is_ok() {
            let _ = fs::remove_file(path);
        }
    }
}

impl ShareEvidence {
    pub(super) fn prepare(&self) -> Result<()> {
        for marker in self.entries() {
            marker.prepare()?;
        }
        Ok(())
    }

    pub(super) fn verify(&self) -> Result<()> {
        for marker in self.entries() {
            marker
                .verify()
                .context("shared worker receipt was not visible locally")?;
        }
        Ok(())
    }

    pub(super) fn clear(&self) {
        for marker in self.entries() {
            marker.clear();
        }
    }

    fn entries(&self) -> [Witness; 2] {
        [&self.paths.worktree, &self.paths.common_dir]
            .map(|path| Witness::new(path, self.nonce, self.worker))
    }
}

fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => require_dir(path),
        Err(error) => Err(error.into()),
    }
}

fn require_dir(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o777 == 0o700,
        "expected a private directory"
    );
    Ok(())
}

fn create(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn read_private(path: &Path, max: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o777 == 0o600,
        "invalid worker state file"
    );
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "worker state file exceeded its limit");
    Ok(bytes)
}
