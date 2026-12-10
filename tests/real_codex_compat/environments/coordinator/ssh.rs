//! Real OpenSSH and a shared local bind mount. The provider, worker installation,
//! login, host key, repository and coordinator are isolated fixtures.

use super::*;

#[path = "ssh/host.rs"]
mod host;
#[path = "ssh/netns.rs"]
mod netns;
#[path = "ssh/reconnect.rs"]
mod reconnect;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit SSH opt-in, Linux user systemd, cgroup v2, bubblewrap, OpenSSH, tmux and Codex 0.171.0 or 0.175.0; no model"]
async fn real_ssh_worker_fences_tunnel_loss_during_jump() -> Result<()> {
    run_scenario(
        Scenario::Stop,
        "real_ssh_worker_fences_tunnel_loss_during_jump",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit SSH opt-in, Linux user systemd, cgroup v2, bubblewrap, OpenSSH and Codex 0.171.0 or 0.175.0; no model"]
async fn real_ssh_worker_reconnects_to_the_same_native_executor() -> Result<()> {
    run_scenario(
        Scenario::Reconnect(reconnect::Finish::AfterReconnect),
        "real_ssh_worker_reconnects_to_the_same_native_executor",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit SSH opt-in, Linux user systemd, cgroup v2, bubblewrap, OpenSSH and Codex 0.171.0 or 0.175.0; no model"]
async fn real_ssh_worker_reconnect_preserves_uncertainty_for_disconnected_exit() -> Result<()> {
    run_scenario(
        Scenario::Reconnect(reconnect::Finish::WhileDisconnected),
        "real_ssh_worker_reconnect_preserves_uncertainty_for_disconnected_exit",
    )
    .await
}

enum Scenario {
    Stop,
    Reconnect(reconnect::Finish),
}

impl Scenario {
    fn budget(&self) -> Duration {
        match self {
            // Includes a native TUI, two lost stop responses and a second
            // cold start. Those steps can exceed 50 seconds in a small VM.
            Self::Stop => Duration::from_secs(70),
            Self::Reconnect(_) => Duration::from_secs(50),
        }
    }
}

async fn run_scenario(scenario: Scenario, test: &str) -> Result<()> {
    if !(env::var("COCO_RUN_REMOTE_SSH_PROOF").as_deref() == Ok("1") || netns::selected())
        || !selected_worker_contract()?
    {
        return Ok(());
    }
    let binary =
        fs::canonicalize(env::var_os(CODEX_BINARY_ENV).context("select exact native Codex")?)?;
    if let Some(root) = netns::child_root().await? {
        run_controller(&root, binary, scenario).await?;
        return netns::confirm(&root, test);
    }
    let temporary = tempfile::Builder::new().prefix("coco-ssh-").tempdir()?;
    let root = temporary.path().canonicalize()?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let shared = root.join("shared");
    let worker = root.join("worker");
    let paths = fixture_paths(&root);
    let installation = prepare(&root, &paths).await?;
    verify_codex_version(&binary, &paths).await?;
    let host = host::Host::start(&root, &shared, &worker, &binary).await?;
    let result = async {
        host.peer.verify_login(&installation).await?;
        if netns::selected() {
            let module = module_path!()
                .split_once("::")
                .context("fixture has no module path")?
                .1;
            netns::run(
                &root,
                &shared,
                &format!("{module}::{test}"),
                test,
                scenario.budget(),
            )
            .await
        } else {
            run_controller(&root, binary, scenario).await
        }
    }
    .await;
    let stopped_worker = cleanup_worker(&paths, &worker).await;
    let stopped_ssh = host.stop().await;
    let cleanup = stopped_worker.and(stopped_ssh);
    match (result, cleanup) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("worker fixture cleanup failed: {cleanup:#}")))
        }
    }
}

async fn run_controller(root: &Path, binary: PathBuf, scenario: Scenario) -> Result<()> {
    let budget = scenario.budget();
    let fixture = Fixture::new(root, binary).await?;
    let host = host::Peer::new(root);
    let mut daemon = fixture.spawn_daemon(&host)?;
    let result = async {
        wait_for_file(&fixture.paths.socket, &mut daemon, &fixture.log).await?;
        netns::verify_coordinator_namespace(root)?;
        timeout(budget, async {
            match scenario {
                Scenario::Stop => fixture.exercise(&host).await,
                Scenario::Reconnect(finish) => reconnect::exercise(&fixture, &host, finish).await,
            }
        })
        .await
        .with_context(|| format!("real SSH lifecycle proof exceeded its {budget:?} budget"))?
    }
    .await;
    let stopped_daemon = fixture.stop_daemon(&mut daemon).await;
    result.with_context(|| format!("isolated daemon: {}", read_log(&fixture.log)))?;
    stopped_daemon?;
    fixture.provider.check()
}

