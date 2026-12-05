use super::*;

const JOURNAL: &str = "midwrite.log";
const RELEASE: &str = "midwrite.release";
const WORKER_EXIT: &str = "midwrite.exit";
const TOOL_RECEIPT: &str = "midwrite-worker-returned-success";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit Compose opt-in, local Docker/BusyBox and a static Codex 0.171.0 binary; no real model"]
async fn compose_disconnect_leaves_in_flight_write_without_a_native_receipt() -> Result<()> {
    let Some(fixture) = ComposeFixture::prepare().await? else {
        return Ok(());
    };
    fixture.run(exercise(&fixture)).await
}

async fn exercise(fixture: &ComposeFixture) -> Result<()> {
    let worker = &fixture.worker;
    let instance = worker.instance_id().await?;
    let mut provider = Provider::start(&fixture.paths).await?;
    let (mut server, relay) = fixture.connect("in-flight").await?;
    let thread = start_worker_thread(&mut server, worker).await?;
    provider.push(provider::text("Seeded for exact restart lookup."), None);
    let seed = complete_turn(
        &mut server,
        &mut provider,
        &thread,
        "Save a synthetic baseline.",
    )
    .await?;

    let journal = worker.cwd().join(JOURNAL);
    let release = worker.cwd().join(RELEASE);
    let worker_exit = worker.cwd().join(WORKER_EXIT);
    let flight = start_gated_command(&mut server, &mut provider, worker, &thread, &journal).await?;
    let turn_ids = [seed.as_str(), flight.turn.as_str()];
    wait_for_active_history(
        &mut server,
        &mut provider,
        &thread,
        turn_ids,
        &flight.command,
    )
    .await?;
    ensure!(
        provider.count() == 2 && !release.exists() && !worker_exit.exists(),
        "gated tool finished or already returned to the provider"
    );
    relay.disconnect().await?;
    status(&mut server, "disconnected").await?;
    // Kill only the exact child App Server, without its ordinary shutdown path.
    server
        .child
        .kill()
        .await
        .context("kill owned test App Server")?;
    drop(server);

    let (mut server, relay) = fixture.connect("in-flight-restart").await?;
    let cold = native_evidence(&mut server, &thread, turn_ids, &flight.command).await?;
    ensure!(
        cold.thread == "notLoaded" && cold.turn.as_deref() == Some("interrupted"),
        "expected passive lookup with an interrupted saved turn: {cold:?}"
    );
    resume_worker_thread(&mut server, worker, &thread).await?;
    let pending = native_evidence(&mut server, &thread, turn_ids, &flight.command).await?;
    ensure!(
        pending.thread == "idle" && pending.turn == cold.turn,
        "expected idle thread with unchanged interrupted turn after resume: {pending:?}"
    );
    ensure!(
        worker.instance_id().await? == instance,
        "worker container was replaced"
    );
    ensure!(
        fs::read_to_string(&journal)? == flight.before() && !worker_exit.exists(),
        "unexpected replay or premature write/exit"
    );

    // The only trigger after restart is this file, never a second tool call.
    fs::write(&release, "continue\n")?;
    ensure!(
        wait_for_lines(&worker_exit, 1).await? == "0\n",
        "worker shell did not exit successfully exactly once"
    );
    let journal = fs::read_to_string(&journal)?;
    ensure!(
        journal == format!("{}after:{}\n", flight.before(), flight.pid),
        "original PID did not finish exactly once: {journal:?}"
    );
    let after = native_evidence(&mut server, &thread, turn_ids, &flight.command).await?;
    ensure!(
        pending == after,
        "native outcome unexpectedly changed when lost process finished: before={pending:?}, after={after:?}"
    );
    ensure!(
        provider.count() == 2,
        "native reconnect triggered more scripted work"
    );
    eprintln!(
        "In-flight proof: same PID wrote both entries and exited 0 on the worker; cold={cold:?}, resumed={after:?}"
    );
    server.stop().await?;
    relay.disconnect().await?;
    provider.check()
}

struct Flight {
    turn: String,
    command: String,
    pid: u32,
}

impl Flight {
    fn before(&self) -> String {
        format!("before:{}\n", self.pid)
    }
}

