use crate::domain::remote_worker::{Attempt, Placement, Stage};
use crate::protocol::{RuntimeStopParams, RuntimeStopState, RuntimeStopTarget};

use super::retirement_home::pinned;
use super::*;

#[tokio::test]
async fn pinned_home_stop_requires_the_original_home_and_worker_attempt() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let attempt = bind(&fixture, &repository, &workspace);
    let command = |target| pinned(&fixture, &workspace, params(&fixture, &workspace, target));
    let plan = fixture
        .coordinator
        .stop_lost_runtime(command(None))
        .await
        .unwrap();
    let restarted = fixture.recovery_coordinator(Arc::clone(&fixture.worker), "restarted");
    assert!(
        matches!(restarted.stop_lost_runtime(command(Some(plan.target.clone()))).await,
        Err(CoordinatorError::InvalidParams(message)) if message.contains("restarted"))
    );
    assert!(fixture.worker.calls().is_empty());

    fixture
        .store
        .advance_remote_attempt(&workspace.id, attempt, Stage::Stopped)
        .unwrap();
    let replacement = register_attempt(&fixture, &workspace);
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(command(Some(plan.target)))
            .await
            .is_err()
    );
    assert!(fixture.worker.calls().is_empty());
    let plan = fixture
        .coordinator
        .stop_lost_runtime(command(None))
        .await
        .unwrap();
    let stopped = fixture
        .coordinator
        .stop_lost_runtime(command(Some(plan.target)))
        .await
        .unwrap();
    assert_eq!(stopped.state, RuntimeStopState::Stopped);
    assert_eq!(
        fixture.worker.calls(),
        [WorkerCall::StopLostExecution {
            workspace_id: workspace.id,
            attempt: replacement,
            thread_id: None,
        }]
    );
}

#[tokio::test]
async fn pinned_home_stop_without_a_path_uses_the_saved_repository() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let attempt = bind(&fixture, &repository, &workspace);
    fs::rename(
        &fixture.source,
        fixture.source.with_file_name("unavailable"),
    )
    .unwrap();

    assert!(matches!(
        fixture
            .coordinator
            .stop_lost_runtime(pinned(
                &fixture,
                &workspace,
                params(&fixture, &workspace, None),
            ))
            .await,
        Err(CoordinatorError::Git(_))
    ));
    let discovered = || RuntimeStopParams {
        scope: RepositoryScope::AllRepositories,
        ..params(&fixture, &workspace, None)
    };
    let mismatched = RuntimeStopParams {
        workspace: workspace.name.clone(),
        ..discovered()
    };
    assert!(matches!(
        fixture
            .coordinator
            .stop_lost_runtime(pinned(&fixture, &workspace, mismatched))
            .await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    let preview = fixture
        .coordinator
        .stop_lost_runtime(pinned(&fixture, &workspace, discovered()))
        .await
        .unwrap();
    assert!(matches!(
        preview.target,
        RuntimeStopTarget::Worker { ticket, .. } if ticket == attempt.ticket
    ));
    assert!(fixture.worker.calls().is_empty());

    let stopped = fixture
        .coordinator
        .stop_lost_runtime(pinned(
            &fixture,
            &workspace,
            RuntimeStopParams {
                expected: Some(preview.target),
                ..discovered()
            },
        ))
        .await
        .unwrap();
    assert_eq!(stopped.state, RuntimeStopState::Stopped);
    assert_eq!(
        fixture.worker.calls(),
        [WorkerCall::StopLostExecution {
            workspace_id: workspace.id,
            attempt,
            thread_id: None,
        }]
    );
}

fn bind_route(fixture: &Fixture, repository: &Repository, workspace: &Workspace) {
    fixture
        .store
        .bind_remote_fixture(
            &workspace.id,
            &Placement {
                name: "fixture".into(),
                worker: uuid::Uuid::new_v4(),
                coordinator: uuid::Uuid::new_v4(),
                worktree: workspace.worktree_path.clone().unwrap(),
                common_dir: repository.git_common_dir.clone(),
            },
        )
        .unwrap();
}

fn bind(fixture: &Fixture, repository: &Repository, workspace: &Workspace) -> Attempt {
    bind_route(fixture, repository, workspace);
    register_attempt(fixture, workspace)
}

fn register_attempt(fixture: &Fixture, workspace: &Workspace) -> Attempt {
    let planned = fixture.store.plan_remote_attempt(&workspace.id).unwrap();
    let requested = fixture
        .store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    fixture
        .store
        .advance_remote_attempt(&workspace.id, requested, Stage::Registered)
        .unwrap()
}

fn params(
    fixture: &Fixture,
    workspace: &Workspace,
    expected: Option<RuntimeStopTarget>,
) -> RuntimeStopParams {
    RuntimeStopParams {
        scope: RepositoryScope::repository(fixture.source.clone()),
        workspace: workspace.id.clone(),
        expected,
    }
}

#[tokio::test]
async fn saved_remote_route_scopes_a_local_attach_even_with_the_pilot_disabled() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let remote = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    bind_route(&fixture, &repository, &remote);
    let mut local = fixture.create_params();
    local.name = "separate-local".into();
    local.operation_id = "separate-local-create".into();
    let local = fixture
        .coordinator
        .create_workspace(local)
        .await
        .unwrap()
        .workspace;
    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: local.id,
            client: None,
        })
        .await
        .unwrap();
    assert!(attached.thread_scoped);
    assert!(attached.execution_environment.is_none());
    assert!(matches!(
        attached.launch,
        WorkspaceAttachLaunch::Start { .. }
    ));
}

