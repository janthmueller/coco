use super::*;
use fixture::TestHome;

fn assert_check<'a>(report: &'a Value, id: &str, status: &str) -> &'a Value {
    let check = report["checks"]
        .as_array()
        .expect("missing diagnostic checks")
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("missing {id}: {report}"));
    assert_eq!(check["status"], status, "unexpected {id} result: {report}");
    check
}

async fn report(client: &Client, scope: &[&str], workspace: &str, success: bool) -> Result<Value> {
    let mut args = scope.to_vec();
    args.extend(["doctor", "--workspace", workspace, "--json"]);
    let output = client.capture(&args, false).await?;
    assert_eq!(
        output.status.success(),
        success,
        "{}",
        client.diagnostic(&output)
    );
    assert!(output.stderr.is_empty(), "{}", client.diagnostic(&output));
    cli_json(&output)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_doctor_distinguishes_home_coverage_and_checkout_errors() -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = TestHome::start(&root.path().join("left")).await?;
    let right = TestHome::start(&root.path().join("right")).await?;
    let workspace = left.create(WORKSPACE_NAME).await?;
    right.create(WORKSPACE_NAME).await?;
    let client = Client::pair(root.path(), &left.paths, &right.paths).await?;
    let id = workspace["id"].as_str().context("missing workspace ID")?;
    let worktree = PathBuf::from(
        workspace["worktreePath"]
            .as_str()
            .context("missing worktree")?,
    );
    let ambiguous = client
        .capture(&["doctor", "--workspace", WORKSPACE_NAME, "--json"], false)
        .await?;
    assert!(
        !ambiguous.status.success() && client.diagnostic(&ambiguous).contains("ambiguous"),
        "{}",
        client.diagnostic(&ambiguous)
    );

    let observations_before = left.observations.lock().unwrap().len();
    let healthy = report(&client, &[], id, true).await?;
    assert_eq!(healthy["home"], "lab");
    assert_eq!(healthy["workspaceId"], id);
    assert_eq!(healthy["complete"], true);
    assert_check(&healthy, "workspaceDoctor.home", "ok");
    assert_check(&healthy, "workspaceDoctor.homeCheckout", "ok");
    assert_check(&healthy, "workspaceDoctor.worker", "skipped");

    let unavailable = root.path().join("unmounted-worktree");
    fs::rename(&worktree, &unavailable)?;
    let missing = report(&client, &["--home", "lab"], WORKSPACE_NAME, false).await?;
    assert_eq!(missing["complete"], false);
    assert_check(&missing, "workspaceDoctor.home", "ok");
    let check = assert_check(&missing, "workspaceDoctor.homeCheckout", "error");
    assert!(check["timedOut"].is_null());
    fs::rename(&unavailable, &worktree)?;
    assert_eq!(left.observations.lock().unwrap().len(), observations_before);

    left.stop().await?;
    let offline = report(&client, &["--home", "lab"], id, false).await?;
    assert_eq!(offline["complete"], false);
    assert_check(&offline, "workspaceDoctor.home", "error");
    assert_check(&offline, "workspaceDoctor.checks", "skipped");
    right.stop().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_doctor_uses_a_read_only_pinned_worker_probe() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (state, worker) = fixture::provision_worker(root.path()).await?;
    let unavailable = root.path().join("worker-unreachable");
    let without_git = root.path().join("worker-without-git");
    let missing_bin = root.path().join("empty-path");
    fs::create_dir(&missing_bin)?;
    let slow_git = root.path().join("worker-slow-git");
    let slow_bin = root.path().join("slow-bin");
    fs::create_dir(&slow_bin)?;
    let slow_git_executable = slow_bin.join("git");
    // Replace the shell so the Git deadline also stops the fixture process.
    fs::write(&slow_git_executable, "#!/bin/sh\nexec sleep 12\n")?;
    fs::set_permissions(&slow_git_executable, fs::Permissions::from_mode(0o700))?;
    let home_root = root.path().join("home");
    let paths = TestHome::prepare(&home_root)?;
    let script = format!(
        "if [ -e {unavailable} ]; then exit 255; fi\n\
         if [ -e {without_git} ]; then export PATH={missing_bin}; fi\n\
         if [ -e {slow_git} ]; then export PATH={slow_bin}:\"$PATH\"; fi\n\
         export COCO_WORKER_STATE_DIR={state}\n\
         exec {daemon} --worker-mode request",
        unavailable = shlex::try_quote(&unavailable.to_string_lossy())?,
        without_git = shlex::try_quote(&without_git.to_string_lossy())?,
        missing_bin = shlex::try_quote(&missing_bin.to_string_lossy())?,
        slow_git = shlex::try_quote(&slow_git.to_string_lossy())?,
        slow_bin = shlex::try_quote(&slow_bin.to_string_lossy())?,
        state = shlex::try_quote(&state.to_string_lossy())?,
        daemon = shlex::try_quote(env!("CARGO_BIN_EXE_cocod"))?,
    );
    let configuration =
        format!("[workers.caller-machine]\nssh = 'fixture-worker'\ninstallation_id = '{worker}'\n");
    let preview =
        fixture::WorkerPreview::prepare(&home_root, &paths, &configuration, &script, false)?;
    let home = TestHome::launch(&home_root, paths, Some(preview)).await?;
    let client = Client::new(root.path(), &home.paths, false).await?;
    let repo = home
        .repository
        .to_str()
        .context("missing repository path")?;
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
    let ledger = state.join("executor.db");
    let before = fs::read(&ledger)?;
    let workspace = named_workspace_status(&home.paths, &home.repository, WORKSPACE_NAME).await?;
    let observations_before = home.observations.lock().unwrap().len();
    assert_worker_checkout_outcomes(&client, &workspace["workspace"], &slow_git, &without_git)
        .await?;

    fs::write(&unavailable, "")?;
    let offline = report(&client, &["--home", "lab"], WORKSPACE_NAME, false).await?;
    assert_eq!(offline["complete"], false);
    assert_check(&offline, "workspaceDoctor.homeCheckout", "ok");
    assert_check(&offline, "workspaceDoctor.worker", "error");
    assert_check(&offline, "workspaceDoctor.workerCheckout", "skipped");
    assert_eq!(fs::read(&ledger)?, before);
    assert_eq!(home.observations.lock().unwrap().len(), observations_before);
    client
        .run(&["--home", "lab", repo, "close", WORKSPACE_NAME])
        .await?;
    let closed = report(&client, &["--home", "lab"], WORKSPACE_NAME, true).await?;
    assert_eq!(closed["complete"], true);
    assert_check(&closed, "workspaceDoctor.homeCheckout", "skipped");
    assert_check(&closed, "workspaceDoctor.worker", "skipped");
    home.stop().await
}

