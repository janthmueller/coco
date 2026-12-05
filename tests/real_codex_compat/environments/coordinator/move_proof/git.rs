//! Deliberately synthetic Git transfer evidence: one private local branch,
//! two independent patches on the same file, one untracked and one ignored
//! sentinel. This is not a transfer format for arbitrary repositories.

use super::*;

const TRACKED: &str = "README.md";
const UNTRACKED: &str = "move-untracked.txt";
const IGNORED: &str = "move-ignored.txt";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    head: Vec<u8>,
    status: Vec<u8>,
    staged: Vec<u8>,
    unstaged: Vec<u8>,
    untracked: Vec<u8>,
}

impl Snapshot {
    fn read(cwd: &Path) -> Result<Self> {
        Ok(Self {
            head: git(cwd, &["rev-parse", "HEAD"])?,
            status: git(cwd, &["status", "--porcelain=v1", "-z"])?,
            staged: diff(cwd, true)?,
            unstaged: diff(cwd, false)?,
            untracked: fs::read(cwd.join(UNTRACKED))?,
        })
    }

    pub(super) fn assert_matches(&self, cwd: &Path) -> Result<()> {
        ensure!(
            *self == Self::read(cwd)?,
            "Git commit, index or working files changed in transfer"
        );
        Ok(())
    }
}

pub(super) fn prepare_repository(repo: &Path) -> Result<()> {
    fs::create_dir(repo)?;
    git(repo, &["init", "--initial-branch=main", "."])?;
    fs::write(repo.join(TRACKED), "Base readme\n")?;
    fs::write(repo.join(".gitignore"), format!("/{IGNORED}\n"))?;
    git(repo, &["add", TRACKED, ".gitignore"])?;
    commit(repo, "initial base")
}

pub(super) fn clone_base(source: &Path, dest: &Path) -> Result<()> {
    git(
        source,
        &[
            "clone",
            "--no-local",
            "--single-branch",
            "--branch",
            "main",
            ".",
            utf8(dest)?,
        ],
    )?;
    Ok(())
}

pub(super) fn seed_local_changes(cwd: &Path) -> Result<Snapshot> {
    fs::write(
        cwd.join(TRACKED),
        "Local commit, not present on the destination\n",
    )?;
    git(cwd, &["add", TRACKED])?;
    commit(cwd, "local-only workspace commit")?;
    fs::write(cwd.join(TRACKED), "Staged line\n")?;
    git(cwd, &["add", TRACKED])?;
    fs::write(cwd.join(TRACKED), "Staged line\nUnstaged line\n")?;
    fs::write(cwd.join(UNTRACKED), "Untracked fixture input\n")?;
    fs::write(cwd.join(IGNORED), "Do not copy this ignored file\n")?;
    let snapshot = Snapshot::read(cwd)?;
    ensure!(!snapshot.staged.is_empty() && !snapshot.unstaged.is_empty());
    Ok(snapshot)
}

pub(super) fn bring_branch(repo: &Path, source: &Path, scratch: &Path) -> Result<()> {
    let bundle = scratch.join("workspace.bundle");
    let branch = format!("refs/heads/{REMOTE}");
    let receive = format!("{branch}:{branch}");
    git(source, &["bundle", "create", utf8(&bundle)?, &branch])?;
    git(repo, &["fetch", "--no-tags", utf8(&bundle)?, &receive])?;
    Ok(())
}

pub(super) fn add_worktree(repo: &Path, target: &Path) -> Result<()> {
    git(repo, &["worktree", "add", utf8(target)?, REMOTE])?;
    Ok(())
}

pub(super) fn restore_dirty_state(source: &Path, target: &Path, scratch: &Path) -> Result<()> {
    let patch = scratch.join("local-changes.patch");
    fs::write(&patch, diff(source, true)?)?;
    git(target, &["apply", "--index", utf8(&patch)?])?;
    fs::write(&patch, diff(source, false)?)?;
    git(target, &["apply", utf8(&patch)?])?;
    fs::copy(source.join(UNTRACKED), target.join(UNTRACKED))?;
    ensure!(
        !target.join(IGNORED).exists(),
        "ignored file copied implicitly"
    );
    Ok(())
}

fn diff(cwd: &Path, staged: bool) -> Result<Vec<u8>> {
    let mut args = vec!["diff", "--binary", "--no-ext-diff", "--no-textconv"];
    if staged {
        args.push("--cached");
    }
    git(cwd, &args)
}

fn commit(cwd: &Path, message: &str) -> Result<()> {
    git(
        cwd,
        &[
            "-c",
            "user.name=CoCo Test",
            "-c",
            "user.email=coco@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
        ],
    )?;
    Ok(())
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("fixture path is not UTF-8")
}

pub(super) fn git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = std::process::Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "diff.autoRefreshIndex=false"])
        .args(args)
        .current_dir(cwd)
        .output()?;
    ensure!(
        output.status.success(),
        "fixture git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}
