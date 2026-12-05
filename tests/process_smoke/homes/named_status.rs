use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_status_finds_other_homes_without_treating_partial_results_as_unique() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let row = right.create("fix/login").await?;
    let right_id = row["id"].as_str().unwrap();
    let unique = cli_json(
        &client
            .run(&["status", "fix/login", "-rucq", "--json"])
            .await?,
    )?;
    assert_unique(&unique, right_id);
    assert_eq!(unique["complete"], true);
    assert_eq!(unique["unavailableHomes"], json!([]));
    assert!(unique["usage"]["cost"].is_object());
    assert_eq!(unique["accountQuota"]["status"], "available");
    assert!(unique["clients"].is_array());

    left.create("fix/login").await?;
    let second_repo = directory.path().join("left/second");
    prepare_repository(&second_repo)?;
    run_cli(&left.paths, &second_repo, &["create", "fix/login"]).await?;
    verify_duplicates(&client, &left.repository, &second_repo, &right.repository).await?;
    let exact = cli_json(
        &client
            .run(&["status", &right_id.to_ascii_uppercase(), "--json"])
            .await?,
    )?;
    assert_unique(&exact, right_id);
    assert_eq!(exact["complete"], true);

    let scoped = cli_json(
        &client
            .run(&["--home", "other", "status", "fix/login", "--json"])
            .await?,
    )?;
    assert_eq!(scoped["workspace"]["id"], right_id);
    assert!(scoped.get("matches").is_none());
    let missing = status_json_failure(&client, "missing").await?;
    assert_eq!(missing["matches"], json!([]));
    assert_eq!(missing["complete"], true);

    left.stop().await?;
    let partial = status_json_failure(&client, "fix/login").await?;
    assert_unique(&partial, right_id);
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["unavailableHomes"], json!(["lab"]));
    let missing = status_json_failure(&client, "missing").await?;
    assert_eq!(missing["matches"], json!([]));
    assert_eq!(missing["complete"], false);
    let partial = client.capture(&["status", "fix/login"], false).await?;
    assert_eq!(partial.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&partial.stdout).starts_with("Home: other · "));
    assert_eq!(
        String::from_utf8_lossy(&partial.stderr).trim(),
        "Could not check homes: lab"
    );
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_status_finds_closed_workspaces_that_jump_cannot_open() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let row = right.create("fix/closed").await?;
    run_cli(
        &right.paths,
        &right.repository,
        &["close", "fix/closed", "--yes"],
    )
    .await?;
    let closed = cli_json(&client.run(&["status", "fix/closed", "--json"]).await?)?;
    assert_unique(&closed, row["id"].as_str().unwrap());
    assert_eq!(closed["workspace"]["phase"], "closed");
    let jump = client
        .capture(&["jump", "fix/closed", "--no-input"], true)
        .await?;
    assert!(!jump.status.success());
    assert!(
        client
            .diagnostic(&jump)
            .contains("no open workspace matches")
    );
    left.stop().await?;
    right.stop().await
}

async fn verify_duplicates(
    client: &Client,
    first: &Path,
    second: &Path,
    third: &Path,
) -> Result<()> {
    let before = fs::read_to_string(&client.ssh_log)?.lines().count();
    let result = status_json_failure(client, "fix/login").await?;
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().count(),
        before + 2
    );
    assert_eq!(result["complete"], true);
    assert!(result.get("workspace").is_none());
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 3);
    for (path, home) in [(first, "lab"), (second, "lab"), (third, "other")] {
        assert!(
            matches.iter().any(|row| {
                row["home"] == home
                    && row["repositoryPath"] == json!(path)
                    && row["workspaceName"] == "fix/login"
            }),
            "{matches:?}"
        );
    }
    let human = client
        .capture(&["status", "fix/login", "-f"], false)
        .await?;
    assert_eq!(human.status.code(), Some(1));
    let output = String::from_utf8_lossy(&human.stdout);
    assert!(output.contains("Multiple workspaces match 'fix/login'"));
    assert!(output.contains("lab") && output.contains("other"));
    assert!(human.stderr.is_empty());
    Ok(())
}

async fn status_json_failure(client: &Client, reference: &str) -> Result<Value> {
    let result = client
        .capture(&["status", reference, "--json"], false)
        .await?;
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stderr.is_empty(), "{}", client.diagnostic(&result));
    cli_json(&result)
}

fn assert_unique(result: &Value, id: &str) {
    assert_eq!(result["workspace"]["id"], id);
    assert_eq!(result["home"], "other");
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["home"], "other");
    assert_eq!(matches[0]["workspaceId"], id);
}
