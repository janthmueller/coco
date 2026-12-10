//! Exact native App Server and worker agent; SSH is a local exec shim and all
//! model replies come from the isolated scripted provider.

use super::{provider::Provider, *};

#[path = "coordinator/first_jump.rs"]
mod first_jump;

#[path = "coordinator/move_proof.rs"]
mod move_proof;

#[path = "coordinator/ssh.rs"]
mod ssh;

const REMOTE: &str = "remote-fixture";
const LOCAL: &str = "local-fixture";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires COCO_RUN_REMOTE_ROUTE_PROOF=1, Linux user systemd and real Codex 0.171.0 or 0.175.0; no model"]
async fn coco_created_worker_and_local_workspaces_route_to_their_own_executors() -> Result<()> {
    if env::var("COCO_RUN_REMOTE_ROUTE_PROOF").as_deref() != Ok("1") || !selected_worker_contract()?
    {
        return Ok(());
    }
    let fixture = RoutedFixture::new().await?;
    let (paths, binary, repo, provider, log) = (
        &fixture.paths,
        &fixture.binary,
        &fixture.repo,
        &fixture.provider,
        &fixture.log,
    );
    let mut daemon = fixture.spawn_daemon()?;
    let result = async {
        wait_for_file(&paths.socket, &mut daemon, log).await?;
        timeout(
            Duration::from_secs(30),
            exercise(paths, binary, repo, provider),
        )
        .await
        .context("the routed native proof timed out")??;
        let attempt = saved_attempt(paths)?.context("missing attempt before restart")?;
        let thread =
            workspace_status_for(paths, binary, repo, REMOTE).await?["workspace"]["codexThreadId"]
                .as_str()
                .context("remote turn did not materialize its conversation")?
                .to_owned();
        stop_daemon(&mut daemon, log).await?;
        daemon = fixture.spawn_daemon()?;
        wait_for_file(&paths.socket, &mut daemon, log).await?;
        timeout(
            Duration::from_secs(50),
            verify_restarted(paths, binary, repo, provider, attempt, &thread),
        )
        .await
        .context("the recovery proof timed out")?
    }
    .await;
    fixture.finish(&mut daemon, result).await
}

struct RoutedFixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    paths: TestPaths,
    binary: PathBuf,
    repo: PathBuf,
    worker: PathBuf,
    log: PathBuf,
    provider: Provider,
}

impl RoutedFixture {
    async fn new() -> Result<Self> {
        let binary = fs::canonicalize(
            env::var_os(CODEX_BINARY_ENV).context("select the exact native Codex fixture")?,
        )?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let paths = TestPaths::new(&root);
        for directory in [&paths.home, &paths.codex_home, &paths.data_dir] {
            fs::create_dir(directory)?;
        }
        verify_codex_version(&binary, &paths).await?;
        let repo = root.join("repo");
        prepare_repository(&repo)?;
        fs::write(
            paths.codex_home.join("environments.toml"),
            "default='none'\ninclude_local=true\n",
        )?;
        let provider = Provider::start(&paths).await?;
        let worker = root.join("worker");
        let installation = provision(&worker).await?;
        fs::write(
            paths.home.join("workers.toml"),
            format!("[workers.fixture]\nssh = 'test-worker'\ninstallation_id = '{installation}'\n"),
        )?;
        let log = root.join("cocod-worker.log");
        Ok(Self {
            _directory: directory,
            root,
            paths,
            binary,
            repo,
            worker,
            log,
            provider,
        })
    }

    fn spawn_daemon(&self) -> Result<Child> {
        spawn_with_shim(
            &self.paths,
            &self.binary,
            &self.log,
            &self.worker,
            &self.root,
        )
    }

    async fn finish(&self, daemon: &mut Child, result: Result<()>) -> Result<()> {
        let worker_stop = cleanup_worker(&self.paths, &self.worker).await;
        let daemon_stop = stop_daemon(daemon, &self.log).await;
        result.with_context(|| format!("isolated CoCo log: {}", read_log(&self.log)))?;
        worker_stop?;
        daemon_stop?;
        self.provider.check()
    }
}

