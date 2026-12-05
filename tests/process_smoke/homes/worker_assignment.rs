use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const ASSIGN: [&str; 4] = ["worker", "assign", WORKSPACE_NAME, "workstation"];

#[path = "worker_assignment/here.rs"]
mod here;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_assignment_discovers_homes_and_mutates_only_the_selected_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut left = Peer::start(&root.path().join("left"), "left", false)?;
    let right = Peer::start(&root.path().join("right"), "right", true)?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;

    let review = client.run(&[&ASSIGN[..], &["--dry-run"]].concat()).await?;
    assert!(client.diagnostic(&review).contains("other · /repos/right"));
    assert_eq!(
        (left.calls(), right.calls()),
        (0, 1),
        "dry run sends only one review"
    );
    client.run(&[&ASSIGN[..], &["--yes"]].concat()).await?;
    assert_eq!((left.calls(), right.calls()), (0, 3));

    verify_duplicate_picker(&client, &left, &right).await?;
    left.stop().await;
    verify_partial_discovery(&client, &right).await
}

async fn verify_duplicate_picker(client: &Client, left: &Peer, right: &Peer) -> Result<()> {
    left.visible.store(true, Ordering::Relaxed);
    let result = client
        .capture(&[&ASSIGN[..], &["--yes", "--no-input"]].concat(), false)
        .await?;
    assert!(!result.status.success() && client.diagnostic(&result).contains("ambiguous"));
    assert_eq!((left.calls(), right.calls()), (0, 3));

    let canceled = client
        .respond(
            &ASSIGN,
            &[
                (&["Assign worker for workspace"], "1"),
                (&["Change execution worker?"], "n\n"),
            ],
        )
        .await?;
    let output = client.diagnostic(&canceled);
    assert!(
        canceled.status.success() && output.contains("lab · /repos/left"),
        "{output}"
    );
    assert_eq!(
        (left.calls(), right.calls()),
        (1, 3),
        "declining only reviews"
    );

    let selected = client
        .respond(
            &ASSIGN,
            &[
                (&["Assign worker for workspace"], "1"),
                (&["Change execution worker?"], "y\n"),
            ],
        )
        .await?;
    let output = client.diagnostic(&selected);
    assert!(
        selected.status.success() && output.contains("will run on workstation"),
        "{output}"
    );
    assert!(output.contains("lab · /repos/left"));
    assert_eq!((left.calls(), right.calls()), (3, 3));
    Ok(())
}

async fn verify_partial_discovery(client: &Client, right: &Peer) -> Result<()> {
    let partial = client
        .capture(&[&ASSIGN[..], &["--yes"]].concat(), false)
        .await?;
    assert!(!partial.status.success());
    assert!(
        client
            .diagnostic(&partial)
            .contains("could not check workspace homes: lab")
    );
    assert_eq!(right.calls(), 3);
    let scoped = client
        .run(&[&["--home", "other"][..], &ASSIGN[..], &["--yes"]].concat())
        .await?;
    assert!(
        client
            .diagnostic(&scoped)
            .contains("will run on workstation")
    );
    assert_eq!(right.calls(), 5);
    Ok(())
}

struct Peer {
    paths: TestPaths,
    visible: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Peer {
    fn start(root: &Path, label: &'static str, visible: bool) -> Result<Self> {
        Self::expecting(
            root,
            label,
            visible,
            json!({"kind":"worker", "name":"workstation"}),
        )
    }

    fn expecting(
        root: &Path,
        label: &'static str,
        visible: bool,
        destination: Value,
    ) -> Result<Self> {
        let paths = TestPaths::new(root);
        fs::create_dir_all(&paths.home)?;
        fs::create_dir_all(paths.socket.parent().unwrap())?;
        let listener = UnixListener::bind(&paths.socket)?;
        let visible = Arc::new(AtomicBool::new(visible));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(serve(
            listener,
            label,
            Arc::clone(&visible),
            Arc::clone(&calls),
            destination,
        ));
        Ok(Self {
            paths,
            visible,
            calls,
            task,
        })
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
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
    listener: UnixListener,
    label: &str,
    visible: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<Value>>>,
    destination: Value,
) -> Result<()> {
    let workspace_id = uuid::Uuid::new_v4().to_string();
    let selection =
        json!({"workspaceId": workspace_id, "generation": format!("generation-{label}")});
    let candidate = json!({"workspaceId": workspace_id, "name": WORKSPACE_NAME,
        "repositoryPath": format!("/repos/{label}"), "recencyAtMs": null});
    loop {
        let (stream, _) = listener.accept().await?;
        let mut socket = BufReader::new(stream);
        let mut line = String::new();
        if socket.read_line(&mut line).await? == 0 {
            continue;
        }
        let request: Value = serde_json::from_str(&line)?;
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("workspace.homeJump.catalog") => json!({
                "generation": selection["generation"],
                "workspaces": if visible.load(Ordering::Relaxed) { vec![&candidate] } else { vec![] },
            }),
            Some("worker.assign") => {
                let review =
                    json!({"workspaceId": workspace_id, "stamp": format!("review-{label}")});
                validate_assignment(params, &selection, &review, &destination)?;
                calls.lock().unwrap().push(params.clone());
                let worker = (destination["kind"] != "home").then_some("workstation");
                json!({"review": review, "workspaceName": WORKSPACE_NAME,
                    "previousWorker": null, "worker": worker,
                    "changes": true, "stopsRuntime": false, "hasConversation": false})
            }
            _ => bail!("unexpected assignment fixture method"),
        };
        reply(socket.into_inner(), &request["id"], result).await?;
    }
}

fn validate_assignment(
    params: &Value,
    selection: &Value,
    review: &Value,
    destination: &Value,
) -> Result<()> {
    let target = &params["target"];
    let confirmed = &params["reviewed"];
    ensure!(
        confirmed.is_null() || confirmed == review,
        "wrong assignment review"
    );
    match target["kind"].as_str() {
        Some("selected") => ensure!(
            target["selection"] == *selection,
            "assignment was not pinned to discovered workspace and generation"
        ),
        Some("scoped") => {
            let expected = if confirmed.is_null() {
                json!(WORKSPACE_NAME)
            } else {
                selection["workspaceId"].clone()
            };
            ensure!(
                target["workspace"] == expected,
                "scoped assignment targets the wrong workspace"
            );
        }
        _ => bail!("invalid assignment target"),
    }
    ensure!(params["destination"] == *destination, "wrong worker");
    Ok(())
}

async fn reply(mut stream: UnixStream, id: &Value, result: Value) -> Result<()> {
    let wire = format!("{}\n", json!({"id":id, "result":result}));
    stream.write_all(wire.as_bytes()).await?;
    Ok(())
}
