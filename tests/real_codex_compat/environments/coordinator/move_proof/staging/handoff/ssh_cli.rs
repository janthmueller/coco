//! Opt-in CLI proof in a disposable Linux systemd environment with OpenSSH
//! and a synthetic, loopback-only Codex provider. No real accounts or hosts.

use super::*;

#[path = "ssh_cli/openssh.rs"]
mod openssh;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated Linux user systemd, OpenSSH, tmux and Codex 0.171.0 or 0.175.0"]
async fn cli_move_over_ssh_recovers_a_lost_reply_and_jumps_in_the_native_thread() -> Result<()> {
    if env::var("COCO_RUN_SSH_MOVE_CLI_PROOF").as_deref() != Ok("1") || !selected_move_contract()? {
        return Ok(());
    }
    ensure!(
        env::var("USER").as_deref() == Ok("move-fixture"),
        "use a dedicated disposable test user"
    );
    let fixture = MoveFixture::new().await?;
    let (source, target, binary) = (&fixture.source, &fixture.destination, &fixture.binary);
    recovery::shorten_native_unload(source)?;
    provision_key(source)?;
    provision_key(target)?;
    let mut origin = spawn(source, binary, true)?;
    let mut destination = spawn(target, binary, false)?;
    let mut cleanup = None;
    let result = async {
        wait_for_file(&source.paths.socket, &mut origin, &source.log).await?;
        wait_for_file(&target.paths.socket, &mut destination, &target.log).await?;
        run_cli(&target.paths, binary, &target.repo, &["repo", "add", "."]).await?;
        let captured = capture_live(source, binary).await?;
        let status = workspace_status_for(&source.paths, binary, &source.repo, REMOTE).await?;
        cleanup = status["workspace"]["id"].as_str().map(str::to_owned);
        check_move(&fixture, &mut origin, &mut destination, &captured).await
    }
    .await;
    let exit_origin = stop_daemon(&mut origin, &source.log).await;
    let exit_target = stop_daemon(&mut destination, &target.log).await;
    if let Some(id) = cleanup {
        cleanup_fixture_scope(source, &id).await?;
    }
    result.with_context(|| {
        format!(
            "source:\n{}\ntarget:\n{}",
            read_log(&source.log),
            read_log(&target.log)
        )
    })?;
    exit_origin?;
    exit_target?;
    ensure!(source.provider.count() == 2 && target.provider.count() == 0);
    source.provider.check()?;
    target.provider.check()
}

async fn check_move(
    fixture: &MoveFixture,
    source_daemon: &mut Child,
    target_daemon: &mut Child,
    captured: &Capture,
) -> Result<()> {
    let (source, target, binary) = (&fixture.source, &fixture.destination, &fixture.binary);
    let source_id = move_identity(source, binary).await?;
    let target_id = move_identity(target, binary).await?;
    pin(target, source, &source_id)?;
    let peer = openssh::Peer::start(&fixture.root, target, &source_id).await?;
    peer.check_shell_denied().await?;
    let missing_pin = peer.move_cli(source, binary, None).await?;
    ensure!(
        !missing_pin.status.success(),
        "an unpinned coordinator must not receive a move"
    );
    ensure!(
        !String::from_utf8_lossy(&missing_pin.stderr).contains("Transfer ID: "),
        "unverified peer reserved the source"
    );
    pin(source, target, &target_id)?;

    peer.lose_activation_reply()?;
    let interrupted = peer.move_cli(source, binary, None).await?;
    ensure!(
        !interrupted.status.success(),
        "fixture must lose the activation acknowledgement"
    );
    let transfer = String::from_utf8_lossy(&interrupted.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("Transfer ID: "))
        .context("move did not report its transfer ID")?
        .parse::<Uuid>()?;
    ensure!(
        !peer.fault_pending(),
        "failed before committing activation: {}",
        String::from_utf8_lossy(&interrupted.stderr)
    );
    ensure!(authority_state(source, transfer)? == "source_released");
    ensure!(authority_state(target, transfer)? == "target_active");
    assert_source_view(source, binary, transfer, false).await?;

    stop_daemon(target_daemon, &target.log).await?;
    *target_daemon = spawn(target, binary, false)?;
    wait_for_file(&target.paths.socket, target_daemon, &target.log).await?;
    expect_retained_source(&peer, source, binary, transfer, captured).await?;
    stop_daemon(source_daemon, &source.log).await?;
    *source_daemon = spawn(source, binary, true)?;
    wait_for_file(&source.paths.socket, source_daemon, &source.log).await?;
    assert_source_view(source, binary, transfer, true).await?;
    stop_daemon(target_daemon, &target.log).await?;
    finish_source_without_target(&peer, source, binary, transfer, captured).await?;
    *target_daemon = spawn(target, binary, false)?;
    wait_for_file(&target.paths.socket, target_daemon, &target.log).await?;
    let status = workspace_status_for(&target.paths, binary, &target.repo, REMOTE).await?;
    let moved = bound_thread(&status)?;
    ensure!(moved.id == captured.bound.id && moved.cwd != captured.bound.cwd);
    captured.git.assert_matches(&moved.cwd)?;
    crate::tui::trust_projects(&target.paths, &[&target.repo, &moved.cwd])?;
    crate::tui::WorkerJump::open_with_marker(
        &target.paths,
        binary,
        &target.repo,
        REMOTE,
        SECOND_ANSWER,
        Duration::from_secs(25),
    )
    .await?
    .close()
    .await?;
    Ok(())
}

