use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_send_picks_across_homes_before_asking_for_the_message() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    left.create(WORKSPACE_NAME).await?;
    right.create(WORKSPACE_NAME).await?;
    let no_input = client.capture(&["--no-input", "send"], false).await?;
    assert!(!no_input.status.success());
    assert!(
        client
            .diagnostic(&no_input)
            .contains("workspace is required")
    );
    assert!(!client.ssh_log.exists());

    const INPUT: &str = "A fixture message from the picker.";
    let sent = client
        .choose_and_write(&["send", "--sort", "name"], "2", INPUT)
        .await?;
    ensure!(sent.status.success(), "{}", client.diagnostic(&sent));
    let text = client.diagnostic(&sent);
    assert!(
        text.contains("repository · lab · Prepared")
            && text.contains("repository · other · Prepared"),
        "{text}"
    );
    assert!(
        text.contains(&format!("Message for {WORKSPACE_NAME} on other:")),
        "{text}"
    );
    assert_eq!(num_sends(&left), 0);
    assert_eq!(num_sends(&right), 1);
    assert_eq!(
        request(&right.observations.lock().unwrap(), "turn/start")?.pointer("/params/input/0/text"),
        Some(&json!(INPUT))
    );
    right.finish_turn(WORKSPACE_NAME).await?;
    left.stop().await?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_send_waits_on_the_owner_not_the_default_home() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    right.create(WORKSPACE_NAME).await?;
    let waiting = client.spawn_piped(&["send", WORKSPACE_NAME, MESSAGE, "--wait"])?;
    right.finish_turn(WORKSPACE_NAME).await?;
    let output = timeout(PROCESS_TIMEOUT, waiting.wait_with_output()).await??;
    assert!(output.status.success(), "{}", client.diagnostic(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Fake Codex completed the turn."
    );
    assert!(output.stderr.is_empty(), "{}", client.diagnostic(&output));
    assert_only_one_send(&right)?;
    assert_eq!(num_sends(&left), 0);
    let ssh = fs::read_to_string(&client.ssh_log)?;
    assert_eq!(ssh.lines().filter(|line| *line == "-T lab-home").count(), 1);
    assert_eq!(
        ssh.lines().filter(|line| *line == "-T other-home").count(),
        2
    );
    left.stop().await?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_or_partial_discovery_never_sends_without_a_choice() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    left.create(WORKSPACE_NAME).await?;
    right.create(WORKSPACE_NAME).await?;
    let args = ["--no-input", "send", WORKSPACE_NAME, MESSAGE];
    let ambiguous = client.capture(&args, false).await?;
    assert!(!ambiguous.status.success());
    assert!(client.diagnostic(&ambiguous).contains("ambiguous"));
    assert_eq!((num_sends(&left), num_sends(&right)), (0, 0));
    let selected = client
        .choose(&["send", WORKSPACE_NAME, MESSAGE], "1")
        .await?;
    ensure!(
        selected.status.success(),
        "{}",
        client.diagnostic(&selected)
    );
    assert_only_one_send(&left)?;
    assert_eq!(num_sends(&right), 0);
    left.finish_turn(WORKSPACE_NAME).await?;
    left.stop().await?;
    let partial = client.capture(&args, false).await?;
    assert!(!partial.status.success());
    assert!(
        client
            .diagnostic(&partial)
            .contains("could not check workspace homes: lab")
    );
    assert_eq!(num_sends(&right), 0);
    let selected = client
        .choose(&["send", WORKSPACE_NAME, MESSAGE], "1")
        .await?;
    ensure!(
        selected.status.success(),
        "{}",
        client.diagnostic(&selected)
    );
    assert_only_one_send(&right)?;
    right.finish_turn(WORKSPACE_NAME).await?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_send_reply_can_be_replayed_only_on_the_original_home() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let workspace = right.create(WORKSPACE_NAME).await?;
    let id = workspace["id"].as_str().unwrap();
    client.lose_reply("__home-send-v1")?;
    let lost = client
        .capture(&["send", WORKSPACE_NAME, MESSAGE], false)
        .await?;
    assert!(!lost.status.success());
    let error = std::str::from_utf8(&lost.stderr)?;
    assert!(error.contains("submission was not confirmed"), "{error}");
    let (_, operation) = error
        .split_once("Operation ID: ")
        .context("missing recovery ID")?;
    let (operation, _) = operation
        .split_once('.')
        .context("missing recovery separator")?;
    assert!(uuid::Uuid::try_parse(operation).is_ok());
    assert!(error.contains(&format!("coco --home other status {id}")));
    assert!(!error.contains(MESSAGE));
    assert_only_one_send(&right)?;
    assert_eq!(num_sends(&left), 0);

    let before = fs::read_to_string(&client.ssh_log)?;
    let unscoped = client
        .capture(&["send", id, MESSAGE, "--operation-id", operation], false)
        .await?;
    assert!(!unscoped.status.success());
    assert!(client.diagnostic(&unscoped).contains("use --home NAME"));
    assert_eq!(fs::read_to_string(&client.ssh_log)?, before);

    client
        .run(&[
            "--home",
            "other",
            "send",
            id,
            MESSAGE,
            "--operation-id",
            operation,
        ])
        .await?;
    assert_only_one_send(&right)?;
    right.finish_turn(WORKSPACE_NAME).await?;
    left.stop().await?;
    right.stop().await
}

fn num_sends(home: &TestHome) -> usize {
    home.observations
        .lock()
        .unwrap()
        .iter()
        .filter(|row| row["method"] == "turn/start")
        .count()
}

fn assert_only_one_send(home: &TestHome) -> Result<()> {
    assert_eq!(num_sends(home), 1);
    let observed = home.observations.lock().unwrap();
    let turn = request(&observed, "turn/start")?;
    assert_eq!(turn.pointer("/params/input/0/text"), Some(&json!(MESSAGE)));
    Ok(())
}
