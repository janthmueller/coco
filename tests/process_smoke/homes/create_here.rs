use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_here_on_the_local_home_needs_no_worker_installation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = TestHome::start(&directory.path().join("local")).await?;
    run_cli(
        &home.paths,
        &home.repository,
        &["--home", "local", "create", "fix/local", "--here"],
    )
    .await?;
    assert!(saved_route(&home, "fix/local")?.is_none());
    home.stop().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_here_checks_only_the_selected_home_and_pins_the_reviewed_worker() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let worker = Client::setup_local_worker(directory.path()).await?;
    let left =
        TestHome::start_with_worker(&directory.path().join("left"), uuid::Uuid::new_v4()).await?;
    let right = TestHome::start_with_worker(&directory.path().join("right"), worker).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    verify_here_refuses_unknown_worker(&client, &left, directory.path()).await?;

    let preview = client
        .respond(
            &["create", "fix/from-picker", "--here", "-i"],
            &[
                (&["Create in repository"], "2"),
                (&["New branch"], "\t"),
                (&["Execution"], "1"),
            ],
        )
        .await?;
    let text = client.diagnostic(&preview);
    ensure!(preview.status.success(), "{text}");
    create::assert_review_destination(&text, "other", &right.repository)?;
    assert!(
        text.lines().any(
            |line| line.contains("Execution") && line.contains("caller-machine · this machine")
        ),
        "{text}"
    );
    assert_exact_route(&right, "fix/from-picker", worker)?;
    assert!(saved_route(&left, "fix/from-picker")?.is_none());

    client
        .run(&[
            "--home",
            "other",
            right.repository.to_str().unwrap(),
            "create",
            "fix/direct",
            "--here",
        ])
        .await?;
    assert_exact_route(&right, "fix/direct", worker)?;
    assert!(!right.observations.lock().unwrap().iter().any(|request| {
        matches!(
            request["method"].as_str(),
            Some("thread/start" | "turn/start" | "environment/add")
        )
    }));
    left.stop().await?;
    right.stop().await
}

#[cfg(target_os = "linux")]
async fn verify_here_refuses_unknown_worker(
    client: &Client,
    home: &TestHome,
    root: &Path,
) -> Result<()> {
    let unregistered = root.join("not-registered");
    prepare_repository(&unregistered)?;
    let result = client
        .capture(
            &[
                "--home",
                "lab",
                unregistered.to_str().unwrap(),
                "create",
                "fix/unwanted",
                "--here",
            ],
            false,
        )
        .await?;
    assert!(
        !result.status.success()
            && client
                .diagnostic(&result)
                .contains("not configured on the workspace home")
    );
    assert!(saved_route(home, "fix/unwanted")?.is_none());
    let repositories = cli_json(
        &client
            .run(&["--home", "lab", "repo", "list", "--json"])
            .await?,
    )?;
    let repositories = repositories["repositories"].as_array().unwrap();
    assert_eq!(repositories.len(), 1);
    assert_eq!(repositories[0]["rootPath"], json!(home.repository));
    assert!(
        !home.paths.worktrees.exists() || fs::read_dir(&home.paths.worktrees)?.next().is_none()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_exact_route(home: &TestHome, workspace: &str, worker: uuid::Uuid) -> Result<()> {
    let (route, attempt) =
        saved_route(home, workspace)?.context("workspace has no saved worker")?;
    assert_eq!(route["worker"], json!(worker));
    assert_eq!(route["name"], "caller-machine");
    assert!(attempt.is_none(), "create must not start execution");
    Ok(())
}

fn saved_route(home: &TestHome, workspace: &str) -> Result<Option<(Value, Option<String>)>> {
    use rusqlite::{OpenFlags, OptionalExtension as _};

    let db = rusqlite::Connection::open_with_flags(
        &home.paths.database,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT route.placement, route.attempt FROM workspace_worker_routes route
         JOIN workspaces w ON w.id = route.workspace_id WHERE w.name = ?1",
            [workspace],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(route, attempt)| Ok((serde_json::from_str(&route)?, attempt)))
        .transpose()
}
