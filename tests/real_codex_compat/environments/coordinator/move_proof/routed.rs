//! Use CoCo's real target creation and jump paths. The stopped fixture's
//! database needs only a synthetic binding to the independently resumed ID.

use super::*;
use crate::tui::WorkerJump;

const CONTINUATION: &str = "Check the moved workspace on the selected worker";
const RESULT: &str = "Moved worktree verified on the selected worker.";
const WORKER_MARKER: &str = "moved-worktree-in-worker";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit move and worker-route opt-in, Linux user systemd, tmux and Codex 0.171.0 or 0.175.0; no model"]
async fn moved_context_jumps_and_runs_on_the_destination_worker() -> Result<()> {
    if env::var("COCO_RUN_WORKSPACE_MOVE_PROOF").as_deref() != Ok("1")
        || env::var("COCO_RUN_REMOTE_ROUTE_PROOF").as_deref() != Ok("1")
        || !selected_move_contract()?
    {
        return Ok(());
    }
    let fixture = MoveFixture::new().await?;
    let (source, destination, binary) = (&fixture.source, &fixture.destination, &fixture.binary);
    let capture = fixture.capture_branch().await?;
    let original_rollout = fs::read(&capture.rollout)?;

    let worker = fixture.root.join("workstation");
    prepare_worker(destination, &worker).await?;
    let target = reserve(destination, binary, &worker).await?;
    git::restore_dirty_state(&capture.bound.cwd, &target.cwd, &fixture.root)?;
    capture.git.assert_matches(&target.cwd)?;
    ensure!(capture.bound.cwd != target.cwd);

    copy_rollout(&source.paths, &destination.paths, &capture.rollout)?;
    check_native_resume(destination, binary, &capture, &target.cwd).await?;
    target.bind(&destination.paths, &capture.bound.id)?;
    routed_continuation(destination, binary, &worker, &target, &capture).await?;

    ensure!(
        fs::read(&capture.rollout)? == original_rollout,
        "source history changed after stop"
    );
    ensure!(
        source.provider.count() == 2,
        "destination used source inference"
    );
    capture.git.assert_matches(&capture.bound.cwd)?;
    capture.git.assert_matches(&target.cwd)?;
    source.provider.check()?;
    destination.provider.check()
}

async fn prepare_worker(destination: &Endpoint, worker: &Path) -> Result<()> {
    let installation = provision(worker).await?;
    fs::write(
        destination.paths.home.join("workers.toml"),
        format!("[workers.workstation]\nssh = 'test-worker'\ninstallation_id = '{installation}'\n"),
    )?;
    fs::write(
        destination.paths.codex_home.join("environments.toml"),
        "default='none'\ninclude_local=true\n",
    )?;
    Ok(())
}

struct PreparedTarget {
    id: String,
    cwd: PathBuf,
}

impl PreparedTarget {
    fn bind(&self, paths: &TestPaths, thread: &str) -> Result<()> {
        ensure!(
            !paths.socket.exists(),
            "fixture target daemon must be stopped"
        );
        let connection = rusqlite::Connection::open(&paths.database)?;
        let cwd = self.cwd.to_str().context("non-UTF-8 fixture cwd")?;
        let count = connection.execute(
            "UPDATE workspaces SET codex_thread_id = ?1
             WHERE id = ?2 AND worktree_path = ?3 AND codex_thread_id IS NULL
               AND lifecycle = 'ready' AND availability = 'open'",
            rusqlite::params![thread, self.id, cwd],
        )?;
        ensure!(
            count == 1,
            "fixture failed to bind the prepared target workspace"
        );
        Ok(())
    }
}

async fn reserve(destination: &Endpoint, binary: &Path, worker: &Path) -> Result<PreparedTarget> {
    let (paths, root, repo, log) = (
        &destination.paths,
        &destination.root,
        &destination.repo,
        &destination.log,
    );
    let mut daemon = spawn_with_shim(paths, binary, log, worker, root)?;
    let result = async {
        wait_for_file(&paths.socket, &mut daemon, log).await?;
        run_cli(
            paths,
            binary,
            repo,
            &[
                "create",
                REMOTE,
                "--checkout",
                REMOTE,
                "--worker",
                "workstation",
            ],
        )
        .await?;
        let status = workspace_status_for(paths, binary, repo, REMOTE).await?;
        let workspace = &status["workspace"];
        ensure!(workspace["codexThreadId"].is_null() && saved_attempt(paths)?.is_none());
        Ok::<_, anyhow::Error>(PreparedTarget {
            id: workspace["id"]
                .as_str()
                .context("missing fixture workspace ID")?
                .to_owned(),
            cwd: PathBuf::from(
                workspace["worktreePath"]
                    .as_str()
                    .context("missing worktree")?,
            ),
        })
    }
    .await;
    let stopped = stop_daemon(&mut daemon, log).await;
    let target =
        result.with_context(|| format!("target CoCo reservation log: {}", read_log(log)))?;
    stopped?;
    Ok(target)
}

