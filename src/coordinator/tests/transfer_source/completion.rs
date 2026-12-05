use anyhow::{Context, Result, ensure};

use super::keys::pin_handoff_keys;
use super::*;
use crate::domain::transfer_stop::SourceStop;
use crate::domain::workspace_transfer::{HandoffProof, SignedHandoff};
use crate::protocol::{
    LocalTransferHandoffParams as Handoff, LocalTransferHandoffResult, WorkspacePathGetParams,
    WorkspacePathListParams,
};
use crate::store::SourceCleanupBinding;
use crate::transfer_keys::{Purpose, TransferKeys};

#[tokio::test]
async fn only_an_exact_activation_receipt_enables_source_cleanup_across_restart() -> Result<()> {
    let source = Source::new().await;
    source.stop().await;
    let store = &source.fixture.store;
    let source_id = store.transfer_authority()?;
    let target_data = tempfile::tempdir()?;
    pin_handoff_keys(
        &source.data,
        source_id,
        target_data.path(),
        source.destination.coordinator_id,
    )
    .await?;
    let keys = TransferKeys::new(target_data.path());
    let SourceStop::Confirmed(intent) = store.source_stop(source.transfer, &source.workspace.id)?
    else {
        anyhow::bail!("fixture source is not stopped");
    };
    let digest = [17; 32];
    store.seal_local_transfer_source(&intent, digest)?;
    let (_, _, identity) = store.inspect_transfer_source(source.transfer, &source.workspace.id)?;
    let proof = HandoffProof {
        identity,
        digest,
        verification_id: Uuid::new_v4(),
        mapping_id: Uuid::new_v4(),
    };
    let receipt = keys.sign(proof.clone(), Purpose::Active).await?;
    let source_scope = RepositoryScope::repository(&source.fixture.source);
    let confirm = |scope, receipt: &SignedHandoff| Handoff::ConfirmActivation {
        scope,
        receipt: receipt.clone(),
    };
    let coordinator = reopen_source(&source)?;
    ensure!(
        coordinator
            .transfer_handoff(confirm(source_scope.clone(), &receipt))
            .await
            .is_err()
    );
    ensure!(
        store
            .acknowledged_source_stop(source.transfer, &source.workspace.id)
            .is_err()
    );
    store.record_source_release(&proof, intent.stop_id)?;
    let readiness = keys.sign(proof.clone(), Purpose::Ready).await?;
    let mut different = proof.clone();
    different.mapping_id = Uuid::new_v4();
    let wrong_mapping = keys.sign(different, Purpose::Active).await?;
    for (scope, evidence) in [
        (source_scope.clone(), &readiness),
        (source_scope.clone(), &wrong_mapping),
        (RepositoryScope::AllRepositories, &receipt),
        (
            RepositoryScope::repository(&source.fixture.worktrees),
            &receipt,
        ),
    ] {
        ensure!(
            coordinator
                .transfer_handoff(confirm(scope, evidence))
                .await
                .is_err()
        );
    }
    assert_view(&coordinator, &source, WorkspacePhase::MovePending).await?;
    ensure!(
        coordinator
            .transfer_handoff(confirm(source_scope.clone(), &receipt))
            .await?
            == LocalTransferHandoffResult::ActivationConfirmed
    );
    drop(coordinator);

    let coordinator = reopen_source(&source)?;
    assert_view(&coordinator, &source, WorkspacePhase::MoveCleanupPending).await?;
    ensure!(
        coordinator
            .transfer_handoff(confirm(source_scope, &receipt))
            .await?
            == LocalTransferHandoffResult::ActivationConfirmed
    );
    ensure!(source.workspace.worktree_path.as_ref().unwrap().is_dir());
    ensure!(
        store
            .require_workspace_authority(&source.workspace.id)
            .is_err()
    );
    ensure!(store.acknowledged_source_stop(source.transfer, &source.workspace.id)? == intent);
    check_cleanup_record(&source, &proof)?;
    Ok(())
}