#[tokio::test]
async fn first_worker_jump_does_not_bind_an_unmaterialized_thread() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    bind_route(&fixture, &repository, &workspace);

    let error = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: workspace.id.clone(),
            client: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CoordinatorError::Worker(WorkerError::InvalidThreadRead(reason))
            if reason.contains("saved, idle thread")
    ));
    let saved = fixture
        .store
        .workspace_by_id(&workspace.id)
        .unwrap()
        .unwrap();
    assert!(saved.codex_thread_id.is_none());
    assert_eq!(saved.phase, WorkspacePhase::Prepared);
    assert!(
        fixture
            .coordinator
            .workspace_clients(&workspace.id)
            .is_empty()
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
async fn planned_stop_is_passive_and_requested_stop_preserves_the_worktree() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    bind_route(&fixture, &repository, &workspace);
    let planned = fixture.store.plan_remote_attempt(&workspace.id).unwrap();
    let preview = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, None))
        .await
        .unwrap();
    let calls = fixture.worker.calls();
    let result = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, Some(preview.target.clone())))
        .await
        .unwrap();
    assert_eq!(result.state, RuntimeStopState::NotDispatched);
    assert_eq!(fixture.worker.calls(), calls);
    assert_eq!(
        fixture.store.plan_remote_attempt(&workspace.id).unwrap(),
        planned
    );

    let requested = fixture
        .store
        .advance_remote_attempt(&workspace.id, planned, Stage::Requested)
        .unwrap();
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(preview.target)))
            .await
            .is_err()
    );
    let preview = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, None))
        .await
        .unwrap();
    let result = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, Some(preview.target)))
        .await
        .unwrap();
    assert_eq!(result.state, RuntimeStopState::Stopped);
    assert!(
        fixture
            .worker
            .calls()
            .contains(&WorkerCall::StopLostExecution {
                workspace_id: workspace.id.clone(),
                attempt: requested,
                thread_id: None,
            })
    );
    assert!(workspace.worktree_path.as_ref().unwrap().is_dir());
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
async fn missing_worktree_does_not_complete_interrupted_close_without_a_stop() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let old = bind(&fixture, &repository, &workspace);
    let path = workspace.worktree_path.as_ref().unwrap();
    let head = git_output(path, &["rev-parse", "HEAD"]);
    fixture
        .store
        .begin_workspace_close(&workspace.id, &head, false)
        .unwrap();
    // Only the disposable Git fixture loses its checkout; no fake stop yet.
    run_git(
        &fixture.source,
        &["worktree", "remove", "--", path.to_str().unwrap()],
    );
    assert_eq!(fixture.coordinator.recover_workspace_retirements().await, 0);
    assert_eq!(
        fixture
            .store
            .workspace_by_id(&workspace.id)
            .unwrap()
            .unwrap()
            .availability,
        WorkspaceAvailability::Closing
    );
    let preview = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, None))
        .await
        .unwrap();
    assert!(matches!(
        preview.target,
        RuntimeStopTarget::Worker {
            stage: Stage::Registered,
            ..
        }
    ));
    fixture
        .store
        .advance_remote_attempt(&workspace.id, old, Stage::Stopped)
        .unwrap();
    assert_eq!(fixture.coordinator.recover_workspace_retirements().await, 1);
    assert_eq!(
        fixture
            .store
            .workspace_by_id(&workspace.id)
            .unwrap()
            .unwrap()
            .availability,
        WorkspaceAvailability::Closed
    );
}

#[tokio::test]
async fn runtime_stop_preview_is_passive_and_an_old_review_cannot_stop_a_replacement() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let old = bind(&fixture, &repository, &workspace);
    let calls = fixture.worker.calls();
    let preview = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, None))
        .await
        .unwrap();
    assert_eq!(preview.state, RuntimeStopState::Preview);
    assert!(matches!(
        preview.target,
        RuntimeStopTarget::Worker { generation, .. } if generation == old.generation
    ));
    assert_eq!(fixture.worker.calls(), calls);
    fixture
        .store
        .advance_remote_attempt(&workspace.id, old, Stage::Stopped)
        .unwrap();
    let replacement = register_attempt(&fixture, &workspace);
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(preview.target)))
            .await
            .is_err()
    );
    assert_eq!(fixture.worker.calls(), calls);
    assert_eq!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .unwrap()
            .attempt,
        Some(replacement)
    );
}

