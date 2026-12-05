use super::*;
use crate::domain::remote_worker::{Placement, Stage};
use crate::domain::transfer_stop::WorkerStopBoundary;

async fn worker_source() -> Source {
    let source = Source::new().await;
    let store = &source.fixture.store;
    let workspace = &source.workspace;
    let repository = store
        .repository_by_id(&workspace.repository_id)
        .unwrap()
        .unwrap();
    let placement = Placement {
        name: "fixture-worker".into(),
        worker: Uuid::new_v4(),
        coordinator: store.transfer_authority().unwrap(),
        worktree: workspace.worktree_path.clone().unwrap(),
        common_dir: repository.git_common_dir,
    };
    store
        .bind_remote_fixture(&workspace.id, &placement)
        .unwrap();
    let planned = store.plan_remote_attempt(&workspace.id).unwrap();
    let requested = store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    let attempt = store
        .advance_remote_attempt(&workspace.id, requested, Stage::Registered)
        .unwrap();
    *source.fixture.worker.remote_transfer_stop.lock().unwrap() =
        Some(super::super::workspace_transfers::RemoteStopFixture {
            store: Arc::clone(store),
            boundary: WorkerStopBoundary { placement, attempt },
            observation: ScopeObservation::Running,
            dispatches: 0,
        });
    source
}

fn observe(source: &Source, observation: ScopeObservation) {
    source
        .fixture
        .worker
        .remote_transfer_stop
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .observation = observation;
}

fn remote_dispatches(source: &Source) -> usize {
    source
        .fixture
        .worker
        .remote_transfer_stop
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .dispatches
}

fn reopen_source(source: &Source) -> Coordinator {
    let store = Arc::new(Store::open(source.fixture._temp.path().join("coordinator.db")).unwrap());
    Coordinator::new(
        store,
        Git::default(),
        source.fixture.worker.clone(),
        source.fixture.worktrees.clone(),
        source.fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        "after-restart".into(),
    )
    .with_local_transfer_capture(&source.data)
}

#[tokio::test]
async fn transfer_worker_preview_and_reservation_require_reachable_exact_executor() {
    let source = worker_source().await;
    let preview = || LocalTransferSourceParams {
        transfer_id: Uuid::nil(),
        ..source.params(Action::Check { anchor: None })
    };
    assert!(matches!(
        source.coordinator.transfer_source(preview()).await.unwrap(),
        Outcome::Checked { .. }
    ));
    observe(&source, ScopeObservation::Replaced);
    assert!(source.coordinator.transfer_source(preview()).await.is_err());
    observe(&source, ScopeObservation::Unconfirmed);
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    assert!(!source.fixture.store.has_workspace_transfer_holds().unwrap());
    assert!(!source.data.join("workspace-transfers").exists());
    assert_eq!(remote_dispatches(&source), 0);
}

#[tokio::test]
async fn transfer_worker_recovers_same_stop_after_lost_reply_without_redispatch() {
    let source = worker_source().await;
    let store = &source.fixture.store;
    let id = &source.workspace.id;
    let attempt = store.remote_route(id).unwrap().unwrap().attempt.unwrap();
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Reserved
    );
    assert!(store.plan_remote_attempt(id).is_err());
    let stop = LocalTransferStopParams {
        scope: RepositoryScope::repository(&source.fixture.source),
        workspace: id.clone(),
        transfer_id: source.transfer,
    };
    assert_eq!(
        source
            .coordinator
            .stop_transfer_source(stop.clone())
            .await
            .unwrap(),
        LocalTransferStopResult::Pending
    );
    assert_eq!(
        store.remote_route(id).unwrap().unwrap().attempt,
        Some(attempt)
    );

    let recovered = reopen_source(&source);
    observe(&source, ScopeObservation::Replaced);
    assert_eq!(
        recovered.stop_transfer_source(stop.clone()).await.unwrap(),
        LocalTransferStopResult::Pending
    );
    assert!(
        recovered
            .transfer_source(source.params(Action::Seal))
            .await
            .is_err()
    );
    assert!(
        recovered
            .transfer_source(source.params(Action::Cancel))
            .await
            .is_err()
    );
    assert_eq!(remote_dispatches(&source), 1);

    observe(&source, ScopeObservation::Stopped);
    assert_eq!(
        recovered.stop_transfer_source(stop).await.unwrap(),
        LocalTransferStopResult::Confirmed
    );
    assert_eq!(
        recovered.store.remote_route(id).unwrap().unwrap().attempt,
        Some(crate::domain::remote_worker::Attempt {
            stage: Stage::Stopped,
            ..attempt
        })
    );
    // A historical stop receipt alone cannot authorize sealing or cancellation.
    observe(&source, ScopeObservation::Unconfirmed);
    assert!(
        recovered
            .transfer_source(source.params(Action::Seal))
            .await
            .is_err()
    );
    observe(&source, ScopeObservation::Stopped);
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    assert!(matches!(
        recovered
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        Outcome::Sealed { .. }
    ));
    assert_eq!(
        recovered
            .transfer_source(source.params(Action::Cancel))
            .await
            .unwrap(),
        Outcome::Cancelled
    );
    let next = recovered.store.plan_remote_attempt(id).unwrap();
    assert_eq!(next.generation.get(), attempt.generation.get() + 1);
    assert_eq!(remote_dispatches(&source), 1);
}