async fn exercise(
    paths: &TestPaths,
    binary: &Path,
    repo: &Path,
    provider: &Provider,
) -> Result<()> {
    run_cli(
        paths,
        binary,
        repo,
        &["create", REMOTE, "--worker", "fixture"],
    )
    .await?;
    ensure!(
        saved_attempt(paths)?.is_none(),
        "create started the worker eagerly"
    );
    send(paths, binary, repo, REMOTE, "actor:remote-worker", provider).await?;
    let attempt = saved_attempt(paths)?.context("remote start did not record an attempt")?;
    ensure!(
        attempt.1 == "registered",
        "remote start was not durably registered"
    );
    run_cli(paths, binary, repo, &["create", LOCAL]).await?;
    send(
        paths,
        binary,
        repo,
        LOCAL,
        "actor:coordinator-local",
        provider,
    )
    .await?;
    ensure!(
        saved_attempt(paths)? == Some(attempt.clone()),
        "local execution modified the remote attempt"
    );
    send(paths, binary, repo, REMOTE, "actor:remote-worker", provider).await?;
    ensure!(
        saved_attempt(paths)? == Some(attempt),
        "a second send changed the remote generation"
    );
    provider.check()
}

async fn verify_restarted(
    paths: &TestPaths,
    binary: &Path,
    repo: &Path,
    provider: &Provider,
    attempt: (Value, String),
    thread: &str,
) -> Result<()> {
    let count = provider.count();
    let blocked = run_cli(
        paths,
        binary,
        repo,
        &["send", REMOTE, "This stale send must not run", "--wait"],
    )
    .await;
    ensure!(
        blocked.is_err(),
        "cold remote writer was adopted automatically"
    );
    ensure!(
        provider.count() == count && saved_attempt(paths)? == Some(attempt.clone()),
        "blocked send modified the remote attempt or called the provider"
    );
    provider.check()?;
    send(
        paths,
        binary,
        repo,
        LOCAL,
        "actor:coordinator-local",
        provider,
    )
    .await?;
    run_cli(paths, binary, repo, &["close", REMOTE, "--yes"]).await?;
    ensure!(
        saved_attempt(paths)?.is_some_and(|(_, phase)| phase == "stopped"),
        "workspace closed without exact stop confirmation"
    );
    run_cli(paths, binary, repo, &["reopen", REMOTE]).await?;
    ensure!(
        saved_attempt(paths)?
            .is_some_and(|(identity, phase)| identity == attempt.0 && phase == "stopped"),
        "reopen is supposed to leave the stopped generation untouched until activation"
    );
    send(paths, binary, repo, REMOTE, "actor:remote-worker", provider).await?;
    let (new, phase) = saved_attempt(paths)?.context("resumed workspace has no attempt")?;
    ensure!(
        phase == "registered"
            && new["generation"].as_u64() == attempt.0["generation"].as_u64().map(|n| n + 1)
            && new["ticket"] != attempt.0["ticket"]
            && new["worker"] == attempt.0["worker"]
            && new["coordinator"] == attempt.0["coordinator"]
            && new["workspace"] == attempt.0["workspace"],
        "post-stop resume did not replace only the stopped worker generation"
    );
    let after = workspace_status_for(paths, binary, repo, REMOTE).await?;
    ensure!(
        after["workspace"]["codexThreadId"] == thread,
        "resume replaced the conversation"
    );
    let worktree = after["workspace"]["worktreePath"]
        .as_str()
        .context("missing resumed worktree")?;
    crate::tui::trust_projects(paths, &[repo, Path::new(worktree)])?;
    queue_routing_check(
        provider,
        "actor:remote-worker",
        "Worker TUI routing verified.",
    );
    crate::tui::verify_remote_worker_jump(paths, binary, repo, REMOTE).await?;
    ensure!(
        saved_attempt(paths)? == Some((new, phase)),
        "jump replaced the active worker"
    );
    run_cli(paths, binary, repo, &["close", REMOTE, "--yes"]).await?;
    provider.check()
}

async fn send(
    paths: &TestPaths,
    binary: &Path,
    repo: &Path,
    workspace: &str,
    actor: &str,
    provider: &Provider,
) -> Result<()> {
    queue_routing_check(provider, actor, "Isolated routing verified.");
    run_cli(
        paths,
        binary,
        repo,
        &[
            "send",
            workspace,
            "Verify the executor in the isolated fixture",
            "--wait",
        ],
    )
    .await?;
    provider.check()
}

fn queue_routing_check(provider: &Provider, actor: &str, completion: &str) {
    provider.push(provider::command("case \"$(cat /proc/self/cgroup)\" in *coco-worker-*) printf 'actor:remote-worker';; *) printf 'actor:coordinator-local';; esac"), None);
    provider.push(provider::text(completion), Some(actor.to_owned()));
}

