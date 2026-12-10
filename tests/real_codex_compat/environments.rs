use super::*;

#[cfg(target_os = "linux")]
#[path = "environments/compose.rs"]
mod compose;
#[cfg(target_os = "linux")]
#[path = "environments/coordinator.rs"]
mod coordinator;
#[path = "environments/executor.rs"]
mod executor;
#[path = "environments/integrations.rs"]
mod integrations;
#[path = "environments/pre_turn.rs"]
mod pre_turn;
#[path = "environments/provider.rs"]
mod provider;
#[path = "environments/support.rs"]
mod support;

use support::Fixture;

// Native metadata selects real tool shapes; every response still comes from loopback.
const MODEL: &str = "gpt-6.2-sol";

fn selected_contract() -> Result<bool> {
    require_explicit_opt_in()?;
    let expected = codex_compat::expected_version();
    if expected != "codex-cli 0.171.0" {
        eprintln!(
            "Skipping environment settings proof for {expected}: this experimental contract is verified only on 0.171.0; baseline compatibility tests remain applicable."
        );
        return Ok(false);
    }
    Ok(true)
}

fn selected_worker_contract() -> Result<bool> {
    require_explicit_opt_in()?;
    let expected = codex_compat::expected_version();
    ensure!(
        matches!(expected.as_str(), "codex-cli 0.171.0" | "codex-cli 0.175.0"),
        "Remote Worker proof requires Codex 0.171.0 or 0.175.0, got {expected}"
    );
    Ok(true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires COCO_RUN_REAL_CODEX_COMPAT=1 and Codex 0.171.0; private loopback fixtures, no real model"]
async fn native_environment_settings_route_tools_after_start_resume_and_fork() -> Result<()> {
    if !selected_contract()? {
        return Ok(());
    }
    let mut fixture = Fixture::new().await?;
    let result = timeout(COMPATIBILITY_TIMEOUT, routing(&mut fixture))
        .await
        .context("native routing proof timed out")
        .and_then(|result| result);
    fixture.finish(result).await
}

async fn routing(fixture: &mut Fixture) -> Result<()> {
    let parent = fixture.start_thread(0).await?;
    fixture.probe(&parent, 0, "fresh").await?;
    fixture.restart().await?;
    fixture
        .request(
            "thread/resume",
            json!({"threadId": parent, "excludeTurns": true}),
        )
        .await?;
    fixture.assert_default_selection(&parent).await?;
    fixture.select(&parent, 1).await?;
    fixture.probe(&parent, 1, "resumed").await?;
    settings_edges(fixture, &parent).await?;

    let forked = fixture
        .request(
            "thread/fork",
            json!({"threadId": parent, "excludeTurns": true}),
        )
        .await?;
    let child = forked["thread"]["id"]
        .as_str()
        .context("fork returned no id")?;
    ensure!(child != parent, "fork reused parent identity");
    fixture.assert_default_selection(child).await?;
    fixture.select(child, 0).await?;
    fixture.probe(child, 0, "forked").await?;
    fixture.assert_selection(&parent, Some(1)).await?;
    fixture.probe(&parent, 1, "parent-retained").await
}

async fn settings_edges(fixture: &mut Fixture, thread: &str) -> Result<()> {
    let before = fixture.provider.count();
    for params in [
        json!({"threadId": thread}),
        json!({"threadId": thread, "environments": null}),
    ] {
        fixture.request("thread/settings/update", params).await?;
        fixture.assert_selection(thread, Some(1)).await?;
    }
    let mut invalid = fixture.executors[0].selection();
    invalid["environmentId"] = json!("not-registered");
    let rejected = fixture
        .request(
            "thread/settings/update",
            json!({"threadId": thread, "environments": [invalid]}),
        )
        .await;
    ensure!(
        rejected.is_err(),
        "native settings accepted an unknown environment"
    );
    fixture.assert_selection(thread, Some(1)).await?;
    fixture
        .request(
            "thread/settings/update",
            json!({"threadId": thread, "environments": []}),
        )
        .await?;
    fixture.assert_selection(thread, None).await?;
    fixture.select(thread, 1).await?;
    ensure!(
        fixture.provider.count() == before,
        "settings edge cases caused inference"
    );
    Ok(())
}
