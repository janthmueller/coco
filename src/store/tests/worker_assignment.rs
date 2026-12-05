use uuid::Uuid;

use super::*;
use crate::domain::remote_worker::{
    ExecutionPlacement, HomeExecution, Installation, Stage, WorkerRegistration,
};
use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity};

fn worker(name: &str) -> Installation {
    Installation {
        name: name.into(),
        id: Uuid::new_v4(),
    }
}

fn assign(store: &Store, workspace: &Workspace, target: Option<&Installation>) {
    let state = store.worker_assignment(&workspace.id).unwrap();
    store
        .replace_worker_assignment(workspace, &state, target)
        .unwrap();
}

#[test]
fn worker_removal_blocks_closed_routes_but_retains_parked_attempts_after_reassignment() {
    let store = Store::in_memory().unwrap();
    let repo = store
        .register_repository(&repository(Path::new("/tmp/registered-worker")))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "bound");
    let installation = worker("test-worker");
    let registration = WorkerRegistration {
        name: installation.name.clone(),
        ssh: "ssh-worker".into(),
        installation_id: installation.id,
    };
    store.register_worker(&registration).unwrap();
    assign(&store, &workspace, Some(&installation));
    let attempt = store.plan_remote_attempt(&workspace.id).unwrap();
    store
        .begin_workspace_close(
            &workspace.id,
            "0000000000000000000000000000000000000000",
            false,
        )
        .unwrap();
    for (from, to) in [
        (
            WorkspaceAvailability::Closing,
            WorkspaceAvailability::Closed,
        ),
        (
            WorkspaceAvailability::Closed,
            WorkspaceAvailability::Reopening,
        ),
        (
            WorkspaceAvailability::Reopening,
            WorkspaceAvailability::Open,
        ),
    ] {
        store
            .transition_workspace_availability(&workspace.id, from, to, None)
            .unwrap();
        assert_eq!(
            store.unregister_worker(&registration.name).unwrap(),
            WorkerUnregistration::HasWorkspaces(1)
        );
        assert_eq!(
            store.registered_workers().unwrap(),
            std::slice::from_ref(&registration)
        );
    }
    assign(&store, &workspace, None);
    assert_eq!(
        store.unregister_worker(&registration.name).unwrap(),
        WorkerUnregistration::Removed
    );
    assert!(store.registered_workers().unwrap().is_empty());
    let preserved = store.workspace_by_id(&workspace.id).unwrap().unwrap();
    assert_eq!(preserved.worktree_path, workspace.worktree_path);
    store.register_worker(&registration).unwrap();
    assign(&store, &preserved, Some(&installation));
    assert_eq!(store.plan_remote_attempt(&workspace.id).unwrap(), attempt);
}

#[test]
fn old_worker_attempts_are_preserved_per_installation_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "assignment");
    let first = worker("first");
    let second = worker("second");
    assign(&store, &workspace, Some(&first));
    let planned = store.plan_remote_attempt(&workspace.id).unwrap();
    let requested = store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    let live = store.worker_assignment(&workspace.id).unwrap();
    assert!(matches!(
        store.replace_worker_assignment(&workspace, &live, Some(&second)),
        Err(StoreError::RemoteExecutorStopRequired)
    ));
    let stopped = store
        .advance_remote_attempt(&workspace.id, requested, Stage::Stopped)
        .unwrap();
    assign(&store, &workspace, Some(&second));
    let other = store.plan_remote_attempt(&workspace.id).unwrap();
    assert_eq!(1, other.generation.get());
    assert_ne!(other.ticket, planned.ticket);
    assign(&store, &workspace, None);
    assert!(!store.has_remote_workspaces().unwrap());
    assert!(store.remote_route(&workspace.id).unwrap().is_none());
    drop(store);

    let store = Store::open(&db).unwrap();
    assign(&store, &workspace, Some(&second));
    // Could already be reserved remotely, despite not being dispatched.
    assert_eq!(store.plan_remote_attempt(&workspace.id).unwrap(), other);
    assign(&store, &workspace, Some(&first));
    assert_eq!(
        store.remote_route(&workspace.id).unwrap().unwrap().attempt,
        Some(stopped)
    );
    let next = store.plan_remote_attempt(&workspace.id).unwrap();
    assert_eq!(next.generation.get(), stopped.generation.get() + 1);
    assert_ne!(next.ticket, stopped.ticket);
}

