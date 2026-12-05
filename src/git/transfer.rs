//! Read-only local transfer capture. Keep raw working bytes separate from
//! Git's staged objects, so clean/smudge filters are not needed.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use super::command::BoundedBytes;
use super::{Git, GitError, GitRepository, WorktreeBinding};
use crate::domain::WorktreeMode;
use crate::transfer_archive;
use crate::transfer_files::{self, CapturedFile, FileLayout, WorkingLimits};

mod repository;
mod restore;

pub(crate) use repository::{ImportChanges, ImportCheckout, ImportSnapshot};

const MAX_FILES: usize = 4096;
const MAX_PATH: usize = 4096;
const PREFIX: [&str; 9] = [
    "--no-lazy-fetch",
    "--no-replace-objects",
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "pack.threads=1",
    "-c",
    "core.hooksPath=/dev/null",
];

#[derive(PartialEq, Eq)]
pub(crate) struct TransferGitState {
    pub(crate) binding: WorktreeBinding,
    pub(crate) index: Vec<u8>,
    pub(crate) files: BTreeMap<String, Option<CapturedFile>>,
}

impl Git {
    pub(crate) fn inspect_transfer_git(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        mode: WorktreeMode,
        branch: Option<&str>,
    ) -> Result<TransferGitState, GitError> {
        let binding = self.transfer_worktree(repository, cwd, mode, branch)?;
        let (index, paths) = self.move_working_paths(&binding.path, &binding.head_sha)?;
        let files = read_working_files(
            &binding.path,
            paths,
            FileLayout::Strict,
            WorkingLimits::MOVE,
        )?;
        Ok(TransferGitState {
            binding,
            index,
            files,
        })
    }

    pub(crate) fn verify_transfer_git(
        &self,
        repository: &GitRepository,
        expected: &TransferGitState,
    ) -> Result<(), GitError> {
        let old = &expected.binding;
        let binding =
            self.transfer_worktree(repository, &old.path, old.mode, old.branch_name.as_deref())?;
        let (index, paths) = self.move_working_paths(&binding.path, &binding.head_sha)?;
        if binding != *old
            || index != expected.index
            || !working_files_match(
                &binding.path,
                &paths,
                expected.files.iter().map(|(name, file)| {
                    (
                        name.as_str(),
                        file.as_ref()
                            .map(|file| (file.bytes.as_slice(), file.executable)),
                    )
                }),
            )?
        {
            return Err(unsupported(
                "the source changed while its snapshot was being read",
            ));
        }
        Ok(())
    }

    fn transfer_worktree(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        mode: WorktreeMode,
        branch: Option<&str>,
    ) -> Result<WorktreeBinding, GitError> {
        let binding = self.verify_worktree(repository, cwd, mode, branch)?;
        if !self.discover(&binding.path)?.is_linked_worktree {
            return Err(unsupported("not a linked CoCo worktree"));
        }
        self.require_ordinary_transfer_git(&binding.path, repository, &binding.head_sha)?;
        Ok(binding)
    }

    fn move_working_paths(
        &self,
        cwd: &Path,
        head: &str,
    ) -> Result<(Vec<u8>, WorkingPaths), GitError> {
        self.working_paths(cwd, head, || {
            self.transfer_output(
                cwd,
                &["ls-files", "--others", "--exclude-standard", "-z"],
                None,
            )
        })
    }

