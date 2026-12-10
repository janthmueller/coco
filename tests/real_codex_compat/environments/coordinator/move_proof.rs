//! A migration experiment, not an import interface. Both homes and Git
//! checkouts are disposable; only the source conversation is copied.

use super::*;

#[path = "move_proof/git.rs"]
mod git;

#[path = "move_proof/routed.rs"]
mod routed;
#[path = "move_proof/staging.rs"]
mod staging;

const FIRST_INPUT: &str = "Preserve this first workspace move fixture message";
const SECOND_INPUT: &str = "Preserve this second workspace move fixture message";
const FIRST_ANSWER: &str = "First workspace move fixture reply.";
const SECOND_ANSWER: &str = "Second workspace move fixture reply.";

fn selected_move_contract() -> Result<bool> {
    require_explicit_opt_in()?;
    let expected = codex_compat::expected_version();
    ensure!(
        matches!(expected.as_str(), "codex-cli 0.171.0" | "codex-cli 0.175.0"),
        "workspace Move proof requires Codex 0.171.0 or 0.175.0, got {expected}"
    );
    Ok(true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit workspace move proof and Codex 0.171.0 or 0.175.0; no model"]
async fn native_conversation_continuation_in_an_independent_home() -> Result<()> {
    if env::var("COCO_RUN_WORKSPACE_MOVE_PROOF").as_deref() != Ok("1") || !selected_move_contract()?
    {
        return Ok(());
    }
    let fixture = MoveFixture::new().await?;
    let (source, destination) = (&fixture.source, &fixture.destination);
    let captured = fixture.capture_branch().await?;
    let target = destination.root.join("transferred-worktree");
    git::add_worktree(&destination.repo, &target)?;
    git::restore_dirty_state(&captured.bound.cwd, &target, &fixture.root)?;
    captured.git.assert_matches(&target)?;
    ensure!(captured.bound.cwd != target);
    let copied = copy_rollout(&source.paths, &destination.paths, &captured.rollout)?;
    ensure!(fs::read(&copied)? == fs::read(&captured.rollout)?);

    check_native_resume(destination, &fixture.binary, &captured, &target).await?;
    captured.git.assert_matches(&captured.bound.cwd)?;
    captured.git.assert_matches(&target)?;
    ensure!(source.provider.count() == 2 && destination.provider.count() == 0);
    source.provider.check()?;
    destination.provider.check()
}

struct MoveFixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    binary: PathBuf,
    source: Endpoint,
    destination: Endpoint,
}

impl MoveFixture {
    async fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let binary = fs::canonicalize(
            env::var_os(CODEX_BINARY_ENV).context("select the exact native Codex fixture")?,
        )?;
        let source = Endpoint::new(root.join("source")).await?;
        let destination = Endpoint::new(root.join("target")).await?;
        verify_codex_version(&binary, &source.paths).await?;
        git::prepare_repository(&source.repo)?;
        git::clone_base(&source.repo, &destination.repo)?;
        Ok(Self {
            _directory: directory,
            root,
            binary,
            source,
            destination,
        })
    }

    async fn capture_branch(&self) -> Result<Capture> {
        let captured = capture(&self.source, &self.binary).await?;
        git::bring_branch(&self.destination.repo, &captured.bound.cwd, &self.root)?;
        Ok(captured)
    }
}

struct Endpoint {
    root: PathBuf,
    paths: TestPaths,
    repo: PathBuf,
    log: PathBuf,
    provider: Provider,
}

impl Endpoint {
    async fn new(root: PathBuf) -> Result<Self> {
        let paths = TestPaths::new(&root);
        for directory in [&paths.home, &paths.codex_home, &paths.data_dir] {
            fs::create_dir_all(directory)?;
        }
        let provider = Provider::start(&paths).await?;
        let repo = root.join("repo");
        let log = root.join("cocod.log");
        Ok(Self {
            root,
            paths,
            repo,
            log,
            provider,
        })
    }

    fn spawn_local(&self, binary: &Path) -> Result<Child> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cocod"));
        command.env_clear();
        configure_daemon(
            &mut command,
            &self.paths,
            binary,
            &self.log,
            &self.root,
            &self.root,
        )?;
        command.env_remove("COCO_EXPERIMENTAL_REMOTE_WORKERS");
        Ok(command.spawn()?)
    }

    async fn open_native(&self, binary: &Path, label: &str) -> Result<RealAppServer> {
        RealAppServer::spawn_with_capabilities(&self.paths, binary, &self.repo, label, true).await
    }
}

struct Capture {
    bound: BoundThread,
    git: git::Snapshot,
    rollout: PathBuf,
    turns: Value,
}