#[test]
fn used_home_execution_and_missing_new_remote_route_both_fail_closed() {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    let used = ready_workspace(&store, &repo.id, "used");
    let configured = worker("worker");
    let before = store.worker_assignment(&used.id).unwrap();
    store.admit_home_execution(&used.id, None).unwrap();
    let remote = ready_workspace(&store, &repo.id, "remote");
    assign(&store, &remote, Some(&configured));
    store
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM workspace_worker_routes WHERE workspace_id = ?1",
            [&remote.id],
        )
        .unwrap();
    drop(store);

    let store = Store::open(db).unwrap();
    let after = store.worker_assignment(&used.id).unwrap();
    assert_eq!(
        after.placement,
        ExecutionPlacement::Home(HomeExecution::Unverified)
    );
    for snapshot in [before, after] {
        assert!(
            store
                .replace_worker_assignment(&used, &snapshot, Some(&configured))
                .is_err()
        );
    }
    assert!(matches!(
        store.remote_route(&remote.id),
        Err(StoreError::RemoteWorkerConflict)
    ));
    assert!(matches!(
        store.admit_home_execution(&remote.id, None),
        Err(StoreError::RemoteWorkerConflict)
    ));
    assert!(store.has_remote_workspaces().unwrap());
}

#[test]
fn older_database_does_not_invent_a_never_used_home_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "old-local");
    store
        .lock()
        .unwrap()
        .execute_batch(
            "DROP TABLE workspace_worker_assignment_state;
         DROP TABLE workspace_worker_parked_attempts;
         PRAGMA user_version = 33;",
        )
        .unwrap();
    drop(store);

    let store = Store::open(db).unwrap();
    let assignment = store.worker_assignment(&workspace.id).unwrap();
    assert_eq!(
        assignment.placement,
        ExecutionPlacement::Home(HomeExecution::Unverified)
    );
    store
        .admit_home_execution(&workspace.id, Some("scoped"))
        .unwrap();
    assert!(
        store
            .replace_worker_assignment(&workspace, &assignment, Some(&worker("worker")))
            .is_err()
    );
}

#[test]
fn home_stop_hold_survives_reopen_and_requires_the_saved_scope_before_release() {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "managed-home");
    assert!(
        store
            .admit_home_execution(&workspace.id, Some("managed"))
            .unwrap()
            .is_none()
    );
    let before = store.worker_assignment(&workspace.id).unwrap();
    let inode = FileIdentity {
        device: 1,
        inode: 2,
    };
    let scope = ScopeIdentity {
        kernel: KernelIdentity {
            boot: Uuid::new_v4(),
            namespace: inode,
            cgroup_mount: inode,
            uid: 1000,
        },
        unit: "coco-test.scope".into(),
        path: "/sys/fs/cgroup/coco-test.scope".into(),
        group: inode,
        invocation: Uuid::new_v4(),
    };
    store
        .begin_home_assignment_stop(&workspace.id, &before, &scope)
        .unwrap();
    drop(store);

    let store = Store::open(&db).unwrap();
    assert!(matches!(
        store.admit_home_execution(&workspace.id, Some("managed")),
        Err(StoreError::HomeExecutionStopPending)
    ));
    assert!(
        store
            .protected_workspace_executors()
            .unwrap()
            .contains(&workspace.id)
    );
    assert!(
        store
            .lock()
            .unwrap()
            .execute("DELETE FROM workspaces WHERE id = ?1", [&workspace.id])
            .is_err()
    );
    let pending = store.worker_assignment(&workspace.id).unwrap();
    assert!(
        store
            .replace_worker_assignment(&workspace, &pending, None)
            .is_err()
    );
    let wrong = ScopeIdentity {
        invocation: Uuid::new_v4(),
        ..scope.clone()
    };
    assert!(
        store
            .confirm_home_assignment_stop(&workspace.id, &wrong)
            .is_err()
    );
    store
        .confirm_home_assignment_stop(&workspace.id, &scope)
        .unwrap();
    drop(store);

    let store = Store::open(db).unwrap();
    assign(&store, &workspace, None);
    let revision = store
        .admit_home_execution(&workspace.id, Some("managed"))
        .unwrap();
    assert!(revision.is_some());
    store.require_workspace_authority(&workspace.id).unwrap();
    assert!(
        !store
            .protected_workspace_executors()
            .unwrap()
            .contains(&workspace.id)
    );
}

#[test]
fn moving_to_unverified_containment_does_not_forge_past_isolation() {
    let store = Store::in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let repo = store
        .register_repository(&repository(directory.path()))
        .unwrap();
    for (index, changed) in [None, Some("different-isolation")].into_iter().enumerate() {
        let workspace = ready_workspace(&store, &repo.id, &format!("mixed-{index}"));
        store
            .admit_home_execution(&workspace.id, Some("managed"))
            .unwrap();
        store.admit_home_execution(&workspace.id, changed).unwrap();
        store
            .admit_home_execution(&workspace.id, Some("managed"))
            .unwrap();
        let actual = store.worker_assignment(&workspace.id).unwrap();
        assert_eq!(
            actual.placement,
            ExecutionPlacement::Home(HomeExecution::Unverified)
        );
        assert!(
            store
                .replace_worker_assignment(&workspace, &actual, Some(&worker("worker")))
                .is_err()
        );
    }
}