    pub(crate) fn require_no_ignored_move_files(&self, cwd: &Path) -> Result<(), GitError> {
        let ignored = self.transfer_output(
            cwd,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "--no-empty-directory",
                "-z",
            ],
            None,
        )?;
        if !ignored.is_empty() {
            return Err(unsupported(
                "the source worktree contains ignored files; Move does not copy them. Store them outside the worktree before retrying",
            ));
        }
        Ok(())
    }

    fn capture_working_state(
        &self,
        cwd: &Path,
        head: &str,
        layout: FileLayout,
        untracked: impl FnOnce() -> Result<Vec<u8>, GitError>,
    ) -> Result<(Vec<u8>, WorkingCapture), GitError> {
        let (index, paths) = self.working_paths(cwd, head, untracked)?;
        Ok((
            index,
            read_working_files(cwd, paths, layout, WorkingLimits::REPO_IMPORT)?,
        ))
    }

    fn working_paths(
        &self,
        cwd: &Path,
        head: &str,
        untracked: impl FnOnce() -> Result<Vec<u8>, GitError>,
    ) -> Result<(Vec<u8>, WorkingPaths), GitError> {
        let index = self.transfer_output(cwd, &["ls-files", "--stage", "-z"], None)?;
        let mut paths = index_entries(&index, head.len())?
            .into_iter()
            .map(|(_, path)| (path, true))
            .collect::<BTreeMap<_, _>>();
        let flags = self.transfer_output(cwd, &["ls-files", "-v", "-z"], None)?;
        if split_nul(&flags).any(|record| !record.starts_with(b"H ")) {
            return Err(unsupported("sparse or assume-unchanged index entries"));
        }
        for name in split_nul(&untracked()?) {
            if paths.insert(utf8_path(name)?, false).is_some() {
                return Err(unsupported("working file listing changed during capture"));
            }
        }
        if paths.len() > MAX_FILES {
            return Err(unsupported("too many working files"));
        }
        Ok((index, paths))
    }

    pub(crate) fn pack_transfer_git(&self, state: &TransferGitState) -> Result<Vec<u8>, GitError> {
        let head = &state.binding.head_sha;
        super::repository::validate_object_id(head)?;
        let mut revisions = format!("{head}\n").into_bytes();
        for (oid, _) in index_entries(&state.index, head.len())? {
            revisions.extend_from_slice(oid.as_bytes());
            revisions.push(b'\n');
        }
        // Pack only HEAD's reachable graph and all stage-zero objects, not
        // unrelated refs/config or the rest of the object store.
        Git {
            capture_limit: transfer_archive::MAX_PACK,
            ..self.clone()
        }
        .pack_revisions(&state.binding.path, &revisions)
    }

    fn pack_revisions(&self, cwd: &Path, revisions: &[u8]) -> Result<Vec<u8>, GitError> {
        let pack = self.transfer_output(
            cwd,
            &["pack-objects", "--stdout", "--revs", "--delta-base-offset"],
            Some(revisions),
        )?;
        if !pack.starts_with(b"PACK") {
            return Err(unsupported("Git did not produce an object pack"));
        }
        Ok(pack)
    }

    fn require_ordinary_transfer_git(
        &self,
        cwd: &Path,
        repository: &GitRepository,
        head: &str,
    ) -> Result<(), GitError> {
        self.require_full_history(cwd, repository)?;
        let entries = self.transfer_output(cwd, &["ls-tree", "-r", "-z", head], None)?;
        if split_nul(&entries).any(|entry| entry.starts_with(b"160000 ")) {
            return Err(unsupported("submodules"));
        }
        let location = self.transfer_output(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
            None,
        )?;
        let location =
            std::str::from_utf8(&location).map_err(|_| unsupported("non-UTF-8 Git directory"))?;
        require_no_git_operation(Path::new(location.trim_end_matches('\n')))?;
        // Intent-to-add is invisible in stage-zero ls-files metadata alone.
        let staged = |intent| {
            self.transfer_output(
                cwd,
                &[
                    "diff",
                    "--cached",
                    "--raw",
                    "-z",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    intent,
                    head,
                    "--",
                ],
                None,
            )
        };
        if staged("--ita-visible-in-index")? != staged("--ita-invisible-in-index")? {
            return Err(unsupported("intent-to-add index entries"));
        }
        Ok(())
    }

    fn require_full_history(&self, cwd: &Path, repository: &GitRepository) -> Result<(), GitError> {
        if self.transfer_output(cwd, &["rev-parse", "--is-shallow-repository"], None)? != b"false\n"
            || repository
                .git_common_dir
                .join("info/grafts")
                .try_exists()
                .map_err(|source| GitError::Io {
                    path: repository.git_common_dir.clone(),
                    source,
                })?
        {
            return Err(unsupported("shallow or grafted history"));
        }
        Ok(())
    }

    fn transfer_output(
        &self,
        cwd: &Path,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, GitError> {
        let commands = PREFIX.into_iter().chain(args.iter().copied());
        let output = match input {
            Some(input) => self.run_with_input(cwd, "transfer-capture", commands, input)?,
            None => self.run(cwd, "transfer-capture", commands)?,
        };
        let BoundedBytes { bytes, .. } = output.stdout;
        Ok(bytes)
    }
}

