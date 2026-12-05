use super::*;
use crate::domain::transfer_stop::{
    FileIdentity, KernelIdentity, ScopeIdentity, ScopeObservation, SourceStop,
};
use crate::protocol::LocalTransferStopResult;
use crate::protocol::{
    LocalTransferStopParams, WorkspaceAttachAdoptParams, WorkspaceAttachRenewParams,
};

pub(super) struct StopFixture {
    pub(super) store: Arc<Store>,
    pub(super) scope: ScopeIdentity,
    pub(super) observation: ScopeObservation,
    pub(super) dispatches: usize,
}

pub(super) struct RemoteStopFixture {
    pub(super) store: Arc<Store>,
    pub(super) boundary: crate::domain::transfer_stop::WorkerStopBoundary,
    pub(super) observation: ScopeObservation,
    pub(super) dispatches: usize,
}

#[tokio::test]
async fn workspace_transfer_scopes_local_jumps_before_first_hold_and_after_flagless_restart() {
    let fixture = Fixture::new_persistent(FakeWorker::default());
    fixture.register().await;
    let source = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let other = fixture
        .coordinator
        .create_workspace(fresh_create_params(
            fixture.source.clone(),
            "other-workspace",
            "create-other",
        ))
        .await
        .unwrap()
        .workspace;
    let params = || WorkspaceAttachParams {
        scope: RepositoryScope::repository(&fixture.source),
        workspace: other.id.clone(),
        client: None,
    };
    assert!(
        !fixture
            .coordinator
            .attach_workspace(params())
            .await
            .unwrap()
            .thread_scoped
    );

    let pilot = fixture
        .recovery_coordinator(Arc::clone(&fixture.worker), "pilot")
        .with_local_transfer_capture(fixture._temp.path());
    let attached = pilot.attach_workspace(params()).await.unwrap();
    assert!(attached.thread_scoped);
    let WorkspaceAttachLaunch::Start { lease_id } = attached.launch else {
        panic!("an unrelated fresh workspace should still open");
    };
    fixture
        .store
        .hold_workspace_transfer_fixture(&source.id)
        .unwrap();
    pilot
        .renew_workspace_attach(WorkspaceAttachRenewParams {
            workspace_id: other.id.clone(),
            lease_id,
        })
        .await
        .unwrap();

    let reopened = Coordinator::new(
        Arc::new(Store::open(fixture._temp.path().join("coordinator.db")).unwrap()),
        Git::default(),
        fixture.worker.clone(),
        fixture.worktrees.clone(),
        fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        "reopened-without-pilot".into(),
    );
    assert!(
        reopened
            .attach_workspace(params())
            .await
            .unwrap()
            .thread_scoped
    );
    assert_eq!(
        reopened
            .attach_workspace(WorkspaceAttachParams {
                workspace: source.id,
                ..params()
            })
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_HELD"
    );
}

