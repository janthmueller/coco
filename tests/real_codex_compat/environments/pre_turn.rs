use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires COCO_RUN_REAL_CODEX_COMPAT=1 and Codex 0.171.0; private loopback fixtures, no real model"]
async fn native_settings_cover_pre_turn_review_and_compaction_consumers() -> Result<()> {
    if !selected_contract()? {
        return Ok(());
    }
    let mut fixture = Fixture::new().await?;
    let result = timeout(COMPATIBILITY_TIMEOUT, pre_turn(&mut fixture))
        .await
        .context("pre-turn native proof timed out")
        .and_then(|result| result);
    fixture.finish(result).await
}

async fn pre_turn(fixture: &mut Fixture) -> Result<()> {
    let parent = fixture.start_thread(0).await?;
    fixture.probe(&parent, 0, "seed").await?;
    fixture.restart().await?;
    fixture
        .request(
            "thread/resume",
            json!({"threadId": parent, "excludeTurns": true}),
        )
        .await?;
    fixture.select(&parent, 1).await?;
    fixture.provider.push(provider::command(
        "printf 'actor:%s\\n' \"${COCO_EXECUTOR_PROOF:-coordinator}\"; printf '%s' \"${COCO_EXECUTOR_PROOF:-coordinator}\" > review.actor"
    ), None);
    fixture.provider.push(
        provider::text(
            &json!({"findings": [], "overall_correctness": "patch is correct",
        "overall_explanation": "Synthetic review complete.", "overall_confidence_score": 1.0})
            .to_string(),
        ),
        Some("actor:executor-b".to_owned()),
    );
    fixture.request("review/start", json!({"threadId": parent, "delivery": "inline",
        "target": {"type": "custom", "instructions": "Run the scripted local execution-location probe."}})).await?;
    let completed = fixture.notification("turn/completed", &parent).await?;
    ensure!(
        completed["params"]["turn"]["status"] == "completed",
        "review failed: {completed}"
    );
    ensure!(
        fs::read_to_string(fixture.executors[1].cwd.join("review.actor"))? == "executor-b",
        "review did not execute on selected executor"
    );
    ensure!(
        !fixture.coordinator.join("review.actor").exists()
            && !fixture.executors[0].cwd.join("review.actor").exists(),
        "review affected another execution environment"
    );
    fixture.assert_selection(&parent, Some(1)).await?;

    let fork = fixture
        .request(
            "thread/fork",
            json!({"threadId": parent, "excludeTurns": true}),
        )
        .await?;
    let child = fork["thread"]["id"].as_str().context("missing child id")?;
    fixture.select(child, 0).await?;
    let before = fixture.provider.count();
    fixture
        .provider
        .push(provider::text("Synthetic compacted history."), None);
    fixture
        .request("thread/compact/start", json!({"threadId": child}))
        .await?;
    let compacted = fixture.notification("turn/completed", child).await?;
    ensure!(
        compacted["params"]["turn"]["status"] == "completed",
        "compaction failed: {compacted}"
    );
    ensure!(
        fixture.provider.count() == before + 1,
        "unexpected compaction inference count"
    );
    fixture.assert_selection(child, Some(0)).await?;
    fixture.probe(child, 0, "after-compact").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires COCO_RUN_REAL_CODEX_COMPAT=1 and Codex 0.171.0; private loopback fixtures, no real model"]
async fn native_user_shell_and_host_filesystem_api_are_not_worker_shortcuts() -> Result<()> {
    if !selected_contract()? {
        return Ok(());
    }
    let mut fixture = Fixture::new().await?;
    let result = timeout(COMPATIBILITY_TIMEOUT, host_paths(&mut fixture))
        .await
        .context("host-path native proof timed out")
        .and_then(|result| result);
    fixture.finish(result).await
}

async fn host_paths(fixture: &mut Fixture) -> Result<()> {
    let thread = fixture.start_thread(0).await?;
    fixture
        .request(
            "thread/shellCommand",
            json!({"threadId": thread,
        "command": "printf unexpected > user-shell.actor", "timeoutMs": 1000}),
        )
        .await?;
    let error = fixture.notification("error", &thread).await?;
    ensure!(
        error
            .to_string()
            .contains("shell is unavailable in this session"),
        "unexpected shell rejection: {error}"
    );
    fixture.notification("turn/completed", &thread).await?;
    for root in std::iter::once(&fixture.coordinator)
        .chain(fixture.executors.iter().map(|executor| &executor.cwd))
    {
        ensure!(
            !root.join("user-shell.actor").exists(),
            "user shell unexpectedly executed"
        );
    }
    fixture
        .request(
            "fs/writeFile",
            json!({"path": fixture.coordinator.join("host-api.txt"), "dataBase64": "aG9zdC1vbmx5"}),
        )
        .await?;
    ensure!(
        fs::read_to_string(fixture.coordinator.join("host-api.txt"))? == "host-only",
        "host fs API did not write centrally"
    );
    let read = fixture
        .request(
            "fs/readFile",
            json!({"path": fixture.coordinator.join("host-api.txt")}),
        )
        .await?;
    ensure!(
        read["dataBase64"] == "aG9zdC1vbmx5",
        "unexpected host fs API read"
    );
    ensure!(
        fixture.provider.count() == 0,
        "host-only operations caused inference"
    );
    Ok(())
}
