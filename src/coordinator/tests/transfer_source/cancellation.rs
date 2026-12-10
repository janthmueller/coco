use std::os::unix::fs::DirBuilderExt as _;

use anyhow::{Context, Result, ensure};

use super::keys::pin_handoff_keys;
use super::*;
use crate::domain::workspace_transfer::{
    CancellationProof, MoveCodexVersion, SignedCancellation, SignedHandoff, SignedPeerHello,
    TargetTransferPhase,
};
use crate::protocol::{
    LocalTransferHandoffParams as Handoff, LocalTransferHandoffResult as Reply,
    LocalTransferPeerAction as PeerAction, LocalTransferPeerParams,
    LocalTransferTargetParams as Target, LocalTransferTargetResult as Receipt, MapTransferTarget,
    TransferPeerResult,
};

const NAME: &str = "moved";

#[tokio::test]
async fn cancelled_target_releases_name_and_thread_but_preserves_data_across_restart() -> Result<()>
{
    let mut source = Source::with_worker(native_fixture()).await;
    source.coordinator = source.coordinator.with_local_transfer_handoff(&source.data);
    let site = Site::prepare(&mut source).await?;
    let target = site.coordinator()?;
    target
        .register_repository(RepositoryRegisterParams {
            path: site.repo.clone(),
        })
        .await?;
    let ready = site.map(&source, &target).await?;
    let old_transfer = source.transfer;
    let old_id = source.destination.workspace_id.to_string();
    let old_path = worktree_for(&target, &old_id)?;
    fs::write(old_path.join("README.md"), b"retained target edit\n")?;
    let receipt = cancel_source(&source, &target, &ready).await?;
    cancel_across_native_versions(&source, &site, &target, &receipt).await?;
    let cancel = || Handoff::CancelTarget {
        receipt: receipt.clone(),
    };
    let expected = Reply::TargetCancelled {
        workspace_id: old_id.clone(),
        retained_worktree_path: Some(old_path.clone()),
    };
    ensure!(target.transfer_handoff(cancel()).await? == expected);
    ensure!(target.store.workspace_by_id(&old_id)?.is_none());
    drop(target);

    let target = site.coordinator()?;
    ensure!(target.transfer_handoff(cancel()).await? == expected);
    let status = target
        .transfer_target(Target::Inspect {
            transfer_id: old_transfer,
        })
        .await?;
    ensure!(
        matches!(status, Receipt::Inspected { phase: TargetTransferPhase::Cancelled, workspace_id, .. } if workspace_id == old_id)
    );
    let digest = hex::encode(receipt.proof.digest);
    ensure!(
        target
            .transfer_target(Target::Stage {
                transfer_id: old_transfer,
                sha256: digest.clone()
            })
            .await
            .unwrap_err()
            .code()
            == "WORKSPACE_TRANSFER_CONFLICT"
    );
    ensure!(
        target
            .transfer_target(Target::Receive {
                transfer_id: old_transfer,
                upload_id: Uuid::new_v4(),
                sha256: digest
            })
            .await
            .unwrap_err()
            .code()
            == "WORKSPACE_TRANSFER_CONFLICT"
    );

    source.transfer = Uuid::new_v4();
    source.destination.workspace_id = Uuid::new_v4();
    source.set_observation(ScopeObservation::Running);
    let next = site.map(&source, &target).await?;
    let new_id = next.proof.identity.target.workspace.clone();
    ensure!(worktree_for(&target, &new_id)? != old_path);
    ensure!(
        target
            .store
            .workspace_by_id(&new_id)?
            .context("new mapping")?
            .codex_thread_id
            .as_deref()
            == Some(source.thread())
    );
    ensure!(target.transfer_handoff(cancel()).await? == expected);
    ensure!(
        target
            .store
            .mapped_transfer(source.transfer)?
            .context("fresh mapping was removed")?
            .prepared
    );
    ensure!(fs::read(old_path.join("README.md"))? == b"retained target edit\n");
    ensure!(
        site.data
            .join("workspace-transfers")
            .join(format!("{}.incoming", old_transfer.simple()))
            .is_file()
    );
    Ok(())
}

