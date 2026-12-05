use super::*;
use provider::Provider;

#[path = "compose/in_flight.rs"]
mod in_flight;
#[path = "compose/worker.rs"]
mod worker;
use worker::{Relay, Worker};

const COMPOSE_OPT_IN: &str = "COCO_RUN_COMPOSE_EXECUTOR_PROOF";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit Compose opt-in, local Docker/BusyBox and a static Codex 0.171.0 binary; no real model"]
async fn compose_executor_routes_tools_and_survives_app_server_restart() -> Result<()> {
    let Some(fixture) = ComposeFixture::prepare().await? else {
        return Ok(());
    };
    fixture.run(trial(&fixture)).await
}

struct ComposeFixture {
    _temporary: tempfile::TempDir,
    _worker_private: tempfile::TempDir,
    binary: PathBuf,
    paths: TestPaths,
    project: Project,
    worker: Worker,
}

impl ComposeFixture {
    async fn prepare() -> Result<Option<Self>> {
        if env::var(COMPOSE_OPT_IN).as_deref() != Ok("1") {
            eprintln!("Skipping local Compose worker proof; set {COMPOSE_OPT_IN}=1 to run it.");
            return Ok(None);
        }
        if !selected_contract()? {
            return Ok(None);
        }
        let binary = fs::canonicalize(
            env::var_os(CODEX_BINARY_ENV)
                .context("set an explicit container-compatible Codex binary")?,
        )?;
        let temporary = tempfile::tempdir()?;
        let root = fs::canonicalize(temporary.path())?;
        let paths = TestPaths::new(&root);
        for path in [&paths.home, &paths.codex_home, &paths.data_dir] {
            fs::create_dir_all(path)?;
        }
        verify_codex_version(&binary, &paths).await?;
        let project = Project::prepare(&paths, &root)?;
        // The host owns an empty decoy at the same absolute path. It is not mounted.
        let worker_private = tempfile::Builder::new()
            .prefix("coco-exec-proof-private-")
            .tempdir_in("/tmp")?;
        let worker = Worker::new(&root, &binary, &project.worktree, worker_private.path())?;
        Ok(Some(Self {
            _temporary: temporary,
            _worker_private: worker_private,
            binary,
            paths,
            project,
            worker,
        }))
    }

    async fn run(&self, scenario: impl std::future::Future<Output = Result<()>>) -> Result<()> {
        let result = timeout(COMPATIBILITY_TIMEOUT, async {
            self.worker.start().await?;
            scenario.await
        })
        .await
        .context("Compose execution-boundary trial timed out")
        .and_then(|result| result);
        let cleanup = self.worker.stop().await;
        match (result, cleanup) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => {
                Err(error.context(format!("test project cleanup also failed: {cleanup:#}")))
            }
        }
    }

    async fn connect(&self, label: &str) -> Result<(RealAppServer, Relay)> {
        let relay = self.worker.connect().await?;
        let mut server = RealAppServer::spawn_with_capabilities(
            &self.paths,
            &self.binary,
            &self.project.repository,
            label,
            true,
        )
        .await?;
        register(&mut server, &self.worker, &relay).await?;
        Ok((server, relay))
    }
}

struct Project {
    repository: PathBuf,
    worktree: PathBuf,
    fork_worktree: PathBuf,
    common_dir: PathBuf,
    central_only: PathBuf,
}

impl Project {
    fn prepare(paths: &TestPaths, root: &Path) -> Result<Self> {
        let repository = root.join("shared/repository");
        let worktree = root.join("shared/worker-worktree");
        let fork_worktree = root.join("shared/central-worktree");
        let common_dir = repository.join(".git");
        let central_only = paths.data_dir.join("central-identity");
        fs::create_dir_all(&repository)?;
        git(paths, &repository, &["init", "--initial-branch=main"])?;
        fs::write(repository.join("seed.txt"), "shared-git-content\n")?;
        git(paths, &repository, &["add", "seed.txt"])?;
        git(
            paths,
            &repository,
            &[
                "-c",
                "user.name=CoCo Test",
                "-c",
                "user.email=coco@example.invalid",
                "commit",
                "-m",
                "fixture",
            ],
        )?;
        for checkout in [&worktree, &fork_worktree] {
            git(
                paths,
                &repository,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    checkout.to_str().context("non-UTF-8 worktree path")?,
                ],
            )?;
            let detected = git(
                paths,
                checkout,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            ensure!(
                Path::new(detected.trim()) == common_dir,
                "unexpected Git common dir"
            );
        }
        fs::write(&central_only, "coordinator-private\n")?;
        Ok(Self {
            repository,
            worktree,
            fork_worktree,
            common_dir,
            central_only,
        })
    }
}

