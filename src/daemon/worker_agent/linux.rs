use std::env;
use std::io::Read;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;
use uuid::Uuid;

use crate::daemon::execution::{
    configured_policy_properties, exec_server_arguments, read_bounded_line, validate_endpoint,
    verify_configured_policy,
};
use crate::diagnostics::{capture_command, parse_version};
use crate::domain::runtime::WorkspaceResourcePolicySnapshot;
use crate::paths::resolve_executable;

use super::contract::BridgeRequest;
use super::contract::{
    Action, Attempt, CodexVersion, LaunchSpec, MAX_FRAME, Phase, Rejection, Reply, Request,
    Response, VERSION,
};
use super::ledger::{FenceError, Ledger};
use super::state::{self, LEDGER, ROOT, prepare_codex_home, private, require_private_ledger};
use super::{resources, shared, systemd};
use systemd::Deadline as _;

const ATTEMPT: &str = "COCO_WORKER_ATTEMPT";

pub(super) async fn run(mode: &str) -> Result<()> {
    if mode == "setup" {
        println!("{}", state::setup()?);
        return Ok(());
    }
    let root = state::existing_root()?;
    let path = root.join(LEDGER);
    match mode {
        "provision" => {
            prepare_codex_home(&root)?;
            let worker = Ledger::provision(&path)?.worker();
            println!("{}", serde_json::json!({"version":VERSION,"worker":worker}));
            Ok(())
        }
        "identity" => {
            println!("{}", state::read_identity(&path)?);
            Ok(())
        }
        "request" => reply(&root, &path).await,
        "bridge" => bridge(&path).await,
        "launch" => launch(&path).await,
        _ => anyhow::bail!("unknown worker mode"),
    }
}

async fn bridge(path: &Path) -> Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut frame = Vec::new();
    // This frame is newline-delimited; the same connection carries the native
    // protocol only after both sides have authenticated its exact attempt.
    (&mut input)
        .take((MAX_FRAME + 1) as u64)
        .read_until(b'\n', &mut frame)
        .await?;
    ensure!(
        frame.len() <= MAX_FRAME && frame.ends_with(b"\n"),
        "invalid worker bridge frame"
    );
    let request: BridgeRequest = serde_json::from_slice(&frame)
        .map_err(|_| anyhow::anyhow!("invalid worker bridge request"))?;
    ensure!(
        request.version == VERSION,
        "incompatible worker bridge version"
    );
    let attempt = request.attempt;
    let ledger = open(path, attempt.worker)?;
    let Ok(Response::Runtime {
        phase: Phase::Admitted,
        port: Some(port),
    }) = inspect(&ledger, attempt).await
    else {
        anyhow::bail!("exact worker executor is not confirmed live");
    };
    let mut remote = timeout(
        Duration::from_secs(3),
        TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)),
    )
    .await??;
    ensure!(
        ledger.state(attempt)? == Phase::Admitted,
        "executor admission was revoked"
    );
    drop(ledger);
    let hello = Reply {
        version: VERSION,
        id: request.id,
        worker: attempt.worker,
        outcome: Ok(Response::BridgeReady),
    };
    let mut output = tokio::io::stdout();
    output.write_all(&serde_json::to_vec(&hello)?).await?;
    output.write_all(b"\n").await?;
    output.flush().await?;
    let (mut from_executor, mut to_executor) = remote.split();
    let upload = async {
        tokio::io::copy(&mut input, &mut to_executor).await?;
        to_executor.shutdown().await
    };
    let download = async {
        tokio::io::copy(&mut from_executor, &mut output).await?;
        output.flush().await
    };
    tokio::pin!(upload, download);
    tokio::select! {
        result = &mut upload => { result?; download.await?; },
        result = &mut download => result?,
    }
    Ok(())
}

fn open(path: &Path, worker: Uuid) -> Result<Ledger> {
    require_private_ledger(path)?;
    Ok(Ledger::open(path, worker)?)
}

async fn reply(root: &Path, path: &Path) -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut input)?;
    ensure!(
        input.len() <= MAX_FRAME,
        "worker request exceeded its frame limit"
    );
    let request: Request =
        serde_json::from_slice(&input).map_err(|_| anyhow::anyhow!("invalid worker request"))?;
    let outcome = if request.version != VERSION {
        Err(Rejection::WrongVersion)
    } else {
        match request.action {
            Action::DiagnosePaths { checkout } => {
                diagnose_paths(path, request.worker, checkout.as_ref()).await
            }
            Action::ObserveResources { attempts } => {
                resources::observe(path, request.worker, attempts).await
            }
            Action::ObserveResourcePolicy { attempt } => {
                resources::observe_policy(path, request.worker, attempt).await
            }
            action => match open(path, request.worker) {
                Ok(mut ledger) => dispatch(root, &mut ledger, action, request.codex_version).await,
                Err(_) => Err(Rejection::WorkerUnavailable),
            },
        }
    };
    let reply = Reply {
        version: VERSION,
        id: request.id,
        worker: request.worker,
        outcome,
    };
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