fn fixture_paths(root: &Path) -> TestPaths {
    let mut paths = TestPaths::new(root);
    paths.worktrees = root.join("shared/worktrees");
    paths
}

async fn prepare(root: &Path, paths: &TestPaths) -> Result<String> {
    let shared = root.join("shared");
    for directory in [&paths.home, &paths.codex_home, &paths.data_dir, &shared] {
        fs::create_dir(directory)?;
    }
    prepare_repository(&shared.join("repo"))?;
    fs::write(
        paths.codex_home.join("environments.toml"),
        "default='none'\ninclude_local=true\n",
    )?;
    let installation = provision(&root.join("worker")).await?;
    fs::write(
        paths.home.join("workers.toml"),
        format!(
            "[workers.fixture]\nssh = '{}'\ninstallation_id = '{installation}'\n",
            host::ALIAS
        ),
    )?;
    Ok(installation)
}

struct Fixture {
    root: PathBuf,
    shared: PathBuf,
    paths: TestPaths,
    binary: PathBuf,
    repo: PathBuf,
    log: PathBuf,
    provider: Provider,
}

impl Fixture {
    async fn new(root: &Path, binary: PathBuf) -> Result<Self> {
        let shared = root.join("shared");
        let repo = shared.join("repo");
        let paths = fixture_paths(root);
        let provider = Provider::start(&paths).await?;
        let log = root.join("coordinator.log");
        Ok(Self {
            root: root.to_owned(),
            shared,
            paths,
            repo,
            log,
            binary,
            provider,
        })
    }

