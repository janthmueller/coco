use super::*;

use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

#[path = "move_source/routes.rs"]
mod routes;

const NAMED: &[&str] = &["move", WORKSPACE_NAME, "--to", "other"];
const BARE: &[&str] = &["move", "--to", "other"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dry_run_uses_the_picker_but_never_confirms_or_allocates_a_transfer() -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = Peer::start(&root.path().join("left"), "left", true)?;
    let right = Peer::start(&root.path().join("right"), "right", false)?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let capture = prepare_restricted_source(root.path())?;
    grant_source(root.path())?;
    let command = [BARE, &["--dry-run"]].concat();
    let result = client
        .respond(&command, &[(&["Move workspace"], "1")])
        .await?;
    let output = client.diagnostic(&result);
    assert!(
        result.status.success() && output.contains("left · lab"),
        "{output}"
    );
    assert!(
        !output.contains("[y/N]")
            && !output.contains("The new worktree has no branch")
            && !output.contains("Transfer ID:"),
        "{output}"
    );
    let checked = captured_frame(&capture)?;
    assert!(checked.get("transferId").is_none());
    assert_eq!(checked["workspace"], left.workspace.to_string());
    assert_eq!(checked["repository"], "/repos/left");
    assert_eq!(checked["sourceId"], json!(left.authority));
    assert_eq!(checked["action"]["kind"], "check");
    assert_eq!(checked["action"]["targetId"], json!(right.authority));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_discovery_pins_the_source_and_requires_confirmation_before_dispatch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = Peer::start(&root.path().join("left"), "left", true)?;
    let mut right = Peer::start(&root.path().join("right"), "right", false)?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let capture = prepare_restricted_source(root.path())?;

    let missing = client.capture(BARE, false).await?;
    assert!(!missing.status.success());
    assert!(
        client
            .diagnostic(&missing)
            .contains("workspace is required")
    );
    assert!(!client.ssh_log.exists());

    let ungranted = client.capture(NAMED, false).await?;
    assert!(!ungranted.status.success());
    assert!(
        client
            .diagnostic(&ungranted)
            .contains("coco home move-setup --from lab")
    );
    assert!(!capture.exists());
    grant_source(root.path())?;

    let unique = client.run(NAMED).await?;
    assert!(client.diagnostic(&unique).contains("Source home: lab"));
    let original = captured_frame(&capture)?;
    assert_start(&original, &left, &right)?;

    right.visible.store(true, Ordering::Relaxed);
    let ambiguous = client.capture(NAMED, false).await?;
    assert!(!ambiguous.status.success());
    let error = client.diagnostic(&ambiguous);
    assert!(error.contains("ambiguous") && error.contains("lab · /repos/left"));
    assert!(error.contains("other · /repos/right"));

    let title = format!("Move {WORKSPACE_NAME} from lab · /repos/left to other?");
    let declined = client
        .respond(BARE, &[(&["Move workspace"], "1"), (&[&title], "\n")])
        .await?;
    let output = client.diagnostic(&declined);
    assert!(
        declined.status.success() && output.contains("Move cancelled"),
        "{output}"
    );
    assert!(
        output.contains("left · lab") && output.contains("right · other"),
        "{output}"
    );
    assert_eq!(
        captured_frame(&capture)?,
        original,
        "decline did not dispatch"
    );

    let confirmed = client
        .respond(NAMED, &[(&["Move workspace"], "1"), (&[&title], "y\n")])
        .await?;
    let output = client.diagnostic(&confirmed);
    assert!(
        confirmed.status.success() && output.contains(&title),
        "{output}"
    );
    let selected = captured_frame(&capture)?;
    assert_start(&selected, &left, &right)?;
    assert_ne!(selected["transferId"], original["transferId"]);

    right.stop().await;
    verify_recovery(&client, &capture, &left, &selected).await
}

async fn verify_recovery(
    client: &Client,
    capture: &Path,
    left: &Peer,
    selected: &Value,
) -> Result<()> {
    let partial = client.capture(NAMED, false).await?;
    assert!(!partial.status.success());
    assert!(
        client
            .diagnostic(&partial)
            .contains("could not check workspace homes: other")
    );
    assert_eq!(&captured_frame(capture)?, selected);

    let id = selected["transferId"].as_str().context("transfer ID")?;
    let workspace = left.workspace.to_string();
    let retry = ["move", &workspace, "--to", "other", "--transfer-id", id];
    let before = fs::read(&client.ssh_log)?;
    let unscoped_retry = client.capture(&retry, false).await?;
    assert!(!unscoped_retry.status.success());
    assert_eq!(
        fs::read(&client.ssh_log)?,
        before,
        "retry never searches homes"
    );
    assert_eq!(&captured_frame(capture)?, selected);

    client
        .run(&[&["--home", "lab", "/repos/left"][..], &retry].concat())
        .await?;
    let saved = captured_frame(capture)?;
    assert_eq!(saved["action"]["kind"], "resume");
    assert_eq!(saved["transferId"], id);
    assert_eq!(saved["sourceId"], json!(left.authority));
    assert_eq!(saved["workspace"], json!(left.workspace.to_string()));
    assert_eq!(saved["repository"], "/repos/left");
    Ok(())
}

