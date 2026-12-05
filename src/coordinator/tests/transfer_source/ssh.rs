//! Real OpenSSH/SFTP and two real CoCo journals. The existing worker fixture
//! supplies native evidence so this can run without any host cgroup service.

use super::keys::pin_handoff_keys;
use super::*;
use crate::protocol::{
    DaemonRequest, LocalTransferHandoffParams as Handoff, LocalTransferHandoffResult as Reply,
    LocalTransferTargetParams as Target, LocalTransferTargetResult as Receipt, MapTransferTarget,
};

use anyhow::{Context, Result, ensure};
use std::os::unix::fs::PermissionsExt as _;
use tokio::time::{Duration, timeout};

mod openssh;
mod peer;
use openssh::OpenSsh;
use peer::{Peer, ReleaseGate};

const NAME: &str = "moved";
const BLOB: &[u8] = &[73; 1024 * 1024];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated OpenSSH proof; requires dedicated move-fixture account in a private namespace"]
async fn open_ssh_handoff_retries_same_transfer_after_upload_and_release_loss() -> Result<()> {
    ensure!(
        std::env::var("COCO_RUN_MOVE_SSH_PROOF").as_deref() == Ok("1"),
        "explicit isolated SSH opt-in required"
    );
    timeout(Duration::from_secs(30), prove_handoff()).await?
}