async fn diagnose_paths(
    ledger: &Path,
    worker: Uuid,
    checkout: Option<&super::contract::CheckoutExpectation>,
) -> Result<Response, Rejection> {
    if state::read_identity(ledger).ok() != Some(worker) {
        return Err(Rejection::WorkerUnavailable);
    }
    Ok(match checkout {
        Some(checkout) => Response::CheckoutInspected {
            inspection: shared::inspect(checkout).await,
        },
        None => Response::ProvenWorker,
    })
}

async fn dispatch(
    root: &Path,
    ledger: &mut Ledger,
    action: Action,
    codex_version: CodexVersion,
) -> Result<Response, Rejection> {
    match action {
        Action::Hello => Ok(Response::ProvenWorker),
        Action::DiagnosePaths { .. }
        | Action::ObserveResources { .. }
        | Action::ObserveResourcePolicy { .. } => Err(Rejection::OperationUnconfirmed),
        Action::CheckShare { paths, nonce } => {
            shared::acknowledge(&paths, nonce, ledger.worker())
                .await
                .map_err(|_| Rejection::BindingRejected)?;
            Ok(Response::SharedPathsSeen)
        }
        Action::Reserve { attempt, spec } => {
            validate_spec(&spec)
                .await
                .map_err(|_| Rejection::BindingRejected)?;
            shared::verify_receipts(&spec.paths, spec.witness, ledger.worker())
                .map_err(|_| Rejection::BindingRejected)?;
            // Refuse a mixed installation before the Home records a
            // possible Start. It can retry the same plan after an upgrade.
            codex_binary(codex_version)
                .await
                .map_err(|_| Rejection::CodexVersionMismatch)?;
            ledger
                .reserve_with_spec(attempt, &spec)
                .map_err(reject_fence)?;
            inspect(ledger, attempt).await
        }
        Action::Inspect { attempt } => inspect_execution(ledger, attempt, codex_version).await,
        Action::InspectStop { attempt } => inspect_stop(ledger, attempt).await,
        Action::Start {
            attempt,
            resource_policy,
        } => {
            // Every submitted attempt is one-shot, even if its reply is lost
            // or the supervisor was unreachable before a process admitted.
            if ledger
                .begin_start(attempt, codex_version, resource_policy.as_ref())
                .map_err(reject_fence)?
            {
                submit(root, attempt, codex_version, resource_policy.as_ref())
                    .await
                    .map_err(|_| Rejection::OperationUnconfirmed)?;
            }
            inspect(ledger, attempt).await
        }
        Action::Stop { attempt } => {
            ledger
                .stop(attempt, |unit, group| async move {
                    systemd::stop_scope(&unit, group.as_deref()).await
                })
                .await
                .map_err(reject_fence)?;
            Ok(Response::Runtime {
                phase: Phase::Stopped,
                port: None,
            })
        }
    }
}

fn reject_fence(error: FenceError) -> Rejection {
    match error {
        FenceError::WrongWorker
        | FenceError::WrongOwner
        | FenceError::WrongGeneration
        | FenceError::WrongTicket
        | FenceError::WrongScope
        | FenceError::WrongSpec
        | FenceError::Phase(_) => Rejection::BindingRejected,
        FenceError::Io(_)
        | FenceError::Database(_)
        | FenceError::Spec(_)
        | FenceError::StopUnconfirmed(_) => Rejection::OperationUnconfirmed,
    }
}

async fn inspect(ledger: &Ledger, attempt: Attempt) -> Result<Response, Rejection> {
    let phase = ledger.state(attempt).map_err(reject_fence)?;
    let port = ledger.endpoint(attempt).map_err(reject_fence)?;
    let port = if let Some(port) = port {
        let cgroup = ledger
            .cgroup(attempt)
            .map_err(reject_fence)?
            .ok_or(Rejection::OperationUnconfirmed)?;
        systemd::live(&attempt.unit(), &cgroup)
            .await
            .map_err(|_| Rejection::OperationUnconfirmed)?
            .then_some(port)
    } else {
        None
    };
    // A stop may have committed while systemd was being inspected.
    let current = ledger.state(attempt).map_err(reject_fence)?;
    Ok(Response::Runtime {
        phase: current,
        port: if phase == current { port } else { None },
    })
}

async fn inspect_execution(
    ledger: &Ledger,
    attempt: Attempt,
    expected: CodexVersion,
) -> Result<Response, Rejection> {
    let response = inspect(ledger, attempt).await?;
    // After losing a Start reply, the Home may be using a different Codex
    // release. Compare to the live attempt's frozen version, not today's
    // Worker executable. A version is not yet proven on a pending launch.
    if matches!(response, Response::Runtime { port: Some(_), .. })
        && ledger.spec(attempt).map_err(reject_fence)?.codex_version != expected
    {
        return Err(Rejection::CodexVersionMismatch);
    }
    Ok(response)
}