async fn cancel_across_native_versions(
    source: &Source,
    site: &Site,
    target: &Coordinator,
    receipt: &SignedCancellation,
) -> Result<()> {
    let version = &site.fixture.worker.transfer_version;
    *version.lock().unwrap() = MoveCodexVersion::V175;
    let identity = &receipt.proof.identity;
    let request = |cancellation_only| LocalTransferPeerParams {
        source_id: identity.source.coordinator,
        repository: site.repo.clone(),
        expected_repository: identity.target_repository.clone(),
        action: PeerAction::Hello {
            nonce: Uuid::new_v4(),
            expected_target: Some(identity.target.coordinator),
            check_only: false,
            cancellation_only,
        },
    };
    let TransferPeerResult::Hello { hello } = target.transfer_peer(request(false)).await? else {
        anyhow::bail!("missing normal Move challenge");
    };
    assert_eq!(hello.proof.codex_version, MoveCodexVersion::V175);
    let error = source
        .coordinator
        .transfer_handoff(Handoff::VerifyPeer { hello })
        .await
        .unwrap_err();
    let message = error.to_string();
    ensure!(
        message.contains("source: 0.171.0, destination: 0.175.0"),
        "{error}"
    );
    ensure!(!message.contains("use Codex"), "{error}");

    let TransferPeerResult::Hello { hello } = target.transfer_peer(request(true)).await? else {
        anyhow::bail!("missing cancellation challenge");
    };
    ensure!(hello.proof.cancellation_only);
    let mut altered = SignedPeerHello {
        proof: hello.proof.clone(),
        signature: hello.signature.clone(),
    };
    altered.proof.cancellation_only = false;
    ensure!(
        source
            .coordinator
            .transfer_handoff(Handoff::VerifyPeer { hello: altered })
            .await
            .is_err()
    );
    ensure!(
        source
            .coordinator
            .transfer_handoff(Handoff::VerifyPeer { hello })
            .await?
            == Reply::PeerVerified
    );
    cancel_with_scoped_peer(site, target, receipt).await?;
    *version.lock().unwrap() = MoveCodexVersion::V171;
    Ok(())
}

async fn cancel_with_scoped_peer(
    site: &Site,
    target: &Coordinator,
    receipt: &SignedCancellation,
) -> Result<()> {
    let another_repo = site.fixture.source.clone();
    target
        .register_repository(RepositoryRegisterParams {
            path: another_repo.clone(),
        })
        .await?;
    let peer_cancel = |repository| LocalTransferPeerParams {
        source_id: receipt.proof.identity.source.coordinator,
        repository,
        expected_repository: None,
        action: PeerAction::Cancel {
            receipt: receipt.clone(),
        },
    };
    ensure!(
        target
            .transfer_peer(peer_cancel(another_repo))
            .await
            .unwrap_err()
            .code()
            == "WORKSPACE_TRANSFER_CONFLICT"
    );
    ensure!(
        target
            .store
            .workspace_by_id(&receipt.proof.identity.target.workspace)?
            .is_some()
    );
    ensure!(matches!(
        target.transfer_peer(peer_cancel(site.repo.clone())).await?,
        TransferPeerResult::Cancelled
    ));
    Ok(())
}

