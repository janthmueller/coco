use super::*;
use crate::domain::remote_worker::{ExecutionPlacement, HomeExecution};
use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity, ScopeObservation};

pub(in crate::coordinator::tests) struct HomeScopeFixture {
    pub(in crate::coordinator::tests) store: Arc<Store>,
    pub(in crate::coordinator::tests) scope: ScopeIdentity,
    pub(in crate::coordinator::tests) binding: &'static str,
    pub(in crate::coordinator::tests) observation: ScopeObservation,
    pub(in crate::coordinator::tests) stop_checks: usize,
}

fn admit(fixture: &Fixture, workspace: &Workspace, observation: ScopeObservation) {
    const BINDING: &str = "home-cgroup-fixture";
    let file = FileIdentity {
        device: 1,
        inode: 2,
    };
    *fixture.worker.assignment.home_scope.lock().unwrap() = Some(HomeScopeFixture {
        store: Arc::clone(&fixture.store),
        scope: ScopeIdentity {
            kernel: KernelIdentity {
                boot: Uuid::new_v4(),
                namespace: file,
                cgroup_mount: file,
                uid: 1000,
            },
            unit: "coco-fixture.scope".into(),
            path: "/sys/fs/cgroup/coco-fixture.scope".into(),
            group: file,
            invocation: Uuid::new_v4(),
        },
        binding: BINDING,
        observation,
        stop_checks: 0,
    });
    fixture
        .store
        .admit_home_execution(&workspace.id, Some(BINDING))
        .unwrap();
}

async fn assign(
    coordinator: &Coordinator,
    fixture: &Fixture,
    workspace: &Workspace,
    target: Option<&str>,
) -> Result<(), CoordinatorError> {
    let preview = coordinator
        .assign_worker(request(fixture, workspace, target, None))
        .await?;
    assert!(preview.changes);
    coordinator
        .assign_worker(request(fixture, workspace, target, Some(preview.review)))
        .await?;
    Ok(())
}

#[tokio::test]
async fn first_managed_home_jump_resumes_a_saved_thread_without_starting_a_turn() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    admit(&fixture, &workspace, ScopeObservation::Stopped);
    // This fake names the first thread started by CoCo "thread-1".
    let thread_id = "thread-1";
    fixture.worker.remember_materialized_thread(NativeThread {
        id: thread_id.into(),
        recency_at_ms: None,
        cwd: workspace.worktree_path.clone().unwrap(),
        name: Some(workspace.name.clone()),
        status: CodexThreadStatus::Idle,
        model: None,
        reasoning_effort: None,
        forked_from_id: None,
    });
    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            workspace: workspace.id,
            scope: RepositoryScope::repository(fixture.source.clone()),
            client: None,
        })
        .await
        .unwrap();
    assert!(attached.thread_scoped);
    assert!(!attached.execution_environment.unwrap().remote);
    assert!(matches!(
        attached.launch,
        WorkspaceAttachLaunch::Resume { thread_id: id, .. } if id == thread_id
    ));
    assert_eq!(
        attached.workspace.codex_thread_id.as_deref(),
        Some(thread_id)
    );
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .any(|call| matches!(call, WorkerCall::Turn { .. }))
    );
}

#[tokio::test]
async fn used_managed_home_switches_without_changing_the_conversation_or_checkout() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    admit(&fixture, &workspace, ScopeObservation::Stopped);
    let workspace = fixture
        .coordinator
        .materialize_workspace_thread(workspace)
        .await
        .unwrap();
    assign(&fixture.coordinator, &fixture, &workspace, Some(FIRST))
        .await
        .unwrap();
    let saved = fixture
        .store
        .workspace_by_id(&workspace.id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.codex_thread_id, workspace.codex_thread_id);
    assert_eq!(saved.worktree_path, workspace.worktree_path);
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
    assert_eq!(
        fixture
            .worker
            .assignment
            .home_scope
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .stop_checks,
        1
    );
    fixture
        .store
        .require_workspace_authority(&workspace.id)
        .unwrap();
}

#[tokio::test]
async fn unconfirmed_home_stop_blocks_work_and_can_be_retried_for_the_exact_scope() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    admit(&fixture, &workspace, ScopeObservation::Unconfirmed);
    let error = assign(&fixture.coordinator, &fixture, &workspace, Some(FIRST))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "HOME_EXECUTION_STOP_PENDING");
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
    let scope = RepositoryScope::repository(fixture.source.clone());
    let error = fixture
        .coordinator
        .start_turn(TurnStartParams {
            workspace: workspace.id.clone(),
            scope: scope.clone(),
            message: "must not start".into(),
            operation_id: "held-home-send".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "HOME_EXECUTION_STOP_PENDING");
    let error = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            workspace: workspace.id.clone(),
            scope,
            client: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "HOME_EXECUTION_STOP_PENDING");

    let restarted =
        fixture.recovery_coordinator(Arc::clone(&fixture.worker), "restarted-assignment");
    fixture
        .worker
        .assignment
        .home_scope
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .observation = ScopeObservation::Stopped;
    // The operator can also recover the pending switch by keeping execution here.
    assign(&restarted, &fixture, &workspace, None)
        .await
        .unwrap();
    let actual = fixture.store.worker_assignment(&workspace.id).unwrap();
    assert_eq!(
        actual.placement,
        ExecutionPlacement::Home(HomeExecution::Unused)
    );
    assert!(
        actual.revision.is_some(),
        "a return home must not reuse the old scope name"
    );
    fixture
        .store
        .require_workspace_authority(&workspace.id)
        .unwrap();
    assert_eq!(
        fixture
            .worker
            .assignment
            .home_scope
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .stop_checks,
        2
    );
}

#[tokio::test]
async fn failed_destination_does_not_hold_or_stop_home_execution() {
    let (fixture, workspace) = setup(
        WorkerState {
            fail_target: true,
            ..WorkerState::enabled()
        },
        None,
    )
    .await;
    admit(&fixture, &workspace, ScopeObservation::Stopped);
    assert!(
        assign(&fixture.coordinator, &fixture, &workspace, Some(FIRST))
            .await
            .is_err()
    );
    fixture
        .store
        .require_workspace_authority(&workspace.id)
        .unwrap();
    assert_eq!(
        fixture
            .worker
            .assignment
            .home_scope
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .stop_checks,
        0
    );
}