async fn inspect_stop(ledger: &Ledger, attempt: Attempt) -> Result<Response, Rejection> {
    let phase = ledger.state(attempt).map_err(reject_fence)?;
    if phase == Phase::Stopped {
        let cgroup = ledger.cgroup(attempt).map_err(reject_fence)?;
        systemd::verify_stopped_scope(&attempt.unit(), cgroup.as_deref())
            .await
            .map_err(|_| Rejection::OperationUnconfirmed)?;
        if ledger.state(attempt).map_err(reject_fence)? != Phase::Stopped {
            return Err(Rejection::OperationUnconfirmed);
        }
    }
    Ok(Response::Runtime { phase, port: None })
}

async fn validate_spec(spec: &LaunchSpec) -> Result<()> {
    ensure!(
        spec.auth_sha256.len() == 64
            && spec
                .auth_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "invalid executor capability digest"
    );
    shared::validate(&spec.paths).await
}

async fn codex_binary(expected: CodexVersion) -> Result<PathBuf> {
    let configured =
        env::var_os("COCO_CODEX_BINARY").map_or_else(|| PathBuf::from("codex"), PathBuf::from);
    let binary =
        resolve_executable(&configured).context("Codex executable unavailable on worker")?;
    let mut command = Command::new(&binary);
    command.arg("--version");
    let output = capture_command(command)
        .await
        .map_err(|_| anyhow::anyhow!("Codex version unavailable"))?;
    ensure!(
        parse_version(&output, "codex-cli ").as_deref() == Some(expected.release()),
        "worker Codex does not match the required version {}",
        expected.release()
    );
    Ok(binary)
}

async fn submit(
    root: &Path,
    attempt: Attempt,
    codex_version: CodexVersion,
    policy: Option<&WorkspaceResourcePolicySnapshot>,
) -> Result<()> {
    let binary = codex_binary(codex_version).await?;
    ensure!(
        Path::new("/sys/fs/cgroup/cgroup.controllers").is_file(),
        "cgroup v2 unavailable"
    );
    let encoded = serde_json::to_string(&attempt)?;
    let output = systemd::command("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--expand-environment=no",
            "--property=KillMode=control-group",
            "--property=SendSIGKILL=yes",
            "--property=TimeoutStopSec=3s",
            "--property=Restart=no",
        ])
        .args(policy.into_iter().flat_map(|snapshot| {
            configured_policy_properties(&snapshot.policy)
                .into_iter()
                .map(|property| format!("--property={property}"))
        }))
        .arg(format!("--unit={}", attempt.unit()))
        .arg(format!("--setenv={ATTEMPT}={encoded}"))
        .arg(format!(
            "--setenv={ROOT}={}",
            root.to_str().context("non-UTF-8 worker state path")?
        ))
        .arg(format!(
            "--setenv=COCO_CODEX_BINARY={}",
            binary.to_str().context("non-UTF-8 Codex path")?
        ))
        .arg("--")
        .arg(env::current_exe()?)
        .args(["--worker-mode", "launch"])
        .output_with_deadline()
        .await?;
    ensure!(
        output.status.success(),
        "worker supervisor did not confirm launch submission"
    );
    Ok(())
}

async fn launch(path: &Path) -> Result<()> {
    let attempt: Attempt =
        serde_json::from_str(&env::var(ATTEMPT).context("missing scoped launch ticket")?)?;
    let cgroup = systemd::process_group_path(std::process::id(), &attempt.unit())?;
    let home = path
        .parent()
        .context("missing worker directory")?
        .join("codex-home");
    let home_metadata = home.symlink_metadata()?;
    ensure!(
        home_metadata.is_dir() && private(&home_metadata, 0o700)?,
        "worker Codex home is unavailable"
    );
    let mut ledger = open(path, attempt.worker)?;
    let spec = ledger.spec(attempt)?;
    validate_spec(&spec).await?;
    shared::verify_receipts(&spec.paths, spec.witness, attempt.worker)?;
    if let Some(snapshot) = &spec.resource_policy {
        snapshot.policy.validate()?;
        verify_configured_policy(&cgroup, &snapshot.policy)
            .context("workspace resource limits were not read back from the Worker cgroup")?;
    }
    let binary = codex_binary(spec.codex_version).await?;
    ledger.admit_in_scope(attempt, &cgroup)?;
    let mut child = Command::new(binary)
        .env("CODEX_HOME", home)
        .args(exec_server_arguments(&spec.auth_sha256))
        .current_dir(&spec.paths.worktree)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .context("native executor missing stdout")?;
    let endpoint = timeout(Duration::from_secs(10), read_bounded_line(&mut stdout, 256))
        .await??
        .context("native executor did not report an endpoint")?;
    let endpoint = validate_endpoint(endpoint)
        .map_err(|_| anyhow::anyhow!("invalid native executor endpoint"))?;
    let address: SocketAddrV4 = endpoint
        .strip_prefix("ws://")
        .context("missing endpoint scheme")?
        .parse()?;
    ledger.publish(attempt, address.port())?;
    ensure!(
        child.wait().await?.success(),
        "native executor exited unsuccessfully"
    );
    Ok(())
}