fn reopen_source(source: &Source) -> Result<Coordinator> {
    Ok(Coordinator::new(
        Arc::new(Store::open(
            source.fixture._temp.path().join("coordinator.db"),
        )?),
        Git::default(),
        source.fixture.worker.clone(),
        source.fixture.worktrees.clone(),
        source.fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        Uuid::new_v4().to_string(),
    )
    .with_local_transfer_handoff(&source.data))
}

fn check_cleanup_record(source: &Source, proof: &HandoffProof) -> Result<()> {
    let store = &source.fixture.store;
    let workspace = &source.workspace;
    let binding = SourceCleanupBinding {
        codex_home: Some(source.fixture.codex_home.clone()),
        worktree: FileIdentity {
            device: 1,
            inode: 2,
        },
        rollout: Some(FileIdentity {
            device: 1,
            inode: 3,
        }),
    };
    assert!(store.finish_source_cleanup(proof, workspace).is_err());
    store.begin_source_cleanup(proof, workspace, &binding)?;
    let reopened = Store::open(source.fixture._temp.path().join("coordinator.db"))?;
    let lookup = |store: &Store| {
        store.source_cleanup(source.transfer, &workspace.repository_id, &workspace.name)
    };
    let intent = lookup(&reopened)?.context("missing source cleanup intent")?;
    assert_eq!(intent.binding.as_ref(), Some(&binding));
    assert!(!intent.removed);
    assert!(
        reopened
            .begin_source_cleanup(
                proof,
                workspace,
                &SourceCleanupBinding {
                    rollout: Some(FileIdentity {
                        device: 1,
                        inode: 4
                    }),
                    ..binding
                }
            )
            .is_err()
    );
    // The application performs filesystem/native disposal before this
    // transaction. This Store fixture checks only DB retention and scope.
    reopened.finish_source_cleanup(proof, workspace)?;
    assert!(reopened.workspace_by_id(&workspace.id)?.is_none());
    assert!(
        lookup(&reopened)?
            .context("missing cleanup receipt")?
            .removed
    );
    assert!(!reopened.has_workspace_transfer_holds()?);
    assert!(
        reopened
            .source_cleanup(source.transfer, "another-repository", &workspace.name)
            .is_err()
    );
    assert!(
        reopened
            .source_cleanup(source.transfer, &workspace.repository_id, "another-name")
            .is_err()
    );
    Ok(())
}

async fn assert_view(
    coordinator: &Coordinator,
    source: &Source,
    phase: WorkspacePhase,
) -> Result<()> {
    let scope = RepositoryScope::repository(&source.fixture.source);
    let list = |phases| WorkspaceListParams {
        scope: scope.clone(),
        phases,
        include_resources: true,
        include_activity: true,
        include_clients: true,
    };
    let normal = coordinator.list_workspaces(list(None)).await?;
    assert_eq!(normal.len(), 1);
    assert_eq!(normal[0].workspace.phase, phase);
    assert!(normal[0].workspace.thread_runtime.is_none());
    let filtered = coordinator
        .list_workspaces(list(Some(vec![phase.as_str().into()])))
        .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].workspace.phase, phase);
    let status = coordinator
        .get_workspace(WorkspaceGetParams {
            scope: scope.clone(),
            workspace: source.workspace.name.clone(),
            include_resources: true,
            include_clients: true,
        })
        .await?;
    assert_eq!(status.move_transfer_id, Some(source.transfer));
    assert_eq!(status.workspace.phase, phase);
    assert!(status.workspace.thread_runtime.is_none());
    let paths = coordinator
        .list_workspace_paths(WorkspacePathListParams {
            scope: scope.clone(),
            include_recency: true,
        })
        .await?;
    assert!(paths.is_empty());
    assert_eq!(
        coordinator
            .workspace_path(WorkspacePathGetParams {
                scope,
                workspace: source.workspace.name.clone(),
            })
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_HELD"
    );
    Ok(())
}