async fn routed_continuation(
    destination: &Endpoint,
    binary: &Path,
    worker: &Path,
    target: &PreparedTarget,
    capture: &Capture,
) -> Result<()> {
    let (paths, log) = (&destination.paths, &destination.log);
    let mut daemon = spawn_with_shim(paths, binary, log, worker, &destination.root)?;
    let result = async {
        wait_for_file(&paths.socket, &mut daemon, log).await?;
        timeout(
            Duration::from_secs(100),
            jump(destination, binary, target, capture),
        )
        .await
        .context("moved workspace jump/turn proof timed out")?
    }
    .await;
    let worker_stop = cleanup_worker(paths, worker).await;
    let daemon_stop = stop_daemon(&mut daemon, log).await;
    let cleanup = worker_stop.and(daemon_stop);
    match (result, cleanup) {
        (Ok(()), result) => result,
        (Err(error), cleanup) => {
            let error = match cleanup {
                Ok(()) => error,
                Err(cleanup) => error.context(format!("fixture shutdown failed: {cleanup:#}")),
            };
            Err(error.context(format!("target CoCo log: {}", read_log(log))))
        }
    }
}

async fn jump(
    destination: &Endpoint,
    binary: &Path,
    target: &PreparedTarget,
    capture: &Capture,
) -> Result<()> {
    let (paths, repo, provider) = (&destination.paths, &destination.repo, &destination.provider);
    crate::tui::trust_projects(paths, &[repo, &target.cwd])?;
    let tui = WorkerJump::open_with_marker(
        paths,
        binary,
        repo,
        REMOTE,
        SECOND_ANSWER,
        Duration::from_secs(35),
    )
    .await?;
    ensure!(
        provider.count() == 0,
        "opening a moved thread used inference"
    );
    let (attempt, stage) = saved_attempt(paths)?.context("jump did not provision a worker")?;
    ensure!(attempt["workspace"] == target.id && stage == "registered");
    let ticket: uuid::Uuid = serde_json::from_value(attempt["ticket"].clone())?;
    provider.push(
        provider::command(&worker_assertions(&target.cwd, ticket)),
        None,
    );
    provider.push(provider::text(RESULT), Some(WORKER_MARKER.to_owned()));
    tui.send(CONTINUATION).await?;
    tui.wait_for_within(RESULT, Duration::from_secs(40)).await?;
    tui.close().await?;
    ensure!(
        provider.count() == 2,
        "unexpected continuation provider traffic"
    );
    provider.assert_first_request_messages(&[
        ("user", FIRST_INPUT),
        ("assistant", FIRST_ANSWER),
        ("user", SECOND_INPUT),
        ("assistant", SECOND_ANSWER),
        ("user", CONTINUATION),
    ])?;
    verify_continuation(paths, target, capture).await
}

fn worker_assertions(target: &Path, ticket: uuid::Uuid) -> String {
    format!(
        "set -e; case \"$(cat /proc/self/cgroup)\" in */coco-worker-*-{}.service) ;; *) exit 70;; esac; \
         test \"$(pwd -P)\" = {}; \
         test \"$(git show :README.md)\" = 'Staged line'; \
         grep -qxF 'Unstaged line' README.md; \
         grep -qxF 'Untracked fixture input' move-untracked.txt; \
         test ! -e move-ignored.txt; printf '{WORKER_MARKER}'",
        ticket.simple(),
        shell_word(target)
    )
}

async fn verify_continuation(
    paths: &TestPaths,
    target: &PreparedTarget,
    capture: &Capture,
) -> Result<()> {
    let mut server = RemoteAppServer::connect_with_capabilities(paths, true).await?;
    let result = server
        .request(
            "thread/read",
            json!({"threadId":capture.bound.id,"includeTurns":true}),
        )
        .await?;
    let thread = &result["thread"];
    ensure!(thread["id"] == capture.bound.id && thread["cwd"] == json!(target.cwd));
    let turns = thread["turns"]
        .as_array()
        .context("last read had no turns")?;
    let previous = capture.turns.as_array().context("source had no turns")?;
    ensure!(turns.len() == previous.len() + 1 && turns.starts_with(previous));
    let last = &turns[previous.len()];
    ensure!(last["status"] == "completed" && last["items"].to_string().contains(WORKER_MARKER));
    Ok(())
}
