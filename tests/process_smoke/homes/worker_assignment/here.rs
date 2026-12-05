use super::*;

const HERE: [&str; 4] = ["worker", "assign", WORKSPACE_NAME, "--here"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_assignment_here_uses_builtin_execution_on_the_local_home() -> Result<()> {
    let root = tempfile::tempdir()?;
    let peer = Peer::expecting(root.path(), "local", true, json!({"kind":"home"}))?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_coco"));
    peer.paths.apply(&mut command);
    let output = timeout(
        PROCESS_TIMEOUT,
        command
            .env_remove("COCO_WORKER_STATE_DIR")
            .args(["--home", "local"])
            .args(HERE)
            .args(["--yes", "-g"])
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("will run on workspace home"));
    assert_eq!(peer.calls(), 2);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_assignment_here_sends_the_callers_identity_only_to_the_selected_home() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let (state, id) = fixture::provision_worker(root.path()).await?;
    let destination = json!({"kind":"installation", "id":id});
    let left = Peer::expecting(&root.path().join("left"), "left", true, destination.clone())?;
    let right = Peer::expecting(&root.path().join("right"), "right", true, destination)?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let denied = client
        .capture(&[&HERE[..], &["--yes"]].concat(), false)
        .await?;
    assert!(!denied.status.success() && client.diagnostic(&denied).contains("ambiguous"));
    left.visible.store(false, Ordering::Relaxed);
    let denied = client
        .capture(&[&HERE[..], &["--yes"]].concat(), false)
        .await?;
    assert!(
        !denied.status.success() && client.diagnostic(&denied).contains("COCO_WORKER_STATE_DIR")
    );
    assert_eq!((left.calls(), right.calls()), (0, 0));
    let client = client.with_local_worker(state)?;

    let review = client.run(&[&HERE[..], &["--dry-run"]].concat()).await?;
    assert!(client.diagnostic(&review).contains("other · /repos/right"));
    let assigned = client.run(&[&HERE[..], &["--yes"]].concat()).await?;
    assert!(
        client
            .diagnostic(&assigned)
            .contains("will run on workstation")
    );
    assert_eq!((left.calls(), right.calls()), (0, 3));

    client
        .run(&[&["--home", "lab", "/repos/left"][..], &HERE[..], &["--yes"]].concat())
        .await?;
    let calls = left.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for call in calls.iter() {
        assert_eq!(
            call["target"]["scope"],
            json!({"kind":"repository", "path":"/repos/left"})
        );
        assert_eq!(call["destination"]["id"], json!(id));
    }
    assert_eq!(right.calls(), 3);
    Ok(())
}