#[cfg(target_os = "linux")]
async fn assert_worker_checkout_outcomes(
    client: &Client,
    workspace: &Value,
    slow_git: &Path,
    without_git: &Path,
) -> Result<()> {
    let scope = ["--home", "lab"];
    let worktree = Path::new(
        workspace["worktreePath"]
            .as_str()
            .context("missing worktree")?,
    );
    let branch = workspace["branchName"]
        .as_str()
        .context("missing workspace branch")?;

    let healthy = report(client, &scope, WORKSPACE_NAME, true).await?;
    assert_eq!(healthy["worker"], "caller-machine");
    assert_eq!(healthy["complete"], true);
    assert_check(&healthy, "workspaceDoctor.worker", "ok");
    assert_check(&healthy, "workspaceDoctor.workerCheckout", "ok");

    run_git(worktree, &["switch", "--quiet", "--detach"])?;
    let mismatch = report(client, &scope, WORKSPACE_NAME, false).await?;
    assert_eq!(mismatch["complete"], true);
    assert_check(&mismatch, "workspaceDoctor.homeCheckout", "error");
    assert_check(&mismatch, "workspaceDoctor.worker", "ok");
    let check = assert_check(&mismatch, "workspaceDoctor.workerCheckout", "error");
    assert!(check["timedOut"].is_null());
    assert_eq!(
        check["message"],
        "Checkout does not match the saved Git paths or branch"
    );
    run_git(worktree, &["switch", "--quiet", branch])?;

    fs::write(slow_git, "")?;
    let timeout = report(client, &scope, WORKSPACE_NAME, false).await?;
    assert_eq!(timeout["complete"], false);
    assert_check(&timeout, "workspaceDoctor.homeCheckout", "ok");
    assert_check(&timeout, "workspaceDoctor.worker", "ok");
    let check = assert_check(&timeout, "workspaceDoctor.workerCheckout", "error");
    assert_eq!(check["timedOut"], true);
    fs::remove_file(slow_git)?;

    fs::write(without_git, "")?;
    let checkout = report(client, &scope, WORKSPACE_NAME, false).await?;
    assert_eq!(checkout["complete"], false);
    assert_check(&checkout, "workspaceDoctor.homeCheckout", "ok");
    assert_check(&checkout, "workspaceDoctor.worker", "ok");
    let check = assert_check(&checkout, "workspaceDoctor.workerCheckout", "error");
    assert!(check["timedOut"].is_null());
    assert_eq!(check["message"], "Could not inspect the Git checkout");

    Ok(())
}