async fn start_gated_command(
    server: &mut RealAppServer,
    provider: &mut Provider,
    worker: &Worker,
    thread: &str,
    journal: &Path,
) -> Result<Flight> {
    let gate_script = format!(
        "set -eu; grep -Fx worker-private {}; printf 'before:%s\\n' \"$$\" >> {JOURNAL}; \
        while [ ! -f {RELEASE} ]; do sleep 0.25; done; \
        printf 'after:%s\\n' \"$$\" >> {JOURNAL}; printf '%s\\n' {TOOL_RECEIPT}",
        shell_word(&worker.private_file("identity")),
    );
    // The tool is genuinely pending and cannot sit around if the test fails.
    let command = format!(
        "timeout 35 /bin/sh -c {}; code=$?; printf '%s\\n' \"$code\" >> {WORKER_EXIT}; exit \"$code\"",
        shlex::try_quote(&gate_script)?,
    );
    provider.push(provider::command_with_yield(&command, 30_000), None);
    let turn = start_turn(server, provider, thread, "Start the gated fixture write.").await?;
    let command = timeout(Duration::from_secs(6), async {
        loop {
            let started = provider
                .watch(server.wait_for_thread_notification("item/started", thread))
                .await?;
            let params = &started["params"];
            if params["turnId"] == turn && params["item"]["type"] == "commandExecution" {
                ensure!(
                    params["item"]["status"] == "inProgress",
                    "expected running native tool: {started}"
                );
                return params["item"]["id"]
                    .as_str()
                    .map(str::to_owned)
                    .context("missing command item identity");
            }
        }
    })
    .await
    .context("gated tool never started")??;
    let first = provider.watch(wait_for_lines(journal, 1)).await?;
    let pid = first
        .strip_prefix("before:")
        .context("missing first write")?
        .trim_end()
        .parse()?;
    ensure!(pid > 1, "invalid worker shell PID");
    Ok(Flight { turn, command, pid })
}

async fn wait_for_lines(path: &Path, count: usize) -> Result<String> {
    timeout(Duration::from_secs(6), async {
        loop {
            match fs::read_to_string(path) {
                Ok(text) if text.ends_with('\n') && text.lines().count() >= count => {
                    return Ok(text);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .with_context(|| format!("worker did not record {count} gated writes"))?
}

async fn wait_for_active_history(
    server: &mut RealAppServer,
    provider: &mut Provider,
    thread: &str,
    turn_ids: [&str; 2],
    command: &str,
) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        loop {
            let report = provider
                .watch(native_evidence(server, thread, turn_ids, command))
                .await?;
            if let Some(state) = report.turn.as_deref() {
                ensure!(
                    state == "inProgress" && report.thread == "active",
                    "tool stopped before test cut: {report:?}"
                );
                return Ok(());
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .context("gated turn never reached paginated native history")?
}

#[derive(Debug, PartialEq, Eq)]
struct NativeEvidence {
    thread: String,
    turn: Option<String>,
    command: Option<String>,
    exit_code: Option<i64>,
}

async fn native_evidence(
    server: &mut RealAppServer,
    thread: &str,
    [seed, turn]: [&str; 2],
    command: &str,
) -> Result<NativeEvidence> {
    let page = server
        .request(
            "thread/turns/list",
            json!({"threadId":thread, "limit":4, "itemsView":"notLoaded"}),
        )
        .await?;
    let rows = page["data"]
        .as_array()
        .context("missing native turn page")?;
    ensure!(
        rows.iter()
            .any(|row| row["id"] == seed && row["status"] == "completed"),
        "lost known complete baseline turn"
    );
    let row = rows.iter().find(|row| row["id"] == turn);
    let item = if row.is_some() {
        command_evidence(server, thread, turn, command).await?
    } else {
        Value::Null
    };
    let summary = server
        .request(
            "thread/read",
            json!({"threadId":thread, "includeTurns":false}),
        )
        .await?;
    ensure!(
        summary["thread"]["id"] == thread,
        "unexpected thread identity after restart"
    );
    let report = NativeEvidence {
        thread: summary["thread"]["status"]["type"]
            .as_str()
            .context("missing thread state")?
            .into(),
        turn: row
            .and_then(|row| row["status"].as_str())
            .map(str::to_owned),
        command: item["status"].as_str().map(str::to_owned),
        exit_code: item["exitCode"].as_i64(),
    };
    ensure!(
        report.command.as_deref() != Some("completed")
            && report.exit_code != Some(0)
            && !item["aggregatedOutput"]
                .as_str()
                .is_some_and(|output| output.contains(TOOL_RECEIPT)),
        "native history reported an unobserved worker success: {report:?}"
    );
    Ok(report)
}

async fn command_evidence(
    server: &mut RealAppServer,
    thread: &str,
    turn: &str,
    id: &str,
) -> Result<Value> {
    let page = server
        .request(
            "thread/items/list",
            json!({"threadId":thread, "turnId":turn, "limit":8}),
        )
        .await?;
    ensure!(
        page["nextCursor"].is_null(),
        "unexpected extra items in synthetic in-flight turn"
    );
    let rows = page["data"]
        .as_array()
        .context("missing native item page")?;
    let mut items = rows
        .iter()
        .filter(|row| row["item"]["type"] == "commandExecution");
    let Some(row) = items.next() else {
        return Ok(Value::Null);
    };
    ensure!(
        items.next().is_none() && row["turnId"] == turn && row["item"]["id"] == id,
        "native history contains different or repeated command identity"
    );
    Ok(row["item"].clone())
}
