use super::*;

#[tokio::test]
async fn pending_create_keeps_the_selected_worker_from_being_removed_before_publication() {
    let fixture = Fixture::new_persistent(FakeWorker {
        assignment: WorkerState::enabled(),
        ..FakeWorker::default()
    });
    let repo = fixture.register().await;
    let mut create = fixture.create_params();
    create.worker = Some(WorkspaceWorkerRequest::Named(FIRST.into()));
    let name = create.name.clone();
    let lock = fixture.coordinator.repository_lock(&repo.id).await;
    let guard = lock.lock().await;
    let (created, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(fixture.coordinator.create_workspace(create), async {
            while fixture.coordinator.try_worker_removal_guard().is_some() {
                tokio::task::yield_now().await;
            }
            assert!(
                fixture
                    .store
                    .workspace_by_name(&repo.id, &name)
                    .unwrap()
                    .is_none()
            );
            drop(guard);
        })
    })
    .await
    .expect("create must guard the worker before publishing its route");
    let workspace = created.unwrap().workspace;
    assert!(fixture.coordinator.try_worker_removal_guard().is_some());
    assert_eq!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .unwrap()
            .placement
            .name,
        FIRST
    );
}

#[tokio::test]
async fn create_with_a_reviewed_worker_persists_the_installation_and_replays_exactly() {
    let state = WorkerState::enabled();
    let caller = state.workers[FIRST].clone();
    let fixture = Fixture::new_persistent(FakeWorker {
        assignment: state,
        ..FakeWorker::default()
    });
    let mut params = fixture.create_params();
    params.worker = Some(WorkspaceWorkerRequest::Pinned(
        fixture
            .coordinator
            .resolve_caller_worker(caller.id)
            .unwrap(),
    ));
    let created = fixture
        .coordinator
        .create_workspace(params.clone())
        .await
        .unwrap()
        .workspace;
    let route = fixture.store.remote_route(&created.id).unwrap().unwrap();
    assert_eq!(route.placement.name, caller.name);
    assert_eq!(route.placement.worker, caller.id);
    assert!(route.attempt.is_none());
    let replay = fixture
        .coordinator
        .create_workspace(params.clone())
        .await
        .unwrap();
    assert_eq!(replay.workspace.id, created.id);
    params.worker = Some(WorkspaceWorkerRequest::Pinned(Installation {
        id: Uuid::new_v4(),
        ..caller
    }));
    assert!(matches!(
        fixture.coordinator.create_workspace(params).await,
        Err(CoordinatorError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn create_refuses_a_changed_worker_before_registering_the_repository() {
    let state = WorkerState::enabled();
    let caller = state.workers[FIRST].id;
    let fixture = Fixture::new_persistent(FakeWorker {
        assignment: state,
        ..FakeWorker::default()
    });
    let mut params = fixture.create_params();
    params.worker = Some(WorkspaceWorkerRequest::Pinned(
        fixture.coordinator.resolve_caller_worker(caller).unwrap(),
    ));
    let mut remapped = WorkerState::enabled();
    remapped.workers.get_mut(SECOND).unwrap().id = caller;
    let new = fixture.recovery_coordinator(
        Arc::new(FakeWorker {
            assignment: remapped,
            ..FakeWorker::default()
        }),
        "remapped-home",
    );
    let error = new.create_workspace(params).await.unwrap_err();
    assert!(
        error.to_string().contains("selected worker changed"),
        "{error}"
    );
    assert!(fixture.store.list_repositories().unwrap().is_empty());
}

fn here(
    fixture: &Fixture,
    workspace: &Workspace,
    id: Uuid,
    reviewed: Option<WorkerAssignmentReview>,
) -> WorkerAssignParams {
    WorkerAssignParams {
        destination: WorkerDestination::Installation { id },
        ..request(fixture, workspace, None, reviewed)
    }
}

#[tokio::test]
async fn here_resolves_the_configured_installation_and_checks_only_that_destination() {
    let state = WorkerState::enabled();
    let caller = state.workers[FIRST].clone();
    let (fixture, workspace) = setup(state, None).await;
    let preview = fixture
        .coordinator
        .assign_worker(here(&fixture, &workspace, caller.id, None))
        .await
        .unwrap();
    assert_eq!(preview.worker.as_deref(), Some(FIRST));
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
    fixture
        .coordinator
        .assign_worker(here(&fixture, &workspace, caller.id, Some(preview.review)))
        .await
        .unwrap();
    let route = fixture.store.remote_route(&workspace.id).unwrap().unwrap();
    assert_eq!(route.placement.worker, caller.id);
    assert_eq!(route.placement.name, caller.name);
    assert_eq!(*fixture.worker.assignment.checked.lock().unwrap(), [caller]);
}

#[tokio::test]
async fn here_refuses_an_unknown_or_ambiguous_installation_without_admitting_work() {
    let mut state = WorkerState::enabled();
    let caller = state.workers[FIRST].id;
    state.workers.get_mut(SECOND).unwrap().id = caller;
    let (fixture, workspace) = setup(state, None).await;
    for (id, expected) in [
        (Uuid::new_v4(), "not configured"),
        (caller, "multiple configured worker names"),
    ] {
        let error = fixture
            .coordinator
            .assign_worker(here(&fixture, &workspace, id, None))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn here_old_review_cannot_authorize_a_different_worker_alias() {
    let state = WorkerState::enabled();
    let caller = state.workers[FIRST].id;
    let (fixture, workspace) = setup(state, None).await;
    let preview = fixture
        .coordinator
        .assign_worker(here(&fixture, &workspace, caller, None))
        .await
        .unwrap();
    let mut remapped = WorkerState::enabled();
    remapped.workers.get_mut(SECOND).unwrap().id = caller;
    let worker = Arc::new(FakeWorker {
        assignment: remapped,
        ..FakeWorker::default()
    });
    // Reuse the daemon generation to exercise the destination in the review
    // rather than rejection simply because of a daemon restart.
    let coordinator =
        fixture.recovery_coordinator(Arc::clone(&worker), &fixture.coordinator.runtime_generation);
    let error = coordinator
        .assign_worker(here(&fixture, &workspace, caller, Some(preview.review)))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("review it again"), "{error}");
    assert!(worker.assignment.checked.lock().unwrap().is_empty());
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
}
