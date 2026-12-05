//! Read-only inventory of existing local checkouts for repository import.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::super::super::{Git, GitError, GitRepository, repository::validate_object_id};
use super::ImportListing;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportCheckout {
    pub(crate) path: PathBuf,
    pub(crate) common_dir: PathBuf,
    pub(crate) head: String,
    pub(crate) branch: Option<String>,
}

impl ImportCheckout {
    pub(super) fn from_repository(
        repo: &GitRepository,
        head: String,
        branch: Option<String>,
    ) -> Self {
        Self {
            path: repo.root_path.clone(),
            common_dir: repo.git_common_dir.clone(),
            head,
            branch,
        }
    }
}

pub(crate) struct ImportChanges {
    pub(crate) tracked: bool,
    pub(crate) untracked: bool,
}

impl Git {
    pub(crate) fn import_checkouts(&self, seed: &Path) -> Result<Vec<ImportCheckout>> {
        let repo = match self.discover(seed) {
            Ok(repo) => repo,
            Err(GitError::NotAWorktree(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let listing = self.import_worktree_listing(&repo.root_path)?;
        let mut linked: Vec<_> = worktree_records(&listing)
            .filter_map(|record| listed_checkout(&repo, record))
            .filter(|checkout| checkout.path != repo.root_path)
            .collect();
        linked.sort_by(|left, right| left.path.cmp(&right.path));
        linked.dedup_by(|left, right| left.path == right.path);
        let (head, branch) = self.import_head(&repo.root_path)?;
        let current = ImportCheckout::from_repository(&repo, head, branch);
        Ok(std::iter::once(current).chain(linked).collect())
    }

    pub(crate) fn import_checkout(&self, path: &Path) -> Result<ImportCheckout> {
        let repo = self.discover(path)?;
        let (head, branch) = self.import_head(&repo.root_path)?;
        Ok(ImportCheckout::from_repository(&repo, head, branch))
    }

    pub(crate) fn import_changes(&self, path: &Path) -> Result<ImportChanges> {
        Ok(ImportChanges {
            tracked: self.import_has_tracked_changes(path)?,
            untracked: !self
                .list_import_files(path, ImportListing::UntrackedSummary)?
                .is_empty(),
        })
    }

    pub(super) fn import_repository_name(&self, repo: &GitRepository) -> Result<String> {
        if !repo.is_linked_worktree {
            return Ok(repo.display_name.clone());
        }
        let listing = self.import_worktree_listing(&repo.root_path)?;
        // Git lists the primary entry first, including for a bare repository.
        // Never use the selected linked worktree's directory as the repo name.
        let primary = worktree_records(&listing)
            .next()
            .and_then(listed_path)
            .context("could not find the repository's primary Git directory")?;
        let name = primary
            .file_name()
            .and_then(|name| name.to_str())
            .context("the primary Git directory has no usable name")?;
        Ok(name.to_owned())
    }

    fn import_worktree_listing(&self, cwd: &Path) -> Result<String> {
        let listing =
            self.transfer_output(cwd, &["worktree", "list", "--porcelain", "-z"], None)?;
        String::from_utf8(listing).context("Git returned non-UTF-8 checkout paths")
    }
}

fn worktree_records(listing: &str) -> impl Iterator<Item = &str> {
    listing.split("\0\0").filter(|record| !record.is_empty())
}

fn listed_path(record: &str) -> Option<&Path> {
    let path = Path::new(record.split('\0').next()?.strip_prefix("worktree ")?);
    path.is_absolute().then_some(path)
}

fn listed_checkout(repo: &GitRepository, record: &str) -> Option<ImportCheckout> {
    let path = listed_path(record)?.canonicalize().ok()?;
    if !path.is_dir()
        || record
            .split('\0')
            .any(|field| field == "bare" || field == "prunable" || field.starts_with("prunable "))
    {
        return None;
    }
    let head = record
        .split('\0')
        .find_map(|field| field.strip_prefix("HEAD "))?;
    validate_object_id(head).ok()?;
    if !head.bytes().any(|byte| byte != b'0') {
        return None;
    }
    let branch = record
        .split('\0')
        .find_map(|field| field.strip_prefix("branch refs/heads/"))
        .map(|name| format!("refs/heads/{name}"));
    if branch.is_some() == record.split('\0').any(|field| field == "detached") {
        return None;
    }
    Some(ImportCheckout {
        path,
        common_dir: repo.git_common_dir.clone(),
        head: head.to_owned(),
        branch,
    })
}
