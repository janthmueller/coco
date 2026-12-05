use uuid::Uuid;

use crate::domain::remote_worker::{Attempt, Installation, Stage};
use crate::protocol::{
    HomeWorkspaceSelection, WorkerAssignParams, WorkerAssignTarget, WorkerAssignmentReview,
    WorkerDestination, WorkspaceWorkerRequest,
};

use super::*;

mod fork;
mod here;
mod home;
mod status;
pub(super) use home::HomeScopeFixture;

const FIRST: &str = "workstation";
const SECOND: &str = "buildbox";

#[derive(Default)]
pub(super) struct WorkerState {
    pub(super) enabled: bool,
    pub(super) workers: BTreeMap<String, Installation>,
    pub(super) checked: StdMutex<Vec<Installation>>,
    pub(super) fail_target: bool,
    pub(super) unload_unconfirmed: bool,
    pub(super) pause_unload_check: StdMutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    pub(super) home_scope: StdMutex<Option<HomeScopeFixture>>,
    record_stop: StdMutex<Option<Arc<Store>>>,
    lose_stop_reply: StdMutex<bool>,
}

impl WorkerState {
    fn enabled() -> Self {
        Self {
            enabled: true,
            workers: [FIRST, SECOND]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        Installation {
                            name: name.into(),
                            id: Uuid::new_v4(),
                        },
                    )
                })
                .collect(),
            ..Self::default()
        }
    }

    pub(super) fn complete_stop(&self, workspace: &str) -> Result<(), WorkerError> {
        if let Some(store) = self.record_stop.lock().unwrap().as_ref() {
            let attempt = store
                .remote_route(workspace)
                .unwrap()
                .unwrap()
                .attempt
                .unwrap();
            store
                .advance_remote_attempt(workspace, attempt, Stage::Stopped)
                .unwrap();
        }
        if *self.lose_stop_reply.lock().unwrap() {
            return Err(WorkerError::RuntimeStopUnconfirmed);
        }
        Ok(())
    }
}

fn request(
    fixture: &Fixture,
    workspace: &Workspace,
    worker: Option<&str>,
    reviewed: Option<WorkerAssignmentReview>,
) -> WorkerAssignParams {
    WorkerAssignParams {
        target: WorkerAssignTarget::Scoped {
            scope: RepositoryScope::repository(fixture.source.clone()),
            workspace: workspace.id.clone(),
        },
        destination: worker.map_or(WorkerDestination::Home, |name| WorkerDestination::Worker {
            name: name.into(),
        }),
        reviewed,
    }
}

async fn setup(state: WorkerState, worker: Option<&str>) -> (Fixture, Workspace) {
    let fixture = Fixture::new_persistent(FakeWorker {
        assignment: state,
        ..FakeWorker::default()
    });
    fixture.register().await;
    let mut create = fixture.create_params();
    create.worker = worker.map(|name| WorkspaceWorkerRequest::Named(name.to_owned()));
    let workspace = fixture
        .coordinator
        .create_workspace(create)
        .await
        .unwrap()
        .workspace;
    (fixture, workspace)
}

fn start_attempt(fixture: &Fixture, workspace: &Workspace) -> Attempt {
    let plan = fixture.store.plan_remote_attempt(&workspace.id).unwrap();
    let requested = fixture
        .store
        .advance_remote_attempt(&workspace.id, plan, Stage::Requested)
        .unwrap();
    fixture
        .store
        .advance_remote_attempt(&workspace.id, requested, Stage::Registered)
        .unwrap()
}

