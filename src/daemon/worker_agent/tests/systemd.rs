use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};

use super::super::systemd::{
    Deadline, command, inspect_unit, populated, process_group_path, stop_scope, successful,
};
use super::{Attempt, FenceError, Ledger, Phase};

const OPT_IN: &str = "COCO_RUN_WORKER_FENCE_PROOF";
const HELPER: &str = "COCO_TEST_WORKER_FENCE_HELPER";
const HELPER_TEST: &str = "daemon::worker_agent::tests::systemd::owned_writer_subprocess";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const TIMEOUT: Duration = Duration::from_secs(8);

#[tokio::test]
#[ignore = "requires explicitly opted-in Linux systemd user cgroups; no model, Docker, or SSH"]
async fn worker_fence_rejects_late_launch_and_stops_a_separate_process_group() -> Result<()> {
    if env::var(OPT_IN).as_deref() != Ok("1") {
        eprintln!("Set {OPT_IN}=1 to exercise ephemeral test-only user services.");
        return Ok(());
    }
    ensure!(
        Path::new(CGROUP_ROOT).join("cgroup.controllers").is_file(),
        "cgroup v2 unavailable"
    );
    let directory = tempfile::Builder::new()
        .prefix("coco-worker-fence-")
        .tempdir()?;
    let root = directory.path().canonicalize()?;
    let db_path = root.join("worker.db");
    let ledger = Ledger::provision(&db_path)?;
    let first = Attempt::first(ledger.worker());
    let next = first.next();
    drop(ledger);

    let result = exercise(&root, first, next).await;
    let first_cleanup = stop_scope(&first.unit(), None).await;
    let next_cleanup = stop_scope(&next.unit(), None).await;
    first_cleanup.context("could not clean up the first owned test unit")?;
    next_cleanup.context("could not clean up the second owned test unit")?;
    result
}

