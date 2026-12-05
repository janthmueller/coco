//! Git capture and restore for a client checkout, independently of Move.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::super::Git;
use super::super::command::ImportListing;
use super::{PREFIX, WorkingCapture, index_entries, split_nul, utf8_path};
#[cfg(any(test, target_os = "linux"))]
use crate::transfer_archive::repository::Archive;
use crate::transfer_archive::repository::{self, Carry, Header, Reference};
use crate::transfer_files::FileLayout;

mod checkout;
pub(crate) use checkout::{ImportChanges, ImportCheckout};
#[cfg(target_os = "linux")]
mod clone;

const MAX_CHECKOUT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHECKOUT_FILES: usize = 32_768;

pub(crate) struct ImportSnapshot {
    pub(crate) name: String,
    pub(crate) checkout: ImportCheckout,
    pub(crate) bytes: Vec<u8>,
    pub(crate) omitted: Vec<&'static str>,
}

impl Git {
    pub(crate) fn capture_repository_import(
        &self,
        source: &Path,
        carry: Carry,
    ) -> Result<ImportSnapshot> {
        if carry != Carry::Committed {
            ensure!(
                [
                    "GIT_DIR",
                    "GIT_COMMON_DIR",
                    "GIT_WORK_TREE",
                    "GIT_INDEX_FILE"
                ]
                .iter()
                .all(|key| std::env::var_os(key).is_none()),
                "unset Git checkout or index overrides before importing local changes"
            );
        }
        let repo = self.discover(source)?;
        let cwd = &repo.root_path;
        let header = self.import_header(cwd, carry)?;
        self.require_full_history(cwd, &repo)?;
        self.check_checkout_tree(cwd, &header.head, false)?;
        let working = || -> Result<(Vec<u8>, WorkingCapture)> {
            if carry == Carry::Committed {
                return Ok((Vec::new(), WorkingCapture::new()));
            }
            self.require_ordinary_transfer_git(cwd, &repo, &header.head)?;
            Ok(
                self.capture_working_state(cwd, &header.head, FileLayout::Replacements, || {
                    if carry == Carry::Dirty {
                        self.list_import_files(cwd, ImportListing::UntrackedFiles)
                    } else {
                        Ok(Vec::new())
                    }
                })?,
            )
        };
        let state = working()?;
        let mut revisions = format!("{}\n", header.head);
        for reference in &header.refs {
            revisions.push_str(&reference.oid);
            revisions.push('\n');
        }
        for (oid, _) in index_entries(&state.0, header.head.len())? {
            revisions.push_str(oid);
            revisions.push('\n');
        }
        let pack = Git {
            capture_limit: repository::MAX_PACK,
            ..self.clone()
        }
        .pack_revisions(cwd, revisions.as_bytes())?;
        let omitted = self.import_omissions(cwd, carry)?;
        ensure!(
            self.import_header(cwd, carry)? == header && working()? == state,
            "the checkout changed while preparing import; retry once Git and the files are stable"
        );
        Ok(ImportSnapshot {
            name: self.import_repository_name(&repo)?,
            checkout: ImportCheckout::from_repository(
                &repo,
                header.head.clone(),
                header.branch.clone(),
            ),
            bytes: repository::encode(&header, &pack, &state.0, &state.1)?,
            omitted,
        })
    }

    fn import_head(&self, cwd: &Path) -> Result<(String, Option<String>)> {
        let head = self
            .transfer_output(cwd, &["rev-parse", "--verify", "HEAD^{commit}"], None)
            .context("repository import requires a commit at HEAD")?;
        let head = std::str::from_utf8(&head)?
            .trim_end_matches('\n')
            .to_owned();
        let branch = self.execute(
            cwd,
            "repository-import",
            PREFIX
                .into_iter()
                .chain(["symbolic-ref", "--quiet", "HEAD"]),
        )?;
        let branch = match branch.status.code() {
            Some(0) => Some(
                String::from_utf8(branch.stdout.bytes)?
                    .trim_end_matches('\n')
                    .to_owned(),
            ),
            Some(1) => None,
            _ => anyhow::bail!("could not determine the branch at repository import HEAD"),
        };
        Ok((head, branch))
    }

