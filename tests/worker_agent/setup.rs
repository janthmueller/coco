use super::*;

const SETUP: &[&str] = &["worker", "setup", "desk", "--ssh", "desk-on-lab"];
const STATE: &str = ".local/share/coco/worker";

fn command(binary: &str, home: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", Path::new(DAEMON).parent().unwrap())
        .current_dir(home);
    command
}

fn cli(home: &Path) -> Command {
    command(env!("CARGO_BIN_EXE_coco"), home)
}

fn worker_from(output: &Output) -> Result<Uuid> {
    ensure!(
        output.status.success(),
        "worker setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let block: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
    let desk = &block["workers"]["desk"];
    assert_eq!(desk["ssh"].as_str(), Some("desk-on-lab"));
    Ok(Uuid::parse_str(desk["installation_id"].as_str().unwrap())?)
}

fn hello(home: &Path, worker: Uuid) -> Result<Output> {
    let mut child = command(DAEMON, home)
        .args(["--worker-mode", "request"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&json!({
            "id":Uuid::new_v4(), "version":1, "worker":worker, "action":{"type":"hello"}
        }))?);
    let output = child.wait_with_output()?;
    // An unprovisioned worker can reject the command before reading stdin.
    // Preserve its failure for the caller instead of racing that early exit.
    if let Err(error) = written
        && (error.kind() != std::io::ErrorKind::BrokenPipe || output.status.success())
    {
        return Err(error.into());
    }
    Ok(output)
}

#[test]
fn setup_is_repeatable_and_shared_by_local_identity_and_the_worker_helper() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let state = home.join(STATE);
    assert!(!hello(&home, Uuid::new_v4())?.status.success());
    assert!(!home.join(".local").exists());

    let first = cli(&home).args(SETUP).output()?;
    let worker = worker_from(&first)?;
    let ledger = state.join("executor.db");
    let original = fs::read(&ledger)?;
    assert_eq!(worker_from(&cli(&home).args(SETUP).output()?)?, worker);
    for (path, expected) in [
        (&state, 0o700),
        (&state.join("codex-home"), 0o700),
        (&ledger, 0o600),
    ] {
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, expected);
    }
    let identity = command(DAEMON, &home)
        .args(["--worker-mode", "identity"])
        .output()?;
    assert!(identity.status.success());
    assert_eq!(
        std::str::from_utf8(&identity.stdout)?.trim(),
        worker.to_string()
    );
    assert_eq!(
        decode(&hello(&home, worker)?)?["outcome"]["Ok"]["type"],
        "provenWorker"
    );
    assert_eq!(fs::read(&ledger)?, original);
    Ok(())
}

#[test]
fn setup_reuses_an_explicit_existing_installation_without_creating_a_default() -> Result<()> {
    let fixture = Fixture::new()?;
    let home = fixture.root.path().canonicalize()?;
    let ledger = fixture.state.join("executor.db");
    let original = fs::read(&ledger)?;
    let output = cli(&home)
        .env("COCO_WORKER_STATE_DIR", &fixture.state)
        .args(SETUP)
        .output()?;
    assert_eq!(worker_from(&output)?, fixture.worker);
    assert!(!home.join(STATE).exists());
    assert_eq!(fs::read(&ledger)?, original);
    Ok(())
}

#[test]
fn setup_rejects_invalid_input_and_does_not_replace_unsafe_or_incomplete_state() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    for args in [
        &["worker", "setup", "local", "--ssh", "desk-on-lab"][..],
        &["worker", "setup", "desk", "--ssh=desk;true"],
        &["--no-input", "worker", "setup", "desk"],
        &[
            "--home",
            "other",
            "worker",
            "setup",
            "desk",
            "--ssh",
            "desk-on-lab",
        ],
    ] {
        let output = cli(&home).args(args).output()?;
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{args:?}"
        );
    }
    assert!(!home.join(".local").exists());

    let outside = tempfile::tempdir()?;
    std::os::unix::fs::symlink(outside.path(), home.join(".local"))?;
    assert!(!cli(&home).args(SETUP).output()?.status.success());
    assert!(fs::read_dir(outside.path())?.next().is_none());

    let state = home.join("partial-state");
    fs::create_dir(&state)?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    let ledger = state.join("executor.db");
    let result = || {
        cli(&home)
            .env("COCO_WORKER_STATE_DIR", &state)
            .args(SETUP)
            .output()
    };
    fs::write(state.join("keep"), b"partial setup data")?;
    assert!(!result()?.status.success() && !ledger.exists());
    fs::write(&ledger, b"not a worker ledger")?;
    fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600))?;
    assert!(!result()?.status.success() && !state.join("codex-home").exists());
    assert_eq!(fs::read(ledger)?, b"not a worker ledger");
    assert_eq!(fs::read(state.join("keep"))?, b"partial setup data");
    Ok(())
}
