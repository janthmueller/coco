use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};

use super::*;

#[tokio::test]
async fn status_opt_in_uses_the_envelope_and_accepts_a_legacy_reply() -> Result<()> {
    let fixture = Fixture::new(vec![vec![row("repo", "agent", "idle")]], vec![]).await?;
    let status = fixture.json(&["status", "-a", "--json"]).await?;
    assert_eq!(names(&status), ["agent"]);
    assert!(status["workspaces"][0].get("execution").is_none());
    assert!(status["workspaces"][0].get("executorStatus").is_none());
    fixture.json(&["list", "-a", "--json"]).await?;
    let calls = fixture.calls();
    let [status, list] = calls.as_slice() else {
        anyhow::bail!("expected one request per command")
    };
    assert_eq!(status["includeWorkspaceExecution"], true);
    assert_eq!(status["includeWorkspaceExecutor"], true);
    assert!(status["params"].get("includeWorkspaceExecution").is_none());
    assert!(status["params"].get("includeWorkspaceExecutor").is_none());
    assert!(list.get("includeWorkspaceExecution").is_none());
    assert!(list.get("includeWorkspaceExecutor").is_none());
    Ok(())
}

#[tokio::test]
async fn runtime_column_and_warning_do_not_replace_the_idle_phase() -> Result<()> {
    let mut affected = row("repo", "agent", "idle");
    affected["execution"] = json!({"kind": "worker", "name": "workstation"});
    affected["executorStatus"] = json!("disconnected");
    let fixture = Fixture::new(vec![vec![affected]], vec![]).await?;
    let overview = fixture.run(&["status", "-a"]).await?;
    assert!(overview.status.success());
    let overview = std::str::from_utf8(&overview.stdout)?;
    assert!(overview.contains("● Idle"), "{overview}");
    assert!(
        overview.contains("! Runtime needs attention in 1 workspace."),
        "{overview}"
    );
    assert!(
        !overview.lines().next().unwrap().contains("RUNTIME"),
        "{overview}"
    );

    let expanded = fixture.run(&["status", "-a", "--runtime"]).await?;
    assert!(expanded.status.success());
    let expanded = std::str::from_utf8(&expanded.stdout)?;
    let columns = expanded
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    assert!(
        columns.windows(2).any(|pair| pair == ["STATE", "RUNTIME"]),
        "{expanded}"
    );
    assert!(expanded.contains("● Idle  Disconnected"), "{expanded}");
    assert!(!expanded.contains("Runtime needs attention"), "{expanded}");

    let json = fixture.json(&["status", "-a", "--json"]).await?;
    assert_eq!(json["workspaces"][0]["phase"], "idle");
    assert_eq!(json["workspaces"][0]["executorStatus"], "disconnected");
    assert_eq!(json["workspaces"][0]["execution"]["name"], "workstation");
    Ok(())
}

#[tokio::test]
async fn follow_refreshes_the_worker_even_when_the_workspace_state_does_not_change() -> Result<()> {
    let mut before = row("repo", "agent", "idle");
    before["execution"] = json!({"kind": "worker", "name": "workstation"});
    let mut after = before.clone();
    after["execution"]["name"] = "buildbox".into();
    let fixture = Fixture::new(vec![vec![before], vec![after]], vec![]).await?;
    let output = follow_until(&fixture, &["status", "-af"], "buildbox").await?;
    assert!(output.contains("WORKER") && output.contains("workstation"));
    Ok(())
}

#[tokio::test]
async fn follow_refreshes_a_runtime_disconnect_while_the_conversation_stays_idle() -> Result<()> {
    let mut before = row("repo", "agent", "idle");
    before["execution"] = json!({"kind": "worker", "name": "workstation"});
    before["executorStatus"] = json!("connected");
    let mut after = before.clone();
    after["executorStatus"] = json!("disconnected");
    let fixture = Fixture::new(vec![vec![before], vec![after]], vec![]).await?;
    let output = follow_until(&fixture, &["status", "-af", "--runtime"], "Disconnected").await?;
    assert!(output.contains("● Idle  Connected"), "{output}");
    assert!(output.contains("● Idle  Disconnected"), "{output}");
    Ok(())
}

#[tokio::test]
async fn follow_resources_drops_missing_worker_values_without_losing_other_workspaces() -> Result<()>
{
    let workspace = |name, memory_bytes| {
        let mut item = row("repo", name, "idle");
        item["execution"] = json!({"kind": "worker", "name": "workstation"});
        item["executorStatus"] = json!("connected");
        item["runtimeResources"] = json!({
            "backend": "exec_server", "state": "running", "scope": "cgroup_v2",
            "memoryCurrentBytes": memory_bytes, "processCount": 2, "cpuPercent": 25.0,
        });
        item
    };
    let alpha = workspace("alpha", 12 * 1024 * 1024);
    let beta = workspace("beta", 24 * 1024 * 1024);
    let mut disconnected = alpha.clone();
    disconnected["executorStatus"] = json!("disconnected");
    disconnected
        .as_object_mut()
        .unwrap()
        .remove("runtimeResources");
    let fixture = Fixture::new(
        vec![
            vec![alpha, beta],
            vec![disconnected, workspace("beta", 32 * 1024 * 1024)],
        ],
        vec![],
    )
    .await?;
    let output = follow_until(&fixture, &["status", "-afr", "--runtime"], "32.0 MiB").await?;
    assert!(
        output.contains("12.0 MiB") && output.contains("24.0 MiB"),
        "{output}"
    );
    let missing = output
        .lines()
        .find(|line| line.contains("alpha") && line.contains("Disconnected"))
        .unwrap();
    assert!(
        missing.contains("—") && !missing.contains("MiB"),
        "{output}"
    );
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| call["params"]["includeResources"] == true)
    );
    Ok(())
}

async fn follow_until(fixture: &Fixture, args: &[&str], expected: &str) -> Result<String> {
    let mut child = fixture
        .command(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let output = tokio::time::timeout(Duration::from_secs(8), async {
        let mut output = String::new();
        while !output.contains(expected) {
            let mut line = String::new();
            anyhow::ensure!(
                stdout.read_line(&mut line).await? > 0,
                "follow exited before reporting the change"
            );
            output.push_str(&line);
            anyhow::ensure!(output.len() < 65536, "unexpectedly large follow output");
        }
        Ok::<_, anyhow::Error>(output)
    })
    .await??;
    assert!(!output.contains('\x1b'));
    assert!(child.try_wait()?.is_none());
    child.kill().await?;
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| call["method"] == "workspace.list")
    );
    Ok(output)
}