#[tokio::test]
async fn preview_is_passive_and_assignment_keeps_workspace_worktree_and_dirty_files() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    let dirty = workspace.worktree_path.as_ref().unwrap().join("kept.txt");
    fs::write(&dirty, "keep me").unwrap();
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, Some(FIRST), None))
        .await
        .unwrap();
    assert!(preview.changes && !preview.stops_runtime && preview.previous_worker.is_none());
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
    fixture
        .coordinator
        .assign_worker(request(
            &fixture,
            &workspace,
            Some(FIRST),
            Some(preview.review),
        ))
        .await
        .unwrap();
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
            .store
            .workspace_by_id(&workspace.id)
            .unwrap()
            .unwrap(),
        workspace
    );
    assert_eq!(fs::read_to_string(dirty).unwrap(), "keep me");
    assert!(
        !fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, Some(FIRST), None))
            .await
            .unwrap()
            .changes
    );
    assert_eq!(fixture.worker.assignment.checked.lock().unwrap().len(), 1);
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn old_stop_receipt_is_required_and_returning_to_home_keeps_the_exact_thread() {
    let (fixture, workspace) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let workspace = fixture
        .coordinator
        .materialize_workspace_thread(workspace)
        .await
        .unwrap();
    let thread = workspace.codex_thread_id.as_ref().unwrap();
    let attempt = start_attempt(&fixture, &workspace);
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    assert!(preview.stops_runtime);
    // The first fixture stop returns Ok without a receipt. That isn't evidence.
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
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
        Some(attempt)
    );
    assert!(fixture.worker.calls().contains(&WorkerCall::Unsubscribe {
        thread_id: thread.clone()
    }));

    *fixture.worker.assignment.record_stop.lock().unwrap() = Some(Arc::clone(&fixture.store));
    *fixture.worker.assignment.lose_stop_reply.lock().unwrap() = true;
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .unwrap()
            .attempt
            .unwrap()
            .stage,
        Stage::Stopped
    );

    // A fresh review can publish after that exact, already-confirmed stop.
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    assert!(!preview.stops_runtime);
    fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
        .await
        .unwrap();
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());
    assert_eq!(
        fixture
            .store
            .workspace_by_id(&workspace.id)
            .unwrap()
            .unwrap()
            .codex_thread_id
            .as_ref(),
        Some(thread)
    );
    assert_eq!(
        fixture
            .worker
            .calls()
            .iter()
            .filter(|call| matches!(call, WorkerCall::StopExecution { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn a_failed_destination_does_not_stop_the_current_worker() {
    let (fixture, workspace) = setup(
        WorkerState {
            fail_target: true,
            ..WorkerState::enabled()
        },
        Some(FIRST),
    )
    .await;
    let attempt = start_attempt(&fixture, &workspace);
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, Some(SECOND), None))
        .await
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(
                &fixture,
                &workspace,
                Some(SECOND),
                Some(preview.review)
            ))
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
        Some(attempt)
    );
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn stale_review_cannot_replace_a_started_home_or_a_different_destination() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, Some(FIRST), None))
        .await
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(
                &fixture,
                &workspace,
                Some(SECOND),
                Some(preview.review)
            ))
            .await
            .is_err()
    );
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, Some(FIRST), None))
        .await
        .unwrap();
    fixture
        .store
        .admit_home_execution(&workspace.id, None)
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(
                &fixture,
                &workspace,
                Some(FIRST),
                Some(preview.review)
            ))
            .await
            .is_err()
    );
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, Some(FIRST), None))
            .await
            .is_err()
    );
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn assignment_respects_explicit_repository_scope() {
    let (fixture, workspace) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let other = Fixture::new(FakeWorker::default());
    fixture
        .coordinator
        .register_repository(RepositoryRegisterParams {
            path: other.source.clone(),
        })
        .await
        .unwrap();
    let mut wrong = request(&fixture, &workspace, None, None);
    wrong.target = WorkerAssignTarget::Scoped {
        scope: RepositoryScope::repository(other.source.clone()),
        workspace: workspace.id.clone(),
    };
    assert!(matches!(
        fixture.coordinator.assign_worker(wrong).await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
}

#[tokio::test]
async fn assignment_requires_an_idle_thread_without_an_attached_tui() {
    let (fixture, workspace) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let workspace = fixture
        .coordinator
        .materialize_workspace_thread(workspace)
        .await
        .unwrap();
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
        panic!("expected resume")
    };
    let attempt = start_attempt(&fixture, &workspace);
    assert!(matches!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, None))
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
    let thread = workspace.codex_thread_id.as_deref().unwrap();
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    fixture.worker.set_native_status(
        thread,
        CodexThreadStatus::Active {
            active_flags: vec![],
        },
    );
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
            .await
            .is_err()
    );
    fixture
        .worker
        .set_native_status(thread, CodexThreadStatus::Idle);
    fixture.worker.set_background_terminals(thread, 1);
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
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
        Some(attempt)
    );
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .any(|call| matches!(call, WorkerCall::StopExecution { .. }))
    );
}

