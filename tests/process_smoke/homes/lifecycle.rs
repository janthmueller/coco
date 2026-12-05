use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_targets_only_the_selected_home_and_checkout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = TestHome::start(&root.path().join("left")).await?;
    let right = TestHome::start(&root.path().join("right")).await?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let left_row = left.create(WORKSPACE_NAME).await?;
    let right_row = right.create(WORKSPACE_NAME).await?;
    let left_tree = tree(&left_row)?;
    let right_tree = tree(&right_row)?;
    let left_repo = left.repository.to_str().context("fixture checkout path")?;
    let path = right.repository.to_str().context("fixture checkout path")?;

    verify_selection(&client, left_repo, &left_tree, &right_tree).await?;
    verify_close_and_reopen(&client, path, &left_tree, &right_tree).await?;
    verify_delete(&client, path, &left_tree, &right_tree).await?;
    let branch = right_row["branchName"].as_str().context("missing branch")?;
    run_git(
        &right.repository,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    )?;
    client
        .run(&["--home", "other", "repo", "remove", path])
        .await?;
    assert!(right.repository.join(".git").exists());
    left.stop().await?;
    right.stop().await
}

async fn verify_selection(
    client: &Client,
    left_repo: &str,
    left_tree: &Path,
    right_tree: &Path,
) -> Result<()> {
    let ambiguous = client
        .capture(&["--no-input", "delete", WORKSPACE_NAME, "--yes"], false)
        .await?;
    assert!(!ambiguous.status.success() && client.diagnostic(&ambiguous).contains("ambiguous"));
    assert!(left_tree.is_dir() && right_tree.is_dir());

    // Both checkout paths are readable here, but the left path is not a
    // registered repository on the right Home. Never widen that lookup.
    let wrong = client
        .capture(
            &["--home", "other", left_repo, "close", WORKSPACE_NAME],
            false,
        )
        .await?;
    assert!(!wrong.status.success() && right_tree.is_dir());

    let picked = client
        .respond(
            &["close", WORKSPACE_NAME, "--sort", "name", "--dry-run"],
            &[(&["Close workspace"], "2")],
        )
        .await?;
    let report = client.diagnostic(&picked);
    assert!(
        picked.status.success() && report.contains("other ·") && report.contains("Close"),
        "{report}"
    );
    assert!(left_tree.is_dir() && right_tree.is_dir());
    Ok(())
}

async fn verify_close_and_reopen(
    client: &Client,
    path: &str,
    left_tree: &Path,
    right_tree: &Path,
) -> Result<()> {
    let unsaved = right_tree.join("unsaved.txt");
    fs::write(&unsaved, "keep this until confirmed\n")?;
    let dirty = client
        .capture(
            &["--home", "other", path, "close", WORKSPACE_NAME, "--yes"],
            false,
        )
        .await?;
    assert!(!dirty.status.success() && client.diagnostic(&dirty).contains("--discard-changes"));
    assert!(unsaved.is_file());
    let declined = client
        .respond(
            &["--home", "other", path, "close", WORKSPACE_NAME],
            &[(&["Discard every listed local change"], "n\n")],
        )
        .await?;
    assert!(!declined.status.success() && client.diagnostic(&declined).contains("close cancelled"));
    assert!(unsaved.is_file());

    client
        .run(&[
            "--home",
            "other",
            path,
            "close",
            WORKSPACE_NAME,
            "--discard-changes",
            "--yes",
        ])
        .await?;
    assert!(!right_tree.exists() && left_tree.is_dir());
    // A named reopen still sees both Homes, even when only one is closed.
    let ambiguous = client.capture(&["reopen", WORKSPACE_NAME], false).await?;
    assert!(!ambiguous.status.success() && client.diagnostic(&ambiguous).contains("ambiguous"));
    let reopened = client
        .respond(
            &["--home", "other", path, "reopen"],
            &[(&["Reopen workspace"], "1")],
        )
        .await?;
    ensure!(
        reopened.status.success(),
        "{}",
        client.diagnostic(&reopened)
    );
    assert!(right_tree.is_dir() && !unsaved.exists());
    Ok(())
}

async fn verify_delete(
    client: &Client,
    path: &str,
    left_tree: &Path,
    right_tree: &Path,
) -> Result<()> {
    let unconfirmed = client
        .capture(&["--home", "other", path, "delete", WORKSPACE_NAME], false)
        .await?;
    assert!(!unconfirmed.status.success() && right_tree.is_dir());
    let confirmed = client
        .respond(
            &[
                "--home",
                "other",
                path,
                "delete",
                WORKSPACE_NAME,
                "--keep-branch",
            ],
            &[(&["Permanently apply this deletion plan"], "y\n")],
        )
        .await?;
    ensure!(
        confirmed.status.success(),
        "{}",
        client.diagnostic(&confirmed)
    );
    assert!(!right_tree.exists() && left_tree.is_dir());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_lifecycle_reply_does_not_repeat_the_change() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = TestHome::start(&root.path().join("home")).await?;
    let workspace = home.create(WORKSPACE_NAME).await?;
    let id = workspace["id"].as_str().context("missing workspace ID")?;
    let client = Client::new(root.path(), &home.paths, false).await?;

    let partial = client
        .capture(&["delete", WORKSPACE_NAME, "--yes"], false)
        .await?;
    assert!(
        !partial.status.success()
            && client
                .diagnostic(&partial)
                .contains("could not check workspace homes")
    );
    assert!(tree(&workspace)?.exists());

    let before = fs::read_to_string(&client.ssh_log)?.lines().count();
    client.lose_reply("__home-command-v1")?;
    let lost = client
        .capture(&["--home", "lab", "delete", WORKSPACE_NAME, "--yes"], false)
        .await?;
    let report = client.diagnostic(&lost);
    assert!(
        !lost.status.success()
            && report.contains(&format!("coco --home lab status {id}"))
            && report.contains("did not retry"),
        "{report}"
    );
    assert!(!tree(&workspace)?.exists());
    let ssh = fs::read_to_string(&client.ssh_log)?;
    assert_eq!(
        ssh.lines().skip(before).collect::<Vec<_>>(),
        ["-T lab-home", "-T lab-home"]
    );
    let replacement = home.create(WORKSPACE_NAME).await?;
    assert_ne!(replacement["id"], id);
    let replay = client
        .capture(&["--home", "lab", "delete", id, "--yes"], false)
        .await?;
    assert!(!replay.status.success() && tree(&replacement)?.exists());
    home.stop().await
}

