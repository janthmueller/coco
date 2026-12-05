//! Restore into the isolated staging repository or an explicitly mapped
//! new detached worktree. No checkout filters or project hooks run.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use super::super::{GitRepository, WorktreePlan};
use super::{
    Git, GitError, WorktreeMode, check_move_file_sizes, index_entries, unsupported,
    working_files_match,
};
use crate::transfer_archive::{Archive, FileBytes};
use crate::transfer_files::FileLayout;

type WorkingFiles<'a> = BTreeMap<&'a str, Option<FileBytes<'a>>>;

impl Git {
    pub(crate) fn inspect_source_cleanup(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        archive: &Archive<'_>,
    ) -> Result<super::super::WorktreeRetirementObservation, GitError> {
        let mode = archive.header.worktree_mode;
        let branch = archive.header.branch.as_deref();
        let binding = self.transfer_worktree(repository, cwd, mode, branch)?;
        let (index, paths) = self.move_working_paths(&binding.path, &binding.head_sha)?;
        if binding.head_sha != archive.header.head
            || index != archive.index
            || !working_files_match(
                &binding.path,
                &paths,
                archive.files.iter().map(|(&name, file)| {
                    (
                        name,
                        file.as_ref()
                            .map(|sealed| (sealed.bytes, sealed.executable)),
                    )
                }),
            )?
        {
            return Err(unsupported(
                "source files or Git state changed after transfer",
            ));
        }
        let mut available = archive.files.values().filter(|file| file.is_some()).count();
        count_working_files(cwd, true, &mut available, 0)?;
        if available != 0 {
            return Err(unsupported("source files changed during cleanup checks"));
        }
        reject_checkout_mounts(cwd)?;
        let observation = self.observe_worktree_retirement(repository, cwd, mode, branch)?;
        if observation.binding != binding
            || observation.ignored_file_count != 0
            || observation.lock_reason.is_some()
        {
            return Err(unsupported(
                "source checkout is locked, changed, or has uncopied files",
            ));
        }
        Ok(observation)
    }

    /// Install objects into the explicitly mapped repository and create an
    /// empty detached worktree. No existing ref or checkout is updated.
    pub(crate) fn prepare_linked_transfer(
        &self,
        repository: &GitRepository,
        plan: &WorktreePlan,
        archive: &Archive<'_>,
    ) -> Result<(), GitError> {
        if plan.mode != WorktreeMode::Detached || plan.base_sha != archive.header.head {
            return Err(unsupported("invalid detached transfer plan"));
        }
        match plan.path.symlink_metadata() {
            Ok(_) => return Err(GitError::DestinationExists(plan.path.clone())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(source) => return Err(io(&plan.path, source)),
        }
        require_file_coverage(archive.index, &archive.files, plan.base_sha.len(), true)?;
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        git.transfer_output(
            &repository.root_path,
            &["-c", "core.fsync=all", "index-pack", "--strict", "--stdin"],
            Some(archive.pack),
        )?;
        let path = plan
            .path
            .to_str()
            .ok_or_else(|| unsupported("non-UTF-8 destination checkout"))?;
        git.transfer_output(
            &repository.root_path,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsync=all",
                "worktree",
                "add",
                "--no-checkout",
                "--detach",
                "--",
                path,
                &plan.base_sha,
            ],
            None,
        )?;
        git.verify_worktree(repository, &plan.path, WorktreeMode::Detached, None)?;
        Ok(())
    }

    pub(crate) fn write_linked_transfer(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        archive: &Archive<'_>,
    ) -> Result<(), GitError> {
        self.verify_worktree(repository, cwd, WorktreeMode::Detached, None)?;
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        git.transfer_output(
            cwd,
            &["-c", "core.fsync=all", "update-index", "-z", "--index-info"],
            Some(archive.index),
        )?;
        restore_working_bytes(cwd, &archive.files, FileLayout::Strict)?;
        self.verify_mapped_transfer(repository, cwd, archive)
    }

    pub(crate) fn verify_mapped_transfer(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        archive: &Archive<'_>,
    ) -> Result<(), GitError> {
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        let binding = git.verify_worktree(repository, cwd, WorktreeMode::Detached, None)?;
        if binding.head_sha != archive.header.head
            || git.transfer_output(cwd, &["ls-files", "--stage", "-z"], None)? != archive.index
        {
            return Err(unsupported("the mapped Git commit or index changed"));
        }
        verify_working_bytes(cwd, &archive.files, FileLayout::Strict)?;
        // Even ignored additions change the mapped stage. Do not silently
        // turn another checkout's files into the destination runtime inputs.
        let expected = archive.files.values().filter(|file| file.is_some()).count();
        let mut available = expected;
        count_working_files(cwd, true, &mut available, 0)?;
        if available != 0 {
            return Err(unsupported("the mapped working files changed"));
        }
        Ok(())
    }

