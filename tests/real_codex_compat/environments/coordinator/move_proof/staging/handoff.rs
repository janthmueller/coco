//! Real local authorities, separate keys, scripted inference only.

use std::os::unix::fs::DirBuilderExt as _;

use super::*;

#[path = "handoff/recovery.rs"]
mod recovery;
#[path = "handoff/ssh_cli.rs"]
mod ssh_cli;

const HANDOFF: &str = "workspace.transfer.handoff";
const MAPPED: &str = "mapped-copy";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit local handoff proof; uses Linux user systemd and Codex 0.171.0 or 0.175.0 against a scripted provider"]
async fn releases_the_exact_source_and_activates_only_the_signed_mapping() -> Result<()> {
    if env::var("COCO_RUN_LOCAL_HANDOFF_PROOF").as_deref() != Ok("1") || !selected_move_contract()?
    {
        return Ok(());
    }
    let fixture = MoveFixture::new().await?;
    let (source, target, binary) = (&fixture.source, &fixture.destination, &fixture.binary);
    recovery::shorten_native_unload(source)?;
    provision_key(source)?;
    provision_key(target)?;
    let mut target_daemon = spawn(target, binary, false)?;
    let result = run_handoff(&fixture, &mut target_daemon).await;
    let stopped = stop_daemon(&mut target_daemon, &target.log).await;
    result.with_context(|| format!("target handoff daemon: {}", read_log(&target.log)))?;
    stopped?;
    ensure!(source.provider.count() == 2 && target.provider.count() == 1);
    source.provider.check()?;
    target.provider.check()
}

async fn run_handoff(fixture: &MoveFixture, target_daemon: &mut Child) -> Result<()> {
    let (source, target, binary) = (&fixture.source, &fixture.destination, &fixture.binary);
    wait_for_file(&target.paths.socket, target_daemon, &target.log).await?;
    let identity = daemon_request(&target.paths, HANDOFF, json!({"kind":"identity"})).await?;
    let staging = daemon_request(&target.paths, TARGET, json!({"kind":"identity"})).await?;
    ensure!(identity["coordinatorId"] == staging["coordinatorId"]);
    let target_id = identity["coordinatorId"]
        .as_str()
        .context("missing target authority")?;
    let seal = source_seal(fixture, &identity["coordinatorId"]).await?;
    let source_id = authority(source)?;
    pin(source, target, target_id)?;
    pin(target, source, &source_id)?;
    stage_and_check(target, &seal).await?;
    let ready = map(fixture, &seal).await?;

    let premature = json!({"kind":"activate","grant":ready});
    ensure!(
        daemon_request(&target.paths, HANDOFF, premature)
            .await
            .is_err()
    );
    let denied = daemon_request(
        &target.paths,
        "turn.start",
        json!({
            "scope":{"kind":"repository","path":target.repo},
            "workspace":seal.workspace, "operationId":"premature", "message":"must not start",
        }),
    )
    .await
    .unwrap_err();
    ensure!(denied.to_string().contains("WORKSPACE_TRANSFER_HELD"));

    let grant = release(fixture, &ready).await?;
    stop_daemon(target_daemon, &target.log).await?;
    *target_daemon = spawn(target, binary, false)?;
    wait_for_file(&target.paths.socket, target_daemon, &target.log).await?;
    let mut wrong = grant.clone();
    wrong["proof"]["mappingId"] = json!(Uuid::new_v4());
    ensure!(
        daemon_request(
            &target.paths,
            HANDOFF,
            json!({"kind":"activate","grant":wrong})
        )
        .await
        .is_err()
    );
    let request = json!({"kind":"activate","grant":grant});
    reject_changed_worktree(target, &seal, &request).await?;
    let active =
        recovery::recover_after_failed_install(fixture, &seal, target_daemon, &request).await?;
    ensure!(active["state"] == "active" && active["workspaceId"] == seal.workspace.to_string());
    stop_daemon(target_daemon, &target.log).await?;
    *target_daemon = spawn(target, binary, false)?;
    wait_for_file(&target.paths.socket, target_daemon, &target.log).await?;
    ensure!(daemon_request(&target.paths, HANDOFF, request).await? == active);
    assert_resumed_target(fixture, &seal).await
}

async fn reject_changed_worktree(target: &Endpoint, seal: &Seal, activate: &Value) -> Result<()> {
    let path: String = rusqlite::Connection::open(&target.paths.database)?.query_row(
        "SELECT worktree_path FROM workspaces WHERE id = ?1",
        [seal.workspace.to_string()],
        |row| row.get(0),
    )?;
    let readme = Path::new(&path).join("README.md");
    let original = fs::read(&readme)?;
    fs::write(&readme, b"changed held checkout")?;
    let rejected = daemon_request(&target.paths, HANDOFF, activate.clone()).await;
    fs::write(&readme, original)?;
    ensure!(rejected.is_err());
    ensure!(authority_state(target, seal.transfer)? == "target_verified");
    Ok(())
}