    fn spawn_daemon(&self, host: &host::Peer) -> Result<Child> {
        let mut command = if netns::child_isolated() {
            // The re-executed scenario already owns both namespace and bind
            // mount. No nested user-namespace mapping is needed.
            Command::new("/bin/sh")
        } else {
            let mut wrapped = host::mount_namespace(&self.root, &self.shared);
            wrapped.args(["--", "/bin/sh"]);
            wrapped
        };
        configure_daemon(
            &mut command,
            &self.paths,
            &self.binary,
            &self.log,
            &self.root,
            &host.directory,
        )?;
        command
            .env("TMPDIR", &self.root)
            .env("SQLITE_TMPDIR", &self.root)
            // Reconnect assertions match workspace_id fields in the captured log.
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "warn,coco::daemon::workers=debug")
            .args([
                "-ec",
                "mountpoint -q -- \"$1\"; printf '%s\\n' \"$$\" > \"$2\"; shift 2; exec \"$@\"",
                "coordinator-fixture",
            ])
            .arg(&self.shared)
            .arg(self.root.join("coordinator.pid"))
            .arg(env!("CARGO_BIN_EXE_cocod"));
        command
            .spawn()
            .context("start CoCo inside shared mount namespace")
    }

    async fn stop_daemon(&self, child: &mut Child) -> Result<()> {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "test coordinator already exited with {status}"
            );
            return Ok(());
        }
        let pid: u32 = fs::read_to_string(self.root.join("coordinator.pid"))?
            .trim()
            .parse()?;
        ensure!(pid > 1, "invalid fixture coordinator pid");
        let status = Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .await?;
        ensure!(status.success(), "could not interrupt the test coordinator");
        ensure!(
            timeout(Duration::from_secs(12), child.wait())
                .await??
                .success(),
            "test coordinator failed on shutdown"
        );
        Ok(())
    }

    async fn cli(&self, args: &[&str]) -> Result<Output> {
        run_cli(&self.paths, &self.binary, &self.repo, args).await
    }

    async fn exercise(&self, host: &host::Peer) -> Result<()> {
        exercise(&self.paths, &self.binary, &self.repo, &self.provider).await?;
        let before = saved_attempt(&self.paths)?.context("no registered SSH worker attempt")?;
        let healthy = self
            .cli(&["runtime", "stop", REMOTE, "--yes"])
            .await
            .expect_err("a healthy worker must not be stopped by recovery");
        ensure!(
            healthy.to_string().contains("RUNTIME_STOP_BLOCKED")
                && saved_attempt(&self.paths)?.as_ref() == Some(&before),
            "healthy generation changed: {healthy}"
        );
        let status = workspace_status_for(&self.paths, &self.binary, &self.repo, REMOTE).await?;
        let workspace = &status["workspace"];
        let thread = workspace["codexThreadId"]
            .as_str()
            .context("missing native thread")?;
        let worktree = Path::new(
            workspace["worktreePath"]
                .as_str()
                .context("missing worktree")?,
        );
        crate::tui::trust_projects(&self.paths, &[&self.repo, worktree])?;
        let tui =
            crate::tui::WorkerJump::open(&self.paths, &self.binary, &self.repo, REMOTE).await?;
        let writer = self.start_writer(&tui).await?;
        self.lose_tunnel(host, &tui, &before, &writer).await?;
        let kept = worktree.join("keep-through-runtime-recovery");
        // A scratch local edit must survive recovery and the next send.
        // The test removes just this file before its final ordinary close.
        fs::write(&kept, "local edit\n")?;
        self.stop_without_closing(host, &before, &writer).await?;
        self.resume_after_runtime_stop(before, thread, &kept).await
    }

    async fn stop_without_closing(
        &self,
        host: &host::Peer,
        before: &(Value, String),
        writer: &Writer,
    ) -> Result<()> {
        let blocked = self
            .cli(&["close", REMOTE, "--yes"])
            .await
            .expect_err("close bypassed the native background-terminal guard");
        ensure!(
            blocked.to_string().contains("running background terminal"),
            "unexpected close blocker: {blocked}"
        );
        ensure!(
            saved_attempt(&self.paths)?.as_ref() == Some(before),
            "a rejected close changed worker ownership"
        );
        self.cli(&["runtime", "stop", REMOTE, "--dry-run"]).await?;
        ensure!(
            fs::read_to_string(&writer.proc_file)? == writer.cgroup,
            "preview executed a stop"
        );
        self.stop_with_no_submission(host, before, writer).await?;
        host.control_fault(Some(host::ControlFault::LostReply))?;
        let lost_reply = self.cli(&["runtime", "stop", REMOTE, "--yes"]).await;
        host.control_fault(None)?;
        let lost_reply = lost_reply.expect_err("CoCo must not infer a stop from a lost reply");
        ensure!(
            lost_reply.to_string().contains("RUNTIME_STOP_UNCONFIRMED"),
            "unexpected failure: {lost_reply}"
        );
        ensure!(
            fs::read_to_string(&writer.proc_file).ok().as_ref() != Some(&writer.cgroup),
            "fixture did not lose the reply after stopping the writer"
        );
        ensure!(
            saved_attempt(&self.paths)?.as_ref() == Some(before),
            "an absent receipt changed the durable attempt"
        );
        ensure!(
            self.cli(&[
                "send",
                REMOTE,
                "Do not send without a stop receipt",
                "--wait"
            ])
            .await
            .is_err(),
            "lost reply authorized another generation"
        );
        self.provider.check()?;
        self.cli(&["runtime", "stop", REMOTE, "--yes"]).await?;
        ensure!(
            saved_attempt(&self.paths)? == Some((before.0.clone(), "stopped".into())),
            "runtime stop did not confirm the old exact attempt"
        );
        ensure!(
            fs::read_to_string(&writer.proc_file).ok().as_ref() != Some(&writer.cgroup),
            "old writer still exists after runtime stop"
        );
        fs::write(&writer.gate, "release only after exact stop\n")?;
        ensure!(
            !writer.late.exists(),
            "the old writer wrote after exact stop"
        );
        self.cli(&["runtime", "stop", REMOTE, "--yes"]).await?;
        Ok(())
    }

    async fn stop_with_no_submission(
        &self,
        host: &host::Peer,
        before: &(Value, String),
        writer: &Writer,
    ) -> Result<()> {
        host.control_fault(Some(host::ControlFault::NoSubmission))?;
        let unconfirmed = self.cli(&["runtime", "stop", REMOTE, "--yes"]).await;
        host.control_fault(None)?;
        ensure!(
            unconfirmed.is_err_and(|error| error.to_string().contains("RUNTIME_STOP_UNCONFIRMED"))
                && fs::read_to_string(&writer.proc_file)? == writer.cgroup
                && saved_attempt(&self.paths)?.as_ref() == Some(before),
            "a missing stop response did not preserve uncertainty"
        );
        // Transport is healthy again and the original executor is physically
        // alive. Only the retired local ownership must now prevent reconnect.
        host.bridge_available(true)?;
        ensure!(
            self.cli(&[
                "send",
                REMOTE,
                "Do not reconnect after an uncertain stop",
                "--wait"
            ])
            .await
            .is_err(),
            "a missing stop response let the old bridge reopen"
        );
        self.provider.check()
    }

    async fn start_writer(&self, tui: &crate::tui::WorkerJump) -> Result<Writer> {
        let marker = self.shared.join("writer.pid");
        let gate = self.shared.join("writer.release");
        let late = self.shared.join("writer.after");
        let namespace = self.shared.join("writer.netns");
        let script = format!(
            "set -eu; case \"$(cat /proc/self/cgroup)\" in *coco-worker-*) ;; *) exit 37 ;; esac; readlink /proc/self/ns/net > {}; printf '%s\\n' \"$$\" > {}; printf 'worker-writer-started\\n'; while [ ! -f {} ]; do sleep 0.1; done; printf 'late-write' > {}",
            shell_word(&namespace),
            shell_word(&marker),
            shell_word(&gate),
            shell_word(&late)
        );
        let command = format!("timeout 35 /bin/sh -c {}", shlex::try_quote(&script)?);
        self.provider
            .push(provider::command_with_yield(&command, 1000), None);
        self.provider.push(
            provider::text("SSH writer is held."),
            Some("worker-writer-started".into()),
        );
        tui.send("Start the held SSH fixture writer").await?;
        tui.wait_for("SSH writer is held.").await?;
        self.provider.check()?;
        let observed = fs::read_to_string(&namespace)?;
        netns::verify_worker_namespace(Path::new(observed.trim()))?;
        let pid: u32 = fs::read_to_string(marker)?.trim().parse()?;
        ensure!(pid > 1, "invalid fixture writer pid");
        let proc_file = PathBuf::from(format!("/proc/{pid}/cgroup"));
        let cgroup = fs::read_to_string(&proc_file)?;
        ensure!(
            cgroup.contains("coco-worker-"),
            "fixture writer is not in the worker scope"
        );
        Ok(Writer {
            proc_file,
            cgroup,
            gate,
            late,
        })
    }

    async fn lose_tunnel(
        &self,
        host: &host::Peer,
        tui: &crate::tui::WorkerJump,
        attempt: &(Value, String),
        writer: &Writer,
    ) -> Result<()> {
        let count = self.provider.count();
        host.bridge_available(false)?;
        host.cut_bridge().await?;
        timeout(Duration::from_secs(5), async {
            while !read_log(&self.log).contains("worker execution transport closed") {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .context("cocod did not observe loss of the real SSH transport")?;
        ensure!(
            fs::read_to_string(&writer.proc_file)? == writer.cgroup,
            "SSH loss stopped or replaced the old worker writer"
        );
        tui.send("No work is allowed on this closed SSH bridge")
            .await?;
        tui.wait_for_worker_loss().await?;
        ensure!(
            fs::read_to_string(&writer.proc_file)? == writer.cgroup,
            "leaving the TUI must not be mistaken for stopping the worker"
        );
        ensure!(
            self.cli(&["send", REMOTE, "No CLI work on a lost worker", "--wait"])
                .await
                .is_err(),
            "a new CoCo send used a lost worker bridge"
        );
        ensure!(
            self.cli(&["jump", REMOTE]).await.is_err(),
            "a new jump accepted a lost worker bridge"
        );
        ensure!(
            saved_attempt(&self.paths)?.as_ref() == Some(attempt),
            "transport loss changed the durable worker generation"
        );
        ensure!(
            self.provider.count() == count,
            "loss or a stale client started another native request"
        );
        self.provider.check()
    }

    async fn resume_after_runtime_stop(
        &self,
        before: (Value, String),
        thread: &str,
        kept: &Path,
    ) -> Result<()> {
        send(
            &self.paths,
            &self.binary,
            &self.repo,
            REMOTE,
            "actor:remote-worker",
            &self.provider,
        )
        .await?;
        let (after, stage) = saved_attempt(&self.paths)?.context("missing new worker attempt")?;
        ensure!(
            stage == "registered"
                && after["worker"] == before.0["worker"]
                && after["generation"].as_u64() == before.0["generation"].as_u64().map(|n| n + 1),
            "recovery did not replace the stopped generation on the same worker"
        );
        let current = workspace_status_for(&self.paths, &self.binary, &self.repo, REMOTE).await?;
        ensure!(
            current["workspace"]["codexThreadId"] == thread,
            "transport recovery replaced the native conversation"
        );
        ensure!(
            fs::read_to_string(kept)? == "local edit\n",
            "recovery removed local worktree data"
        );
        fs::remove_file(kept)?;
        self.cli(&["close", REMOTE, "--yes"]).await?;
        Ok(())
    }
}

struct Writer {
    proc_file: PathBuf,
    cgroup: String,
    gate: PathBuf,
    late: PathBuf,
}
