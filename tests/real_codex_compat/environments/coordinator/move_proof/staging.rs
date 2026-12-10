//! Exercise the real pilot across two independent local daemons. Only the
//! operator's sealed copy crosses the boundary; the target remains inert.

use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::*;

const TARGET: &str = "workspace.transfer.target";
const SOURCE: &str = "workspace.transfer.source";

#[path = "staging/handoff.rs"]
mod handoff;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit local transfer proof; Linux user systemd and Codex 0.171.0 or 0.175.0; scripted provider"]
async fn stages_a_real_sealed_source_without_target_activation() -> Result<()> {
    if env::var("COCO_RUN_LOCAL_TRANSFER_PROOF").as_deref() != Ok("1") || !selected_move_contract()?
    {
        return Ok(());
    }
    let fixture = MoveFixture::new().await?;
    let source = &fixture.source;
    let target = &fixture.destination;
    let binary = &fixture.binary;
    let config = source.paths.codex_home.join("config.toml");
    let original = fs::read_to_string(&config)?;
    fs::write(&config, format!("thread_unload_delay_secs = 1\n{original}"))?;
    let mut target_daemon = spawn(target, binary, false)?;
    let result = async {
        wait_for_file(&target.paths.socket, &mut target_daemon, &target.log).await?;
        let identity = daemon_request(&target.paths, TARGET, json!({"kind":"identity"})).await?;
        let seal = source_seal(&fixture, &identity["coordinatorId"]).await?;
        let expected = stage_and_check(target, &seal).await?;
        let source_db = rusqlite::Connection::open(&source.paths.database)?;
        let held: bool = source_db.query_row(
            "SELECT holds_workspace FROM workspace_transfers WHERE transfer_id = ?1 AND phase = 'source_sealed'",
            [seal.transfer.to_string()], |row| row.get(0),
        )?;
        ensure!(held, "target verification released the source");
        drop(source_db);
        stop_daemon(&mut target_daemon, &target.log).await?;
        target_daemon = spawn(target, binary, false)?;
        wait_for_file(&target.paths.socket, &mut target_daemon, &target.log).await?;
        ensure!(daemon_request(&target.paths, TARGET, seal.stage()).await? == expected);
        let copy = spool(target).join(format!("{}.target", seal.transfer.simple()));
        fs::write(copy.join("worktree/README.md"), b"changed staged fixture")?;
        ensure!(
            daemon_request(&target.paths, TARGET, seal.stage())
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let stopped = stop_daemon(&mut target_daemon, &target.log).await;
    result.with_context(|| format!("target staging daemon: {}", read_log(&target.log)))?;
    stopped?;
    ensure!(source.provider.count() == 2 && target.provider.count() == 0);
    source.provider.check()?;
    target.provider.check()
}

struct Seal {
    transfer: Uuid,
    workspace: Uuid,
    digest: String,
    capture: Capture,
    copy: PathBuf,
}

impl Seal {
    fn stage(&self) -> Value {
        json!({"kind":"stage","transferId":self.transfer,"sha256":self.digest})
    }
}

async fn source_seal(fixture: &MoveFixture, coordinator: &Value) -> Result<Seal> {
    let source = &fixture.source;
    let binary = &fixture.binary;
    let mut daemon = spawn(source, binary, true)?;
    let mut workspace = None;
    let result = async {
        wait_for_file(&source.paths.socket, &mut daemon, &source.log).await?;
        let capture = capture_live(source, binary).await?;
        let status = workspace_status_for(&source.paths, binary, &source.repo, REMOTE).await?;
        let id = status["workspace"]["id"]
            .as_str()
            .context("missing source workspace ID")?;
        workspace = Some(id.to_owned());
        let transfer = Uuid::new_v4();
        let target_workspace = Uuid::new_v4();
        let base = json!({
            "scope": {"kind":"repository","path":source.repo},
            "workspace":id, "transferId":transfer,
        });
        let digest = hold_stop_and_seal(source, coordinator, target_workspace, &base).await?;
        let copy = spool(source).join(format!("{}.source", transfer.simple()));
        ensure!(hex::encode(Sha256::digest(fs::read(&copy)?)) == digest);
        capture.git.assert_matches(&capture.bound.cwd)?;
        Ok(Seal {
            transfer,
            workspace: target_workspace,
            digest,
            capture,
            copy,
        })
    }
    .await;
    let stopped = stop_daemon(&mut daemon, &source.log).await;
    if let Some(workspace) = workspace {
        // A failure after a hold must not leak a scope. Only the exact unit
        // for this disposable coordinator and its new fixture workspace.
        cleanup_fixture_scope(source, &workspace).await?;
    }
    let seal =
        result.with_context(|| format!("source staging daemon: {}", read_log(&source.log)))?;
    stopped?;
    Ok(seal)
}

async fn hold_stop_and_seal(
    source: &Endpoint,
    coordinator: &Value,
    workspace: Uuid,
    base: &Value,
) -> Result<String> {
    let mut reserve = base.clone();
    reserve["action"] = json!({"kind":"reserve","destination":{
        "coordinatorId": coordinator, "workspaceId": workspace,
    }});
    ensure!(daemon_request(&source.paths, SOURCE, reserve).await?["state"] == "reserved");
    let stop = daemon_request(
        &source.paths,
        "workspace.transfer.source.stop",
        base.clone(),
    )
    .await?;
    ensure!(
        stop == "confirmed",
        "contained source stop was not confirmed"
    );
    let mut seal = base.clone();
    seal["action"] = json!({"kind":"seal"});
    timeout(Duration::from_secs(18), async {
        loop {
            let result = daemon_request(&source.paths, SOURCE, seal.clone()).await?;
            match result["state"].as_str() {
                Some("sealed") => {
                    return Ok(result["sha256"]
                        .as_str()
                        .context("missing seal")?
                        .to_owned());
                }
                Some("waitingForNativeUnload") => {
                    tokio::time::sleep(Duration::from_millis(80)).await
                }
                _ => anyhow::bail!("unexpected source seal outcome"),
            }
        }
    })
    .await
    .context("source did not finish native unload and seal")?
}

async fn stage_and_check(target: &Endpoint, seal: &Seal) -> Result<Value> {
    let incoming = spool(target).join(format!("{}.incoming", seal.transfer.simple()));
    fs::copy(&seal.copy, &incoming)?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o600))?;
    let mut wrong = seal.stage();
    wrong["sha256"] = json!("00".repeat(32));
    ensure!(daemon_request(&target.paths, TARGET, wrong).await.is_err());
    let result = daemon_request(&target.paths, TARGET, seal.stage()).await?;
    ensure!(result["state"] == "verified" && result["workspaceId"] == seal.workspace.to_string());
    let stage = spool(target).join(format!("{}.target", seal.transfer.simple()));
    seal.capture.git.assert_matches(&stage.join("worktree"))?;
    ensure!(
        daemon_request(&target.paths, TARGET, seal.stage()).await? == result,
        "the read-only Git inspection disturbed the verified target"
    );
    let saved = rusqlite::Connection::open(&target.paths.database)?;
    let held: bool = saved.query_row(
        "SELECT holds_workspace FROM workspace_transfers WHERE transfer_id = ?1 AND phase = 'target_verified'",
        [seal.transfer.to_string()], |row| row.get(0),
    )?;
    let workspaces: u32 =
        saved.query_row("SELECT count(*) FROM workspaces", [], |row| row.get(0))?;
    ensure!(
        held && workspaces == 0,
        "staging created an active workspace"
    );
    ensure!(
        !target.paths.codex_home.join("sessions").exists()
            || fs::read_dir(target.paths.codex_home.join("sessions"))?
                .next()
                .is_none()
    );
    Ok(result)
}

