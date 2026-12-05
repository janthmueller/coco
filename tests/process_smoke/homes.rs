use super::app_server::handle_daemon_connection;
use super::support::*;
use super::*;

#[cfg(target_os = "linux")]
#[path = "homes/clone.rs"]
mod clone;
#[path = "homes/create.rs"]
mod create;
#[path = "homes/create_here.rs"]
mod create_here;
#[path = "homes/decide.rs"]
mod decide;
#[path = "homes/discovery.rs"]
mod discovery;
#[path = "homes/fixture.rs"]
mod fixture;
#[path = "homes/follow.rs"]
mod follow;
#[path = "homes/lifecycle.rs"]
mod lifecycle;
#[path = "homes/move_source.rs"]
mod move_source;
#[path = "homes/named_status.rs"]
mod named_status;
#[path = "homes/onboarding.rs"]
mod onboarding;
#[cfg(target_os = "linux")]
#[path = "homes/onboarding_ssh.rs"]
mod onboarding_ssh;
#[path = "homes/repositories.rs"]
mod repositories;
#[path = "homes/send.rs"]
mod send;
#[path = "homes/status.rs"]
mod status;
#[path = "homes/transport.rs"]
mod transport;
#[path = "homes/worker_assignment.rs"]
mod worker_assignment;
#[cfg(target_os = "linux")]
#[path = "homes/worker_registration.rs"]
mod worker_registration;
#[cfg(target_os = "linux")]
#[path = "homes/worker_removal.rs"]
mod worker_removal;
#[path = "homes/workspace_doctor.rs"]
mod workspace_doctor;
use transport::Client;

const MESSAGE: &str = "Keep quotes ' \" $; and\nmultiple lines: ä";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_home_owns_creation_send_status_and_jump_from_a_stateless_client() -> Result<()> {
    remote_home_scenario(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires OpenSSH sshd, ssh and ssh-keygen; uses disposable keys and a scripted App Server"]
async fn openssh_home_owns_creation_send_status_and_jump_from_a_stateless_client() -> Result<()> {
    remote_home_scenario(true).await
}

async fn remote_home_scenario(real_ssh: bool) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let paths = TestPaths::new(directory.path());
    let repository = directory.path().join("home's checkout");
    let daemon_log = directory.path().join("home-daemon.log");
    prepare_repository(&repository)?;
    fs::create_dir(&paths.home)?;
    write_fake_codex(&paths.fake_codex)?;
    let mut daemon = spawn_daemon(&paths, &daemon_log)?;
    wait_for_file(&paths.codex_args, &mut daemon, &daemon_log).await?;
    let endpoint = verify_app_server_arguments(&read_arguments(&paths.codex_args)?, &paths.token)?;
    let listener = TcpListener::bind(endpoint.trim_start_matches("ws://")).await?;
    let observations = Arc::new(Mutex::new(Vec::new()));
    let (finish, completion) = oneshot::channel();
    let server = start_fixture(listener, observations.clone(), completion, None);
    wait_for_file(&paths.socket, &mut daemon, &daemon_log).await?;

    let client = Client::new(directory.path(), &paths, real_ssh).await?;
    let worktree = create_and_send(&client, &repository, real_ssh).await?;
    status::verify_partial_overview(&client, "offline", "lab", WORKSPACE_NAME).await?;
    verify_jump(&client, &paths, &endpoint, &worktree).await?;

    // Leaving the remote terminal must not stop the home's existing turn.
    let still_working = client.status().await?;
    let decision = still_working["openDecisions"][0]["id"]
        .as_str()
        .context("jump stopped or lost the active approval")?;
    client
        .run(&["--home", "lab", "decide", decision, "--choice", "1"])
        .await?;
    finish
        .send(())
        .map_err(|()| anyhow::anyhow!("fake turn was lost"))?;
    wait_for_named_workspace_phase(&paths, &repository, WORKSPACE_NAME, "idle").await?;
    verify_only_the_home_was_used(&client, &observations).await?;

    interrupt(&daemon).await?;
    assert!(timeout(PROCESS_TIMEOUT, daemon.wait()).await??.success());
    timeout(PROCESS_TIMEOUT, server).await???;
    Ok(())
}

fn start_fixture(
    listener: TcpListener,
    observations: Arc<Mutex<Vec<Value>>>,
    completion: oneshot::Receiver<()>,
    version: Option<&'static str>,
) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let websocket = tokio_tungstenite::accept_async(stream).await?;
        let initialize_reply = version.map_or_else(
            || json!({}),
            |version| json!({"userAgent": format!("fixture/{version}")}),
        );
        let daemon =
            handle_daemon_connection(websocket, observations, completion, initialize_reply);
        tokio::pin!(daemon);
        let mut relays = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                result = &mut daemon => return result,
                connection = listener.accept() => {
                    let (stream, _) = connection?;
                    relays.spawn(handle_empty_jump_relay(stream));
                }
                Some(result) = relays.join_next() => result??,
            }
        }
    })
}

