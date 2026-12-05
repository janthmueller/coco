//! Share evidence consists only of empty directories, invisible to Git.
//! It proves bidirectional visibility at one point in time, not isolation.

use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use uuid::Uuid;

pub(in crate::daemon) struct Witness {
    root: PathBuf,
    receipt: PathBuf,
}

impl Witness {
    pub(in crate::daemon) fn new(root: &Path, nonce: Uuid, worker: Uuid) -> Self {
        let root = root.join(format!(".coco-share-{}", nonce.simple()));
        let receipt = root.join(format!("seen-{}", worker.simple()));
        Self { root, receipt }
    }

    pub(in crate::daemon) fn prepare(&self) -> Result<()> {
        create_private_dir(&self.root)?;
        require_canonical(&self.root)?;
        create_private_dir(&self.challenge())
    }

    pub(in crate::daemon) fn check_challenge(&self) -> Result<()> {
        require_canonical(&self.root)?;
        require_private_dir(&self.challenge())
    }

    #[cfg(target_os = "linux")]
    pub(in crate::daemon) fn acknowledge(&self) -> Result<()> {
        self.check_challenge()?;
        create_private_dir(&self.receipt)
    }

    pub(in crate::daemon) fn verify(&self) -> Result<()> {
        self.check_challenge()?;
        require_private_dir(&self.receipt)
    }

    pub(in crate::daemon) fn clear(&self) {
        if self.check_challenge().is_ok() {
            // Never recurse. Unexpected files/entries remain untouched.
            let _ = fs::remove_dir(&self.receipt);
            let _ = fs::remove_dir(self.challenge());
            let _ = fs::remove_dir(&self.root);
        }
    }

    fn challenge(&self) -> PathBuf {
        self.root.join("challenge")
    }
}

fn require_canonical(path: &Path) -> Result<()> {
    require_private_dir(path)?;
    ensure!(
        path.canonicalize()? == path,
        "share witness is not canonical"
    );
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => require_private_dir(path),
        Err(error) => Err(error.into()),
    }
}

fn require_private_dir(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o777 == 0o700,
        "invalid share witness directory"
    );
    Ok(())
}