fn require_no_git_operation(git_dir: &Path) -> Result<(), GitError> {
    for name in [
        "index.lock",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
    ] {
        let path = git_dir.join(name);
        match path.symlink_metadata() {
            Ok(_) => {
                return Err(unsupported(
                    "a Git operation or index update is in progress",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(source) => return Err(GitError::Io { path, source }),
        }
    }
    Ok(())
}

fn index_entries(index: &[u8], oid_bytes: usize) -> Result<Vec<(&str, String)>, GitError> {
    let mut entries = Vec::new();
    for line in split_nul(index) {
        if entries.len() == MAX_FILES {
            return Err(unsupported("too many index entries"));
        }
        let line = std::str::from_utf8(line).map_err(|_| unsupported("non-UTF-8 index path"))?;
        let (state, name) = line
            .split_once('\t')
            .ok_or_else(|| unsupported("invalid index entry"))?;
        let mut state = state.split(' ');
        let mode = state.next();
        let oid = state
            .next()
            .ok_or_else(|| unsupported("missing staged object"))?;
        if !matches!(mode, Some("100644" | "100755"))
            || state.next() != Some("0")
            || state.next().is_some()
            || oid.len() != oid_bytes
        {
            return Err(unsupported("unmerged, linked, or non-portable index entry"));
        }
        super::repository::validate_object_id(oid)?;
        entries.push((oid, utf8_path(name.as_bytes())?));
    }
    Ok(entries)
}

type WorkingPaths = BTreeMap<String, bool>;
type WorkingCapture = BTreeMap<String, Option<CapturedFile>>;

fn working_files_match<'a>(
    cwd: &Path,
    paths: &WorkingPaths,
    expected: impl ExactSizeIterator<Item = (&'a str, Option<(&'a [u8], bool)>)>,
) -> Result<bool, GitError> {
    if paths.len() != expected.len() {
        return Ok(false);
    }
    for (name, (expected_name, file)) in paths.keys().zip(expected) {
        if name != expected_name
            || !transfer_files::matches_with_layout(cwd, Path::new(name), file, FileLayout::Strict)
                .map_err(|source| GitError::Io {
                    path: cwd.join(name),
                    source,
                })?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn check_move_file_sizes(cwd: &Path, paths: WorkingPaths) -> Result<(), GitError> {
    let limits = WorkingLimits::MOVE;
    let mut remaining = limits.total as u64;
    for (name, tracked) in paths {
        let size = transfer_files::capture_file_size(cwd, Path::new(&name)).map_err(|source| {
            GitError::Io {
                path: cwd.join(&name),
                source,
            }
        })?;
        let size = match size {
            Some(size) => size,
            None if tracked => continue,
            None => {
                return Err(unsupported(
                    "an untracked file disappeared during the Move check",
                ));
            }
        };
        if size > limits.per_file as u64 {
            return Err(unsupported("a working file exceeds the 64 MiB Move limit"));
        }
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| unsupported("working files exceed the 256 MiB Move limit"))?;
    }
    Ok(())
}

fn read_working_files(
    cwd: &Path,
    paths: WorkingPaths,
    layout: FileLayout,
    limits: WorkingLimits,
) -> Result<WorkingCapture, GitError> {
    let mut remaining = limits.total;
    paths
        .into_iter()
        .map(|(name, tracked)| {
            let path = PathBuf::from(&name);
            let file = transfer_files::read_with_layout(
                cwd,
                &path,
                remaining.min(limits.per_file),
                layout,
            )
            .map_err(|source| GitError::Io {
                path: cwd.join(&path),
                source,
            })?;
            if let Some(file) = &file {
                remaining -= file.bytes.len();
            } else if !tracked {
                return Err(unsupported("an untracked file disappeared during capture"));
            }
            Ok((name, file))
        })
        .collect()
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
}

fn utf8_path(bytes: &[u8]) -> Result<String, GitError> {
    let path = std::str::from_utf8(bytes).map_err(|_| unsupported("non-UTF-8 working path"))?;
    if path.len() > MAX_PATH
        || path.contains(['\\', ':'])
        || path.split('/').count() > 64
        || path
            .split('/')
            .any(|name| matches!(name, "" | "." | "..") || name.eq_ignore_ascii_case(".git"))
    {
        return Err(unsupported("unsupported working path"));
    }
    Ok(path.to_owned())
}

fn unsupported(reason: &'static str) -> GitError {
    GitError::TransferState(reason)
}
