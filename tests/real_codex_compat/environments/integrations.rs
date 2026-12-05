use super::*;

pub(super) fn install(paths: &TestPaths, coordinator: &Path) -> Result<()> {
    let capture = coordinator.join("native-hook.actor");
    let script = coordinator.join("probe-mcp.py");
    fs::write(&script, include_str!("probe_mcp.py"))?;
    let python = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("python3"))
        .find(|candidate| candidate.is_file())
        .context("python3 is required for the integration-location fixture")?;
    let python = fs::canonicalize(python)?;
    let hook = format!(
        "{} {} --hook {}",
        shell_word(&python),
        shell_word(&script),
        shell_word(&capture)
    );
    fs::write(
        paths.codex_home.join("hooks.json"),
        serde_json::to_vec(&json!({"hooks": {
            "SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": hook, "timeout": 5}]}]
        }}))?,
    )?;
    let mut config = fs::read_to_string(paths.codex_home.join("config.toml"))?;
    let script = toml::Value::String(script.to_string_lossy().into_owned());
    let python = toml::Value::String(python.to_string_lossy().into_owned());
    let remote_cwd = toml::Value::String(
        paths
            .data_dir
            .join("executor-a")
            .to_string_lossy()
            .into_owned(),
    );
    config.push_str(&format!(
        "\n[mcp_servers.central_probe]\ncommand = {python}\nargs = [{script}]\nrequired = true\n\
        [mcp_servers.remote_probe]\ncommand = {python}\nargs = [{script}]\nenvironment_id = 'executor-a'\ncwd = {remote_cwd}\nrequired = true\n"
    ));
    fs::write(paths.codex_home.join("config.toml"), config)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(target_os = "linux")]
#[ignore = "requires COCO_RUN_REAL_CODEX_COMPAT=1, Codex 0.171.0 and python3; private loopback fixtures, no real model"]
async fn native_mcp_location_and_user_hook_source_do_not_follow_thread_selection() -> Result<()> {
    if !selected_contract()? {
        return Ok(());
    }
    let mut fixture = Fixture::with_integrations(true).await?;
    let result = timeout(COMPATIBILITY_TIMEOUT, locations(&mut fixture))
        .await
        .context("integration-location proof timed out")
        .and_then(|result| result);
    fixture.finish(result).await
}

#[cfg(target_os = "linux")]
async fn locations(fixture: &mut Fixture) -> Result<()> {
    let thread = fixture.start_thread(0).await?;
    for (server, owner) in [
        ("central_probe", fixture.server_pid()?),
        ("remote_probe", fixture.executors[0].pid()?),
    ] {
        let reply = fixture
            .request(
                "mcpServer/tool/call",
                json!({"threadId": thread,
            "server": server, "tool": "where", "arguments": {}}),
            )
            .await?;
        ensure!(reply["isError"] != true, "native MCP call failed: {reply}");
        let observation: Value = serde_json::from_str(
            reply["content"][0]["text"]
                .as_str()
                .context("missing MCP observation")?,
        )?;
        assert_owner(&observation, owner, fixture)?;
    }
    ensure!(
        fixture.provider.count() == 0,
        "direct MCP calls caused inference"
    );
    fixture.select(&thread, 1).await?;
    let retained = fixture
        .request(
            "mcpServer/tool/call",
            json!({"threadId": thread,
        "server": "remote_probe", "tool": "where", "arguments": {}}),
        )
        .await?;
    let observation = serde_json::from_str(
        retained["content"][0]["text"]
            .as_str()
            .context("missing retained MCP observation")?,
    )?;
    assert_owner(&observation, fixture.executors[0].pid()?, fixture)?;
    fixture.probe(&thread, 1, "with-integrations").await?;
    let hooks = fs::read_to_string(fixture.coordinator.join("native-hook.actor"))
        .context("user-level native SessionStart hook did not produce its ancestry observation")?;
    ensure!(!hooks.is_empty(), "native user hook did not execute");
    for line in hooks.lines() {
        assert_owner(&serde_json::from_str(line)?, fixture.server_pid()?, fixture)?;
    }
    fixture.assert_selection(&thread, Some(1)).await
}

#[cfg(target_os = "linux")]
fn assert_owner(observation: &Value, owner: u32, fixture: &Fixture) -> Result<()> {
    let ancestors = observation["ancestors"]
        .as_array()
        .context("missing physical process ancestry")?;
    ensure!(
        ancestors.contains(&json!(owner)),
        "missing expected process owner {owner}: {observation}"
    );
    for other in [
        fixture.server_pid()?,
        fixture.executors[0].pid()?,
        fixture.executors[1].pid()?,
    ] {
        if other != owner {
            ensure!(
                !ancestors.contains(&json!(other)),
                "observed wrong process owner {other}: {observation}"
            );
        }
    }
    Ok(())
}
