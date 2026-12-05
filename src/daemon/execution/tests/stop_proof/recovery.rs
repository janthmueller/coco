//! Crash the fixture owner on either edge of the stop. The observing process
//! has no registry entry or native endpoint. Reads must not restart or stop
//! an executor, even when its systemd unit name has been reused.

use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use uuid::Uuid;

use super::*;
use crate::coordinator::Coordinator;
use crate::daemon::worker::CodexWorker;
use crate::domain::transfer_stop::{ScopeObservation as Observation, SourceStop, StopBoundary};
use crate::domain::workspace_transfer::SourceTransferPhase;
use crate::git::Git;
use crate::hooks::HookRegistry;
use crate::protocol::{
    LocalTransferStopParams, LocalTransferStopResult, RepositoryScope, RuntimeStopParams,
    RuntimeStopState, RuntimeStopTarget,
};
use crate::store::Store;

const ROOT_PREFIX: &str = "coco-stop-recovery-";
const ACTOR_ROOT: &str = "COCO_STOP_PROOF_ACTOR_ROOT";
const ACTOR_TOKEN: &str = "COCO_STOP_PROOF_ACTOR_TOKEN";
const ACTOR_EDGE: &str = "COCO_STOP_PROOF_ACTOR_EDGE";
const ACTOR_READY: &str = "actor-parked";
const ACTOR_WORKSPACE: &str = "COCO_STOP_PROOF_ACTOR_WORKSPACE";
const ACTOR_TRANSFER: &str = "COCO_STOP_PROOF_ACTOR_TRANSFER";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug)]
enum Edge {
    BeforeDispatch,
    BeforeReceipt,
}