    pub(crate) fn check_transfer_anchor(
        &self,
        repository: &GitRepository,
        quarantine: &Path,
        anchor: &str,
        head: &str,
    ) -> Result<(), GitError> {
        self.require_local_transfer_anchor(repository, anchor)?;
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        git.require_transfer_ancestor(quarantine, anchor, head)
    }

    pub(crate) fn check_move_destination(
        &self,
        repository: &GitRepository,
        workspace: &str,
        anchor: &str,
    ) -> Result<(), GitError> {
        super::super::worktree::validate_workspace_name(workspace)?;
        self.require_local_transfer_anchor(repository, anchor)
    }

    pub(crate) fn check_move_source_checkout(
        &self,
        repository: &GitRepository,
        cwd: &Path,
        mode: WorktreeMode,
        branch: Option<&str>,
        anchor: &str,
    ) -> Result<(), GitError> {
        super::super::repository::validate_object_id(anchor)?;
        let binding = self.transfer_worktree(repository, cwd, mode, branch)?;
        self.require_transfer_ancestor(&binding.path, anchor, &binding.head_sha)?;
        self.require_no_ignored_move_files(&binding.path)?;
        let (_, paths) = self.move_working_paths(&binding.path, &binding.head_sha)?;
        check_move_file_sizes(&binding.path, paths)
    }

    fn require_local_transfer_anchor(
        &self,
        repository: &GitRepository,
        anchor: &str,
    ) -> Result<(), GitError> {
        super::super::repository::validate_object_id(anchor)?;
        let peeled = format!("{anchor}^{{commit}}");
        let exact = self.transfer_output(
            &repository.root_path,
            &["rev-parse", "--verify", "--end-of-options", &peeled],
            None,
        );
        if exact.is_ok_and(|output| output.strip_suffix(b"\n") == Some(anchor.as_bytes())) {
            return Ok(());
        }
        Err(unsupported(
            "the destination repository does not contain the exact Git anchor",
        ))
    }

    fn require_transfer_ancestor(
        &self,
        cwd: &Path,
        anchor: &str,
        head: &str,
    ) -> Result<(), GitError> {
        self.transfer_output(cwd, &["merge-base", "--is-ancestor", anchor, head], None)
            .map(|_| ())
            .map_err(|_| {
                unsupported("the selected Git anchor is not an ancestor of the source HEAD")
            })
    }

    pub(crate) fn restore_transfer_git(
        &self,
        cwd: &Path,
        archive: &Archive<'_>,
    ) -> Result<(), GitError> {
        if fs::read_dir(cwd)
            .map_err(|source| io(cwd, source))?
            .next()
            .is_some()
        {
            return Err(unsupported("the isolated target repository is not empty"));
        }
        let git = Git {
            isolated_config: true,
            ..self.clone()
        };
        let head = &archive.header.head;
        super::super::repository::validate_object_id(head)?;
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
                "--initial-branch=coco-staging",
                format,
            ],
            None,
        )?;
        git.transfer_output(
            cwd,
            &["index-pack", "--strict", "--stdin"],
            Some(archive.pack),
        )?;
        git.restore_transfer_head(cwd, archive)?;
        git.restore_raw_working_state(
            cwd,
            head,
            archive.index,
            &archive.files,
            true,
            FileLayout::Strict,
        )
    }

    pub(super) fn restore_raw_working_state(
        &self,
        cwd: &Path,
        head: &str,
        index: &[u8],
        files: &WorkingFiles<'_>,
        allow_untracked: bool,
        layout: FileLayout,
    ) -> Result<(), GitError> {
        require_file_coverage(index, files, head.len(), allow_untracked)?;
        if !index.is_empty() {
            self.transfer_output(cwd, &["update-index", "-z", "--index-info"], Some(index))?;
        }
        self.transfer_output(cwd, &["fsck", "--connectivity-only", "--no-reflogs"], None)?;
        if self.transfer_output(cwd, &["ls-files", "--stage", "-z"], None)? != index {
            return Err(unsupported(
                "the target index differs from the sealed index",
            ));
        }
        restore_working_bytes(cwd, files, layout)
    }

    fn restore_transfer_head(&self, cwd: &Path, archive: &Archive<'_>) -> Result<(), GitError> {
        let head = &archive.header.head;
        let commit = format!("{head}^{{commit}}");
        let resolved = self.transfer_output(
            cwd,
            &["rev-parse", "--verify", "--end-of-options", &commit],
            None,
        )?;
        if resolved != format!("{head}\n").as_bytes() {
            return Err(unsupported(
                "the target pack does not contain the sealed commit",
            ));
        }
        let zero = "0".repeat(head.len());
        match (
            archive.header.worktree_mode,
            archive.header.branch.as_deref(),
        ) {
            (WorktreeMode::Detached, None) => {
                self.transfer_output(
                    cwd,
                    &["update-ref", "--no-deref", "HEAD", head, &zero],
                    None,
                )?;
            }
            (WorktreeMode::NewBranch | WorktreeMode::ExistingBranch, Some(branch)) => {
                let reference = format!("refs/heads/{branch}");
                self.transfer_output(cwd, &["check-ref-format", &reference], None)?;
                self.transfer_output(cwd, &["update-ref", &reference, head, &zero], None)?;
                self.transfer_output(cwd, &["symbolic-ref", "HEAD", &reference], None)?;
            }
            _ => return Err(unsupported("the sealed branch and worktree mode disagree")),
        }
        Ok(())
    }
}

