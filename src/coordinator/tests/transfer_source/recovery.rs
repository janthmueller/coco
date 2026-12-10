use super::*;
use crate::domain::transfer_stop::{SourceStop, TransferStopIntent};
use crate::domain::workspace_transfer::{
    Participant, SourceTransferPhase as Phase, TransferIdentity,
};
use crate::protocol::{RuntimeStopParams, RuntimeStopState, RuntimeStopTarget};

fn reopened(source: &Source) -> Coordinator {
    Coordinator::new(
        Arc::new(Store::open(source.fixture._temp.path().join("coordinator.db")).unwrap()),
        Git::default(),
        source.fixture.worker.clone(),
        source.fixture.worktrees.clone(),
        source.fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        "source-restarted".into(),
    )
    .with_local_transfer_capture(&source.data)
}

fn runtime_stop(source: &Source, expected: Option<RuntimeStopTarget>) -> RuntimeStopParams {
    RuntimeStopParams {
        scope: RepositoryScope::repository(&source.fixture.source),
        workspace: source.workspace.id.clone(),
        expected,
    }
}

fn record_home_stop(source: &Source, transfer: Uuid) -> TransferStopIntent {
    let scope = source
        .fixture
        .worker
        .transfer_stop
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .scope
        .clone();
    source
        .fixture
        .store
        .begin_local_transfer_stop(transfer, &source.workspace.id, scope)
        .unwrap()
}

fn dispatches(source: &Source) -> usize {
    source
        .fixture
        .worker
        .transfer_stop
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .dispatches
}

#[tokio::test]
async fn explicit_home_stop_recovers_after_restart_and_leaves_the_move_pending() {
    let source = Source::new().await;
    let command = |target| runtime_stop(&source, target);
    assert!(
        source
            .coordinator
            .stop_lost_runtime(command(None))
            .await
            .is_err()
    );
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Reserved
    );
    assert!(
        source
            .coordinator
            .stop_lost_runtime(command(None))
            .await
            .is_err()
    );
    let intent = record_home_stop(&source, source.transfer);
    let restarted = reopened(&source);
    restarted.recover_transfer_stops().await;
    let calls = source.fixture.worker.calls();
    let preview = restarted.stop_lost_runtime(command(None)).await.unwrap();
    assert_eq!(preview.state, RuntimeStopState::Preview);
    assert_eq!(
        preview.target,
        RuntimeStopTarget::HomeMove {
            workspace_id: source.workspace.id.clone(),
            transfer_id: source.transfer,
            stop_id: intent.stop_id,
        }
    );
    assert_eq!(source.fixture.worker.calls(), calls);
    assert_eq!(dispatches(&source), 0);
    for _ in 0..2 {
        assert_eq!(
            restarted
                .stop_lost_runtime(command(Some(preview.target.clone())))
                .await
                .unwrap()
                .state,
            RuntimeStopState::Stopped
        );
    }
    assert_eq!(dispatches(&source), 1);
    let id = &source.workspace.id;
    assert!(
        matches!(restarted.store.source_stop(source.transfer, id).unwrap(),
        SourceStop::Confirmed(saved) if saved == intent)
    );
    assert!(matches!(
        restarted.store.require_workspace_authority(id),
        Err(StoreError::WorkspaceTransferHeld)
    ));
    let workspace = restarted.store.workspace_by_id(id).unwrap().unwrap();
    assert_eq!(workspace.codex_thread_id, source.workspace.codex_thread_id);
    assert_eq!(workspace.worktree_path, source.workspace.worktree_path);
    assert!(workspace.worktree_path.unwrap().is_dir());
    assert_eq!(
        restarted
            .transfer_source(source.params(Action::Cancel))
            .await
            .unwrap(),
        Outcome::Cancelled
    );
    restarted.store.require_workspace_authority(id).unwrap();
}