async fn prove_handoff() -> Result<()> {
    let mut source = Source::with_worker(native_fixture()).await;
    let target = Fixture::new_persistent(native_fixture());
    source.destination.coordinator_id = target.store.transfer_authority()?;
    let target_data = tempfile::tempdir_in(target._temp.path())?;
    fs::set_permissions(target_data.path(), fs::Permissions::from_mode(0o700))?;
    let repo = target._temp.path().join("destination-repo");
    run_git(
        target._temp.path(),
        &[
            "clone",
            "--no-local",
            source.fixture.source.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    let target_coordinator = target
        .recovery_coordinator(Arc::clone(&target.worker), "target")
        .with_local_transfer_target(target_data.path())
        .with_local_transfer_handoff(target_data.path());
    target_coordinator
        .register_repository(RepositoryRegisterParams { path: repo.clone() })
        .await?;

    let source_id = source.fixture.store.transfer_authority()?;
    pin_handoff_keys(
        &source.data,
        source_id,
        target_data.path(),
        source.destination.coordinator_id,
    )
    .await?;
    let copy = seal(&source).await?;
    let input = source.path();
    let gate = Arc::new(ReleaseGate::default());
    let source_peer = Peer::start(
        source.fixture._temp.path(),
        source.coordinator.with_local_transfer_handoff(&source.data),
        Some(gate.clone()),
    )
    .await?;
    let target_peer = Peer::start(target._temp.path(), target_coordinator, None).await?;
    let ssh = OpenSsh::start(
        &target._temp.path().join("ssh"),
        [source_peer.address, target_peer.address],
    )
    .await?;
    let target_tunnel = target_peer.tunnel(&ssh, 0).await?;
    let target_client = &target_tunnel.client;
    check_identity(target_client, source.destination.coordinator_id)
        .await
        .with_context(|| ssh.diagnostics())?;
    upload_and_retry(&ssh, target_client, target_data.path(), &input, &copy).await?;
    let ready = stage_and_map(target_client, &copy, &repo).await?;

    let source_scope = RepositoryScope::repository(&source.fixture.source);
    let original = ScopedWorkspace {
        scope: source_scope,
        id: source.workspace.id.clone(),
    };
    let grant =
        release_with_lost_reply(&source_peer, &ssh, &gate, &original, copy.transfer, ready).await?;
    let activated = target_client
        .request(Handoff::Activate {
            grant: grant.clone(),
        })
        .await?;
    ensure!(
        activated
            == (Reply::Active {
                workspace_id: copy.workspace.clone()
            })
    );
    ensure!(activated == target_client.request(Handoff::Activate { grant }).await?);
    let target_workspace = ScopedWorkspace {
        scope: RepositoryScope::repository(&repo),
        id: copy.workspace,
    };
    check_single_authority(
        &source_peer,
        &ssh,
        &original,
        target_client,
        &target_workspace,
        &source.workspace,
    )
    .await?;
    ensure!(
        target
            .worker
            .transfer_adoptions
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    );
    Ok(())
}

fn native_fixture() -> FakeWorker {
    FakeWorker {
        transfer_fixture: true,
        ..FakeWorker::default()
    }
}

struct CopySeal {
    transfer: Uuid,
    workspace: String,
    sha256: String,
}

struct ScopedWorkspace {
    scope: RepositoryScope,
    id: String,
}

async fn seal(source: &Source) -> Result<CopySeal> {
    let cwd = source
        .workspace
        .worktree_path
        .as_ref()
        .context("source worktree")?;
    fs::write(cwd.join("copy.dat"), BLOB)?;
    fs::write(cwd.join("README.md"), b"staged\n")?;
    run_git(cwd, &["add", "README.md"]);
    fs::write(cwd.join("README.md"), b"unstaged\n")?;
    source.stop().await;
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    let Outcome::Sealed { sha256 } = source
        .coordinator
        .transfer_source(source.params(Action::Seal))
        .await?
    else {
        anyhow::bail!("source did not seal");
    };
    Ok(CopySeal {
        transfer: source.transfer,
        workspace: source.destination.workspace_id.to_string(),
        sha256,
    })
}

async fn check_identity(client: &crate::rpc::RpcClient, expected: Uuid) -> Result<()> {
    ensure!(
        client.request(Target::Identity).await?
            == (Receipt::Identity {
                coordinator_id: expected
            })
    );
    Ok(())
}

async fn upload_and_retry(
    ssh: &OpenSsh,
    client: &crate::rpc::RpcClient,
    data: &Path,
    input: &Path,
    copy: &CopySeal,
) -> Result<()> {
    let directory = data.join("workspace-transfers");
    let transfer = copy.transfer;
    let upload_path =
        |upload: Uuid| directory.join(format!("{}.upload-{}", transfer.simple(), upload.simple()));
    let expected = fs::metadata(input)?.len();
    let first = Uuid::new_v4();
    let partial = upload_path(first);
    let mut downloading = ssh.upload(input, &partial, true).await?;
    openssh::wait_for(&mut downloading, || async {
        fs::metadata(&partial).is_ok_and(|m| (1..expected).contains(&m.len()))
    })
    .await?;
    downloading.kill().await?;
    ensure!(
        fs::metadata(&partial)?.len() < expected,
        "fixture must lose part of the SFTP transfer"
    );
    let receive = |upload_id| Target::Receive {
        transfer_id: transfer,
        upload_id,
        sha256: copy.sha256.clone(),
    };
    ensure!(client.request(receive(first)).await.is_err());
    ensure!(
        client
            .request(Target::Inspect {
                transfer_id: transfer
            })
            .await
            .is_err()
    );
    let incoming = directory.join(format!("{}.incoming", transfer.simple()));
    ensure!(!incoming.exists());

    let retry = Uuid::new_v4();
    let mut uploading = ssh.upload(input, &upload_path(retry), false).await?;
    ensure!(
        timeout(Duration::from_secs(5), uploading.wait())
            .await??
            .success(),
        "retry SFTP upload failed"
    );
    let accepted = client.request(receive(retry)).await?;
    ensure!(
        accepted
            == (Receipt::Received {
                workspace_id: copy.workspace.clone(),
                sha256: copy.sha256.clone()
            })
    );
    ensure!(
        client.request(receive(Uuid::new_v4())).await? == accepted,
        "lost receive reply must be recoverable"
    );
    ensure!(
        client
            .request(Target::Receive {
                transfer_id: transfer,
                upload_id: retry,
                sha256: "0".repeat(64)
            })
            .await
            .is_err()
    );
    ensure!(
        fs::read(incoming)? == fs::read(input)?,
        "replay replaced the verified copy"
    );
    ensure!(
        client
            .request(Target::Inspect {
                transfer_id: transfer
            })
            .await
            .is_err(),
        "upload must not claim ownership"
    );
    Ok(())
}

async fn stage_and_map(
    client: &crate::rpc::RpcClient,
    copy: &CopySeal,
    repo: &Path,
) -> Result<crate::domain::workspace_transfer::SignedHandoff> {
    let stage = client
        .request(Target::Stage {
            transfer_id: copy.transfer,
            sha256: copy.sha256.clone(),
        })
        .await?;
    ensure!(
        matches!(stage, Receipt::Verified {workspace_id, ..} if workspace_id == copy.workspace)
    );
    let anchor = git_output(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let Reply::Ready { receipt } = client
        .request(Handoff::Map {
            request: MapTransferTarget {
                transfer_id: copy.transfer,
                sha256: copy.sha256.clone(),
                repository: repo.into(),
                workspace: NAME.into(),
                anchor,
                profile: "default".into(),
                worker: "local".into(),
            },
        })
        .await?
    else {
        anyhow::bail!("target was not ready")
    };
    let error = client
        .request(WorkspaceAttachParams {
            scope: RepositoryScope::repository(repo),
            workspace: copy.workspace.clone(),
            client: None,
        })
        .await
        .unwrap_err();
    ensure!(error.to_string().contains("WORKSPACE_TRANSFER_HELD"));
    Ok(receipt)
}

async fn release_with_lost_reply(
    source: &Peer,
    ssh: &OpenSsh,
    gate: &ReleaseGate,
    original: &ScopedWorkspace,
    transfer: Uuid,
    ready: crate::domain::workspace_transfer::SignedHandoff,
) -> Result<crate::domain::workspace_transfer::SignedHandoff> {
    let tunnel = source.tunnel(ssh, 0).await?;
    let client = tunnel.client.clone();
    let release = client.request(Handoff::Release {
        scope: original.scope.clone(),
        ready,
    });
    tokio::pin!(release);
    tokio::select! {
        () = gate.committed.notified() => (),
        res = &mut release => anyhow::bail!("release returned before dropping the tunnel: {res:?}"),
    }
    tunnel.cut().await?;
    ensure!(
        timeout(Duration::from_secs(5), release).await?.is_err(),
        "release reply was not lost"
    );
    gate.deliver.notify_one();
    let retry = source.tunnel(ssh, 1).await?;
    let request = || Handoff::RecoverRelease {
        scope: original.scope.clone(),
        workspace: original.id.clone(),
        transfer_id: transfer,
    };
    let recovered = retry.client.request(request()).await?;
    ensure!(retry.client.request(request()).await? == recovered);
    let Reply::Released { grant } = recovered else {
        anyhow::bail!("source did not recover the committed release");
    };
    ensure!(
        grant.proof.identity.id == transfer && grant.proof.identity.source.workspace == original.id
    );
    Ok(grant)
}

async fn check_single_authority(
    source: &Peer,
    ssh: &OpenSsh,
    original: &ScopedWorkspace,
    target: &crate::rpc::RpcClient,
    moved: &ScopedWorkspace,
    workspace: &Workspace,
) -> Result<()> {
    let source = source.tunnel(ssh, 2).await?;
    let attach = |scope: &ScopedWorkspace| WorkspaceAttachParams {
        scope: scope.scope.clone(),
        workspace: scope.id.clone(),
        client: None,
    };
    let denied = source.client.request(attach(original)).await.unwrap_err();
    ensure!(denied.to_string().contains("WORKSPACE_TRANSFER_HELD"));
    let result = target.request(attach(moved)).await?;
    ensure!(result.workspace.codex_thread_id == workspace.codex_thread_id);
    let cwd = result
        .workspace
        .worktree_path
        .context("missing mapped worktree")?;
    ensure!(Some(&cwd) != workspace.worktree_path.as_ref());
    ensure!(fs::read(cwd.join("copy.dat"))? == BLOB);
    ensure!(fs::read(cwd.join("README.md"))? == b"unstaged\n");
    ensure!(git_output(&cwd, &["show", ":README.md"]).trim() == "staged");
    Ok(())
}
