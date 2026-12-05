//! Private, unregistered staging and an atomic no-replace publication.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::{RenameFlags, renameat_with};

use super::{CloneSource, validate_name};
use crate::git::Git;
use crate::transfer_archive::repository::Archive;
use crate::transfer_files::require_private_directory;

pub(crate) struct Destination {
    root: File,
    path: PathBuf,
    name: String,
}

impl Destination {
    pub(crate) fn open(root: &Path, name: String) -> Result<Self> {
        validate_name(&name)?;
        ensure!(
            root.is_absolute() && root.canonicalize()? == root,
            "repository import root must be an absolute, canonical directory"
        );
        require_private_directory(root)
            .context("repository import root must be a private directory (0700)")?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root)?;
        ensure!(
            directory.metadata()?.uid() == rustix::process::geteuid().as_raw(),
            "repository import root must be owned by the Home user"
        );
        let destination = Self {
            root: directory,
            path: root.join(&name),
            name,
        };
        destination.ensure_unoccupied()?;
        Ok(destination)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn stage(&self, bytes: &[u8]) -> Result<Staged> {
        let archive = Archive::parse(bytes)?;
        let staged = self.staging()?;
        let cwd = staged.checkout();
        fs::DirBuilder::new().mode(0o700).create(&cwd)?;
        Git::default().restore_repository_import(&cwd, &archive)?;
        Ok(staged)
    }

    pub(crate) async fn stage_clone(&self, source: &CloneSource) -> Result<Staged> {
        let staged = self.staging()?;
        let checkout = staged.checkout();
        fs::DirBuilder::new().mode(0o700).create(&checkout)?;
        let git = Git::default();
        git.fetch_repository_clone(&checkout, source.url()).await?;
        tokio::task::spawn_blocking(move || {
            git.finish_repository_clone(&checkout)?;
            Ok(staged)
        })
        .await?
    }

    fn staging(&self) -> Result<Staged> {
        self.ensure_unoccupied()?;
        Ok(Staged(
            tempfile::Builder::new()
                .prefix(".coco-import-")
                .tempdir_in(self.parent())?,
        ))
    }

    pub(crate) fn publish(&self, staged: Staged) -> Result<()> {
        self.ensure_unoccupied()?;
        renameat_with(
            File::open(staged.0.path())?,
            "checkout",
            &self.root,
            self.name.as_str(),
            RenameFlags::NOREPLACE,
        )
        .with_context(|| {
            format!(
                "could not publish checkout at {}; nothing was overwritten",
                self.path.display()
            )
        })?;
        Ok(())
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        self.root.sync_all()
    }

    fn ensure_unoccupied(&self) -> Result<()> {
        require_private_directory(self.parent())?;
        let original = self.root.metadata()?;
        let current = self.parent().symlink_metadata()?;
        ensure!(
            (original.dev(), original.ino()) == (current.dev(), current.ino()),
            "repository import root changed during transfer"
        );
        match self.path.symlink_metadata() {
            Ok(_) => anyhow::bail!(
                "repository import destination already exists: {}",
                self.path.display()
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn parent(&self) -> &Path {
        self.path.parent().expect("import destination has a root")
    }
}

pub(crate) struct Staged(tempfile::TempDir);

impl Staged {
    fn checkout(&self) -> PathBuf {
        self.0.path().join("checkout")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_occupied_path_is_never_replaced_by_a_staged_directory() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(
            root.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let destination = Destination::open(root.path(), "repo".to_owned()).unwrap();
        let directory = tempfile::tempdir_in(root.path()).unwrap();
        let staging_path = directory.path().to_owned();
        fs::create_dir(staging_path.join("checkout")).unwrap();
        fs::write(staging_path.join("checkout/new"), b"fixture").unwrap();
        fs::create_dir(destination.path()).unwrap();
        let error = destination.publish(Staged(directory)).unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert!(fs::read_dir(destination.path()).unwrap().next().is_none());
        assert!(!staging_path.exists());
    }

    #[test]
    fn symlink_destinations_and_invalid_names_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(
            root.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        std::os::unix::fs::symlink("missing", root.path().join("existing")).unwrap();
        for name in [
            "existing",
            ".",
            "..",
            "../other",
            ".git",
            ".coco-import-fixture",
            "escaped/repo",
        ] {
            assert!(
                Destination::open(root.path(), name.to_owned()).is_err(),
                "{name}"
            );
        }
    }
}