impl Edge {
    fn argument(self) -> &'static str {
        match self {
            Self::BeforeDispatch => "before-dispatch",
            Self::BeforeReceipt => "before-receipt",
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit opt-in, native Codex 0.171.0 and real Linux user systemd; model-free"]
async fn lost_stop_confirmation_does_not_touch_a_replacement_scope() -> Result<()> {
    if std::env::var("COCO_RUN_MOVE_STOP_PROOF").as_deref() != Ok("1") {
        return Ok(());
    }
    let binary = native_binary()?;
    verify_version(&binary).await?;
    run_case(Edge::BeforeDispatch, &binary).await?;
    run_case(Edge::BeforeReceipt, &binary).await
}

async fn run_case(edge: Edge, binary: &Path) -> Result<()> {
    let directory = tempfile::Builder::new()
        .prefix(ROOT_PREFIX)
        .tempdir_in("/tmp")?;
    let root = directory.path().canonicalize()?;
    let token = Uuid::new_v4().to_string();
    fs::write(root.join("fixture-token"), &token)?;
    prepare_worktrees(&root)?;
    fs::create_dir(root.join("codex-home"))?;
    let store = Store::open(root.join("transfer.sqlite"))?;
    let (workspace, transfer) =
        store.new_local_transfer_stop_fixture(&root.join("repo"), &root.join(SOURCE))?;
    let request = LocalTransferStopParams {
        scope: RepositoryScope::repository(root.join("repo")),
        workspace,
        transfer_id: transfer,
    };
    drop(store);

    // Establish the test-only cleanup authority before anything is launched.
    // Do not re-run startup's stale-scope sweep during observation.
    let containment = systemd(&root, &HashSet::new()).await?;
    let mut child = spawn_actor(&root, &token, edge, &request)?;
    let result = async {
        wait_for_actor(&root, &mut child).await?;
        crash(&mut child).await?;
        verify_after_crash(&root, binary, &containment, edge, &request).await
    }
    .await;
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    let cleanup = containment.prepare(&request.workspace).cleanup().await;
    let peer_cleanup = containment.prepare(PEER).cleanup().await;
    result.with_context(|| format!("stop fixture {edge:?}: {}", actor_log(&root)))?;
    cleanup?;
    peer_cleanup?;
    Ok(())
}

async fn verify_after_crash(
    root: &Path,
    binary: &Path,
    containment: &WorkspaceContainment,
    edge: Edge,
    request: &LocalTransferStopParams,
) -> Result<()> {
    let store = Arc::new(Store::open(root.join("transfer.sqlite"))?);
    let SourceStop::Pending(saved) = store.source_stop(request.transfer_id, &request.workspace)?
    else {
        anyhow::bail!("crashed owner did not leave a pending stop in the actual journal");
    };
    let StopBoundary::Home(scope) = &saved.boundary else {
        anyhow::bail!("crashed fixture owner used a different stop boundary");
    };
    let protected = store.protected_workspace_executors()?;
    let workspace = &request.workspace;
    match edge {
        Edge::BeforeDispatch => {
            let mut peer = launch(root, binary, containment, PEER).await?;
            let peer_scope = peer.containment.capture_transfer_stop().await?;
            let restarted = systemd(root, &protected).await?;
            let coordinator =
                recovery_coordinator(root, binary, restarted.clone(), Arc::clone(&store)).await;
            coordinator.recover_transfer_stops().await;
            ensure!(
                restarted.observe_transfer_stop(workspace, scope).await? == Observation::Running,
                "a still-live source scope must not become a stop receipt"
            );
            ensure!(
                matches!(store.source_stop(request.transfer_id, workspace)?, SourceStop::Pending(current) if current == saved)
            );
            ensure!(
                coordinator.stop_transfer_source(request.clone()).await?
                    == LocalTransferStopResult::Pending
            );
            ensure!(
                restarted.observe_transfer_stop(PEER, &peer_scope).await? == Observation::Stopped,
                "ordinary stale scope cleanup did not stop the unrelated writer"
            );
            let _ = timeout(WAIT, peer.child.wait()).await??;
            verify_explicit_home_stop(&coordinator, &restarted, &store, request, &saved).await?;
        }
        Edge::BeforeReceipt => {
            let restarted = systemd(root, &protected).await?;
            let coordinator =
                recovery_coordinator(root, binary, restarted.clone(), Arc::clone(&store)).await;
            wait_for_scope_absence(&restarted, workspace, scope).await?;
            let mut foreign_boot = scope.clone();
            foreign_boot.kernel.boot = Uuid::new_v4();
            ensure!(
                restarted
                    .observe_transfer_stop(workspace, &foreign_boot)
                    .await?
                    == Observation::Unconfirmed
            );
            // Exercise the branch that would dispatch Stop if it found the
            // exact original invocation. Do not recover the receipt first.
            verify_replacement(
                root,
                binary,
                &restarted,
                Arc::clone(&store),
                request,
                scope,
                SourceTransferPhase::StopPending,
            )
            .await?;
            wait_for_scope_absence(&restarted, workspace, scope).await?;
            coordinator.recover_transfer_stops().await;
            ensure!(
                matches!(store.source_stop(request.transfer_id, workspace)?, SourceStop::Confirmed(current) if current == saved)
            );
            ensure!(
                store.require_workspace_authority(workspace).is_err(),
                "stop must not lift the source hold"
            );
            eprintln!(
                "Crash before receipt: same kernel and no old scope; stop recovered by observation"
            );
            verify_replacement(
                root,
                binary,
                &restarted,
                store,
                request,
                scope,
                SourceTransferPhase::StopConfirmed,
            )
            .await?;
        }
    }
    Ok(())
}

async fn wait_for_scope_absence(
    containment: &WorkspaceContainment,
    workspace: &str,
    scope: &ScopeIdentity,
) -> Result<()> {
    // Collection of a stopped transient scope can lag the completed job.
    // Only the observation, not an elapsed deadline, proves stop.
    timeout(WAIT, async {
        loop {
            match containment.observe_transfer_stop(workspace, scope).await? {
                Observation::Stopped => return Ok(()),
                Observation::Unconfirmed => tokio::time::sleep(Duration::from_millis(50)).await,
                other => anyhow::bail!("unexpected state after successful stop: {other:?}"),
            }
        }
    })
    .await
    .context("could not verify disappearance of the fixture scope")?
}

async fn verify_explicit_home_stop(
    coordinator: &Coordinator,
    containment: &WorkspaceContainment,
    store: &Store,
    request: &LocalTransferStopParams,
    saved: &crate::domain::transfer_stop::TransferStopIntent,
) -> Result<()> {
    let StopBoundary::Home(scope) = &saved.boundary else {
        anyhow::bail!("expected a saved Home stop");
    };
    let preview = coordinator
        .stop_lost_runtime(runtime_stop(request, None))
        .await?;
    ensure!(
        preview.target
            == (RuntimeStopTarget::HomeMove {
                workspace_id: saved.workspace_id.clone(),
                transfer_id: saved.transfer_id,
                stop_id: saved.stop_id,
            })
    );
    ensure!(preview.state == RuntimeStopState::Preview);
    ensure!(
        containment
            .observe_transfer_stop(&request.workspace, scope)
            .await?
            == Observation::Running
    );

    match coordinator
        .stop_lost_runtime(runtime_stop(request, Some(preview.target)))
        .await
    {
        Ok(result) => ensure!(result.state == RuntimeStopState::Stopped),
        Err(error) if error.code() == "RUNTIME_STOP_BLOCKED" => {
            // Systemd can briefly retain the inactive unit. Only observe it
            // now; do not dispatch another stop to make the fixture pass.
            timeout(WAIT, async {
                loop {
                    if coordinator.stop_transfer_source(request.clone()).await?
                        == LocalTransferStopResult::Confirmed
                    {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .context("the explicit recovery did not stop the old invocation")??;
        }
        Err(error) => return Err(error.into()),
    }
    ensure!(
        matches!(store.source_stop(saved.transfer_id, &saved.workspace_id)?,
        SourceStop::Confirmed(confirmed) if confirmed == *saved)
    );
    ensure!(
        store
            .require_workspace_authority(&request.workspace)
            .is_err()
    );
    eprintln!(
        "Crash before dispatch: explicit recovery stopped the exact old invocation; source still held"
    );
    Ok(())
}

fn runtime_stop(
    request: &LocalTransferStopParams,
    expected: Option<RuntimeStopTarget>,
) -> RuntimeStopParams {
    RuntimeStopParams {
        scope: request.scope.clone(),
        workspace: request.workspace.clone(),
        expected,
    }
}

async fn verify_replacement(
    root: &Path,
    binary: &Path,
    containment: &WorkspaceContainment,
    store: Arc<Store>,
    request: &LocalTransferStopParams,
    previous: &ScopeIdentity,
    phase: SourceTransferPhase,
) -> Result<()> {
    // Deliberately reuse the exact name in the fixture. A production transfer
    // hold should prevent this, but evidence still has to reject a stale ID.
    let workspace = &request.workspace;
    ensure!(
        store
            .inspect_transfer_source(request.transfer_id, workspace)?
            .0
            == phase
    );
    let mut runtime = launch(root, binary, containment, workspace).await?;
    let result = async {
        let new = runtime.containment.capture_transfer_stop().await?;
        ensure!(
            previous.unit == new.unit
                && previous.path == new.path
                && previous.invocation != new.invocation,
            "fixture used a different scope name or path"
        );
        let restarted = systemd(root, &store.protected_workspace_executors()?).await?;
        let coordinator =
            recovery_coordinator(root, binary, restarted.clone(), Arc::clone(&store)).await;
        ensure!(
            restarted.observe_transfer_stop(workspace, previous).await? == Observation::Replaced,
            "old evidence matched a new invocation"
        );
        ensure!(
            coordinator.stop_transfer_source(request.clone()).await?
                == LocalTransferStopResult::Pending,
            "a replaced runtime must not become a current stop confirmation"
        );
        let preview = coordinator
            .stop_lost_runtime(runtime_stop(request, None))
            .await?;
        ensure!(matches!(
            coordinator.stop_lost_runtime(runtime_stop(request, Some(preview.target))).await,
            Err(error) if error.code() == "RUNTIME_STOP_BLOCKED"
        ));
        ensure!(
            restarted.observe_transfer_stop(workspace, &new).await? == Observation::Running
                && runtime.child.try_wait()?.is_none(),
            "recovering a stale stop disturbed the replacement"
        );
        ensure!(
            store
                .inspect_transfer_source(request.transfer_id, workspace)?
                .0
                == phase
        );
        ensure!(store.require_workspace_authority(workspace).is_err());
        eprintln!(
            "Same scope name reused with {phase:?}: explicit recovery left the replacement running"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let stopped = runtime.shutdown().await;
    result?;
    stopped?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "private recovery actor; run only through the parent fixture"]
async fn stop_recovery_actor() -> Result<()> {
    let Some(root) = std::env::var_os(ACTOR_ROOT).map(PathBuf::from) else {
        return Ok(());
    };
    let token = std::env::var(ACTOR_TOKEN)?;
    ensure!(
        root.parent() == Some(Path::new("/tmp"))
            && root.canonicalize()? == root
            && root
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(ROOT_PREFIX))
            && Uuid::parse_str(&token).is_ok()
            && fs::read_to_string(root.join("fixture-token"))? == token,
        "bad disposable stop fixture root"
    );
    let stop_before_crash = match std::env::var(ACTOR_EDGE)?.as_str() {
        "before-dispatch" => false,
        "before-receipt" => true,
        _ => anyhow::bail!("unknown fixture crash edge"),
    };
    let workspace = std::env::var(ACTOR_WORKSPACE)?;
    let transfer = Uuid::parse_str(&std::env::var(ACTOR_TRANSFER)?)?;
    let store = Store::open(root.join("transfer.sqlite"))?;
    ensure!(matches!(
        store.source_stop(transfer, &workspace)?,
        SourceStop::Held
    ));
    let containment = systemd(&root, &store.protected_workspace_executors()?).await?;
    let binary = native_binary()?;
    let runtime = launch(&root, &binary, &containment, &workspace).await?;
    let (client, _events, _io) = CodexClient::test_io_pair(4096).await;
    let executors =
        WorkspaceExecutors::new(client, binary, None, containment.clone(), HashMap::new());
    executors.entry(&workspace).await.lock().await.runtime = Some(runtime);
    let scope = executors
        .capture_transfer_stop(&workspace, &root.join(SOURCE))
        .await?;
    let saved = store.begin_local_transfer_stop(transfer, &workspace, scope)?;
    let StopBoundary::Home(scope) = &saved.boundary else {
        anyhow::bail!("local fixture requires a Home boundary");
    };
    drop(store);
    if stop_before_crash {
        executors
            .stop_owned_transfer_scope(&workspace, scope)
            .await?;
        park_until_crash(&root).await
    } else {
        let result = park_until_crash(&root).await;
        executors.close().await;
        result
    }
}

fn spawn_actor(
    root: &Path,
    token: &str,
    edge: Edge,
    request: &LocalTransferStopParams,
) -> Result<Child> {
    let module = module_path!()
        .split_once("::")
        .context("test module path missing")?
        .1;
    let test = format!("{module}::stop_recovery_actor");
    let log = fs::File::create(root.join("actor.log"))?;
    Ok(tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            &test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ACTOR_ROOT, root)
        .env(ACTOR_TOKEN, token)
        .env(ACTOR_EDGE, edge.argument())
        .env(ACTOR_WORKSPACE, &request.workspace)
        .env(ACTOR_TRANSFER, request.transfer_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()?)
}

async fn park_until_crash(root: &Path) -> Result<()> {
    // This marker just orders the crash. It is not read by the observer.
    fs::write(root.join(ACTOR_READY), b"parked")?;
    tokio::time::sleep(Duration::from_secs(40)).await;
    anyhow::bail!("fixture parent did not terminate the owner")
}

async fn crash(child: &mut Child) -> Result<()> {
    child.start_kill()?;
    let status = timeout(WAIT, child.wait()).await??;
    ensure!(
        status.signal() == Some(9),
        "fixture owner did not die abruptly: {status}"
    );
    Ok(())
}

async fn wait_for_actor(root: &Path, child: &mut Child) -> Result<()> {
    timeout(WAIT, async {
        loop {
            if let Some(exit) = child.try_wait()? {
                anyhow::bail!("fixture owner exited before the crash point: {exit}");
            }
            if root.join(ACTOR_READY).try_exists()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("fixture owner did not reach the crash point")?
}

async fn systemd(root: &Path, protected: &HashSet<String>) -> Result<WorkspaceContainment> {
    let containment = initialize_containment(root, protected).await?;
    ensure!(
        containment.resource_scope() == WorkspaceResourceScope::CgroupV2,
        "stop recovery requires real Linux cgroup containment"
    );
    Ok(containment)
}

async fn launch(
    root: &Path,
    binary: &Path,
    containment: &WorkspaceContainment,
    workspace: &str,
) -> Result<ManagedExecServer> {
    let cwd = root.join(SOURCE);
    let home = root.join("codex-home");
    let environment = WorkerExecutionEnvironment {
        environment_id: environment_id(workspace),
        cwd: cwd.clone(),
        runtime_workspace_roots: vec![cwd.clone()],
    };
    Ok(ManagedExecServer::spawn(
        binary,
        Some(&home),
        &cwd,
        environment,
        containment.prepare(workspace),
        WorkspaceResourcePolicySnapshot::default(),
    )
    .await?)
}

fn native_binary() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("COCO_REAL_CODEX_BINARY").context("select exact Codex")?)
            .canonicalize()?,
    )
}

async fn recovery_coordinator(
    root: &Path,
    binary: &Path,
    containment: WorkspaceContainment,
    store: Arc<Store>,
) -> Coordinator {
    let (client, _events, io) = CodexClient::test_io_pair(4096).await;
    tokio::spawn(report_unloaded_thread(io, root.join(SOURCE)));
    let executors = WorkspaceExecutors::new(
        client.clone(),
        binary.to_owned(),
        None,
        containment,
        HashMap::new(),
    );
    let worker = Arc::new(CodexWorker::new(client, Some(executors)));
    Coordinator::new(
        store,
        Git::default(),
        worker,
        root.join("worktrees"),
        root.join("codex-home"),
        Arc::new(HookRegistry::empty()),
        "stop-proof-restarted".into(),
    )
}

// Only the executor and systemd boundary are real in this crash fixture.
// The restarted coordinator may read thread metadata but cannot start work.
async fn report_unloaded_thread(io: DuplexStream, cwd: PathBuf) -> Result<()> {
    let mut io = BufReader::new(io);
    let mut line = String::new();
    while io.read_line(&mut line).await? != 0 {
        let request: Value = serde_json::from_str(&line)?;
        ensure!(request["method"] == "thread/read" && request["params"]["includeTurns"] == false);
        let reply = json!({
            "id": request["id"],
            "result": { "thread": {
                "id": request["params"]["threadId"],
                "cwd": cwd,
                "status": { "type": "notLoaded" }
            }}
        });
        io.get_mut()
            .write_all(format!("{reply}\n").as_bytes())
            .await?;
        line.clear();
    }
    Ok(())
}

fn actor_log(root: &Path) -> String {
    fs::read_to_string(root.join("actor.log")).unwrap_or_default()
}