#[tokio::test]
async fn runtime_stop_preserves_scope_and_blocks_a_tui_or_active_native_turn() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let attachment = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: workspace.id.clone(),
            client: None,
        })
        .await
        .unwrap();
    let WorkspaceAttachLaunch::Resume { lease_id, .. } = attachment.launch else {
        panic!("expected resume");
    };
    let attempt = bind(&fixture, &repository, &workspace);
    let target = RuntimeStopTarget::Worker {
        workspace_id: workspace.id.clone(),
        generation: attempt.generation,
        ticket: attempt.ticket,
        stage: attempt.stage,
    };
    let other = Fixture::new(FakeWorker::default());
    fixture
        .coordinator
        .register_repository(RepositoryRegisterParams {
            path: other.source.clone(),
        })
        .await
        .unwrap();
    let mut wrong_scope = params(&fixture, &workspace, Some(target.clone()));
    wrong_scope.scope = RepositoryScope::repository(other.source.clone());
    assert!(matches!(
        fixture.coordinator.stop_lost_runtime(wrong_scope).await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    assert!(matches!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(target.clone())))
            .await,
        Err(CoordinatorError::WorkspaceAttachInProgress)
    ));
    fixture
        .coordinator
        .release_workspace_attach(WorkspaceAttachReleaseParams {
            workspace_id: workspace.id.clone(),
            lease_id,
        })
        .unwrap();
    fixture.worker.set_native_status(
        workspace.codex_thread_id.as_deref().unwrap(),
        CodexThreadStatus::Active {
            active_flags: vec![],
        },
    );
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(target)))
            .await
            .is_err()
    );
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .any(|call| matches!(call, WorkerCall::StopLostExecution { .. }))
    );
}

#[tokio::test]
async fn a_confirmed_stop_with_stale_terminals_blocks_activation_until_cleanup() {
    let fixture = Fixture::new(FakeWorker {
        lost_stop_cleanup_pending: true,
        ..FakeWorker::default()
    });
    let repository = fixture.register().await;
    let workspace = fixture
        .create_and_materialize(fixture.create_params())
        .await;
    let old = bind(&fixture, &repository, &workspace);
    let stopped = fixture
        .store
        .advance_remote_attempt(&workspace.id, old, Stage::Stopped)
        .unwrap();
    let thread = workspace.codex_thread_id.as_deref().unwrap();
    fixture.worker.set_background_terminals(thread, 1);
    let result = fixture
        .coordinator
        .stop_lost_runtime(params(
            &fixture,
            &workspace,
            Some(RuntimeStopTarget::Worker {
                workspace_id: workspace.id.clone(),
                generation: stopped.generation,
                ticket: stopped.ticket,
                stage: stopped.stage,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(result.state, RuntimeStopState::StoppedCleanupPending);
    assert!(
        fixture
            .worker
            .calls()
            .contains(&WorkerCall::StopLostExecution {
                workspace_id: workspace.id.clone(),
                attempt: stopped,
                thread_id: Some(thread.to_owned())
            })
    );
    assert!(
        fixture
            .coordinator
            .ensure_workspace_thread_loaded(workspace.clone())
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .unwrap()
            .attempt,
        Some(stopped)
    );
    fixture.worker.set_background_terminals(thread, 0);
    let recovered = fixture
        .coordinator
        .ensure_workspace_thread_loaded(workspace.clone())
        .await
        .unwrap();
    assert_eq!(recovered.codex_thread_id, workspace.codex_thread_id);
}

#[tokio::test]
async fn runtime_stop_review_is_not_valid_for_another_workers_same_generation() {
    let fixture = Fixture::new(FakeWorker::default());
    let repository = fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let attempt = bind(&fixture, &repository, &workspace);
    let mut target = fixture
        .coordinator
        .stop_lost_runtime(params(&fixture, &workspace, None))
        .await
        .unwrap()
        .target;
    // Worker generations count independently. The ticket distinguishes them.
    let RuntimeStopTarget::Worker { ticket, .. } = &mut target else {
        panic!("expected worker stop");
    };
    *ticket = uuid::Uuid::new_v4();
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(target.clone())))
            .await
            .is_err()
    );
    fixture
        .store
        .advance_remote_attempt(&workspace.id, attempt, Stage::Stopped)
        .unwrap();
    assert!(
        fixture
            .coordinator
            .stop_lost_runtime(params(&fixture, &workspace, Some(target)))
            .await
            .is_err()
    );
    assert!(fixture.worker.calls().is_empty());
}