async fn exercise(root: &Path, first: Attempt, next: Attempt) -> Result<()> {
    let db_path = root.join("worker.db");
    let mut worker = Ledger::open(&db_path, first.worker)?;
    worker.reserve(first)?;
    ensure!(
        inspect_unit(&first.unit()).await?.missing(),
        "first scope unexpectedly present"
    );
    worker
        .stop(first, |unit, group| async move {
            stop_scope(&unit, group.as_deref()).await
        })
        .await?;
    drop(worker);

    // Deliver a start after confirmed stop, as a fresh process under the
    // correct generation's actual cgroup. It must not reach writer launch.
    start_service(root, first).await?;
    let denied = wait_file(&root.join("denied-1")).await?;
    ensure!(
        denied == "Stopped\n",
        "late launch was not rejected from reopened state"
    );
    ensure!(
        !root.join("journal-1").exists(),
        "revoked start could write"
    );

    let mut worker = Ledger::open(&db_path, next.worker)?;
    ensure!(
        worker.state(first)? == Phase::Stopped,
        "stop receipt not durable"
    );
    worker.reserve(next)?;
    start_service(root, next).await?;
    let journal = root.join("journal-2");
    let before = wait_file(&journal).await?;
    let pid: u32 = before
        .strip_prefix("before:")
        .context("missing first write")?
        .trim()
        .parse()?;
    let cgroup = process_group_path(pid, &next.unit())?;
    let writer = process_status(pid)?.context("writer exited before stop")?;
    ensure!(populated(&cgroup)?, "descendant scope was not running");
    ensure!(
        writer.live && writer.group == pid,
        "live writer did not enter its own process group"
    );
    ensure!(
        worker.state(next)? == Phase::Admitted,
        "missing durable admission"
    );
    ensure!(matches!(
        worker
            .stop(first, |_, _| async {
                panic!("stale stop reached the supervisor")
            })
            .await,
        Err(FenceError::WrongGeneration)
    ));

    let observed_group = &cgroup;
    worker
        .stop(next, |unit, group| async move {
            ensure!(
                group.as_deref() == Some(observed_group),
                "durable cgroup differs from the live witness"
            );
            stop_scope(&unit, group.as_deref()).await
        })
        .await?;
    ensure!(!populated(&cgroup)?, "stopped cgroup still populated");
    ensure!(
        process_status(pid)?.is_none_or(|status| !status.live || status.started != writer.started),
        "the original writer escaped its cgroup"
    );
    fs::write(root.join("release"), "after stop\n")?;
    ensure!(
        fs::read_to_string(journal)? == before,
        "writer survived confirmed stop"
    );
    drop(worker);
    ensure!(
        Ledger::open(&db_path, next.worker)?.state(next)? == Phase::Stopped,
        "final stop receipt missing"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Helper {
    root: PathBuf,
    attempt: Attempt,
    write_only: bool,
}

async fn start_service(root: &Path, attempt: Attempt) -> Result<()> {
    let input = serde_json::to_string(&Helper {
        root: root.to_owned(),
        attempt,
        write_only: false,
    })?;
    let output = command("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--property=KillMode=control-group",
            "--property=SendSIGKILL=yes",
            "--property=TimeoutStopSec=2s",
            "--property=RuntimeMaxSec=18s",
            "--property=Restart=no",
        ])
        .arg(format!("--unit={}", attempt.unit()))
        .arg(format!("--setenv={HELPER}={input}"))
        .arg("--")
        .arg(env::current_exe()?)
        .args(["--ignored", "--exact", HELPER_TEST, "--test-threads=1"])
        .output_with_deadline()
        .await?;
    successful(output, "start owned test service")
}

#[test]
#[ignore = "child of the isolated worker-fencing proof, not a stand-alone test"]
fn owned_writer_subprocess() -> Result<()> {
    let Ok(input) = env::var(HELPER) else {
        return Ok(());
    };
    let mut helper: Helper = serde_json::from_str(&input)?;
    let attempt = helper.attempt;
    ensure!(
        helper
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("coco-worker-fence-")),
        "not an owned test fixture directory"
    );
    let observed = process_group_path(std::process::id(), &attempt.unit())?;
    let mut worker = Ledger::open(&helper.root.join("worker.db"), attempt.worker)?;
    if helper.write_only {
        ensure!(
            worker.state(attempt)? == Phase::Admitted,
            "descendant has no admitted generation"
        );
        return gated_write(&helper);
    }
    let observed_unit = observed
        .file_name()
        .and_then(|name| name.to_str())
        .context("missing service name")?;
    ensure!(observed_unit == attempt.unit());
    match worker.admit_in_scope(attempt, &observed) {
        Err(FenceError::Phase(phase @ (Phase::Revoked | Phase::Stopped))) => {
            fs::write(
                helper.root.join(format!("denied-{}", attempt.generation)),
                format!("{phase:?}\n"),
            )?;
            return Ok(());
        }
        result => result?,
    }
    // Give the descendant a new POSIX process group. Cgroup membership, not
    // a PID snapshot or the parent's group, must determine stop completeness.
    use std::os::unix::process::CommandExt as _;
    helper.write_only = true;
    let status = std::process::Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", HELPER_TEST, "--test-threads=1"])
        .env(HELPER, serde_json::to_string(&helper)?)
        .process_group(0)
        .status()?;
    ensure!(status.success(), "owned descendant failed");
    Ok(())
}

fn gated_write(helper: &Helper) -> Result<()> {
    let path = helper
        .root
        .join(format!("journal-{}", helper.attempt.generation));
    let before = format!("before:{}\n", std::process::id());
    fs::write(&path, &before)?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if helper.root.join("release").is_file() {
            fs::write(&path, format!("{before}after\n"))?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("fixture gate timed out")
}

async fn wait_file(path: &Path) -> Result<String> {
    timeout(TIMEOUT, async {
        loop {
            match fs::read_to_string(path) {
                Ok(value) if value.ends_with('\n') => return Ok(value),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("fixture did not record {}", path.display()))?
}

struct ProcessStatus {
    group: u32,
    started: u64,
    live: bool,
}

fn process_status(pid: u32) -> Result<Option<ProcessStatus>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let (_, fields) = stat.rsplit_once(')').context("malformed proc stat")?;
    let fields: Vec<_> = fields.split_whitespace().collect();
    ensure!(fields.len() > 19, "incomplete proc stat");
    Ok(Some(ProcessStatus {
        group: fields[2].parse()?,
        started: fields[19].parse()?,
        live: !matches!(fields[0], "Z" | "X"),
    }))
}
