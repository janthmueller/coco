use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_picks_exact_target_and_forwards_the_same_binding_for_check_and_start() -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = Peer::start(&root.path().join("left"), "left", true)?;
    let right = Peer::start(&root.path().join("right"), "right", false)?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let capture = prepare_restricted_source(root.path())?;
    grant_source(root.path())?;
    let selected = json!({"id": "repo-target-b", "path": "/clones/b"});
    let scoped = json!({"scoped": {
        "sourceRepository": "/repos/left", "workspace": left.workspace,
        "name": WORKSPACE_NAME, "repositories": [
            {"id": "repo-target-a", "path": "/clones/a"}, selected,
        ]
    }});
    fs::write(
        root.path().join("client/move-target-catalog"),
        format!("{scoped}\n"),
    )?;
    let ambiguous = client.capture(NAMED, false).await?;
    assert!(
        !ambiguous.status.success() && client.diagnostic(&ambiguous).contains("--to-repo PATH")
    );
    let ungranted = client
        .capture(&[NAMED, &["--to-repo", "/clones/other"]].concat(), false)
        .await?;
    assert!(!ungranted.status.success() && client.diagnostic(&ungranted).contains("no Move route"));
    assert!(!capture.exists());

    let title = format!("Move {WORKSPACE_NAME} from lab · /repos/left to other · /clones/b?");
    let result = client
        .respond(NAMED, &[(&["Move to repository"], "2"), (&[&title], "y\n")])
        .await?;
    let output = client.diagnostic(&result);
    assert!(
        result.status.success() && output.contains("/clones/a") && output.contains(&title),
        "{output}"
    );
    let effects = output
        .find("The new worktree has no branch; commands run on the destination home.")
        .context("missing Move destination effects")?;
    assert!(effects < output.find(&title).unwrap(), "{output}");
    let started = captured_frame(&capture)?;
    assert_eq!(started["targetRepository"], selected);
    assert_start(&started, &left, &right)?;

    let checked = client
        .run(&[NAMED, &["--dry-run", "--to-repo", "/clones/b"]].concat())
        .await?;
    assert!(!client.diagnostic(&checked).contains("Transfer ID:"));
    let check_frame = captured_frame(&capture)?;
    assert_eq!(check_frame["targetRepository"], started["targetRepository"]);
    assert_eq!(check_frame["action"]["kind"], "check");
    assert!(check_frame.get("transferId").is_none());
    Ok(())
}