async fn provision(worker: &Path) -> Result<String> {
    fs::create_dir(worker)?;
    fs::set_permissions(worker, fs::Permissions::from_mode(0o700))?;
    let output = Command::new(env!("CARGO_BIN_EXE_cocod"))
        .args(["--worker-mode", "provision"])
        .env("COCO_WORKER_STATE_DIR", worker)
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "isolated worker provisioning failed"
    );
    let reply: Value = serde_json::from_slice(&output.stdout)?;
    Ok(reply["worker"]
        .as_str()
        .context("missing worker installation")?
        .to_owned())
}

fn spawn_with_shim(
    paths: &TestPaths,
    binary: &Path,
    log: &Path,
    worker: &Path,
    root: &Path,
) -> Result<Child> {
    let shim = root.join("ssh");
    fs::write(
        &shim,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
[ "$#" -eq 3 ] && [ "$2" = test-worker ] || exit 64
case "$3" in
    'exec cocod --worker-mode request') exec "$COCO_TEST_WORKER_BIN" --worker-mode request ;;
    'exec cocod --worker-mode bridge') exec "$COCO_TEST_WORKER_BIN" --worker-mode bridge ;;
    *) exit 64 ;;
esac
"#,
    )?;
    fs::set_permissions(shim, fs::Permissions::from_mode(0o700))?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_cocod"));
    configure_daemon(&mut command, paths, binary, log, root, root)?;
    command
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn,coco::daemon::workers=debug")
        .env("COCO_WORKER_STATE_DIR", worker)
        .env("COCO_TEST_WORKER_BIN", env!("CARGO_BIN_EXE_cocod"))
        .spawn()
        .map_err(Into::into)
}

fn configure_daemon(
    command: &mut Command,
    paths: &TestPaths,
    binary: &Path,
    log: &Path,
    root: &Path,
    ssh_dir: &Path,
) -> Result<()> {
    paths.apply(command, binary);
    let existing = env::var_os("PATH").unwrap_or_default();
    let path =
        env::join_paths(std::iter::once(ssh_dir.to_owned()).chain(env::split_paths(&existing)))?;
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("CODEX_EXEC_SERVER_") {
            command.env_remove(name);
        }
    }
    command
        .env("PATH", path)
        .env("COCO_WORKSPACE_EXECUTION", "shared")
        .env("COCO_EXPERIMENTAL_REMOTE_WORKERS", "1")
        .env("COCO_HOOKS_PATH", root.join("hooks-absent.json"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("ENV")
        .env_remove("BASH_ENV")
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(log)?))
        .kill_on_drop(true);
    Ok(())
}

fn saved_attempt(paths: &TestPaths) -> Result<Option<(Value, String)>> {
    use rusqlite::OptionalExtension as _;
    if !paths.database.is_file() {
        return Ok(None);
    }
    let connection = rusqlite::Connection::open(&paths.database)?;
    let row: Option<(String, String, String)> = connection.query_row(
        "SELECT route.workspace_id, route.placement, route.attempt FROM workspace_worker_routes route
         JOIN workspaces w ON w.id = route.workspace_id WHERE w.name = ?1 AND route.attempt IS NOT NULL",
        [REMOTE], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((workspace, placement, attempt)) = row else {
        return Ok(None);
    };
    let placement: Value = serde_json::from_str(&placement)?;
    let attempt: Value = serde_json::from_str(&attempt)?;
    Ok(Some((
        json!({"workspace":workspace,"worker":placement["worker"],"coordinator":placement["coordinator"],"generation":attempt["generation"],"ticket":attempt["ticket"]}),
        attempt["stage"]
            .as_str()
            .context("missing remote phase")?
            .to_owned(),
    )))
}

async fn cleanup_worker(paths: &TestPaths, worker: &Path) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let Some((attempt, stage)) = saved_attempt(paths)? else {
        return Ok(());
    };
    if stage == "stopped" || stage == "planned" {
        return Ok(());
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_cocod"))
        .args(["--worker-mode", "request"])
        .env("COCO_WORKER_STATE_DIR", worker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let request = json!({"version":1,"id":uuid::Uuid::new_v4(),"worker":attempt["worker"],"action":{"type":"stop","attempt":attempt}});
    child
        .stdin
        .take()
        .context("missing cleanup input")?
        .write_all(&serde_json::to_vec(&request)?)
        .await?;
    let output = timeout(Duration::from_secs(16), child.wait_with_output()).await??;
    let reply: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        output.status.success() && reply["outcome"]["Ok"]["phase"] == "stopped",
        "isolated worker shutdown not confirmed"
    );
    Ok(())
}
