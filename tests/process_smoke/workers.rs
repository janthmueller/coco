use super::app_server::run_fake_recovery_server;
use super::support::*;
use super::*;

#[tokio::test]
async fn worker_list_does_not_start_a_daemon() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let paths = TestPaths::new(temporary.path());
    let output = capture_cli(&paths, temporary.path(), &["worker", "list"], None).await?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("running cocod"));
    for path in [
        &paths.data_dir,
        &paths.socket,
        &paths.workers,
        &paths.codex_args,
    ] {
        assert!(!path.exists(), "worker list created {}", path.display());
    }
    Ok(())
}

#[tokio::test]
async fn invalid_worker_config_stops_daemon_before_starting_codex_or_touching_state() -> Result<()>
{
    let temporary = tempfile::tempdir()?;
    let paths = TestPaths::new(temporary.path());
    write_fake_codex(&paths.fake_codex)?;
    fs::write(
        &paths.workers,
        "[workers.build]\nssh = 'unknown@private-test-host'\n",
    )?;
    let log = temporary.path().join("invalid-worker.log");
    let mut daemon = spawn_daemon(&paths, &log)?;
    ensure!(!timeout(PROCESS_TIMEOUT, daemon.wait()).await??.success());
    let log = read_log(&log);
    ensure!(log.contains("invalid SSH alias for worker build"));
    ensure!(!log.contains("private-test-host"));
    for path in [&paths.data_dir, &paths.socket, &paths.codex_args] {
        ensure!(!path.exists(), "invalid config created {}", path.display());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_list_is_passive_and_doctor_uses_only_the_configured_test_destination() -> Result<()>
{
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let paths = TestPaths::new(root);
    let log = root.join("cocod.log");
    let probes = root.join("probes");
    let probe_output = root.join("probe-output");
    write_fake_codex(&paths.fake_codex)?;
    write_fake_ssh(root)?;
    let has_identity = prepare_identity(root, &paths.workers).await?;
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let test_path = std::env::join_paths(
        std::iter::once(root.to_owned()).chain(std::env::split_paths(&old_path)),
    )?;
    let mut daemon = spawn_daemon_with(&paths, &log, |command| {
        command
            .env("PATH", test_path)
            .env("COCO_WORKER_STATE_DIR", root.join("worker-installation"))
            .env("COCO_TEST_WORKER_BIN", env!("CARGO_BIN_EXE_cocod"))
            .env("COCO_TEST_PROBES", &probes)
            .env("COCO_TEST_PROBE_OUTPUT", &probe_output);
    })?;
    wait_for_file(&paths.codex_args, &mut daemon, &log).await?;
    let endpoint = verify_app_server_arguments(&read_arguments(&paths.codex_args)?, &paths.token)?;
    let address: SocketAddr = endpoint
        .strip_prefix("ws://")
        .context("invalid endpoint")?
        .parse()?;
    let listener = TcpListener::bind(address).await?;
    let native_requests = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(run_fake_recovery_server(
        listener,
        Arc::default(),
        Arc::clone(&native_requests),
        root.to_owned(),
        root.to_owned(),
    ));
    wait_for_file(&paths.socket, &mut daemon, &log).await?;

    let inventory = cli_json(&run_cli(&paths, root, &["worker", "ls", "--json"]).await?)?;
    assert_eq!(
        inventory["workers"],
        json!([
            {"name": "local", "kind": "local"},
            {"name": "workstation", "kind": "ssh"},
        ])
    );
    assert!(!probes.exists());
    let unknown = capture_cli(&paths, root, &["doctor", "--worker", "missing"], None).await?;
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("WORKER_NOT_CONFIGURED"));
    assert!(!probes.exists());

    fs::write(
        &probe_output,
        "coco-worker/2\nLinux\ncodex-cli 0.171.0\ngit version 2.51.0\nlauncher git available\n",
    )?;
    let args = ["doctor", "--worker", "workstation", "--json"];
    let report = cli_json(&run_cli(&paths, root, &args).await?)?;
    assert_eq!(report["worker"], inventory["workers"][1]);
    let checks = report["checks"]
        .as_array()
        .context("missing worker checks")?;
    assert_eq!(checks.len(), 5 + usize::from(has_identity));
    assert_eq!(checks[4]["id"], "worker.launcher.git");
    if has_identity {
        assert_eq!(checks[5]["id"], "worker.installation");
    }
    assert!(checks.iter().all(|check| check["status"] == "ok"));
    assert_eq!(fs::read_to_string(&probes)?, "test-private-alias\n");
    assert!(!report.to_string().contains("test-private-alias"));

    assert_doctor_failures(&paths, root, &probe_output, &args).await?;

    interrupt(&daemon).await?;
    ensure!(timeout(PROCESS_TIMEOUT, daemon.wait()).await??.success());
    timeout(PROCESS_TIMEOUT, server).await???;
    assert!(native_requests.lock().unwrap().iter().all(|request| {
        matches!(
            request["method"].as_str(),
            Some("initialize" | "initialized")
        )
    }));
    Ok(())
}

async fn assert_doctor_failures(
    paths: &TestPaths,
    root: &Path,
    probe_output: &Path,
    args: &[&str],
) -> Result<()> {
    fs::write(
        probe_output,
        "coco-worker/2\nLinux\ncodex-cli 0.171.0\ngit version 2.51.0\nlauncher git missing\n",
    )?;
    let missing = capture_cli(paths, root, args, None).await?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stderr.is_empty());
    let missing = cli_json(&missing)?;
    assert_eq!(missing["checks"][3]["id"], "worker.git");
    assert_eq!(missing["checks"][3]["status"], "ok");
    assert_eq!(missing["checks"][4]["id"], "worker.launcher.git");
    assert_eq!(missing["checks"][4]["status"], "error");
    assert!(
        missing["checks"][4]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("systemd user services"))
    );

    fs::write(probe_output, "arbitrary-remote-banner\n")?;
    let invalid = capture_cli(paths, root, args, None).await?;
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stderr.is_empty());
    let invalid = cli_json(&invalid)?;
    assert_eq!(invalid["checks"][0]["id"], "worker.ssh");
    assert_eq!(invalid["checks"][0]["status"], "error");
    assert!(!invalid.to_string().contains("arbitrary-remote-banner"));
    Ok(())
}

