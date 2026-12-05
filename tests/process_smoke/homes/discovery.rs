use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unscoped_jump_finds_the_owner_and_never_guesses_during_partial_discovery() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let workspace = right.create(WORKSPACE_NAME).await?;
    let checkout = workspace["worktreePath"].as_str().unwrap();

    // The old config named lab as its default. Both a name and an exact ID
    // must find the workspace on the other authority without a default.
    let named = client
        .capture(&["--no-input", "jump", WORKSPACE_NAME], true)
        .await?;
    ensure!(named.status.success(), "{}", client.diagnostic(&named));
    assert_jump_home(&client, &right, checkout)?;
    let exact = client
        .capture(
            &["--no-input", "jump", workspace["id"].as_str().unwrap()],
            true,
        )
        .await?;
    ensure!(exact.status.success(), "{}", client.diagnostic(&exact));
    assert!(!left.paths.jump_args.exists());

    left.create(WORKSPACE_NAME).await?;
    verify_duplicate_and_picker(&client, &right, checkout).await?;
    left.stop().await?;
    verify_partial_and_explicit(&client, &right, checkout).await?;
    right.stop().await
}

async fn verify_duplicate_and_picker(
    client: &Client,
    right: &TestHome,
    checkout: &str,
) -> Result<()> {
    let duplicate = client
        .capture(&["--no-input", "jump", WORKSPACE_NAME], true)
        .await?;
    assert!(!duplicate.status.success());
    let text = client.diagnostic(&duplicate);
    assert!(
        text.contains("ambiguous") && text.contains("lab ·") && text.contains("other ·"),
        "{text}"
    );

    let chosen = client.choose(&["jump", "--sort", "name"], "2").await?;
    ensure!(chosen.status.success(), "{}", client.diagnostic(&chosen));
    let text = client.diagnostic(&chosen);
    assert!(
        text.contains("repository · lab · Prepared")
            && text.contains("repository · other · Prepared"),
        "{text}"
    );
    assert_jump_home(client, right, checkout)
}

async fn verify_partial_and_explicit(
    client: &Client,
    right: &TestHome,
    checkout: &str,
) -> Result<()> {
    let blocked = client
        .capture(&["--no-input", "jump", WORKSPACE_NAME], true)
        .await?;
    assert!(!blocked.status.success());
    assert!(
        client
            .diagnostic(&blocked)
            .contains("could not check workspace homes: lab")
    );
    assert!(
        !fs::read_to_string(&client.ssh_log)?
            .lines()
            .last()
            .unwrap()
            .starts_with("-tt")
    );

    let missing = client.capture(&["jump", "missing"], true).await?;
    assert!(!missing.status.success());
    assert!(
        client
            .diagnostic(&missing)
            .contains("on reachable homes; could not check: lab")
    );
    let chosen = client.choose(&["jump", WORKSPACE_NAME], "1").await?;
    ensure!(chosen.status.success(), "{}", client.diagnostic(&chosen));
    assert!(
        client
            .diagnostic(&chosen)
            .contains("Could not check homes: lab")
    );
    assert_jump_home(client, right, checkout)?;

    let commands_before = fs::read_to_string(&client.ssh_log)?.lines().count();
    let picked = client
        .capture(&["--home", "other", "jump", WORKSPACE_NAME], true)
        .await?;
    ensure!(picked.status.success(), "{}", client.diagnostic(&picked));
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().count(),
        commands_before + 1
    );
    assert_jump_home(client, right, checkout)
}

fn assert_jump_home(client: &Client, home: &TestHome, checkout: &str) -> Result<()> {
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().last(),
        Some("-tt other-home")
    );
    let arguments = read_arguments(&home.paths.jump_args)?;
    assert!(
        arguments
            .windows(2)
            .any(|arguments| arguments == ["-C", checkout])
    );
    Ok(())
}
