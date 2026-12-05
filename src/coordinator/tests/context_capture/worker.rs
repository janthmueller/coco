use super::*;
use crate::domain::remote_worker::Installation;
use crate::protocol::WorkspaceWorkerRequest;

fn worker_fixture(fail_fork_after_creation: bool) -> Fixture {
    let installation = Installation {
        name: "laptop".into(),
        id: uuid::Uuid::new_v4(),
    };
    let mut assignment = super::super::worker_assignment::WorkerState::default();
    assignment.enabled = true;
    assignment
        .workers
        .insert(installation.name.clone(), installation);
    Fixture::new(FakeWorker {
        assignment,
        fail_fork_after_creation,
        ..Default::default()
    })
}

#[tokio::test]
async fn placed_capture_of_an_active_source_is_durable_and_resumes_before_attach() {
    let fixture = worker_fixture(false);
    let source = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let thread = source.codex_thread_id.as_deref().unwrap();
    fixture.worker.set_native_status(
        thread,
        CodexThreadStatus::Active {
            active_flags: Vec::new(),
        },
    );
    let mut params = fixture.fork_params(&source, "placed-child", false);
    params.worker = Some(WorkspaceWorkerRequest::Named("laptop".into()));
    let child = fixture
        .coordinator
        .create_workspace(params.clone())
        .await
        .unwrap()
        .workspace;
    let captured = child.codex_thread_id.as_deref().unwrap();
    assert_eq!(child.parent_thread_id.as_deref(), Some(thread));
    assert_ne!(captured, thread);
    assert_ne!(child.worktree_path, source.worktree_path);
    let route = fixture.store.remote_route(&child.id).unwrap().unwrap();
    assert_eq!(route.placement.name, "laptop");
    assert!(route.attempt.is_none());
    assert!(!fixture.coordinator.has_thread_subscription(captured));
    assert!(fixture.coordinator.has_thread_subscription(thread));
    assert_eq!(
        fixture
            .coordinator
            .create_workspace(params)
            .await
            .unwrap()
            .workspace
            .codex_thread_id
            .as_deref(),
        Some(captured)
    );
    // Even if native background unload has not finished, the checked resume
    // path must run before giving a client the newly assigned environment.
    fixture
        .worker
        .set_native_status(captured, CodexThreadStatus::Idle);
    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            client: None,
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: child.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        attached.workspace.codex_thread_id.as_deref(),
        Some(captured)
    );
    assert!(
        attached
            .execution_environment
            .is_some_and(|env| env.remote && env.cwd == child.worktree_path.unwrap())
    );
    let calls = fixture.worker.calls();
    let mutations: Vec<_> = calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                WorkerCall::Fork { .. }
                    | WorkerCall::Unsubscribe { .. }
                    | WorkerCall::Resume { .. }
                    | WorkerCall::Turn { .. }
            )
        })
        .collect();
    assert!(
        matches!(mutations.as_slice(), [
        WorkerCall::Fork { source_thread_id, last_turn_id, .. },
        WorkerCall::Unsubscribe { thread_id: released },
        WorkerCall::Resume { thread_id: resumed, .. },
    ] if source_thread_id == thread && last_turn_id.as_deref() == Some("thread-1-completed") && released == captured && resumed == captured),
        "{mutations:?}"
    );
    assert!(matches!(
        fixture
            .coordinator
            .read_bound_thread(&source)
            .await
            .unwrap()
            .status,
        CodexThreadStatus::Active { .. }
    ));
}

#[tokio::test]
async fn a_lost_placed_fork_reply_does_not_dispatch_again_or_start_an_executor() {
    let fixture = worker_fixture(true);
    let source = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let mut params = fixture.fork_params(&source, "placed-lost-fork", false);
    params.worker = Some(WorkspaceWorkerRequest::Named("laptop".into()));
    for _ in 0..2 {
        assert!(
            fixture
                .coordinator
                .create_workspace(params.clone())
                .await
                .is_err()
        );
    }
    let saved = fixture
        .store
        .workspace_by_name(&source.repository_id, &params.name)
        .unwrap()
        .unwrap();
    assert_eq!(saved.lifecycle, WorkspaceLifecycle::Failed);
    assert!(saved.codex_thread_id.is_none());
    assert!(
        fixture
            .store
            .remote_route(&saved.id)
            .unwrap()
            .unwrap()
            .attempt
            .is_none()
    );
    assert_eq!(
        fixture
            .worker
            .calls()
            .iter()
            .filter(|call| matches!(call, WorkerCall::Fork { .. }))
            .count(),
        1
    );
}
