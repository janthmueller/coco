use uuid::Uuid;

use super::*;
use crate::domain::remote_worker::{Installation, Placement, Stage};
use crate::domain::runtime::WorkspaceResourcePolicy;

#[test]
fn remote_start_and_policy_edits_share_the_durable_dispatch_boundary() {
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("state.db");
    let store = Store::open(&database).unwrap();
    let repo = store.register_repository(&repository(root.path())).unwrap();
    let workspace = ready_workspace(&store, &repo.id, "limited");
    let peer = ready_workspace(&store, &repo.id, "other");
    let worker = Uuid::new_v4();
    let coordinator = Uuid::new_v4();
    for row in [&workspace, &peer] {
        store
            .bind_remote_fixture(
                &row.id,
                &Placement {
                    name: "test-worker".into(),
                    worker,
                    coordinator,
                    worktree: row.worktree_path.clone().unwrap(),
                    common_dir: repo.git_common_dir.clone(),
                },
            )
            .unwrap();
    }
    let planned = store.plan_remote_attempt(&workspace.id).unwrap();
    let policy = WorkspaceResourcePolicy {
        cpu_max_millicores: Some(750),
        tasks_max: Some(64),
        ..Default::default()
    };
    let saved = store
        .replace_workspace_resource_policy(&workspace.id, 0, &policy)
        .unwrap();
    assert!(matches!(
        store.request_remote_start(&workspace.id, planned, 0),
        Err(StoreError::ResourcePolicyRevisionMismatch {
            expected: 0,
            actual: 1
        })
    ));
    assert_eq!(store.plan_remote_attempt(&workspace.id).unwrap(), planned);
    let requested = store
        .request_remote_start(&workspace.id, planned, saved.revision)
        .unwrap();
    drop(store);

    let store = Store::open(&database).unwrap();
    assert_eq!(
        store.workspace_resource_policy(&workspace.id).unwrap(),
        saved
    );
    assert_eq!(store.plan_remote_attempt(&workspace.id).unwrap(), requested);
    let assert_frozen = || {
        assert!(matches!(
            store.replace_workspace_resource_policy(
                &workspace.id,
                saved.revision,
                &Default::default()
            ),
            Err(StoreError::WorkerResourcePolicyBusy)
        ))
    };
    assert_frozen();
    let live = store
        .advance_remote_attempt(&workspace.id, requested, Stage::Registered)
        .unwrap();
    assert_frozen();
    assert!(
        store
            .workspace_resource_policy(&peer.id)
            .unwrap()
            .policy
            .is_empty()
    );
    store
        .replace_workspace_resource_policy(&peer.id, 0, &policy)
        .unwrap();
    store
        .advance_remote_attempt(&workspace.id, live, Stage::Stopped)
        .unwrap();
    let reset = store
        .replace_workspace_resource_policy(&workspace.id, saved.revision, &Default::default())
        .unwrap();
    assert_eq!(reset.revision, 2);
    assert!(reset.policy.is_empty());
    let next = store.plan_remote_attempt(&workspace.id).unwrap();
    assert_eq!(next.generation.get(), live.generation.get() + 1);
}

#[test]
fn worker_route_remains_exact_across_reopen_and_blocks_deletion_until_confirmed_stop() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("state.db");
    let store = Store::open(&database).unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "remote");
    let placement = Placement {
        name: "test-worker".into(),
        worker: Uuid::new_v4(),
        coordinator: Uuid::new_v4(),
        worktree: workspace.worktree_path.unwrap(),
        common_dir: repo.git_common_dir,
    };
    assert!(store.remote_route(&workspace.id).unwrap().is_none());
    store
        .bind_remote_fixture(&workspace.id, &placement)
        .unwrap();
    assert!(
        store
            .bind_remote_fixture(
                &workspace.id,
                &Placement {
                    worker: Uuid::new_v4(),
                    ..placement.clone()
                }
            )
            .is_err()
    );
    let planned = store.plan_remote_attempt(&workspace.id).unwrap();
    assert_eq!(planned.stage, Stage::Planned);
    let requested = store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    drop(store);

    let store = Store::open(&database).unwrap();
    let route = store.remote_route(&workspace.id).unwrap().unwrap();
    assert_eq!(route.placement, placement);
    assert_eq!(route.attempt, Some(requested));
    assert_eq!(store.plan_remote_attempt(&workspace.id).unwrap(), requested);
    assert!(
        store
            .advance_remote_attempt(&workspace.id, planned, Stage::Stopped)
            .is_err()
    );
    let remove = |store: &Store| {
        store.lock().unwrap().execute(
            "DELETE FROM workspace_worker_routes WHERE workspace_id = ?1",
            [&workspace.id],
        )
    };
    assert!(remove(&store).is_err());
    let recorded = store
        .advance_remote_attempt(&workspace.id, requested, Stage::Registered)
        .unwrap();
    assert!(remove(&store).is_err());
    store
        .advance_remote_attempt(&workspace.id, recorded, Stage::Stopped)
        .unwrap();
    let next = store.plan_remote_attempt(&workspace.id).unwrap();
    assert_eq!(next.generation.get(), requested.generation.get() + 1);
    assert_ne!(next.ticket, requested.ticket);
    assert!(
        store
            .advance_remote_attempt(&workspace.id, recorded, Stage::Stopped)
            .is_err()
    );
    assert!(
        store
            .advance_remote_attempt(&workspace.id, next, Stage::Stopped)
            .is_err()
    );
    assert_eq!(remove(&store).unwrap(), 1);
}