#[tokio::test]
async fn discovered_assignment_rejects_a_restarted_home_before_preview_or_apply() {
    let (fixture, workspace) = setup(WorkerState::enabled(), None).await;
    let selection = HomeWorkspaceSelection {
        generation: fixture.coordinator.runtime_generation.clone(),
        workspace_id: Uuid::parse_str(&workspace.id).unwrap(),
    };
    let build = |selection, reviewed| {
        let mut params = request(&fixture, &workspace, Some(FIRST), reviewed);
        params.target = WorkerAssignTarget::Selected { selection };
        params
    };
    let stale = HomeWorkspaceSelection {
        generation: "previous-daemon".into(),
        ..selection.clone()
    };
    let error = fixture
        .coordinator
        .assign_worker(build(stale.clone(), None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed or restarted"));
    let preview = fixture
        .coordinator
        .assign_worker(build(selection.clone(), None))
        .await
        .unwrap();
    let error = fixture
        .coordinator
        .assign_worker(build(stale, Some(preview.review)))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed or restarted"));
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert!(fixture.store.remote_route(&workspace.id).unwrap().is_none());

    let preview = fixture
        .coordinator
        .assign_worker(build(selection.clone(), None))
        .await
        .unwrap();
    fixture
        .coordinator
        .assign_worker(build(selection, Some(preview.review)))
        .await
        .unwrap();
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
async fn a_stalled_native_unload_does_not_stop_or_reassign_the_worker() {
    let (fixture, workspace) = setup(
        WorkerState {
            unload_unconfirmed: true,
            ..WorkerState::enabled()
        },
        Some(FIRST),
    )
    .await;
    let workspace = fixture
        .coordinator
        .materialize_workspace_thread(workspace)
        .await
        .unwrap();
    let attempt = start_attempt(&fixture, &workspace);
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    assert!(
        fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, None, Some(preview.review)))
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
        Some(attempt)
    );
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .any(|call| matches!(call, WorkerCall::StopExecution { .. }))
    );
}

#[tokio::test]
async fn waiting_for_codex_does_not_hold_the_repository_lock_or_authorize_a_stale_stop() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (fixture, workspace) = setup(
        WorkerState {
            pause_unload_check: StdMutex::new(Some((Arc::clone(&entered), Arc::clone(&release)))),
            ..WorkerState::enabled()
        },
        Some(FIRST),
    )
    .await;
    let workspace = fixture
        .coordinator
        .materialize_workspace_thread(workspace)
        .await
        .unwrap();
    let attempt = start_attempt(&fixture, &workspace);
    let preview = fixture
        .coordinator
        .assign_worker(request(&fixture, &workspace, None, None))
        .await
        .unwrap();
    let review = request(&fixture, &workspace, None, Some(preview.review));

    let (result, replacement) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(fixture.coordinator.assign_worker(review), async {
            entered.notified().await;
            let lock = fixture
                .coordinator
                .repository_lock(&workspace.repository_id)
                .await;
            let _guard = lock.lock().await;
            fixture
                .store
                .advance_remote_attempt(&workspace.id, attempt, Stage::Stopped)
                .unwrap();
            let replacement = start_attempt(&fixture, &workspace);
            release.notify_one();
            replacement
        })
    })
    .await
    .expect("unload observation must not hold the repository lock");
    assert!(result.is_err());
    assert_eq!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .unwrap()
            .attempt,
        Some(replacement)
    );
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .any(|call| matches!(call, WorkerCall::StopExecution { .. }))
    );
}