    fn import_header(&self, cwd: &Path, carry: Carry) -> Result<Header> {
        let (head, branch) = self.import_head(cwd)?;
        let references = self.transfer_output(
            cwd,
            &[
                "for-each-ref",
                "--sort=refname",
                "--format=%(objectname)%09%(refname)%09%(symref)",
                "refs/heads",
                "refs/tags",
            ],
            None,
        )?;
        let lines = std::str::from_utf8(&references)?.lines();
        let mut refs = Vec::new();
        for line in lines {
            ensure!(
                refs.len() < repository::MAX_REFS,
                "too many local refs for import"
            );
            let mut fields = line.split('\t');
            let oid = fields.next().context("missing local object ID")?;
            let name = fields.next().context("missing local ref name")?;
            ensure!(
                fields.next() == Some("") && fields.next().is_none(),
                "cannot import symbolic or malformed refs"
            );
            refs.push(Reference {
                name: name.to_owned(),
                oid: oid.to_owned(),
            });
        }
        let header = Header {
            head,
            branch,
            refs,
            carry,
        };
        header.validate()?;
        Ok(header)
    }

    fn import_omissions(&self, cwd: &Path, carry: Carry) -> Result<Vec<&'static str>> {
        let mut omitted = Vec::new();
        if carry == Carry::Committed && self.import_has_tracked_changes(cwd)? {
            omitted.push("staged or unstaged tracked changes");
        }
        if carry != Carry::Dirty
            && !self
                .list_import_files(cwd, ImportListing::UntrackedSummary)?
                .is_empty()
        {
            omitted.push("untracked files");
        }
        if !self
            .list_import_files(cwd, ImportListing::IgnoredSummary)?
            .is_empty()
        {
            omitted.push("ignored files");
        }
        Ok(omitted)
    }

    fn import_has_tracked_changes(&self, cwd: &Path) -> Result<bool> {
        // Git status can otherwise run a configured clean filter. Keep the
        // tracked-change check independent of the effective exclude listing.
        let overrides = self.import_status_overrides(cwd)?;
        let status = self
            .run(
                cwd,
                "repository-import-status",
                PREFIX
                    .into_iter()
                    .chain(overrides.iter().map(String::as_str))
                    .chain([
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "--no-renames",
                        "--untracked-files=no",
                        "--ignore-submodules=all",
                    ]),
            )?
            .stdout
            .bytes;
        Ok(!status.is_empty())
    }

    fn import_status_overrides(&self, cwd: &Path) -> Result<Vec<String>> {
        let config = self.execute(
            cwd,
            "repository-import-filters",
            PREFIX.into_iter().chain([
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|process|required)$",
            ]),
        )?;
        ensure!(
            (config.status.success()
                || (config.status.code() == Some(1) && config.stdout.bytes.is_empty()))
                && !config.stdout.truncated
                && !config.stderr.truncated,
            "could not check local Git filters before import"
        );
        let mut overrides = Vec::new();
        for key in split_nul(&config.stdout.bytes) {
            let key = std::str::from_utf8(key)?;
            ensure!(
                key.starts_with("filter.")
                    && !key.contains('=')
                    && !key.chars().any(char::is_control)
                    && overrides.len() < 1024,
                "unsupported filter configuration for read-only repository import"
            );
            let value = if key.ends_with(".required") {
                "false"
            } else {
                ""
            };
            overrides.push("-c".to_owned());
            overrides.push(format!("{key}={value}"));
        }
        Ok(overrides)
    }

    fn check_checkout_tree(&self, cwd: &Path, head: &str, allow_gitlinks: bool) -> Result<()> {
        let tree = self.transfer_output(cwd, &["ls-tree", "-r", "-l", "-z", head], None)?;
        let mut remaining = MAX_CHECKOUT_BYTES;
        for (index, row) in split_nul(&tree).enumerate() {
            ensure!(
                index < MAX_CHECKOUT_FILES,
                "too many files at repository import HEAD"
            );
            let row = std::str::from_utf8(row)?;
            let (meta, path) = row.split_once('\t').context("invalid import tree entry")?;
            utf8_path(path.as_bytes())?;
            let mut fields = meta.split_ascii_whitespace();
            let (mode, kind, object) = (fields.next(), fields.next(), fields.next());
            if allow_gitlinks && mode == Some("160000") && kind == Some("commit") {
                continue; // A clone leaves submodules uninitialized, with no network access.
            }
            ensure!(
                matches!(mode, Some("100644" | "100755" | "120000"))
                    && kind == Some("blob")
                    && object.is_some(),
                "unsupported file type or submodule at HEAD"
            );
            let bytes = fields.next().context("missing Git blob size")?.parse()?;
            remaining = remaining
                .checked_sub(bytes)
                .context("repository checkout exceeds 256 MiB")?;
        }
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn restore_repository_import(
        &self,
        cwd: &Path,
        archive: &Archive<'_>,
    ) -> Result<()> {
        ensure!(
            std::fs::read_dir(cwd)?.next().is_none(),
            "repository import staging is not empty"
        );
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        let head = &archive.header.head;
        let format = if head.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        git.transfer_output(
            cwd,
            &[
                "init",
                "--quiet",
                "--template=",
                "--initial-branch=coco-import",
                format,
            ],
            None,
        )?;
        git.transfer_output(
            cwd,
            &[
                "-c",
                "core.fsync=all",
                "index-pack",
                "--threads=1",
                "--strict",
                "--stdin",
            ],
            Some(archive.pack),
        )?;
        let commit = format!("{head}^{{commit}}");
        let resolved = git.transfer_output(
            cwd,
            &["rev-parse", "--verify", "--end-of-options", &commit],
            None,
        )?;
        ensure!(
            resolved == format!("{head}\n").as_bytes(),
            "imported HEAD must be a commit"
        );
        git.check_checkout_tree(cwd, head, false)?;
        git.restore_import_refs(cwd, &archive.header)?;
        if archive.header.carry == Carry::Committed {
            git.materialize_committed_checkout(cwd, head)?;
        } else {
            git.restore_raw_working_state(
                cwd,
                head,
                archive.index,
                &archive.files,
                archive.header.carry == Carry::Dirty,
                FileLayout::Replacements,
            )?;
        }
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    fn materialize_committed_checkout(&self, cwd: &Path, head: &str) -> Result<()> {
        self.transfer_output(cwd, &["-c", "core.fsync=all", "read-tree", head], None)?;
        self.transfer_output(cwd, &["checkout-index", "--all", "--index"], None)?;
        self.transfer_output(cwd, &["diff-index", "--quiet", head, "--"], None)?;
        self.transfer_output(cwd, &["fsck", "--connectivity-only", "--no-reflogs"], None)?;
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    fn restore_import_refs(&self, cwd: &Path, header: &Header) -> Result<()> {
        use std::fmt::Write as _;
        let mut changes = String::new();
        for reference in &header.refs {
            // Header validation forbids whitespace, NUL and non-local refs.
            // Git itself checks ref syntax, object type and old state.
            writeln!(changes, "create {} {}", reference.name, reference.oid)?;
        }
        if !changes.is_empty() {
            self.transfer_output(
                cwd,
                &["-c", "core.fsync=all", "update-ref", "--stdin"],
                Some(changes.as_bytes()),
            )?;
        }
        match header.branch.as_deref() {
            Some(branch) => self.transfer_output(
                cwd,
                &["-c", "core.fsync=all", "symbolic-ref", "HEAD", branch],
                None,
            )?,
            // The isolated checkout starts with an unborn symbolic HEAD.
            // Replace that ref directly; it does not resolve to a previous oid.
            None => self.transfer_output(
                cwd,
                &[
                    "-c",
                    "core.fsync=all",
                    "update-ref",
                    "--no-deref",
                    "HEAD",
                    &header.head,
                ],
                None,
            )?,
        };
        Ok(())
    }
}
