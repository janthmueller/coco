//! Exercise the production stop primitive without retiring a workspace.
//! The source and peer are disposable cgroups using a real App Server; no
//! turn is started. Never expose this proof as a runtime command.

use std::fs;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::*;
use crate::codex::CodexClientOptions;
use crate::coordinator::WorkerRuntime;
use crate::daemon::worker::CodexWorker;
use crate::domain::runtime::WorkspaceResourceScope;

mod recovery;
mod writer;
use writer::Writer;

const SOURCE: &str = "move-stop-source";
const PEER: &str = "move-stop-peer";
const SEED: &str = "workspace file retained by runtime stop\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit opt-in, native Codex 0.171.0 and real Linux user systemd; model-free"]
async fn one_contained_workspace_stops_without_stopping_the_shared_app_server() -> Result<()> {
    if std::env::var("COCO_RUN_MOVE_STOP_PROOF").as_deref() != Ok("1") {
        return Ok(());
    }
    let directory = tempfile::Builder::new()
        .prefix("coco-stop-")
        .tempdir_in("/tmp")?;
    let root = directory.path().canonicalize()?;
    let binary = PathBuf::from(
        std::env::var_os("COCO_REAL_CODEX_BINARY").context("select the pinned Codex binary")?,
    )
    .canonicalize()?;
    verify_version(&binary).await?;
    prepare_worktrees(&root)?;
    let home = root.join("codex-home");
    fs::create_dir(&home)?;
    fs::write(
        home.join("config.toml"),
        "model_provider = 'no-inference'\nmodel = 'gpt-6.2-sol'\ncheck_for_update_on_startup = false\nthread_unload_delay_secs = 1\n\
         [features]\nremote_plugin = false\n\
         [model_providers.no-inference]\nname = 'No inference in stop proof'\n\
         base_url = 'http://127.0.0.1:9/v1'\nwire_api = 'responses'\nrequires_openai_auth = false\n",
    )?;
    let containment = initialize_containment(&root, &HashSet::new()).await?;
    ensure!(
        containment.resource_scope() == WorkspaceResourceScope::CgroupV2,
        "this test requires cgroup v2, not the process-tree fallback"
    );
    let (client, _events) = CodexClient::spawn(CodexClientOptions {
        codex_binary: binary.clone(),
        codex_home: Some(home.clone()),
        worker_placement_pilot: true,
        ..Default::default()
    })
    .await?;
    let executors = WorkspaceExecutors::new(
        client.clone(),
        binary,
        Some(home.clone()),
        containment.clone(),
        HashMap::new(),
    );
    let result = timeout(
        Duration::from_secs(75),
        exercise(&root, &home, &client, &executors),
    )
    .await;
    executors.close().await;
    // A failed stop can remove a runtime handle. Clean up only the two
    // exact fixture units even when the registry no longer has that handle.
    let source_cleanup = containment.prepare(SOURCE).cleanup().await;
    let peer_cleanup = containment.prepare(PEER).cleanup().await;
    let closed = client.close().await;
    result.context("native one-workspace stop proof timed out")??;
    source_cleanup?;
    peer_cleanup?;
    closed?;
    Ok(())
}

async fn exercise(
    root: &Path,
    home: &Path,
    client: &CodexClient,
    executors: &WorkspaceExecutors,
) -> Result<()> {
    let source_path = root.join(SOURCE);
    let peer_path = root.join(PEER);
    let source_env = executors.ensure(SOURCE, &source_path).await?;
    executors.ensure(PEER, &peer_path).await?;
    let thread = saved_thread(client, &source_env, home).await?;
    let source = Writer::arm(executors, root, SOURCE, &source_path).await?;
    let peer = Writer::arm(executors, root, PEER, &peer_path).await?;
    ensure!(
        source.cgroup != peer.cgroup,
        "fixture reused one execution scope"
    );
    source.verify_waiting()?;
    peer.verify_waiting()?;
    let status_before = status(&source_path)?;

    executors.stop(SOURCE).await?;
    source.verify_stopped()?;
    peer.verify_waiting()?;
    source.release()?;
    peer.release()?;
    peer.wait_for_write().await?;
    source.verify_stopped()?;
    ensure!(!source.wrote(), "the old source writer resumed after stop");
    let stopped = executors.resources(SOURCE).await?;
    ensure!(stopped.state == WorkspaceRuntimeState::Inactive && stopped.process_id.is_none());
    let resources = executors.resources(PEER).await?;
    ensure!(
        resources.state == WorkspaceRuntimeState::Running
            && resources.process_id == Some(peer.supervisor)
            && resources.cgroup_unit.as_deref() == Some(peer.unit.as_str()),
        "non-target executor was replaced or stopped"
    );
    ensure!(fs::read_to_string(source_path.join("seed.txt"))? == SEED);
    ensure!(
        status(&source_path)? == status_before,
        "the source Git worktree changed"
    );
    thread.verify(client, &source_path).await?;
    thread
        .verify_transfer_history(client, home, &source_path)
        .await?;
    eprintln!(
        "Source cgroup empty, original peer wrote after stop, Git worktree and native thread retained"
    );
    Ok(())
}