async fn capture(source: &Endpoint, binary: &Path) -> Result<Capture> {
    let mut daemon = source.spawn_local(binary)?;
    let result = async {
        wait_for_file(&source.paths.socket, &mut daemon, &source.log).await?;
        capture_live(source, binary).await
    }
    .await;
    let stopped = stop_daemon(&mut daemon, &source.log).await;
    let capture = result.with_context(|| format!("source CoCo log: {}", read_log(&source.log)))?;
    stopped?;
    Ok(capture)
}

async fn capture_live(source: &Endpoint, binary: &Path) -> Result<Capture> {
    let (paths, repo) = (&source.paths, &source.repo);
    run_cli(paths, binary, repo, &["create", REMOTE]).await?;
    for (input, reply) in [(FIRST_INPUT, FIRST_ANSWER), (SECOND_INPUT, SECOND_ANSWER)] {
        source.provider.push(provider::text(reply), None);
        run_cli(paths, binary, repo, &["send", REMOTE, input, "--wait"]).await?;
    }
    let bound = bound_thread(&workspace_status_for(paths, binary, repo, REMOTE).await?)?;
    let git = git::seed_local_changes(&bound.cwd)?;
    let mut native = RemoteAppServer::connect_with_capabilities(paths, true).await?;
    let reply = native
        .request(
            "thread/read",
            json!({"threadId":bound.id,"includeTurns":true}),
        )
        .await?;
    let thread = &reply["thread"];
    let turns = thread["turns"].clone();
    ensure!(thread["id"] == bound.id && thread["cwd"] == json!(bound.cwd));
    ensure!(turns.as_array().is_some_and(|turns| turns.len() == 2));
    for (index, (input, answer)) in [(FIRST_INPUT, FIRST_ANSWER), (SECOND_INPUT, SECOND_ANSWER)]
        .into_iter()
        .enumerate()
    {
        ensure!(turns[index]["status"] == "completed");
        let turn = turns[index]["items"].to_string();
        ensure!(turn.contains(input) && turn.contains(answer));
    }
    let rollout =
        Path::new(thread["path"].as_str().context("no source rollout")?).canonicalize()?;
    native.close(&bound.id).await?;
    Ok(Capture {
        bound,
        git,
        rollout,
        turns,
    })
}

fn copy_rollout(source: &TestPaths, target: &TestPaths, rollout: &Path) -> Result<PathBuf> {
    ensure!(rollout.starts_with(source.codex_home.join("sessions")));
    let relative = rollout.strip_prefix(&source.codex_home)?;
    let destination = target.codex_home.join(relative);
    ensure!(
        !destination.exists(),
        "fixture target contains this thread already"
    );
    fs::create_dir_all(destination.parent().context("rollout needs a parent")?)?;
    fs::copy(rollout, &destination)?;
    Ok(destination)
}

async fn check_native_resume(
    destination: &Endpoint,
    binary: &Path,
    source: &Capture,
    target: &Path,
) -> Result<()> {
    let id = &source.bound.id;
    let mut server = destination.open_native(binary, "imported").await?;
    let cold = read_thread(&mut server, id, true).await?;
    ensure!(
        cold["id"] == *id,
        "the copied rollout changed thread identity"
    );
    let cold_turns = cold["turns"].as_array().context("missing turn list")?;
    // A clean home can know the ID before native resume rebuilds the turn
    // projection. Do not confuse a matching ID with a complete import.
    ensure!(
        cold["cwd"] == json!(source.bound.cwd),
        "the copied rollout did not describe the old worktree"
    );
    eprintln!(
        "Cold read of a byte-for-byte rollout copy: {} projected turns",
        cold_turns.len()
    );
    let resume = server
        .request(
            "thread/resume",
            json!({"threadId": id, "cwd": target, "runtimeWorkspaceRoots": [target]}),
        )
        .await?;
    ensure!(
        resume["thread"]["id"] == *id && resume["thread"]["turns"] == source.turns,
        "resume lost source history"
    );
    ensure!(
        resume["cwd"] == json!(target),
        "resume loaded a different cwd"
    );
    ensure!(
        resume["thread"]["cwd"] == json!(target),
        "resume did not retarget thread metadata"
    );
    eprintln!("Native resume restored the same thread and historical turns at the destination cwd");
    server
        .request(
            "thread/name/set",
            json!({"threadId":id,"name":source.bound.name}),
        )
        .await?;
    server.stop().await?;
    let mut restarted = destination
        .open_native(binary, "imported-restarted")
        .await?;
    let cold = read_thread(&mut restarted, id, true).await?;
    let kept_target_cwd = cold["cwd"] == json!(target);
    let kept_history = cold["id"] == *id && cold["turns"] == source.turns;
    let kept_name = cold["name"] == source.bound.name;
    restarted.stop().await?;
    ensure!(kept_history, "restarting the target lost native history");
    ensure!(
        kept_target_cwd,
        "native resume did not persist the destination cwd"
    );
    ensure!(
        kept_name,
        "restarting the target lost the workspace's thread name"
    );
    Ok(())
}