fn spool(endpoint: &Endpoint) -> PathBuf {
    endpoint.paths.data_dir.join("workspace-transfers")
}

fn spawn(endpoint: &Endpoint, binary: &Path, source: bool) -> Result<Child> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cocod"));
    command.env_clear();
    configure_daemon(
        &mut command,
        &endpoint.paths,
        binary,
        &endpoint.log,
        &endpoint.root,
        &endpoint.root,
    )?;
    command.env_remove("COCO_EXPERIMENTAL_REMOTE_WORKERS");
    if endpoint
        .paths
        .data_dir
        .join("workspace-transfer-keys/signing")
        .exists()
    {
        command.env("COCO_EXPERIMENTAL_WORKSPACE_HANDOFF", "1");
    }
    if source {
        command
            .env("COCO_EXPERIMENTAL_WORKSPACE_MOVE_SOURCE", "1")
            .env("COCO_WORKSPACE_EXECUTION", "exec-server")
            .env("COCO_WORKSPACE_CONTAINMENT", "systemd");
        for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
    } else {
        command.env("COCO_EXPERIMENTAL_WORKSPACE_MOVE_TARGET", "1");
    }
    Ok(command.spawn()?)
}

async fn cleanup_fixture_scope(source: &Endpoint, workspace: &str) -> Result<()> {
    let canonical = source.paths.data_dir.canonicalize()?;
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let work = Sha256::digest(workspace.as_bytes());
    let unit = format!(
        "coco{}-workspace-{}.scope",
        hex::encode(&digest[..16]),
        hex::encode(&work[..16])
    );
    let status = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await?;
    // A collected unit also makes systemctl return nonzero.
    if !status.success() {
        let output = Command::new("systemctl")
            .args(["--user", "show", "-p", "LoadState", "--value", &unit])
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            output.stdout == b"not-found\n",
            "isolated source scope could not be collected"
        );
    }
    Ok(())
}