async fn map(fixture: &MoveFixture, seal: &Seal) -> Result<Value> {
    let (target, binary) = (&fixture.destination, &fixture.binary);
    run_cli(&target.paths, binary, &target.repo, &["repo", "add", "."]).await?;
    let head = String::from_utf8(git::git(&target.repo, &["rev-parse", "HEAD"])?)?;
    let request = json!({"kind":"map","request":{
       "transferId":seal.transfer,"sha256":seal.digest,"repository":target.repo,"workspace":MAPPED,
       "anchor":head.trim(),"profile":"default","worker":"local",
    }});
    let mut bad = request.clone();
    bad["request"]["anchor"] = json!("0".repeat(40));
    ensure!(daemon_request(&target.paths, HANDOFF, bad).await.is_err());
    let ready = daemon_request(&target.paths, HANDOFF, request.clone()).await?;
    ensure!(ready["state"] == "ready");
    ensure!(ready == daemon_request(&target.paths, HANDOFF, request).await?);
    ensure!(authority_state(target, seal.transfer)? == "target_verified");
    Ok(ready["receipt"].clone())
}

async fn release(fixture: &MoveFixture, ready: &Value) -> Result<Value> {
    let source = &fixture.source;
    let mut daemon = spawn(source, &fixture.binary, true)?;
    let result: Result<Value> = async {
        wait_for_file(&source.paths.socket, &mut daemon, &source.log).await?;
        let request = json!({
            "kind":"release", "scope":{"kind":"repository","path":source.repo}, "ready":ready,
        });
        let mut wrong = request.clone();
        wrong["ready"]["proof"]["verificationId"] = json!(Uuid::new_v4());
        ensure!(daemon_request(&source.paths, HANDOFF, wrong).await.is_err());
        let response = daemon_request(&source.paths, HANDOFF, request.clone()).await?;
        ensure!(response["state"] == "released");
        let transfer = serde_json::from_value(ready["proof"]["identity"]["id"].clone())?;
        ensure!(authority_state(source, transfer)? == "source_released");
        stop_daemon(&mut daemon, &source.log).await?;
        daemon = spawn(source, &fixture.binary, true)?;
        wait_for_file(&source.paths.socket, &mut daemon, &source.log).await?;
        ensure!(daemon_request(&source.paths, HANDOFF, request).await? == response);
        recovery::check_released_source(source, transfer, &response).await?;
        let denied = daemon_request(
            &source.paths,
            "turn.start",
            json!({
                "scope":{"kind":"repository","path":source.repo},
                "workspace":ready["proof"]["identity"]["source"]["workspace"],
                "operationId":"after-release", "message":"must not start",
            }),
        )
        .await
        .unwrap_err();
        ensure!(denied.to_string().contains("WORKSPACE_TRANSFER_HELD"));
        Ok(response["grant"].clone())
    }
    .await;
    let stopped = stop_daemon(&mut daemon, &source.log).await;
    let grant =
        result.with_context(|| format!("source release daemon: {}", read_log(&source.log)))?;
    stopped?;
    Ok(grant)
}

async fn assert_resumed_target(fixture: &MoveFixture, seal: &Seal) -> Result<()> {
    let (target, binary) = (&fixture.destination, &fixture.binary);
    let status = workspace_status_for(&target.paths, binary, &target.repo, MAPPED).await?;
    let bound = bound_thread(&status)?;
    ensure!(bound.id == seal.capture.bound.id && bound.cwd != seal.capture.bound.cwd);
    seal.capture.git.assert_matches(&bound.cwd)?;
    ensure!(authority_state(target, seal.transfer)? == "target_active");
    ensure!(authority_state(&fixture.source, seal.transfer)? == "source_released");
    const NEXT: &str = "Continue the verified mapped workspace history";
    target
        .provider
        .push(provider::text("Continued in the mapped checkout."), None);
    run_cli(
        &target.paths,
        binary,
        &target.repo,
        &["send", MAPPED, NEXT, "--wait"],
    )
    .await?;
    target.provider.assert_first_request_messages(&[
        ("user", FIRST_INPUT),
        ("assistant", FIRST_ANSWER),
        ("user", SECOND_INPUT),
        ("assistant", SECOND_ANSWER),
        ("user", NEXT),
    ])
}

fn key_dir(endpoint: &Endpoint) -> PathBuf {
    endpoint.paths.data_dir.join("workspace-transfer-keys")
}

fn provision_key(endpoint: &Endpoint) -> Result<()> {
    let directory = key_dir(endpoint);
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(directory.join("signing"))
        .status()?;
    ensure!(status.success(), "fixture key creation failed");
    Ok(())
}

fn pin(endpoint: &Endpoint, peer: &Endpoint, authority: &str) -> Result<()> {
    fs::copy(
        key_dir(peer).join("signing.pub"),
        key_dir(endpoint).join(format!("{authority}.pub")),
    )?;
    Ok(())
}

fn authority(endpoint: &Endpoint) -> Result<String> {
    let database = rusqlite::Connection::open(&endpoint.paths.database)?;
    Ok(database.query_row(
        "SELECT id FROM worker_route_authority WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

fn authority_state(endpoint: &Endpoint, transfer: Uuid) -> Result<String> {
    let database = rusqlite::Connection::open(&endpoint.paths.database)?;
    Ok(database.query_row(
        "SELECT phase FROM workspace_transfers WHERE transfer_id = ?1",
        [transfer.to_string()],
        |row| row.get(0),
    )?)
}