struct SavedThread {
    id: String,
    rollout: PathBuf,
    bytes: Vec<u8>,
}

async fn saved_thread(
    client: &CodexClient,
    environment: &WorkerExecutionEnvironment,
    home: &Path,
) -> Result<SavedThread> {
    let result = client.request("thread/start", json!({
        "cwd": environment.cwd,
        "runtimeWorkspaceRoots": environment.runtime_workspace_roots,
        "environments": [{"environmentId": environment.environment_id,
            "cwd": environment.cwd, "runtimeWorkspaceRoots": environment.runtime_workspace_roots}],
        "approvalPolicy": "never",
    })).await?;
    let id = result["thread"]["id"]
        .as_str()
        .context("missing native thread id")?
        .to_owned();
    client
        .request(
            "thread/name/set",
            json!({"threadId":id,"name":"Workspace stop fixture"}),
        )
        .await?;
    let before = read(client, &id).await?;
    let rollout = PathBuf::from(before["path"].as_str().context("missing durable rollout")?)
        .canonicalize()?;
    ensure!(
        rollout.starts_with(home.join("sessions")),
        "rollout outside the disposable Codex home"
    );
    let bytes = fs::read(&rollout)?;
    ensure!(
        !bytes.is_empty(),
        "the empty conversation was not persisted"
    );
    Ok(SavedThread { id, rollout, bytes })
}

impl SavedThread {
    async fn verify_transfer_history(
        &self,
        client: &CodexClient,
        home: &Path,
        cwd: &Path,
    ) -> Result<()> {
        let worker = CodexWorker::new(client.clone(), None);
        let saved = worker
            .transfer_history(&self.id, cwd, home, false)
            .await?
            .context("source preflight did not expose the exact native rollout")?;
        ensure!(saved.bytes == self.bytes);
        ensure!(
            worker
                .transfer_history(&self.id, cwd, home, true)
                .await?
                .is_none()
        );
        worker.unsubscribe_thread(&self.id).await?;
        let copied = timeout(Duration::from_secs(12), async {
            loop {
                if let Some(history) = worker.transfer_history(&self.id, cwd, home, true).await? {
                    return Ok::<_, anyhow::Error>(history);
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        })
        .await
        .context("native thread did not unload after unsubscribe")??;
        ensure!(copied.bytes == fs::read(&self.rollout)?);
        ensure!(copied.name.as_deref() == Some("Workspace stop fixture"));
        Ok(())
    }

    async fn verify(&self, client: &CodexClient, cwd: &Path) -> Result<()> {
        let after = read(client, &self.id).await?;
        ensure!(after["id"] == self.id && after["cwd"] == json!(cwd));
        ensure!(after["name"] == "Workspace stop fixture" && after["turns"] == json!([]));
        ensure!(
            fs::read(&self.rollout)? == self.bytes,
            "stop modified the native rollout"
        );
        Ok(())
    }
}

async fn read(client: &CodexClient, thread: &str) -> Result<Value> {
    let result = client
        .request(
            "thread/read",
            json!({"threadId":thread,"includeTurns":true}),
        )
        .await?;
    Ok(result["thread"].clone())
}

async fn verify_version(binary: &Path) -> Result<()> {
    let output = timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(binary)
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success() && String::from_utf8(output.stdout)?.trim() == "codex-cli 0.171.0",
        "fixture requires exact Codex 0.171.0"
    );
    Ok(())
}

fn prepare_worktrees(root: &Path) -> Result<()> {
    let repo = root.join("repo");
    fs::create_dir(&repo)?;
    git(&repo, &["init", "--initial-branch=main"])?;
    fs::write(repo.join("seed.txt"), SEED)?;
    git(&repo, &["add", "seed.txt"])?;
    git(
        &repo,
        &[
            "-c",
            "user.name=Stop Fixture",
            "-c",
            "user.email=stop@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture seed",
        ],
    )?;
    for name in [SOURCE, PEER] {
        let worktree = root.join(name);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                worktree.to_str().context("non-UTF-8 fixture path")?,
            ],
        )?;
    }
    Ok(())
}

fn status(path: &Path) -> Result<Vec<u8>> {
    git(path, &["status", "--porcelain=v1", "-z"])
}

fn git(path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(path)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "fixture Git command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}