fn assert_start(frame: &Value, left: &Peer, right: &Peer) -> Result<()> {
    assert_eq!(frame["sourceId"], json!(left.authority));
    assert_eq!(frame["workspace"], json!(left.workspace.to_string()));
    assert_eq!(frame["repository"], "/repos/left");
    assert_eq!(frame["destination"], "other");
    assert_eq!(frame["action"]["kind"], "start");
    assert_eq!(frame["action"]["targetId"], json!(right.authority));
    assert!(!Uuid::parse_str(frame["transferId"].as_str().context("transfer ID")?)?.is_nil());
    Ok(())
}

fn prepare_restricted_source(root: &Path) -> Result<PathBuf> {
    let client = root.join("client");
    let ssh = client.join("ssh");
    let fallback = client.join("ssh-control");
    fs::rename(&ssh, &fallback)?;
    let capture = client.join("move-request");
    let catalog = client.join("move-target-catalog");
    fs::write(
        &ssh,
        format!(
            r#"#!/bin/sh
set -eu
capture_move() {{
    while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
    [ "$#" -eq 3 ] && [ "$2" = 'lab-source' ] || return 1
    [ "$3" = 'coco-move-source-v1' ] || exit 64
    IFS= read -r frame
    case "$frame" in
      *'"kind":"targets"'*)
        if [ -f {catalog} ]; then exec cat {catalog}; fi
        printf '%s\n' '{{"scoped":null}}'
        exit 0
        ;;
    esac
    printf '%s\n' "$frame" > {capture}
    exit 0
}}
capture_move "$@" || exec {fallback} "$@"
"#,
            catalog = shlex::try_quote(catalog.to_str().unwrap())?,
            capture = shlex::try_quote(capture.to_str().unwrap())?,
            fallback = shlex::try_quote(fallback.to_str().unwrap())?,
        ),
    )?;
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700))?;
    Ok(capture)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_local_retry_never_opens_ssh_or_reserves_a_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let peer = Peer::start(root.path(), "left", true)?;
    let config = root.path().join("unreadable-homes.toml");
    fs::write(&config, "invalid [toml")?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_coco"));
    command.env_clear();
    peer.paths.apply(&mut command);
    let output = timeout(
        PROCESS_TIMEOUT,
        command
            .env("COCO_HOMES_PATH", config)
            .current_dir(root.path())
            .kill_on_drop(true)
            .args([
                "move",
                WORKSPACE_NAME,
                "--to",
                "other",
                "--transfer-id",
                &Uuid::new_v4().to_string(),
            ])
            .output(),
    )
    .await??;
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("transfer ID must identify an existing move on this source"),
        "{error}"
    );
    Ok(())
}

fn grant_source(root: &Path) -> Result<()> {
    let config = root.join("client/homes.toml");
    let current = fs::read_to_string(&config)?;
    fs::write(
        config,
        current.replace(
            "ssh = 'lab-home'",
            "ssh = 'lab-home'\nmove_source_ssh = 'lab-source'",
        ),
    )?;
    Ok(())
}

fn captured_frame(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

struct Peer {
    paths: TestPaths,
    authority: Uuid,
    workspace: Uuid,
    visible: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Peer {
    fn start(dir: &Path, name: &'static str, visible: bool) -> Result<Self> {
        let paths = TestPaths::new(dir);
        fs::create_dir_all(&paths.home)?;
        fs::create_dir_all(paths.socket.parent().unwrap())?;
        let listener = UnixListener::bind(&paths.socket)?;
        let authority = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let visible = Arc::new(AtomicBool::new(visible));
        let inventory = visible.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serve(
                    stream,
                    name,
                    authority,
                    workspace,
                    inventory.load(Ordering::Relaxed),
                )
                .await
                .unwrap();
            }
        });
        Ok(Self {
            paths,
            authority,
            workspace,
            visible,
            task,
        })
    }

    async fn stop(&mut self) {
        self.task.abort();
        assert!((&mut self.task).await.unwrap_err().is_cancelled());
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    stream: UnixStream,
    name: &str,
    authority: Uuid,
    workspace: Uuid,
    visible: bool,
) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let request: Value = serde_json::from_str(&line)?;
    let result = match request["method"].as_str() {
        Some("health") => json!({"status":"ok"}),
        Some("workspace.transfer.handoff") => {
            ensure!(request["params"]["kind"] == "identity");
            json!({"state":"identity", "coordinatorId":authority})
        }
        Some("workspace.homeJump.catalog") => {
            let workspaces = if visible {
                vec![json!({
                    "workspaceId":workspace, "name":WORKSPACE_NAME,
                    "repositoryPath":format!("/repos/{name}"), "recencyAtMs":null,
                })]
            } else {
                vec![]
            };
            json!({"generation":format!("fixture-{name}"), "workspaces":workspaces})
        }
        Some("workspace.transfer.source") => match request["params"]["action"]["kind"].as_str() {
            Some("cleanup") => json!({"state":"awaitingActivation"}),
            Some("describe") => json!({
                "state":"described", "workspaceId":workspace, "name":WORKSPACE_NAME, "baseSha":null,
            }),
            Some("inspect") => {
                ensure!(request["params"]["workspace"] == workspace.to_string());
                let reply = json!({"id": request["id"], "error": {
                    "code":"WORKSPACE_TRANSFER_CONFLICT", "message":"unknown transfer",
                }});
                stream.write_all(format!("{reply}\n").as_bytes()).await?;
                return Ok(());
            }
            _ => bail!("unexpected move mutation: {}", request["params"]["action"]),
        },
        _ => bail!("unexpected move discovery method: {}", request["method"]),
    };
    stream
        .write_all(format!("{}\n", json!({"id":request["id"], "result":result})).as_bytes())
        .await?;
    Ok(())
}