#[tokio::test]
async fn home_move_stop_rejects_stale_confirmations_and_unverified_scopes() {
    let source = Source::new().await;
    source
        .coordinator
        .transfer_source(source.reserve())
        .await
        .unwrap();
    let intent = record_home_stop(&source, source.transfer);
    let restarted = reopened(&source);
    let preview = restarted
        .stop_lost_runtime(runtime_stop(&source, None))
        .await
        .unwrap();
    let command = || runtime_stop(&source, Some(preview.target.clone()));
    let foreign = Fixture::new(FakeWorker::default());
    restarted
        .register_repository(RepositoryRegisterParams {
            path: foreign.source.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        restarted
            .stop_lost_runtime(RuntimeStopParams {
                scope: RepositoryScope::repository(&foreign.source),
                ..command()
            })
            .await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    let stale = RuntimeStopTarget::HomeMove {
        workspace_id: source.workspace.id.clone(),
        transfer_id: source.transfer,
        stop_id: Uuid::new_v4(),
    };
    assert!(
        restarted
            .stop_lost_runtime(runtime_stop(&source, Some(stale)))
            .await
            .is_err()
    );
    source.fixture.worker.set_native_status(
        source.thread(),
        CodexThreadStatus::Active {
            active_flags: vec![],
        },
    );
    assert!(restarted.stop_lost_runtime(command()).await.is_err());
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    for observation in [ScopeObservation::Unconfirmed, ScopeObservation::Replaced] {
        source.set_observation(observation);
        assert_eq!(
            restarted
                .stop_lost_runtime(command())
                .await
                .unwrap_err()
                .code(),
            "RUNTIME_STOP_BLOCKED"
        );
        assert!(
            matches!(restarted.store.source_stop(source.transfer, &source.workspace.id).unwrap(),
            SourceStop::Pending(saved) if saved == intent)
        );
    }
    assert_eq!(dispatches(&source), 0);
    // Resolve the original intent by observation, cancel it, and record a new
    // move on the same workspace. The original review cannot stop the new one.
    source.set_observation(ScopeObservation::Stopped);
    restarted
        .transfer_source(source.params(Action::Cancel))
        .await
        .unwrap();
    source.set_observation(ScopeObservation::Running);
    let new_transfer = Uuid::new_v4();
    restarted
        .transfer_source(LocalTransferSourceParams {
            transfer_id: new_transfer,
            ..source.reserve()
        })
        .await
        .unwrap();
    let new_intent = record_home_stop(&source, new_transfer);
    assert!(restarted.stop_lost_runtime(command()).await.is_err());
    assert!(
        matches!(restarted.store.source_stop(new_transfer, &source.workspace.id).unwrap(),
        SourceStop::Pending(saved) if saved == new_intent)
    );
    assert_eq!(dispatches(&source), 0);
}

#[tokio::test]
async fn stopped_transfer_can_cancel_after_restart_only_with_current_evidence() {
    let source = Source::new().await;
    source.stop().await;
    let coordinator = reopened(&source);
    let reopened_store = &coordinator.store;
    let identity = TransferIdentity {
        id: source.transfer,
        source: Participant {
            coordinator: reopened_store.transfer_authority().unwrap(),
            workspace: source.workspace.id.clone(),
        },
        target: Participant {
            coordinator: source.destination.coordinator_id,
            workspace: source.destination.workspace_id.to_string(),
        },
        target_repository: None,
        codex_version: source.destination.codex_version,
    };

    source.set_observation(ScopeObservation::Replaced);
    assert_eq!(
        coordinator
            .transfer_source(source.params(Action::Inspect))
            .await
            .unwrap(),
        Outcome::Inspected {
            phase: Phase::StopConfirmed,
            sha256: None,
            identity: identity.clone(),
        }
    );
    assert!(
        coordinator
            .transfer_source(source.params(Action::Cancel))
            .await
            .is_err()
    );
    assert!(
        reopened_store
            .require_workspace_authority(&source.workspace.id)
            .is_err()
    );
    source.set_observation(ScopeObservation::Stopped);
    for _ in 0..2 {
        assert_eq!(
            coordinator
                .transfer_source(source.params(Action::Cancel))
                .await
                .unwrap(),
            Outcome::Cancelled
        );
    }
    assert_eq!(
        coordinator
            .transfer_source(source.params(Action::Inspect))
            .await
            .unwrap(),
        Outcome::Inspected {
            phase: Phase::Cancelled,
            sha256: None,
            identity,
        }
    );
    assert_eq!(
        source
            .fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .dispatches,
        1
    );
    assert_eq!(
        coordinator.transfer_source(source.reserve()).await.unwrap(),
        Outcome::Cancelled
    );
    reopened_store
        .require_workspace_authority(&source.workspace.id)
        .unwrap();
    assert!(source.workspace.worktree_path.as_ref().unwrap().is_dir());
}
