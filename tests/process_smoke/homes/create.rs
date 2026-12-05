use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_picks_one_repository_with_its_home_and_keeps_explicit_scopes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let ambiguous = client
        .capture(&["--no-input", "create", "fix/new"], false)
        .await?;
    assert!(!ambiguous.status.success());
    assert!(
        client
            .diagnostic(&ambiguous)
            .contains("more than one repository")
    );
    assert_eq!(workspaces(&client, "lab").await?, json!([]));
    assert_eq!(workspaces(&client, "other").await?, json!([]));

    let chosen = client
        .respond(
            &["create", "fix/new", "--branch", "integration/new", "-i"],
            &[
                (&["Create in repository"], "2"),
                (&["Current checkout"], "\t"),
                (&["Location"], "1"),
            ],
        )
        .await?;
    ensure!(chosen.status.success(), "{}", client.diagnostic(&chosen));
    let text = client.diagnostic(&chosen);
    assert!(
        text.contains("Create in repository") && text.contains("lab") && text.contains("other"),
        "{text}"
    );
    assert_review_destination(&text, "other", &right.repository)?;
    assert_eq!(workspaces(&client, "lab").await?, json!([]));
    let remote = workspaces(&client, "other").await?;
    assert_eq!(remote[0]["name"], "fix/new");
    assert_eq!(remote[0]["branchName"], "integration/new");
    assert_eq!(remote[0]["repository"]["rootPath"], json!(right.repository));

    // Even the legacy config naming lab must not forward home-specific
    // commands or paths unless the caller actually supplies --home.
    let before = fs::read_to_string(&client.ssh_log)?;
    let path = left.repository.to_str().unwrap();
    for arguments in [
        &["--home", "local", "repo", "list"][..],
        &[path, "status", "--json"],
        &["repo", "remove", path],
    ] {
        let local = client.capture(arguments, false).await?;
        assert!(!local.status.success());
        assert!(client.diagnostic(&local).contains("no-client-daemon.sock"));
    }
    assert_eq!(fs::read_to_string(&client.ssh_log)?, before);

    run_cli(&left.paths, &left.repository, &["repo", "remove", "."]).await?;
    let auto = client
        .respond(
            &["create", "fix/only", "-i"],
            &[(&["New branch"], "\t"), (&["Location"], "1")],
        )
        .await?;
    let text = client.diagnostic(&auto);
    ensure!(auto.status.success(), "{text}");
    assert!(!text.contains("Create in repository"), "{text}");
    assert_review_destination(&text, "other", &right.repository)?;
    assert_eq!(
        workspaces(&client, "other")
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    left.stop().await?;
    let partial = client
        .capture(&["--no-input", "create", "fix/unknown"], false)
        .await?;
    assert!(!partial.status.success());
    assert!(
        client
            .diagnostic(&partial)
            .contains("could not check homes: lab")
    );
    assert_eq!(
        workspaces(&client, "other")
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_home_review_can_be_cancelled_without_creating() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = TestHome::start(&directory.path().join("home")).await?;
    let client = Client::new(directory.path(), &home.paths, false).await?;
    let result = client
        .respond(
            &[
                "--home",
                "lab",
                home.repository.to_str().unwrap(),
                "create",
                "fix/cancel",
                "-i",
            ],
            &[(&["New branch"], "\t"), (&["Location"], "3")],
        )
        .await?;
    let text = client.diagnostic(&result);
    assert!(!result.status.success(), "{text}");
    assert!(text.contains("workspace creation cancelled"), "{text}");
    assert_review_destination(&text, "lab", &home.repository)?;
    assert_eq!(workspaces(&client, "lab").await?, json!([]));
    home.stop().await
}

pub(super) fn assert_review_destination(text: &str, home: &str, path: &Path) -> Result<()> {
    let path = path.canonicalize()?;
    assert!(text.contains("Create workspace"), "{text}");
    assert!(
        text.lines().any(|line| line.contains("Location")
            && line.contains(&format!("{home} · {}", path.display()))),
        "{text}"
    );
    Ok(())
}

async fn workspaces(client: &Client, alias: &str) -> Result<Value> {
    Ok(cli_json(&client.run(&["--home", alias, "status", "--json"]).await?)?["workspaces"].clone())
}
