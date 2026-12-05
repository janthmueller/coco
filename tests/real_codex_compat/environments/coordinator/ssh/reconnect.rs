//! The real coordinator owns reconnect. The fixture only breaks SSH and
//! observes the original native command and exact worker process.

#[path = "reconnect/writer.rs"]
mod writer;

use super::*;
use writer::{GatedWriter, Process, executor_process};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Finish {
    AfterReconnect,
    WhileDisconnected,
}

pub(super) async fn exercise(fixture: &Fixture, host: &host::Peer, finish: Finish) -> Result<()> {
    let target = Binding::start(fixture).await?;
    let mut app = RemoteAppServer::connect_with_capabilities(&fixture.paths, true).await?;
    request(
        &mut app,
        "thread/resume",
        json!({"threadId":target.thread,"excludeTurns":true}),
    )
    .await?;
    let (writer, old, turn, command) = start_writer(fixture, &mut app, &target).await?;
    let executor = executor_process(&fixture.binary, &old.group)?;
    let calls = fixture.provider.count();

    if finish == Finish::WhileDisconnected {
        host.bridge_available(false)?;
    }
    host.cut_bridge().await?;
    target
        .wait_log(fixture, "worker execution transport closed")
        .await?;
    old.verify()?;
    if finish == Finish::WhileDisconnected {
        wait_status(&mut app, &target.environment, "disconnected").await?;
        writer.release(&old).await?;
        ensure!(
            command_exit(&mut app, &target.thread, &turn, &command)
                .await?
                .is_none(),
            "the disconnected App Server reported an unobserved exit"
        );
        target
            .wait_log(fixture, "worker execution reconnect unconfirmed")
            .await?;
        host.bridge_available(true)?;
        target.verify_passive_reads(fixture, &mut app).await?;
    } else {
        // No test call to environment/info or a new turn triggers this
        // recovery. The same live owner observes loss on its current stream.
        target
            .wait_log(fixture, "worker execution transport restored")
            .await?;
        wait_status(&mut app, &target.environment, "ready").await?;
        let stop = fixture.cli(&["runtime", "stop", REMOTE, "--yes"]).await;
        ensure!(
            stop.is_err_and(|error| error.to_string().contains("RUNTIME_STOP_BLOCKED")),
            "checked stop retired an already restored worker"
        );
        old.verify()?;
        ensure!(
            command_exit(&mut app, &target.thread, &turn, &command)
                .await?
                .is_none(),
            "native readiness manufactured a command exit"
        );
        writer.release(&old).await?;
    }
    ensure!(
        fixture.provider.count() == calls,
        "reconnect prompted the provider again"
    );
    fixture.provider.check()?;

    send(
        &fixture.paths,
        &fixture.binary,
        &fixture.repo,
        REMOTE,
        "actor:remote-worker",
        &fixture.provider,
    )
    .await?;
    wait_status(&mut app, &target.environment, "ready").await?;
    writer.verify_once(&old)?;
    ensure!(
        executor_process(&fixture.binary, &old.group)? == executor,
        "new work replaced the executor process"
    );
    target.verify_control(fixture)?;
    let observed = command_exit(&mut app, &target.thread, &turn, &command).await?;
    ensure!(
        observed.is_none() || observed == Some(0),
        "native history disagreed with the original worker command"
    );
    eprintln!(
        "Original command: completed once on worker ({}); native exit receipt present = {}",
        if finish == Finish::AfterReconnect {
            "connected"
        } else {
            "disconnected"
        },
        observed.is_some()
    );
    timeout(Duration::from_secs(5), app.close(&target.thread))
        .await
        .context("could not close native proof client")?
}

async fn start_writer(
    fixture: &Fixture,
    app: &mut RemoteAppServer,
    target: &Binding,
) -> Result<(GatedWriter, Process, String, String)> {
    let writer = GatedWriter::new(&fixture.shared);
    fixture
        .provider
        .push(provider::command_with_yield(&writer.command()?, 1000), None);
    fixture.provider.push(
        provider::text("Original writer is waiting."),
        Some("original-writer-started".into()),
    );
    let turn = run_turn(app, target, "Start the controlled fixture writer").await?;
    fixture.provider.check()?;
    let process = writer.started()?;
    let command = native_command_id(app, &target.thread, &turn).await?;
    ensure!(
        command_exit(app, &target.thread, &turn, &command)
            .await?
            .is_none(),
        "gated writer already has a native exit receipt"
    );
    Ok((writer, process, turn, command))
}

struct Binding {
    thread: String,
    cwd: PathBuf,
    environment: String,
    attempt: (Value, String),
    workspace_id: String,
    coordinator: Vec<u8>,
    app_endpoint: Vec<u8>,
}

impl Binding {
    async fn start(fixture: &Fixture) -> Result<Self> {
        fixture
            .cli(&["create", REMOTE, "--worker", "fixture"])
            .await?;
        send(
            &fixture.paths,
            &fixture.binary,
            &fixture.repo,
            REMOTE,
            "actor:remote-worker",
            &fixture.provider,
        )
        .await?;
        let attempt =
            saved_attempt(&fixture.paths)?.context("missing registered worker attempt")?;
        ensure!(attempt.1 == "registered");
        let status =
            workspace_status_for(&fixture.paths, &fixture.binary, &fixture.repo, REMOTE).await?;
        let workspace = &status["workspace"];
        let ticket = attempt.0["ticket"]
            .as_str()
            .context("missing worker ticket")?
            .parse::<uuid::Uuid>()?;
        let workspace_id = attempt.0["workspace"]
            .as_str()
            .context("missing workspace identity")?
            .to_owned();
        let binding = Self {
            thread: workspace["codexThreadId"]
                .as_str()
                .context("missing native thread")?
                .to_owned(),
            cwd: PathBuf::from(
                workspace["worktreePath"]
                    .as_str()
                    .context("missing worktree")?,
            ),
            environment: format!("coco-remote-{}", ticket.simple()),
            attempt,
            workspace_id,
            coordinator: fs::read(fixture.root.join("coordinator.pid"))?,
            app_endpoint: fs::read(&fixture.paths.endpoint)?,
        };
        binding.verify_control(fixture)?;
        Ok(binding)
    }

