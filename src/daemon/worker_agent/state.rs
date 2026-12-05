//! Worker-local state. An ordinary control call never provisions it.

use std::env;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use super::ledger::Ledger;

pub(super) const ROOT: &str = "COCO_WORKER_STATE_DIR";
pub(super) const LEDGER: &str = "executor.db";
const CODEX_HOME: &str = "codex-home";
const DEFAULT_PARENTS: [&str; 3] = [".local", "share", "coco"];

struct Location {
    path: PathBuf,
    // Only the default can create intermediate directories.
    home: Option<PathBuf>,
}

impl Location {
    fn resolve() -> Result<Self> {
        if let Some(path) = env::var_os(ROOT) {
            let path = PathBuf::from(path);
            ensure!(
                path.is_absolute() && path.file_name().is_some(),
                "COCO_WORKER_STATE_DIR must name an absolute worker-local directory"
            );
            return Ok(Self { path, home: None });
        }
        let home = PathBuf::from(
            env::var_os("HOME").context("worker setup needs HOME or COCO_WORKER_STATE_DIR")?,
        );
        ensure!(home.is_absolute(), "worker HOME must be absolute");
        let home = home.canonicalize()?;
        let mut path = home.clone();
        for component in DEFAULT_PARENTS {
            path.push(component);
        }
        path.push("worker");
        Ok(Self {
            path,
            home: Some(home),
        })
    }

    fn checked_path(self) -> Result<PathBuf> {
        ensure!(
            self.path.canonicalize()? == self.path,
            "worker state needs a canonical directory"
        );
        require_private_directory(&self.path, "worker directory")?;
        Ok(self.path)
    }

    fn create_for_setup(self) -> Result<PathBuf> {
        match self.path.symlink_metadata() {
            Ok(_) => return self.checked_path(),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(home) = &self.home {
            let mut parent = home.clone();
            require_owned_parent(&parent)?;
            for component in DEFAULT_PARENTS {
                parent.push(component);
                make_directory(&parent)?;
                require_owned_parent(&parent)?;
            }
        } else {
            let parent = self
                .path
                .parent()
                .context("worker directory needs an existing parent")?;
            ensure!(
                parent.canonicalize()? == parent,
                "worker directory needs a canonical parent"
            );
        }
        make_directory(&self.path)?;
        self.checked_path()
    }
}

pub(super) fn existing_root() -> Result<PathBuf> {
    Location::resolve()?.checked_path()
}

pub(super) fn setup() -> Result<Uuid> {
    let root = Location::resolve()?.create_for_setup()?;
    let ledger = root.join(LEDGER);
    match ledger.symlink_metadata() {
        Ok(_) => {
            let id = read_identity(&ledger)?;
            require_private_directory(&root.join(CODEX_HOME), "worker Codex home")?;
            Ok(id)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            ensure!(
                fs::read_dir(&root)?.next().is_none(),
                "worker directory is not empty and the identity is missing; refusing to replace worker data"
            );
            prepare_codex_home(&root)?;
            Ok(Ledger::provision(&ledger)?.worker())
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn read_identity(path: &Path) -> Result<Uuid> {
    require_private_ledger(path)?;
    Ok(Ledger::read_identity(path)?)
}

pub(super) fn prepare_codex_home(root: &Path) -> Result<()> {
    let home = root.join(CODEX_HOME);
    make_directory(&home)?;
    require_private_directory(&home, "worker Codex home")
}

fn make_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            let parent = path.parent().context("worker directory needs a parent")?;
            fs::File::open(parent)?.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn require_owned_parent(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && owned(&metadata)? && metadata.permissions().mode() & 0o022 == 0,
        "default worker-state parents must be owned directories that others cannot write"
    );
    Ok(())
}

fn require_private_directory(path: &Path, description: &str) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && private(&metadata, 0o700)?,
        "{description} must be an owned private directory (0700)"
    );
    Ok(())
}

pub(super) fn require_private_ledger(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && private(&metadata, 0o600)?,
        "worker ledger must be an owned regular file (0600)"
    );
    Ok(())
}

fn owned(metadata: &Metadata) -> Result<bool> {
    Ok(metadata.uid() == fs::metadata("/proc/self")?.uid())
}

pub(super) fn private(metadata: &Metadata, mask: u32) -> Result<bool> {
    Ok(owned(metadata)? && metadata.permissions().mode() & 0o777 == mask)
}