async fn handle_empty_jump_relay(stream: TcpStream) -> Result<()> {
    // A prepared jump opens its relay upstream before it starts the native
    // window. The fixture window exits without sending any native requests.
    let mut websocket = tokio_tungstenite::accept_async(stream).await?;
    while let Some(Ok(message)) = websocket.next().await {
        ensure!(
            !message.is_text() && !message.is_binary(),
            "unexpected empty jump traffic"
        );
        if message.is_close() {
            break;
        }
    }
    Ok(())
}

async fn create_and_send(client: &Client, repository: &Path, real_ssh: bool) -> Result<PathBuf> {
    let path = repository.to_str().unwrap();
    client.run(&["--home", "lab", "repo", "add", path]).await?;
    if real_ssh {
        let created = client
            .respond(
                &["create", WORKSPACE_NAME, "-i"],
                &[
                    (&["Create in repository"], "1"),
                    (&["New branch"], "\t"),
                    (&["Location"], "1"),
                ],
            )
            .await?;
        ensure!(created.status.success(), "{}", client.diagnostic(&created));
        let text = client.diagnostic(&created);
        assert!(text.contains("Create in repository"), "{text}");
        create::assert_review_destination(&text, "lab", repository)?;
    } else {
        client
            .run(&["--home", "lab", "create", WORKSPACE_NAME])
            .await?;
    }
    let status = client.status().await?;
    assert_eq!(status["workspace"]["phase"], "prepared");
    let worktree = PathBuf::from(status["workspace"]["worktreePath"].as_str().unwrap());
    assert!(worktree.is_dir());
    let collection = cli_json(&client.run(&["--home", "lab", "status", "--json"]).await?)?;
    assert_eq!(collection["workspaces"].as_array().unwrap().len(), 1);
    assert!(collection.get("homes").is_none());
    if real_ssh {
        let sent = client
            .choose(&["send", WORKSPACE_NAME, MESSAGE], "1")
            .await?;
        ensure!(sent.status.success(), "{}", client.diagnostic(&sent));
        assert!(
            client
                .diagnostic(&sent)
                .contains("Could not check homes: offline")
        );
    } else {
        client
            .run(&["--home", "lab", "send", WORKSPACE_NAME, MESSAGE])
            .await?;
    }
    wait_for_approval(client).await?;
    Ok(worktree)
}

async fn wait_for_approval(client: &Client) -> Result<()> {
    timeout(PROCESS_TIMEOUT, async {
        loop {
            if client.status().await?["workspace"]["phase"] == "waiting_for_approval" {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await?
}

async fn verify_jump(
    client: &Client,
    paths: &TestPaths,
    endpoint: &str,
    worktree: &Path,
) -> Result<()> {
    let piped = client
        .capture(&["--home", "lab", "jump", WORKSPACE_NAME], false)
        .await?;
    assert!(!piped.status.success());
    assert!(String::from_utf8_lossy(&piped.stderr).contains("requires a terminal"));
    let jumped = client
        .capture(&["--home", "lab", "jump", WORKSPACE_NAME], true)
        .await?;
    ensure!(
        jumped.status.success(),
        "jump: {}",
        String::from_utf8_lossy(&jumped.stdout)
    );
    verify_jump_arguments(&read_arguments(&paths.jump_args)?, endpoint, worktree)?;
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().last(),
        Some("-tt lab-home")
    );
    let found = client.choose(&["jump", WORKSPACE_NAME], "1").await?;
    ensure!(
        found.status.success(),
        "discovered jump: {}",
        client.diagnostic(&found)
    );
    assert!(
        client
            .diagnostic(&found)
            .contains("Could not check homes: offline")
    );
    verify_jump_arguments(&read_arguments(&paths.jump_args)?, endpoint, worktree)?;
    Ok(())
}

async fn verify_only_the_home_was_used(
    client: &Client,
    observations: &Mutex<Vec<Value>>,
) -> Result<()> {
    let local = client
        .capture(&["--home", "local", "status", "-a"], false)
        .await?;
    assert!(!local.status.success());
    assert!(String::from_utf8_lossy(&local.stderr).contains("no-client-daemon.sock"));
    let offline = client
        .capture(&["--home", "offline", "status"], false)
        .await?;
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("workspace home 'offline'"));
    assert!(String::from_utf8_lossy(&offline.stderr).contains("did not retry"));
    let before = fs::read_to_string(&client.ssh_log)?;
    let unsupported = client
        .capture(&["--home", "lab", "diff", WORKSPACE_NAME], false)
        .await?;
    assert!(!unsupported.status.success());
    assert!(
        client
            .diagnostic(&unsupported)
            .contains("not available through a workspace home")
    );
    assert_eq!(fs::read_to_string(&client.ssh_log)?, before);
    let observations = observations.lock().unwrap();
    let turn = request(&observations, "turn/start")?;
    assert_eq!(turn.pointer("/params/input/0/text"), Some(&json!(MESSAGE)));
    assert_eq!(turn.pointer("/params/threadId"), Some(&json!(THREAD_ID)));
    assert!(
        !observations
            .iter()
            .any(|frame| frame["method"] == "turn/interrupt")
    );
    Ok(())
}
