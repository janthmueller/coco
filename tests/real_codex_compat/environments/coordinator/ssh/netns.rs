//! Re-run one known test inside an unprivileged network namespace. The outer
//! test owns the real worker, its SSH listener, and cleanup on both sides.

use std::os::unix::fs::MetadataExt;

use super::*;

const OPT_IN: &str = "COCO_RUN_REMOTE_SSH_NETNS_PROOF";
const CHILD_ROOT: &str = "COCO_TEST_SSH_NETNS_ROOT";
const WORKER_NETNS: &str = "COCO_TEST_SSH_WORKER_NETNS";
const PROOF: &str = "netns-verified";

pub(super) fn selected() -> bool {
    env::var(OPT_IN).as_deref() == Ok("1")
}

pub(super) fn child_isolated() -> bool {
    env::var_os(CHILD_ROOT).is_some()
}

pub(super) async fn child_root() -> Result<Option<PathBuf>> {
    let Some(path) = env::var_os(CHILD_ROOT) else {
        return Ok(None);
    };
    let root = PathBuf::from(path);
    let worker = expected_worker_namespace().context("namespace fixture has no worker identity")?;
    let temporary = env::temp_dir().canonicalize()?;
    let metadata = root.symlink_metadata()?;
    ensure!(
        selected()
            && root.parent() == Some(temporary.as_path())
            && root
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("coco-ssh-"))
            && metadata.is_dir()
            && metadata.mode() & 0o777 == 0o700
            && metadata.uid() == fs::metadata("/proc/self")?.uid()
            && namespace()? != worker,
        "invalid disposable coordinator network fixture"
    );
    let port: u16 = fs::read_to_string(root.join("openssh/port"))?.parse()?;
    ensure!(
        timeout(
            Duration::from_secs(1),
            TcpStream::connect(("127.0.0.1", port))
        )
        .await?
        .is_err(),
        "worker's loopback SSH port is visible from the coordinator"
    );
    Ok(Some(root))
}

pub(super) async fn run(
    root: &Path,
    shared: &Path,
    qualified: &str,
    test: &str,
    scenario_budget: Duration,
) -> Result<()> {
    let scope = format!(
        "coco-ssh-netns-test-{}.scope",
        uuid::Uuid::new_v4().simple()
    );
    let log = root.join("netns.log");
    let stdout = fs::File::create(&log)?;
    let mut command = host::mount_namespace(root, shared);
    command
        .args(["--unshare-net", "--"])
        .arg(env::current_exe()?)
        .args([
            "--exact",
            qualified,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]);
    let mut runner = Command::new("systemd-run");
    runner
        .args([
            "--user",
            "--scope",
            "--collect",
            "--quiet",
            "--unit",
            &scope,
            "--",
        ])
        .arg(command.as_std().get_program())
        .args(command.as_std().get_args())
        .env(CHILD_ROOT, root)
        .env(WORKER_NETNS, namespace()?)
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stdout))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // Leave time for the child to start and shut down its daemon as well.
    let result = timeout(scenario_budget + Duration::from_secs(25), runner.status()).await;
    let cleanup = stop_scope(&scope).await;
    let output = read_log(&log);
    let scenario = (|| {
        let status = result.with_context(|| format!("namespaced test timed out: {output}"))??;
        ensure!(status.success(), "namespaced test failed: {output}");
        ensure!(
            fs::read_to_string(root.join(PROOF))? == test,
            "isolated scenario did not run"
        );
        eprintln!("{output}");
        Ok(())
    })();
    match (scenario, cleanup) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("coordinator scope cleanup failed: {cleanup:#}")))
        }
    }
}

async fn stop_scope(scope: &str) -> Result<()> {
    // The id is unique to this invocation. A collected scope has already
    // exited; otherwise reap everything in this test's coordinator scope.
    let stopped = timeout(
        Duration::from_secs(8),
        Command::new("systemctl")
            .args(["--user", "stop", scope])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if stopped.status.success() {
        return Ok(());
    }
    let remaining = timeout(
        Duration::from_secs(8),
        Command::new("systemctl")
            .args(["--user", "show", "--value", "--property=LoadState", scope])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        remaining.stdout == b"not-found\n",
        "could not clean up test scope {scope}"
    );
    Ok(())
}

fn namespace() -> Result<PathBuf> {
    Ok(fs::read_link("/proc/self/ns/net")?)
}

fn expected_worker_namespace() -> Option<PathBuf> {
    env::var_os(WORKER_NETNS).map(PathBuf::from)
}

pub(super) fn verify_coordinator_namespace(root: &Path) -> Result<()> {
    if child_isolated() {
        let pid: u32 = fs::read_to_string(root.join("coordinator.pid"))?
            .trim()
            .parse()?;
        ensure!(pid > 1, "invalid fixture coordinator pid");
        ensure!(
            fs::read_link(format!("/proc/{pid}/ns/net"))? == namespace()?,
            "CoCo did not inherit the isolated coordinator network"
        );
    }
    Ok(())
}

pub(super) fn verify_worker_namespace(observed: &Path) -> Result<()> {
    if let Some(expected) = expected_worker_namespace() {
        ensure!(
            observed == expected && observed != namespace()?,
            "worker command did not run in the separate worker network namespace"
        );
    }
    Ok(())
}

pub(super) fn confirm(root: &Path, test: &str) -> Result<()> {
    fs::write(root.join(PROOF), test)?;
    eprintln!("Verified real SSH and worker execution across distinct network namespaces.");
    Ok(())
}