fn git(paths: &TestPaths, cwd: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("HOME", &paths.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.templateDir=",
        ])
        .args(args)
        .current_dir(cwd)
        .output()?;
    ensure!(
        output.status.success(),
        "private Git fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn trial(fixture: &ComposeFixture) -> Result<()> {
    let ComposeFixture {
        paths,
        project,
        worker,
        ..
    } = fixture;
    let identity = worker.instance_id().await?;
    verify_shared_paths(fixture).await?;
    let mut provider = Provider::start(paths).await?;
    let (mut server, relay) = fixture.connect("compose").await?;
    let selection = worker.selection();
    let thread = start_worker_thread(&mut server, worker).await?;
    let thread = thread.as_str();
    probe(&mut server, &mut provider, project, worker, thread, "first").await?;

    relay.disconnect().await?;
    status(&mut server, "disconnected").await?;
    ensure!(
        worker.instance_id().await? == identity,
        "transport loss replaced the worker"
    );
    server.stop().await?;

    let (mut server, relay) = fixture.connect("compose-restart").await?;
    resume_worker_thread(&mut server, worker, thread).await?;
    ensure!(
        provider.count() == 3,
        "resume/reselection unexpectedly invoked the provider"
    );
    ensure!(
        worker.read_private("first.patch").await? == "worker-patch:first\n",
        "worker state was not retained"
    );
    ensure!(
        worker.instance_id().await? == identity,
        "App Server restart replaced the worker"
    );
    probe(
        &mut server,
        &mut provider,
        project,
        worker,
        thread,
        "resumed",
    )
    .await?;
    verify_coordinator_fork(
        &mut server,
        &mut provider,
        project,
        worker,
        thread,
        &selection,
    )
    .await?;
    server.stop().await?;
    relay.disconnect().await?;
    ensure!(provider.count() == 8, "unexpected repeated scripted work");
    provider.check()
}

async fn verify_shared_paths(fixture: &ComposeFixture) -> Result<()> {
    let worker = &fixture.worker;
    ensure!(
        worker
            .sees_shared_directory(&fixture.project.worktree)
            .await?,
        "worktree is not shared"
    );
    ensure!(
        worker
            .sees_shared_directory(&fixture.project.common_dir)
            .await?,
        "Git common dir is not shared"
    );
    // The same absolute path exists in both namespaces, but the coordinator's
    // harmless challenge is not visible in the worker's private tmpfs copy.
    ensure!(worker.read_private("identity").await? == "worker-private\n");
    ensure!(
        !worker
            .sees_shared_directory(fixture._worker_private.path())
            .await?,
        "matching path alone passed as a shared directory"
    );
    Ok(())
}

async fn verify_coordinator_fork(
    server: &mut RealAppServer,
    provider: &mut Provider,
    project: &Project,
    worker: &Worker,
    parent: &str,
    parent_selection: &Value,
) -> Result<()> {
    let fork = server
        .request(
            "thread/fork",
            json!({"threadId":parent, "cwd":project.fork_worktree,
        "excludeTurns":true}),
        )
        .await?;
    let child = fork["thread"]["id"]
        .as_str()
        .context("missing fork thread id")?;
    ensure!(child != parent, "fork reused the parent thread identity");
    let selection = json!({"environmentId":"local", "cwd":project.fork_worktree,
        "runtimeWorkspaceRoots":[project.fork_worktree]});
    server
        .request(
            "thread/settings/update",
            json!({"threadId":child, "environments":[selection]}),
        )
        .await?;
    let command = format!(
        "set -eu; test ! -e {}; cat {}; grep -Fx shared-git-content seed.txt; printf '%s\\n' local-write >> fork.actor",
        shell_word(&worker.private_file("identity")),
        shell_word(&project.central_only)
    );
    provider.push(provider::command(&command), None);
    provider.push(
        provider::text("Fork proof complete."),
        Some("coordinator-private".into()),
    );
    complete_turn(
        server,
        provider,
        child,
        "Run the isolated coordinator fork proof.",
    )
    .await?;
    ensure!(
        fs::read_to_string(project.fork_worktree.join("fork.actor"))? == "local-write\n"
            && !project.worktree.join("fork.actor").exists()
            && !project.fork_worktree.join("first.actor").exists(),
        "fork shared the original worktree effects"
    );
    let original = server
        .request(
            "thread/read",
            json!({"threadId":parent, "includeTurns":false}),
        )
        .await?;
    ensure!(
        original["thread"]["environments"] == json!([parent_selection]),
        "fork changed parent selection"
    );
    Ok(())
}