#[test]
fn legacy_closed_workspace_cannot_reopen_until_its_dispatched_attempt_stops() {
    let store = Store::in_memory().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = store.register_repository(&repository(root.path())).unwrap();
    let workspace = ready_workspace(&store, &repo.id, "remote");
    store
        .bind_remote_fixture(
            &workspace.id,
            &Placement {
                name: "fixture".into(),
                worker: Uuid::new_v4(),
                coordinator: Uuid::new_v4(),
                worktree: workspace.worktree_path.unwrap(),
                common_dir: repo.git_common_dir,
            },
        )
        .unwrap();
    let planned = store.plan_remote_attempt(&workspace.id).unwrap();
    store
        .begin_workspace_close(&workspace.id, "0123456789abcdef", false)
        .unwrap();
    store
        .transition_workspace_availability(
            &workspace.id,
            WorkspaceAvailability::Closing,
            WorkspaceAvailability::Closed,
            None,
        )
        .unwrap();
    // A legacy record might have finalized close without this fence.
    let requested = store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    let reopen = || {
        store.transition_workspace_availability(
            &workspace.id,
            WorkspaceAvailability::Closed,
            WorkspaceAvailability::Reopening,
            None,
        )
    };
    assert!(matches!(
        reopen(),
        Err(StoreError::RemoteExecutorStopRequired)
    ));
    store
        .advance_remote_attempt(&workspace.id, requested, Stage::Stopped)
        .unwrap();
    assert_eq!(
        reopen().unwrap().availability,
        WorkspaceAvailability::Reopening
    );
}

#[test]
fn v21_migration_leaves_existing_workspaces_local() {
    let store = Store::in_memory().unwrap();
    let repo = store
        .register_repository(&repository(Path::new("/tmp/local-at-v21")))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "local");
    {
        let connection = store.lock().unwrap();
        connection
            .execute_batch("DROP TABLE workspace_worker_routes; PRAGMA user_version = 21;")
            .unwrap();
        migrations::migrate(&connection).unwrap();
    }
    assert!(store.remote_route(&workspace.id).unwrap().is_none());
    assert_eq!(
        store.workspace_by_id(&workspace.id).unwrap(),
        Some(workspace)
    );
}

#[test]
fn creates_route_atomically_and_pins_one_authority_through_reopen() {
    let temporary = tempfile::tempdir().unwrap();
    let database = temporary.path().join("state.db");
    let store = Store::open(&database).unwrap();
    let repo = store
        .register_repository(&repository(temporary.path()))
        .unwrap();
    let pinned = Installation {
        name: "fixture".into(),
        id: Uuid::new_v4(),
    };
    let mut invalid = new_workspace(&repo.id, "would-lose-binding");
    invalid.worktree_path = None;
    let event = || EventDraft::workspace(EventKind::WorkspaceCreated, EventSource::Coco, json!({}));
    assert!(
        store
            .create_workspace_with_event_and_worker(invalid, event(), Some(&pinned))
            .is_err()
    );
    assert!(
        store
            .workspace_by_name(&repo.id, "would-lose-binding")
            .unwrap()
            .is_none()
    );
    let workspace = {
        let mut input = new_workspace(&repo.id, "bound-on-create");
        input.context = json!({"request":{"worker":"fixture"}});
        store
            .create_workspace_with_event_and_worker(input, event(), Some(&pinned))
            .unwrap()
            .0
    };
    let first = store.remote_route(&workspace.id).unwrap().unwrap();
    assert_eq!(first.attempt, None);
    assert_eq!(first.placement.worker, pinned.id);
    assert_eq!(first.placement.worktree, workspace.worktree_path.unwrap());
    assert_eq!(first.placement.common_dir, repo.git_common_dir);
    drop(store);
    let store = Store::open(&database).unwrap();
    let second = store
        .create_workspace_with_event_and_worker(
            new_workspace(&repo.id, "other-workspace"),
            event(),
            Some(&pinned),
        )
        .unwrap()
        .0;
    assert_eq!(
        store
            .remote_route(&second.id)
            .unwrap()
            .unwrap()
            .placement
            .coordinator,
        first.placement.coordinator
    );
    // Simulate a damaged Store, not an API that can unassign a workspace.
    store
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM workspace_worker_routes WHERE workspace_id=?1",
            [&workspace.id],
        )
        .unwrap();
    assert!(matches!(
        store.remote_route(&workspace.id),
        Err(StoreError::RemoteWorkerConflict)
    ));
}