async fn cancel_source(
    source: &Source,
    target: &Coordinator,
    ready: &SignedHandoff,
) -> Result<SignedCancellation> {
    let recover = || Handoff::RecoverCancellation {
        scope: RepositoryScope::repository(&source.fixture.source),
        workspace: source.workspace.id.clone(),
        transfer_id: source.transfer,
    };
    ensure!(
        source
            .coordinator
            .transfer_handoff(recover())
            .await
            .is_err()
    );
    let not_a_cancellation = SignedCancellation {
        proof: CancellationProof {
            identity: ready.proof.identity.clone(),
            digest: ready.proof.digest,
        },
        signature: ready.signature.clone(),
    };
    ensure!(
        target
            .transfer_handoff(Handoff::CancelTarget {
                receipt: not_a_cancellation
            })
            .await
            .is_err()
    );
    ensure!(
        source
            .coordinator
            .transfer_source(source.params(Action::Cancel))
            .await?
            == Outcome::Cancelled
    );
    ensure!(
        source
            .coordinator
            .transfer_handoff(Handoff::Release {
                scope: RepositoryScope::repository(&source.fixture.source),
                ready: ready.clone(),
            })
            .await
            .is_err()
    );
    let result = source.coordinator.transfer_handoff(recover()).await?;
    ensure!(source.coordinator.transfer_handoff(recover()).await? == result);
    let Reply::Cancelled { receipt } = result else {
        anyhow::bail!("source did not attest cancellation");
    };

    // A correctly signed but nonmatching receipt must not release this hold.
    let mut other = receipt.proof.clone();
    other.digest = [0x77; 32];
    let other = crate::transfer_keys::TransferKeys::new(&source.data)
        .sign_cancellation(other)
        .await?;
    ensure!(
        target
            .transfer_handoff(Handoff::CancelTarget { receipt: other })
            .await
            .unwrap_err()
            .code()
            == "WORKSPACE_TRANSFER_CONFLICT"
    );
    Ok(receipt)
}

struct Site {
    fixture: Fixture,
    repo: PathBuf,
    data: PathBuf,
}

impl Site {
    async fn prepare(source: &mut Source) -> Result<Self> {
        let fixture = Fixture::new_persistent(native_fixture());
        let root = fixture._temp.path();
        let repo = root.join("target-repo");
        run_git(
            root,
            &[
                "clone",
                "--no-local",
                source.fixture.source.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        let data = root.join("target-data");
        fs::DirBuilder::new().mode(0o700).create(&data)?;
        let target_id = fixture.store.transfer_authority()?;
        source.destination.coordinator_id = target_id;
        pin_handoff_keys(
            &source.data,
            source.fixture.store.transfer_authority()?,
            &data,
            target_id,
        )
        .await?;
        Ok(Self {
            fixture,
            repo,
            data,
        })
    }

    fn coordinator(&self) -> Result<Coordinator> {
        let fixture = &self.fixture;
        let store = Arc::new(Store::open(fixture._temp.path().join("coordinator.db"))?);
        Ok(Coordinator::new(
            store,
            Git::default(),
            fixture.worker.clone(),
            fixture.worktrees.clone(),
            fixture.codex_home.clone(),
            Arc::new(HookRegistry::empty()),
            "cancel-target".into(),
        )
        .with_local_transfer_target(&self.data)
        .with_local_transfer_handoff(&self.data))
    }

    async fn map(&self, source: &Source, target: &Coordinator) -> Result<SignedHandoff> {
        target.transfer_target(Target::Identity).await?;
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
            anyhow::bail!("source was not sealed");
        };
        let transfer_id = source.transfer;
        fs::copy(
            source.path(),
            self.data
                .join("workspace-transfers")
                .join(format!("{}.incoming", transfer_id.simple())),
        )?;
        let staged = target
            .transfer_target(Target::Stage {
                transfer_id,
                sha256: sha256.clone(),
            })
            .await?;
        ensure!(matches!(staged, Receipt::Verified { .. }));
        let result = target
            .transfer_handoff(Handoff::Map {
                request: MapTransferTarget {
                    transfer_id,
                    sha256,
                    repository: self.repo.clone(),
                    workspace: NAME.into(),
                    anchor: git_output(&self.repo, &["rev-parse", "HEAD"]).trim().into(),
                    profile: "default".into(),
                    worker: "local".into(),
                },
            })
            .await?;
        let Reply::Ready { receipt } = result else {
            anyhow::bail!("target was not prepared");
        };
        Ok(receipt)
    }
}

fn worktree_for(target: &Coordinator, workspace: &str) -> Result<PathBuf> {
    target
        .store
        .workspace_by_id(workspace)?
        .context("provisional workspace missing")?
        .worktree_path
        .context("provisional worktree missing")
}

fn native_fixture() -> FakeWorker {
    FakeWorker {
        transfer_fixture: true,
        ..FakeWorker::default()
    }
}
