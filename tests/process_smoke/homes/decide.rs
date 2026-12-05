use super::*;
use fixture::TestHome;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const APPROVAL: &str = "Choose an option";
const PRIVATE_PROMPT: &str = "Verify the worktree before continuing";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decide_finds_only_the_exact_id_among_two_pending_homes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let left_id = pending(&left).await?;
    let right_id = pending(&right).await?;
    assert_ne!(left_id, right_id);

    let unknown = uuid::Uuid::new_v4().to_string();
    let missing = client
        .capture(&["decide", &unknown, "--choice", "1"], false)
        .await?;
    assert_rejected(&client, &missing, "was not found on any configured home");
    let before = fs::read_to_string(&client.ssh_log)?;
    for scope in ["-a", "-g", "/somewhere"] {
        let rejected = client.capture(&[scope, "decide", &right_id], false).await?;
        assert_rejected(
            &client,
            &rejected,
            "does not accept a leading repository path",
        );
        assert_eq!(fs::read_to_string(&client.ssh_log)?, before);
    }
    assert_eq!((responses(&left), responses(&right)), (0, 0));

    let answered = client
        .respond(&["decide", &right_id], &[(&[APPROVAL], "1")])
        .await?;
    let text = client.diagnostic(&answered);
    ensure!(answered.status.success(), "{text}");
    assert!(
        text.contains("Home: other") && text.contains(PRIVATE_PROMPT),
        "{text}"
    );
    right.complete_turn(WORKSPACE_NAME).await?;
    assert_eq!((responses(&left), responses(&right)), (0, 1));
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().last(),
        Some("-tt other-home")
    );
    let resolved = client
        .capture(&["decide", &right_id, "--choice", "1"], false)
        .await?;
    assert_rejected(&client, &resolved, "is resolved on other");
    assert_eq!((responses(&left), responses(&right)), (0, 1));

    client
        .run(&["--no-input", "decide", &left_id, "--choice", "1"])
        .await?;
    left.complete_turn(WORKSPACE_NAME).await?;
    assert_eq!((responses(&left), responses(&right)), (1, 1));
    left.stop().await?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_coverage_requires_an_explicit_home() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut home = TestHome::start(&directory.path().join("home")).await?;
    let client = Client::new(directory.path(), &home.paths, false).await?;
    let id = pending(&home).await?;
    let partial = client
        .capture(&["decide", &id, "--choice", "1"], false)
        .await?;
    assert_rejected(
        &client,
        &partial,
        "could not check workspace homes: offline",
    );
    assert_eq!(responses(&home), 0);
    assert_eq!(fs::read_to_string(&client.ssh_log)?.lines().count(), 2);

    client
        .run(&["--home", "lab", "decide", &id, "--choice", "1"])
        .await?;
    home.complete_turn(WORKSPACE_NAME).await?;
    assert_eq!(responses(&home), 1);
    assert_eq!(fs::read_to_string(&client.ssh_log)?.lines().count(), 3);
    home.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_answered_elsewhere_while_the_prompt_is_open_cannot_be_sent_again() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let mut right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    let id = pending(&right).await?;
    let mut waiting = client.spawn_at_prompt(&["decide", &id], APPROVAL)?;
    wait_until_prompted(&mut waiting).await?;

    right.finish_turn(WORKSPACE_NAME).await?;
    waiting
        .stdin
        .take()
        .context("missing PTY input")?
        .write_all(b"1\n")
        .await?;
    let stale = timeout(PROCESS_TIMEOUT, waiting.wait_with_output()).await??;
    let text = client.diagnostic(&stale);
    assert!(
        !stale.status.success() && text.contains("INVALID_DECISION_STATE"),
        "{text}"
    );
    assert_eq!((responses(&left), responses(&right)), (0, 1));
    left.stop().await?;
    right.stop().await
}

async fn pending(home: &TestHome) -> Result<String> {
    home.create(WORKSPACE_NAME).await?;
    run_cli(
        &home.paths,
        &home.repository,
        &["send", WORKSPACE_NAME, MESSAGE],
    )
    .await?;
    let status = wait_for_named_workspace_phase(
        &home.paths,
        &home.repository,
        WORKSPACE_NAME,
        "waiting_for_approval",
    )
    .await?;
    Ok(status["openDecisions"][0]["id"]
        .as_str()
        .context("expected pending decision")?
        .to_owned())
}

async fn wait_until_prompted(child: &mut Child) -> Result<()> {
    let mut stdout = BufReader::new(child.stdout.take().context("missing PTY output")?);
    timeout(PROCESS_TIMEOUT, async {
        loop {
            let mut line = String::new();
            ensure!(
                stdout.read_line(&mut line).await? > 0,
                "PTY exited before prompting"
            );
            if line.contains(APPROVAL) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    child.stdout = Some(stdout.into_inner());
    Ok(())
}

fn responses(home: &TestHome) -> usize {
    home.observations
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame["id"] == 900)
        .count()
}

fn assert_rejected(client: &Client, output: &Output, message: &str) {
    let text = client.diagnostic(output);
    assert!(!output.status.success() && text.contains(message), "{text}");
    assert!(
        !text.contains(PRIVATE_PROMPT) && !text.contains(APPROVAL),
        "{text}"
    );
}