fn require_file_coverage(
    index: &[u8],
    files: &WorkingFiles<'_>,
    oid_len: usize,
    allow_untracked: bool,
) -> Result<(), GitError> {
    if !index.is_empty() && !index.ends_with(b"\0") {
        return Err(unsupported("the sealed Git index is incomplete"));
    }
    let paths: std::collections::BTreeSet<_> = index_entries(index, oid_len)?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    if paths.iter().any(|path| !files.contains_key(path.as_str()))
        || files
            .iter()
            .any(|(path, bytes)| (!allow_untracked || bytes.is_none()) && !paths.contains(*path))
    {
        return Err(unsupported("the index and working file records disagree"));
    }
    Ok(())
}

fn restore_working_bytes(
    cwd: &Path,
    files: &WorkingFiles<'_>,
    layout: FileLayout,
) -> Result<(), GitError> {
    for (&relative, expected) in files {
        let path = cwd.join(relative);
        if let Some(expected) = expected {
            let parent = path
                .parent()
                .ok_or_else(|| unsupported("working path has no parent"))?;
            fs::create_dir_all(parent).map_err(|source| io(parent, source))?;
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            options.mode(if expected.executable { 0o700 } else { 0o600 });
            let mut file = options.open(&path).map_err(|source| io(&path, source))?;
            file.write_all(expected.bytes)
                .map_err(|source| io(&path, source))?;
            file.sync_all().map_err(|source| io(&path, source))?;
            for directory in parent.ancestors().take_while(|path| path.starts_with(cwd)) {
                fs::File::open(directory)
                    .and_then(|open| open.sync_all())
                    .map_err(|source| io(directory, source))?;
            }
        }
    }
    verify_working_bytes(cwd, files, layout)
}

fn verify_working_bytes(
    cwd: &Path,
    files: &WorkingFiles<'_>,
    layout: FileLayout,
) -> Result<(), GitError> {
    for (&relative, expected) in files {
        let path = cwd.join(relative);
        let matches = crate::transfer_files::matches_with_layout(
            cwd,
            Path::new(relative),
            expected.as_ref().map(|file| (file.bytes, file.executable)),
            layout,
        )
        .map_err(|source| io(&path, source))?;
        if !matches {
            return Err(unsupported(
                "the target working files differ from the sealed copy",
            ));
        }
    }
    Ok(())
}

fn count_working_files(
    path: &Path,
    first: bool,
    available: &mut usize,
    depth: usize,
) -> Result<(), GitError> {
    if depth > 64 {
        return Err(unsupported("the mapped working directory is too deep"));
    }
    for entry in fs::read_dir(path).map_err(|source| io(path, source))? {
        let entry = entry.map_err(|source| io(path, source))?;
        if first && entry.file_name() == ".git" {
            continue;
        }
        let kind = entry.file_type().map_err(|source| io(path, source))?;
        if kind.is_dir() {
            count_working_files(&entry.path(), false, available, depth + 1)?;
        } else if !kind.is_file() || *available == 0 {
            return Err(unsupported(
                "the checkout contains files or entries not in the transferred snapshot",
            ));
        } else {
            *available -= 1;
        }
    }
    Ok(())
}

fn reject_checkout_mounts(cwd: &Path) -> Result<(), GitError> {
    if !cfg!(target_os = "linux") {
        return Err(unsupported(
            "source cleanup requires Linux mount observation",
        ));
    }
    let path = Path::new("/proc/self/mountinfo");
    let mounts = fs::read_to_string(path).map_err(|source| io(path, source))?;
    for line in mounts.lines() {
        let mount = line
            .split_ascii_whitespace()
            .nth(4)
            .ok_or_else(|| unsupported("could not verify checkout mounts"))?;
        let mount = mount
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        if Path::new(&mount).starts_with(cwd) {
            return Err(unsupported("source checkout contains a mounted filesystem"));
        }
    }
    Ok(())
}

fn io(path: &Path, source: std::io::Error) -> GitError {
    GitError::Io {
        path: path.to_owned(),
        source,
    }
}