async fn register(server: &mut RealAppServer, worker: &Worker, relay: &Relay) -> Result<()> {
    server
        .request("environment/add", worker.registration(relay))
        .await?;
    server
        .request(
            "environment/info",
            json!({"environmentId": "compose-worker"}),
        )
        .await?;
    status(server, "ready").await
}

async fn start_worker_thread(server: &mut RealAppServer, worker: &Worker) -> Result<String> {
    let started = server.request("thread/start", json!({"cwd": worker.cwd(), "model": MODEL,
        "environments": [worker.selection()], "approvalPolicy": "never", "sandbox": "danger-full-access",
        "historyMode": "paginated"})).await?;
    started["thread"]["id"]
        .as_str()
        .map(str::to_owned)
        .context("missing worker thread id")
}

async fn resume_worker_thread(
    server: &mut RealAppServer,
    worker: &Worker,
    thread: &str,
) -> Result<()> {
    let selection = worker.selection();
    server
        .request(
            "thread/resume",
            json!({"threadId":thread, "excludeTurns":true}),
        )
        .await?;
    server
        .request(
            "thread/settings/update",
            json!({"threadId":thread, "environments":[&selection]}),
        )
        .await?;
    let restored = server
        .request(
            "thread/read",
            json!({"threadId":thread, "includeTurns":false}),
        )
        .await?;
    ensure!(
        restored["thread"]["id"] == thread
            && restored["thread"]["environments"] == json!([selection]),
        "resume did not restore the exact thread and worker selection"
    );
    Ok(())
}

async fn status(server: &mut RealAppServer, expected: &str) -> Result<()> {
    let evidence = server
        .request(
            "environment/status",
            json!({"environmentId": "compose-worker"}),
        )
        .await?;
    ensure!(
        evidence["status"] == expected,
        "expected worker connection {expected}: {evidence}"
    );
    Ok(())
}

async fn probe(
    server: &mut RealAppServer,
    provider: &mut Provider,
    project: &Project,
    worker: &Worker,
    thread: &str,
    phase: &str,
) -> Result<()> {
    let patch_name = format!("{phase}.patch");
    let private_patch = worker.private_file(&patch_name);
    let command = format!(
        "set -eu; test ! -e {}; test -f {}; grep -Fx shared-git-content seed.txt; cat {}; printf '%s\\n' worker-write >> {}",
        shell_word(&project.central_only),
        shell_word(&project.common_dir.join("HEAD")),
        shell_word(&worker.private_file("identity")),
        shell_word(&PathBuf::from(format!("{phase}.actor"))),
    );
    provider.push(provider::command(&command), None);
    provider.push(json!({"type":"custom_tool_call", "call_id":"test", "name":"apply_patch",
        "input":format!("*** Begin Patch\n*** Add File: {}\n+worker-patch:{phase}\n*** End Patch", private_patch.display())}), Some("worker-private".into()));
    provider.push(
        provider::text("Worker proof complete."),
        Some(patch_name.clone()),
    );
    complete_turn(
        server,
        provider,
        thread,
        &format!("Run the isolated worker proof: {phase}."),
    )
    .await?;
    ensure!(
        worker.read_private(&patch_name).await? == format!("worker-patch:{phase}\n"),
        "patch did not reach the private worker filesystem"
    );
    ensure!(
        !private_patch.exists(),
        "worker-private patch appeared on the coordinator"
    );
    ensure!(
        fs::read_to_string(project.worktree.join(format!("{phase}.actor")))? == "worker-write\n",
        "shared write missing or duplicated"
    );
    Ok(())
}

async fn complete_turn(
    server: &mut RealAppServer,
    provider: &mut Provider,
    thread: &str,
    prompt: &str,
) -> Result<String> {
    let turn = start_turn(server, provider, thread, prompt).await?;
    let completed = provider
        .watch(server.wait_for_thread_notification("turn/completed", thread))
        .await?;
    ensure!(
        completed["params"]["turn"]["id"] == turn
            && completed["params"]["turn"]["status"] == "completed",
        "native turn did not complete: {completed}"
    );
    Ok(turn)
}

async fn start_turn(
    server: &mut RealAppServer,
    provider: &mut Provider,
    thread: &str,
    prompt: &str,
) -> Result<String> {
    let result = provider
        .watch(server.request(
            "turn/start",
            json!({"threadId": thread,
        "input":[{"type":"text", "text":prompt}]}),
        ))
        .await?;
    result["turn"]["id"]
        .as_str()
        .map(str::to_owned)
        .context("turn/start returned no ID")
}
