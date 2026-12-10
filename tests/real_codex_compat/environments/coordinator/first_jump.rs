use super::*;
use crate::tui::WorkerJump;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit route proof, Linux user systemd, tmux and Codex 0.171.0 or 0.175.0; no model"]
async fn fresh_worker_jump_opens_without_a_first_send() -> Result<()> {
    if env::var("COCO_RUN_REMOTE_ROUTE_PROOF").as_deref() != Ok("1") || !selected_worker_contract()?
    {
        return Ok(());
    }
    let fixture = RoutedFixture::new().await?;
    let mut daemon = fixture.spawn_daemon()?;
    let result = async {
        wait_for_file(&fixture.paths.socket, &mut daemon, &fixture.log).await?;
        timeout(Duration::from_secs(115), exercise(&fixture))
            .await
            .context("empty worker jump proof timed out")?
    }
    .await;
    fixture.finish(&mut daemon, result).await
}

async fn exercise(fixture: &RoutedFixture) -> Result<()> {
    let (paths, binary, repo) = (&fixture.paths, &fixture.binary, &fixture.repo);
    run_cli(
        paths,
        binary,
        repo,
        &["create", REMOTE, "--worker", "fixture"],
    )
    .await?;
    ensure!(
        saved_attempt(paths)?.is_none(),
        "creation launched an executor"
    );
    let prepared = workspace_status_for(paths, binary, repo, REMOTE).await?;
    ensure!(prepared["workspace"]["codexThreadId"].is_null());
    let worktree = prepared["workspace"]["worktreePath"]
        .as_str()
        .context("missing worktree")?;
    crate::tui::trust_projects(paths, &[repo, Path::new(worktree)])?;

    WorkerJump::open_empty(paths, binary, repo, REMOTE)
        .await?
        .close()
        .await?;
    eprintln!("Opened and closed the first worker TUI without sending a message");
    ensure!(
        fixture.provider.count() == 0,
        "opening an empty TUI started a turn"
    );
    let opened = workspace_status_for(paths, binary, repo, REMOTE).await?;
    let thread = opened["workspace"]["codexThreadId"]
        .as_str()
        .context("no saved thread")?;
    verify_empty_thread(paths, thread).await?;
    eprintln!("The saved worker thread has zero turns");
    let attempt = saved_attempt(paths)?.context("no worker attempt after jump")?;
    ensure!(attempt.1 == "registered");

    let reopened = WorkerJump::open_empty(paths, binary, repo, REMOTE).await?;
    ensure!(
        fixture.provider.count() == 0,
        "reopening an empty TUI started a turn"
    );
    queue_routing_check(
        &fixture.provider,
        "actor:remote-worker",
        "First worker jump verified.",
    );
    reopened
        .send("Verify the real worker from the first TUI message")
        .await?;
    reopened
        .wait_for_within("First worker jump verified.", Duration::from_secs(40))
        .await
        .with_context(|| {
            format!(
                "the first TUI turn produced {} scripted provider requests",
                fixture.provider.count()
            )
        })?;
    reopened.close().await?;
    ensure!(
        saved_attempt(paths)? == Some(attempt),
        "jump changed the worker attempt"
    );
    let current = workspace_status_for(paths, binary, repo, REMOTE).await?;
    ensure!(
        current["workspace"]["codexThreadId"] == thread,
        "jump replaced the empty thread"
    );
    ensure!(
        fixture.provider.count() == 2,
        "only the first text turn may call the provider"
    );
    fixture.provider.check()?;
    run_cli(paths, binary, repo, &["close", REMOTE, "--yes"]).await?;
    Ok(())
}

async fn verify_empty_thread(paths: &TestPaths, thread: &str) -> Result<()> {
    let mut server = RemoteAppServer::connect_with_capabilities(paths, true).await?;
    let reply = server
        .request(
            "thread/read",
            json!({"threadId":thread,"includeTurns":true}),
        )
        .await?;
    let path = reply["thread"]["path"]
        .as_str()
        .context("missing persisted rollout")?;
    ensure!(
        fs::metadata(path)?.len() > 0,
        "empty thread has no saved metadata"
    );
    ensure!(
        reply["thread"]["turns"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    Ok(())
}