async fn expect_retained_source(
    peer: &openssh::Peer,
    source: &Endpoint,
    binary: &Path,
    transfer: Uuid,
    captured: &Capture,
) -> Result<()> {
    let ignored = captured.bound.cwd.join("move-ignored.txt");
    let rejected = peer.move_cli(source, binary, Some(transfer)).await?;
    ensure!(
        !rejected.status.success(),
        "ignored fixture file must survive"
    );
    let error = String::from_utf8_lossy(&rejected.stderr);
    ensure!(
        error.contains("source cleanup is pending") && error.contains("snapshot"),
        "{error}"
    );
    ensure!(ignored.is_file() && captured.rollout.is_file());
    captured.git.assert_matches(&captured.bound.cwd)?;
    // Remove only the synthetic exclusion created by this fixture.
    fs::remove_file(ignored)?;

    let readme = captured.bound.cwd.join("README.md");
    let original = fs::read(&readme)?;
    fs::write(&readme, b"new source-only edit after transfer\n")?;
    let rejected = peer.move_cli(source, binary, Some(transfer)).await?;
    ensure!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    ensure!(
        error.contains("source files or Git state changed"),
        "{error}"
    );
    ensure!(fs::read(&readme)? == b"new source-only edit after transfer\n");
    ensure!(captured.rollout.is_file());
    fs::write(readme, original)?;
    let rejected = run_cli(
        &source.paths,
        binary,
        &source.repo,
        &["send", REMOTE, "must stay held"],
    )
    .await
    .unwrap_err();
    ensure!(rejected.to_string().contains("WORKSPACE_TRANSFER_HELD"));
    Ok(())
}

async fn finish_source_without_target(
    peer: &openssh::Peer,
    source: &Endpoint,
    binary: &Path,
    transfer: Uuid,
    captured: &Capture,
) -> Result<()> {
    let replay = peer.move_cli(source, binary, Some(transfer)).await?;
    ensure!(
        replay.status.success(),
        "source cleanup: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    ensure!(!captured.bound.cwd.exists() && !captured.rollout.exists());
    let snapshot = spool(source).join(format!("{}.source", transfer.simple()));
    ensure!(!snapshot.exists());
    let missing = workspace_status_for(&source.paths, binary, &source.repo, REMOTE)
        .await
        .unwrap_err();
    ensure!(missing.to_string().contains("WORKSPACE_NOT_FOUND"));
    ensure!(
        git::git(
            &source.repo,
            &["rev-parse", &format!("refs/heads/{REMOTE}")]
        )
        .is_ok()
    );
    run_cli(
        &source.paths,
        binary,
        &source.repo,
        &["create", REMOTE, "--detached"],
    )
    .await?;
    let replacement = workspace_status_for(&source.paths, binary, &source.repo, REMOTE).await?;
    ensure!(
        peer.move_cli(source, binary, Some(transfer))
            .await?
            .status
            .success()
    );
    let after = workspace_status_for(&source.paths, binary, &source.repo, REMOTE).await?;
    ensure!(replacement["workspace"]["id"] == after["workspace"]["id"]);
    ensure!(
        Path::new(
            after["workspace"]["worktreePath"]
                .as_str()
                .context("replacement path")?
        )
        .is_dir()
    );
    Ok(())
}

async fn assert_source_view(
    source: &Endpoint,
    binary: &Path,
    transfer: Uuid,
    confirmed: bool,
) -> Result<()> {
    let status = workspace_status_for(&source.paths, binary, &source.repo, REMOTE).await?;
    let expected = if confirmed {
        "move_cleanup_pending"
    } else {
        "move_pending"
    };
    ensure!(status["workspace"]["phase"] == expected);
    ensure!(status["moveTransferId"] == transfer.to_string());
    let output = run_cli(&source.paths, binary, &source.repo, &["list", "--json"]).await?;
    let list: Value = serde_json::from_slice(&output.stdout)?;
    let workspaces = list["workspaces"]
        .as_array()
        .context("missing workspace list")?;
    ensure!(workspaces.len() == 1 && workspaces[0]["phase"] == expected);
    Ok(())
}

async fn move_identity(endpoint: &Endpoint, binary: &Path) -> Result<String> {
    let identity = run_cli(
        &endpoint.paths,
        binary,
        &endpoint.repo,
        &["move-peer", "identity"],
    )
    .await?;
    let text = std::str::from_utf8(&identity.stdout)?;
    let (id, key) = text
        .split_once('\n')
        .context("incomplete CoCo transfer identity")?;
    ensure!(Uuid::parse_str(id).is_ok() && key.starts_with("ssh-ed25519 "));
    Ok(id.to_owned())
}