fn tree(workspace: &Value) -> Result<PathBuf> {
    Ok(PathBuf::from(
        workspace["worktreePath"]
            .as_str()
            .context("missing worktree")?,
    ))
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_stop_through_home_does_not_need_the_discovered_checkout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = TestHome::start_with_worker(&root.path().join("home"), uuid::Uuid::new_v4()).await?;
    let client = Client::new(root.path(), &home.paths, false).await?;
    let repo = home.repository.to_str().context("missing path")?;
    client
        .run(&[
            "--home",
            "lab",
            repo,
            "create",
            WORKSPACE_NAME,
            "--worker",
            "caller-machine",
        ])
        .await?;
    let status = client.status().await?;
    let id = status["workspace"]["id"]
        .as_str()
        .context("missing workspace ID")?;
    let unavailable = root.path().join("unmounted-checkout");
    fs::rename(&home.repository, &unavailable)?;

    // Both invocations must reach stop admission rather than trying Git.
    for args in [
        &[
            "--home",
            "lab",
            "runtime",
            "stop",
            WORKSPACE_NAME,
            "--dry-run",
        ][..],
        &[
            "--home",
            "lab",
            "runtime",
            "stop",
            id,
            "--global",
            "--dry-run",
        ][..],
    ] {
        let output = client.capture(args, false).await?;
        let report = client.diagnostic(&output);
        assert!(
            !output.status.success() && report.contains("no remote attempt to stop"),
            "{report}"
        );
    }

    let before = fs::read_to_string(&client.ssh_log)?.lines().count();
    let scoped = client
        .capture(
            &["--home", "lab", repo, "runtime", "stop", id, "--dry-run"],
            false,
        )
        .await?;
    let report = client.diagnostic(&scoped);
    assert!(
        !scoped.status.success() && report.contains("could not check: lab"),
        "{report}"
    );
    // The failed explicit path lookup must not fall through to a lifecycle invocation.
    let ssh = fs::read_to_string(&client.ssh_log)?;
    assert_eq!(
        ssh.lines().skip(before).collect::<Vec<_>>(),
        ["-T lab-home"]
    );
    fs::rename(&unavailable, &home.repository)?;
    home.stop().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real OpenSSH; uses disposable keys, private pipes and a scripted App Server"]
async fn openssh_checks_lifecycle_of_a_worker_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = TestHome::start_with_worker(&root.path().join("home"), uuid::Uuid::new_v4()).await?;
    let client = Client::new(root.path(), &home.paths, true).await?;
    let repo = home.repository.to_str().context("missing path")?;
    client
        .run(&[
            "--home",
            "lab",
            repo,
            "create",
            WORKSPACE_NAME,
            "--worker",
            "caller-machine",
        ])
        .await?;
    let before = client.status().await?;
    let id = before["workspace"]["id"]
        .as_str()
        .context("missing workspace ID")?;
    let worktree = tree(&before["workspace"])?;

    // Nothing was dispatched yet. Runtime stop must not invent a stop or
    // ask the unavailable Worker to confirm one.
    let stop = client
        .capture(
            &["--home", "lab", repo, "runtime", "stop", id, "--dry-run"],
            false,
        )
        .await?;
    assert!(
        !stop.status.success()
            && client
                .diagnostic(&stop)
                .contains("no remote attempt to stop")
    );
    assert!(worktree.exists());

    client.run(&["--home", "lab", repo, "close", id]).await?;
    assert!(!worktree.exists());
    client.run(&["--home", "lab", repo, "reopen", id]).await?;
    assert!(worktree.is_dir());
    let assignment = client
        .run(&[
            "--home",
            "lab",
            repo,
            "worker",
            "assign",
            id,
            "caller-machine",
            "--dry-run",
        ])
        .await?;
    assert!(
        String::from_utf8_lossy(&assignment.stdout).contains("already assigned to caller-machine"),
        "{}",
        client.diagnostic(&assignment)
    );
    client
        .run(&["--home", "lab", repo, "delete", id, "--yes"])
        .await?;
    assert!(!worktree.exists());
    assert!(
        home.observations
            .lock()
            .unwrap()
            .iter()
            .all(|request| request["method"] != "turn/start")
    );
    home.stop().await
}
