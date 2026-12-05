//! Private adapter for provisioning an independent Git checkout on a Home.

use std::path::Path;

use anyhow::{Result, ensure};

use crate::git::Git;
pub(crate) use crate::git::{ImportChanges, ImportCheckout, ImportSnapshot};
pub(crate) use crate::transfer_archive::repository::Carry;
#[cfg(target_os = "linux")]
pub(crate) use crate::transfer_archive::repository::MAX_BYTES;

mod clone_source;
pub(crate) use clone_source::{CloneOrigin, CloneSource};

pub(crate) fn capture(path: &Path, carry: Carry) -> Result<ImportSnapshot> {
    let snapshot = Git::default().capture_repository_import(path, carry)?;
    validate_name(&snapshot.name)?;
    Ok(snapshot)
}

pub(crate) fn checkouts(seed: &Path) -> Result<Vec<ImportCheckout>> {
    Git::default().import_checkouts(seed)
}

pub(crate) fn checkout(path: &Path) -> Result<ImportCheckout> {
    Git::default().import_checkout(path)
}

pub(crate) fn changes(path: &Path) -> Result<ImportChanges> {
    Git::default().import_changes(path)
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !matches!(name, "" | "." | "..")
            && !name.eq_ignore_ascii_case(".git")
            && !name.starts_with(".coco-import-")
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "the checkout directory name must be at most 128 letters, digits, dots, hyphens or underscores"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
mod install;
#[cfg(target_os = "linux")]
pub(crate) use install::{Destination, Staged};