async fn prepare_identity(root: &Path, config: &Path) -> Result<bool> {
    let mut content = "[workers.workstation]\nssh = 'test-private-alias'\n".to_owned();
    if cfg!(target_os = "linux") {
        let worker = root.join("worker-installation");
        fs::create_dir(&worker)?;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
        let output = Command::new(env!("CARGO_BIN_EXE_cocod"))
            .args(["--worker-mode", "provision"])
            .env("COCO_WORKER_STATE_DIR", worker)
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "isolated worker provisioning failed"
        );
        let response = cli_json(&output)?;
        let identity = response["worker"]
            .as_str()
            .context("missing provisioned worker identity")?;
        use std::fmt::Write as _;
        writeln!(content, "installation_id = '{identity}'")?;
    }
    fs::write(config, content)?;
    Ok(cfg!(target_os = "linux"))
}

fn write_fake_ssh(directory: &Path) -> Result<()> {
    let path = directory.join("ssh");
    fs::write(
        &path,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
[ "$#" -eq 3 ] && [ "$2" = test-private-alias ] || exit 64
case "$3" in
    'exec cocod --worker-mode request') exec "$COCO_TEST_WORKER_BIN" --worker-mode request ;;
    *'uname -s'*'git --version'*'show-environment'*) ;;
    *) exit 64 ;;
esac
printf '%s\n' "$2" >> "$COCO_TEST_PROBES"
printf 'arbitrary-remote-stderr\n' >&2
exec cat "$COCO_TEST_PROBE_OUTPUT"
"#,
    )?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_remote_workspace_cannot_fall_back_to_the_local_app_server() -> Result<()> {
    const NAME: &str = "remote-fixture";
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let paths = TestPaths::new(root);
    let repo = root.join("repo");
    prepare_repository(&repo)?;
    write_fake_codex(&paths.fake_codex)?;
    let log = root.join("worker-route.log");
    let mut daemon = spawn_daemon(&paths, &log)?;
    wait_for_file(&paths.codex_args, &mut daemon, &log).await?;
    let endpoint = verify_app_server_arguments(&read_arguments(&paths.codex_args)?, &paths.token)?;
    let address: SocketAddr = endpoint
        .strip_prefix("ws://")
        .context("invalid endpoint")?
        .parse()?;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn(run_fake_recovery_server(
        TcpListener::bind(address).await?,
        Arc::default(),
        Arc::clone(&requests),
        repo.clone(),
        repo.clone(),
    ));
    wait_for_file(&paths.socket, &mut daemon, &log).await?;
    let rejected = capture_cli(
        &paths,
        &repo,
        &["create", NAME, "--worker", "unconfigured"],
        None,
    )
    .await?;
    assert!(!rejected.status.success());
    // Same name still works as a local creation. The rejected assignment did
    // not reserve the workspace name or create a conflicting Git branch.
    run_cli(&paths, &repo, &["create", NAME]).await?;
    let status = cli_json(&run_cli(&paths, &repo, &["status", NAME, "--json"]).await?)?;
    let workspace = &status["workspace"];
    let id = workspace["id"].as_str().context("missing workspace ID")?;
    let worktree = workspace["worktreePath"]
        .as_str()
        .context("missing checkout")?;
    save_unavailable_placement(&paths.database, id, worktree, &repo.join(".git"))?;
    for arguments in [
        &["send", NAME, "synthetic turn"][..],
        &["jump", NAME][..],
        &["delete", NAME, "--yes"][..],
    ] {
        let outcome = capture_cli(&paths, &repo, arguments, None).await?;
        assert!(
            !outcome.status.success(),
            "remote action should have been blocked: {arguments:?}"
        );
    }
    assert!(Path::new(worktree).is_dir());
    assert!(!paths.jump_args.exists());
    interrupt(&daemon).await?;
    ensure!(timeout(PROCESS_TIMEOUT, daemon.wait()).await??.success());
    timeout(PROCESS_TIMEOUT, server).await???;
    assert!(!requests.lock().unwrap().iter().any(|request| matches!(
        request["method"].as_str(),
        Some("thread/start" | "thread/resume" | "turn/start" | "environment/add")
    )));
    Ok(())
}

fn save_unavailable_placement(
    database: &Path,
    id: &str,
    worktree: &str,
    common: &Path,
) -> Result<()> {
    use uuid::Uuid;
    let placement = json!({
        "name":"unconfigured", "worker":Uuid::new_v4(), "coordinator":Uuid::new_v4(),
        "worktree":worktree, "common_dir":common,
    });
    let attempt = json!({"ticket":Uuid::new_v4(),"generation":1,"witness":Uuid::new_v4(),"stage":"requested"});
    let connection = rusqlite::Connection::open(database)?;
    connection.execute("INSERT INTO workspace_worker_routes (workspace_id, placement, attempt) VALUES (?1, ?2, ?3)", rusqlite::params![id, placement.to_string(), attempt.to_string()])?;
    Ok(())
}