    fn verify_control(&self, fixture: &Fixture) -> Result<()> {
        ensure!(
            saved_attempt(&fixture.paths)?.as_ref() == Some(&self.attempt),
            "reconnect changed the worker generation"
        );
        ensure!(
            fs::read(fixture.root.join("coordinator.pid"))? == self.coordinator
                && fs::read(&fixture.paths.endpoint)? == self.app_endpoint,
            "a control process was replaced"
        );
        let listeners = self.count_log(fixture, "worker execution bridge listening");
        ensure!(
            listeners == 1,
            "expected one bridge listening event for this workspace, found {listeners}"
        );
        Ok(())
    }

    async fn verify_passive_reads(
        &self,
        fixture: &Fixture,
        app: &mut RemoteAppServer,
    ) -> Result<()> {
        fixture.cli(&["status", REMOTE, "--json"]).await?;
        fixture
            .cli(&["runtime", "stop", REMOTE, "--dry-run"])
            .await?;
        wait_status(app, &self.environment, "disconnected").await?;
        ensure!(
            self.count_log(fixture, "worker execution transport restored") == 0
                && self.count_log(fixture, "worker execution reconnect unconfirmed") == 1,
            "passive reads opened a worker connection"
        );
        Ok(())
    }

    async fn wait_log(&self, fixture: &Fixture, event: &str) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            while self.count_log(fixture, event) == 0 {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .with_context(|| format!("fixture did not observe {event}"))
    }

    fn count_log(&self, fixture: &Fixture, event: &str) -> usize {
        read_log(&fixture.log)
            .lines()
            .filter(|line| {
                line.contains(event)
                    && line.split_ascii_whitespace().any(|field| {
                        field
                            .strip_prefix("workspace_id=")
                            .is_some_and(|value| value.trim_matches('"') == self.workspace_id)
                    })
            })
            .count()
    }
}

async fn request(app: &mut RemoteAppServer, method: &str, params: Value) -> Result<Value> {
    timeout(Duration::from_secs(8), app.request(method, params))
        .await
        .with_context(|| format!("native reconnect request {method} timed out"))?
}

async fn wait_status(app: &mut RemoteAppServer, environment: &str, expected: &str) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        loop {
            let status = app
                .request("environment/status", json!({"environmentId":environment}))
                .await?;
            if status["status"] == expected {
                return Ok(());
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .with_context(|| format!("native environment did not report {expected}"))?
}

async fn run_turn(app: &mut RemoteAppServer, target: &Binding, message: &str) -> Result<String> {
    let started = request(app,
            "turn/start",
            json!({"threadId":target.thread,"cwd":target.cwd,
        "environments":[{"environmentId":target.environment,"cwd":target.cwd,"runtimeWorkspaceRoots":[target.cwd]}],
        "input":[{"type":"text","text":message}]}),
        )
        .await?;
    let turn = started["turn"]["id"]
        .as_str()
        .context("missing turn identity")?
        .to_owned();
    timeout(Duration::from_secs(8), async {
        loop {
            let notice = app
                .wait_for_thread_notification("turn/completed", &target.thread)
                .await?;
            if notice["params"]["turn"]["id"] == turn {
                ensure!(
                    notice["params"]["turn"]["status"] == "completed",
                    "fixture turn did not complete"
                );
                return Ok(turn);
            }
        }
    })
    .await
    .context("fixture turn did not finish")?
}

async fn native_command_id(app: &mut RemoteAppServer, thread: &str, turn: &str) -> Result<String> {
    timeout(Duration::from_secs(5), async {
        loop {
            let notice = app
                .wait_for_thread_notification("item/started", thread)
                .await?;
            let params = &notice["params"];
            if params["turnId"] == turn && params["item"]["type"] == "commandExecution" {
                return params["item"]["id"]
                    .as_str()
                    .map(str::to_owned)
                    .context("missing native command ID");
            }
        }
    })
    .await
    .context("native App Server did not identify the running command")?
}

async fn command_exit(
    app: &mut RemoteAppServer,
    thread: &str,
    turn: &str,
    command_id: &str,
) -> Result<Option<i64>> {
    let page = request(
        app,
        "thread/items/list",
        json!({"threadId":thread,"turnId":turn,"limit":16}),
    )
    .await?;
    let mut commands = page["data"]
        .as_array()
        .context("missing native items")?
        .iter()
        .filter(|row| row["item"]["type"] == "commandExecution");
    let command = commands.next();
    ensure!(
        commands.next().is_none() && page["nextCursor"].is_null(),
        "unexpected additional command in the original turn"
    );
    let Some(command) = command else {
        return Ok(None);
    };
    ensure!(
        command["turnId"] == turn && command["item"]["id"] == command_id,
        "native history changed the original command identity"
    );
    Ok(command["item"]["exitCode"].as_i64())
}
