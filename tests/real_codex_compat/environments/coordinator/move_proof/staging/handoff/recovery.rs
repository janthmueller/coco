use super::*;

pub(super) fn shorten_native_unload(source: &Endpoint) -> Result<()> {
    let config = source.paths.codex_home.join("config.toml");
    let original = fs::read_to_string(&config)?;
    fs::write(&config, format!("thread_unload_delay_secs = 1\n{original}"))?;
    Ok(())
}

pub(super) async fn check_released_source(
    source: &Endpoint,
    transfer: Uuid,
    release: &Value,
) -> Result<()> {
    let mut scope = json!({
        "scope":{"kind":"repository","path":source.repo},
        "workspace":REMOTE,"transferId":transfer,
    });
    scope["action"] = json!({"kind":"inspect"});
    let status = daemon_request(&source.paths, SOURCE, scope.clone()).await?;
    ensure!(status["state"] == "inspected" && status["phase"] == "released");
    scope["action"] = json!({"kind":"cancel"});
    ensure!(
        daemon_request(&source.paths, SOURCE, scope.clone())
            .await
            .is_err()
    );
    scope
        .as_object_mut()
        .context("source fixture request")?
        .remove("action");
    scope["kind"] = json!("recoverRelease");
    ensure!(daemon_request(&source.paths, HANDOFF, scope).await? == *release);
    Ok(())
}

pub(super) async fn recover_after_failed_install(
    fixture: &MoveFixture,
    seal: &Seal,
    daemon: &mut Child,
    activate: &Value,
) -> Result<Value> {
    let target = &fixture.destination;
    let mut resume = json!({
        "kind":"recoverActivation","scope":{"kind":"repository","path":target.repo},
        "workspace":MAPPED,"transferId":seal.transfer,
    });
    ensure!(
        daemon_request(&target.paths, HANDOFF, resume.clone())
            .await
            .is_err()
    );

    // Make only the disposable rollout's parent read-only. Validation can
    // still read it and commit the grant; the subsequent exclusive install
    // must fail. This exercises the production journal before restarting.
    let source_sessions = fixture.source.paths.codex_home.join("sessions");
    let relative = seal.capture.rollout.strip_prefix(source_sessions)?;
    let path = target.paths.codex_home.join("sessions").join(relative);
    let parent = path
        .parent()
        .context("config did not select a rollout parent")?;
    fs::create_dir_all(parent)?;
    let permissions = fs::metadata(parent)?.permissions();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o500))?;
    let failed = daemon_request(&target.paths, HANDOFF, activate.clone()).await;
    fs::set_permissions(parent, permissions)?;
    ensure!(
        failed.is_err() && !path.exists(),
        "native install should fail after recording the grant"
    );
    let inspect = json!({"kind":"inspect","transferId":seal.transfer});
    let status = daemon_request(&target.paths, TARGET, inspect.clone()).await?;
    ensure!(status["phase"] == "adopting" && status["hasSavedGrant"] == true);

    stop_daemon(daemon, &target.log).await?;
    *daemon = spawn(target, &fixture.binary, false)?;
    wait_for_file(&target.paths.socket, daemon, &target.log).await?;
    resume["scope"]["path"] = json!(fixture.source.repo);
    ensure!(
        daemon_request(&target.paths, HANDOFF, resume.clone())
            .await
            .is_err()
    );
    resume["scope"]["path"] = json!(target.repo);
    let active = daemon_request(&target.paths, HANDOFF, resume.clone()).await?;
    ensure!(daemon_request(&target.paths, HANDOFF, resume).await? == active);
    ensure!(daemon_request(&target.paths, TARGET, inspect).await?["phase"] == "active");
    Ok(active)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit local handoff proof; uses Linux user systemd and Codex 0.171.0 or 0.175.0 against a scripted provider"]
async fn cancelled_confirmed_transfer_can_send_again_at_its_original_source() -> Result<()> {
    if env::var("COCO_RUN_LOCAL_HANDOFF_PROOF").as_deref() != Ok("1") || !selected_move_contract()?
    {
        return Ok(());
    }
    let fixture = MoveFixture::new().await?;
    let source = &fixture.source;
    shorten_native_unload(source)?;
    let seal = source_seal(&fixture, &json!(Uuid::new_v4())).await?;
    let mut daemon = spawn(source, &fixture.binary, true)?;
    let result = async {
        wait_for_file(&source.paths.socket, &mut daemon, &source.log).await?;
        cancel_and_continue_source(&fixture, &seal).await
    }
    .await;
    let stopped = stop_daemon(&mut daemon, &source.log).await;
    result.with_context(|| format!("cancelled source daemon: {}", read_log(&source.log)))?;
    stopped?;
    ensure!(source.provider.count() == 3 && fixture.destination.provider.count() == 0);
    source.provider.check()
}

async fn cancel_and_continue_source(fixture: &MoveFixture, seal: &Seal) -> Result<()> {
    let source = &fixture.source;
    let mut request = json!({
        "scope":{"kind":"repository","path":source.repo},
        "workspace":REMOTE,"transferId":seal.transfer,"action":{"kind":"inspect"},
    });
    let status = daemon_request(&source.paths, SOURCE, request.clone()).await?;
    ensure!(status["phase"] == "sealed");
    request["action"]["kind"] = json!("cancel");
    for _ in 0..2 {
        ensure!(
            daemon_request(&source.paths, SOURCE, request.clone()).await?["state"] == "cancelled"
        );
    }
    ensure!(authority_state(source, seal.transfer)? == "source_cancelled" && seal.copy.is_file());
    source
        .provider
        .push(provider::text("Continued at the original source."), None);
    run_cli(
        &source.paths,
        &fixture.binary,
        &source.repo,
        &[
            "send",
            REMOTE,
            "Continue after cancelling the workspace transfer",
            "--wait",
        ],
    )
    .await?;
    let status = workspace_status_for(&source.paths, &fixture.binary, &source.repo, REMOTE).await?;
    let bound = bound_thread(&status)?;
    ensure!(bound.id == seal.capture.bound.id && bound.cwd == seal.capture.bound.cwd);
    seal.capture.git.assert_matches(&bound.cwd)
}