#[tokio::test]
async fn workspace_transfers_hold_activation_and_retirement_without_touching_the_worker() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    fixture
        .store
        .hold_workspace_transfer_fixture(&workspace.id)
        .unwrap();
    let worker = Arc::new(FakeWorker::default());
    let coordinator =
        fixture.recovery_coordinator(Arc::clone(&worker), "after-held-workspace-restart");
    let scope = RepositoryScope::repository(fixture.source.clone());
    let error = coordinator
        .start_turn(TurnStartParams {
            scope: scope.clone(),
            workspace: workspace.id.clone(),
            operation_id: "held-send".into(),
            message: "This input must not start a native turn".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    let error = coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope: scope.clone(),
            workspace: workspace.id.clone(),
            client: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    let error = coordinator
        .close_workspace(WorkspaceCloseParams {
            scope: scope.clone(),
            workspace: workspace.id.clone(),
            archive_thread: true,
            discard_changes: true,
            dry_run: false,
            expected_plan: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    let error = coordinator
        .delete_workspace(WorkspaceDeleteParams {
            scope,
            workspace: workspace.id.clone(),
            delete_thread: true,
            delete_branch: true,
            discard_changes: true,
            discard_unretained_commits: true,
            dry_run: false,
            expected_plan: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    assert!(worker.calls().is_empty());
    assert!(workspace.worktree_path.unwrap().is_dir());
    assert_eq!(
        fixture
            .store
            .workspace_by_id(&workspace.id)
            .unwrap()
            .unwrap()
            .availability,
        WorkspaceAvailability::Open
    );
}

#[tokio::test]
async fn workspace_transfers_do_not_extend_a_preexisting_attach_lease() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: workspace.id.clone(),
            client: None,
        })
        .await
        .unwrap();
    let WorkspaceAttachLaunch::Start { lease_id } = attached.launch else {
        panic!("expected a startup lease")
    };
    fixture
        .store
        .hold_workspace_transfer_fixture(&workspace.id)
        .unwrap();

    let error = fixture
        .coordinator
        .renew_workspace_attach(WorkspaceAttachRenewParams {
            workspace_id: workspace.id.clone(),
            lease_id: lease_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    let error = fixture
        .coordinator
        .adopt_workspace_thread(WorkspaceAttachAdoptParams {
            workspace_id: workspace.id.clone(),
            lease_id: lease_id.clone(),
            thread_id: "unbound-thread".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    fixture
        .coordinator
        .release_workspace_attach(WorkspaceAttachReleaseParams {
            workspace_id: workspace.id,
            lease_id,
        })
        .unwrap();
}

#[tokio::test]
async fn local_transfer_stop_needs_exact_hold_and_refuses_an_attached_client() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let scope = RepositoryScope::repository(fixture.source.clone());
    let mut request = LocalTransferStopParams {
        scope: scope.clone(),
        workspace: workspace.id.clone(),
        transfer_id: uuid::Uuid::new_v4(),
    };
    let error = fixture
        .coordinator
        .stop_transfer_source(request.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_CONFLICT");

    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope,
            workspace: workspace.id.clone(),
            client: None,
        })
        .await
        .unwrap();
    // The fake TUI does not run the real daemon's durable admission path.
    fixture
        .store
        .admit_home_execution(&workspace.id, Some("fixture-binding"))
        .unwrap();
    request.transfer_id = fixture
        .store
        .hold_workspace_transfer_fixture(&workspace.id)
        .unwrap();
    let error = fixture
        .coordinator
        .stop_transfer_source(request.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, CoordinatorError::WorkspaceAttachInProgress));
    assert!(matches!(
        fixture
            .store
            .source_stop(request.transfer_id, &workspace.id)
            .unwrap(),
        crate::domain::transfer_stop::SourceStop::Held
    ));
    let WorkspaceAttachLaunch::Start { lease_id } = attached.launch else {
        panic!("expected initial lease")
    };
    fixture
        .coordinator
        .release_workspace_attach(WorkspaceAttachReleaseParams {
            workspace_id: workspace.id.clone(),
            lease_id,
        })
        .unwrap();
    let error = fixture
        .coordinator
        .stop_transfer_source(request.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CoordinatorError::Worker(WorkerError::RuntimeStopBlocked(_))
    ));
    assert!(matches!(
        fixture
            .store
            .source_stop(request.transfer_id, &workspace.id)
            .unwrap(),
        crate::domain::transfer_stop::SourceStop::Held
    ));
}

#[tokio::test]
async fn source_stop_lost_reply_is_observed_without_a_second_dispatch() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let workspace = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    fixture
        .store
        .admit_home_execution(&workspace.id, Some("fixture-binding"))
        .unwrap();
    let transfer_id = fixture
        .store
        .hold_workspace_transfer_fixture(&workspace.id)
        .unwrap();
    let node = FileIdentity {
        device: 1,
        inode: 1,
    };
    *fixture.worker.transfer_stop.lock().unwrap() = Some(StopFixture {
        store: Arc::clone(&fixture.store),
        scope: ScopeIdentity {
            kernel: KernelIdentity {
                boot: uuid::Uuid::new_v4(),
                namespace: node,
                cgroup_mount: node,
                uid: 1000,
            },
            unit: "coco-test.scope".into(),
            path: "/sys/fs/cgroup/coco-test.scope".into(),
            group: node,
            invocation: uuid::Uuid::new_v4(),
        },
        observation: ScopeObservation::Running,
        dispatches: 0,
    });
    let request = LocalTransferStopParams {
        scope: RepositoryScope::repository(fixture.source.clone()),
        workspace: workspace.id.clone(),
        transfer_id,
    };
    for _ in 0..2 {
        assert_eq!(
            fixture
                .coordinator
                .stop_transfer_source(request.clone())
                .await
                .unwrap(),
            LocalTransferStopResult::Pending
        );
    }
    let SourceStop::Pending(expected) = fixture
        .store
        .source_stop(transfer_id, &workspace.id)
        .unwrap()
    else {
        panic!("missing durable stop")
    };
    {
        let mut state = fixture.worker.transfer_stop.lock().unwrap();
        let state = state.as_mut().unwrap();
        assert_eq!(state.dispatches, 1);
        state.observation = ScopeObservation::Stopped;
    }
    assert_eq!(
        fixture
            .coordinator
            .stop_transfer_source(request)
            .await
            .unwrap(),
        LocalTransferStopResult::Confirmed
    );
    assert!(
        matches!(fixture.store.source_stop(transfer_id, &workspace.id).unwrap(), SourceStop::Confirmed(current) if current == expected)
    );
    assert!(
        fixture
            .store
            .require_workspace_authority(&workspace.id)
            .is_err()
    );
    assert_eq!(
        fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .dispatches,
        1
    );
}
