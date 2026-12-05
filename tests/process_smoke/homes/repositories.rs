use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_list_combines_homes_and_repo_remove_only_unregisters_on_the_chosen_home() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let path = left.repository.to_str().unwrap();
    // Exercise the identical path and ID on independent home inventories.
    client
        .run(&["--home", "other", "repo", "add", path])
        .await?;
    verify_inventory(&client, &left).await?;

    let before = fs::read_to_string(&client.ssh_log)?;
    let rejected = client
        .capture(&["--all-repos", "repo", "list"], false)
        .await?;
    assert!(!rejected.status.success() && client.diagnostic(&rejected).contains("does not accept"));
    let rejected = client
        .capture(&["--home", "lab", "repo", "remove", "."], false)
        .await?;
    assert!(
        !rejected.status.success()
            && client
                .diagnostic(&rejected)
                .contains("needs an absolute path")
    );
    assert_eq!(fs::read_to_string(&client.ssh_log)?, before);

    let removed = client.run(&["--home", "lab", "repo", "rm", path]).await?;
    assert!(client.diagnostic(&removed).contains("Removed repository"));
    assert!(left.repository.join(".git").is_dir());
    let scoped = cli_json(
        &client
            .run(&["--home", "lab", "repo", "list", "--json"])
            .await?,
    )?;
    assert_eq!(scoped["repositories"], json!([]));
    let complete = cli_json(&client.run(&["repo", "list", "--json"]).await?)?;
    assert_eq!(complete["complete"], true);
    assert_eq!(complete["repositories"].as_array().unwrap().len(), 2);
    assert!(
        complete["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["home"] == "other" && repo["rootPath"] == path)
    );

    right.create("fix/keep-repo").await?;
    let guarded = client
        .capture(
            &[
                "--home",
                "other",
                "repo",
                "remove",
                right.repository.to_str().unwrap(),
            ],
            false,
        )
        .await?;
    assert!(
        !guarded.status.success()
            && client
                .diagnostic(&guarded)
                .contains("REPOSITORY_HAS_WORKSPACES")
    );

    left.stop().await?;
    verify_unavailable(&client, &complete["repositories"]).await?;
    right.stop().await?;
    let offline = client.capture(&["repo", "list", "--json"], false).await?;
    assert!(!offline.status.success());
    let offline: Value = serde_json::from_slice(&offline.stdout)?;
    assert_eq!(offline["complete"], false);
    assert_eq!(offline["repositories"], json!([]));
    assert_eq!(
        offline["homes"],
        json!([
            {"name":"lab","available":false}, {"name":"other","available":false}
        ])
    );
    Ok(())
}

async fn verify_inventory(client: &Client, left: &TestHome) -> Result<()> {
    let aggregate = cli_json(&client.run(&["repo", "ls", "--json"]).await?)?;
    assert_eq!(aggregate["complete"], true);
    assert_eq!(
        aggregate["homes"],
        json!([
            {"name":"lab","available":true}, {"name":"other","available":true}
        ])
    );
    let entries = aggregate["repositories"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    let shared = entries
        .iter()
        .filter(|entry| entry["rootPath"] == json!(left.repository))
        .collect::<Vec<_>>();
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0]["id"], shared[1]["id"]);
    assert_eq!(shared[0]["home"], "lab");
    assert_eq!(shared[1]["home"], "other");

    let scoped = cli_json(
        &client
            .run(&["--home", "lab", "repo", "list", "--json"])
            .await?,
    )?;
    assert!(scoped.get("homes").is_none() && scoped.get("complete").is_none());
    let mut expected = scoped["repositories"][0].clone();
    expected["home"] = json!("lab");
    assert_eq!(*shared[0], expected);
    let text = client.run(&["repo", "list"]).await?;
    let stdout = String::from_utf8(text.stdout)?;
    assert!(
        stdout.starts_with("HOME") && stdout.contains("lab") && stdout.contains("other"),
        "{stdout}"
    );
    Ok(())
}

async fn verify_unavailable(client: &Client, reachable: &Value) -> Result<()> {
    let json = client.capture(&["repo", "list", "--json"], false).await?;
    assert!(!json.status.success());
    let partial: Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["repositories"], *reachable);
    assert_eq!(
        partial["homes"],
        json!([
            {"name":"lab","available":false}, {"name":"other","available":true}
        ])
    );
    let human = client.capture(&["repo", "list"], false).await?;
    assert!(!human.status.success());
    assert!(String::from_utf8(human.stdout)?.contains("other"));
    assert!(String::from_utf8(human.stderr)?.contains("Could not check homes: lab"));
    Ok(())
}
