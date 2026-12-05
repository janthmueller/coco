use super::*;

async fn saved_fork(worker: Option<&str>, compact: bool) -> (Fixture, Workspace, Workspace) {
    let (fixture, source) = setup(WorkerState::enabled(), None).await;
    let source = fixture
        .coordinator
        .materialize_workspace_thread(source)
        .await
        .unwrap();
    let mut params = fixture.fork_params(&source, "saved-fork", compact);
    params.worker = worker.map(|name| WorkspaceWorkerRequest::Named(name.into()));
    let fork = fixture
        .coordinator
        .create_workspace(params)
        .await
        .unwrap()
        .workspace;
    (fixture, source, fork)
}

async fn change(
    fixture: &Fixture,
    fork: &Workspace,
    worker: Option<&str>,
) -> Result<crate::protocol::WorkerAssignResult, CoordinatorError> {
    let preview = fixture
        .coordinator
        .assign_worker(request(fixture, fork, worker, None))
        .await?;
    assert!(preview.changes && preview.has_conversation);
    fixture
        .coordinator
        .assign_worker(request(fixture, fork, worker, Some(preview.review)))
        .await
}

fn route(fixture: &Fixture, fork: &Workspace) -> Route {
    fixture.store.remote_route(&fork.id).unwrap().unwrap()
}

#[tokio::test]
async fn used_fork_waits_for_exact_stop_then_resumes_without_touching_its_source() {
    let (fixture, source, fork) = saved_fork(Some(FIRST), false).await;
    let source_thread = source.codex_thread_id.as_deref().unwrap();
    let fork_thread = fork.codex_thread_id.as_deref().unwrap();
    let calls_before = fixture.worker.calls().len();
    let worktree = fork.worktree_path.as_ref().unwrap();
    fs::write(worktree.join("kept.txt"), "fork work").unwrap();
    // Capture intentionally omits the daemon subscription marker. A lost
    // release can leave this exact native thread loaded nonetheless.
    assert!(!fixture.coordinator.has_thread_subscription(fork_thread));
    fixture
        .worker
        .set_native_status(fork_thread, CodexThreadStatus::Idle);
    fixture.worker.set_native_status(
        source_thread,
        CodexThreadStatus::Active {
            active_flags: Vec::new(),
        },
    );
    let attempt = start_attempt(&fixture, &fork);

    assert!(change(&fixture, &fork, Some(SECOND)).await.is_err());
    assert_eq!(route(&fixture, &fork).attempt, Some(attempt));
    assert_eq!(route(&fixture, &fork).placement.name, FIRST);

    *fixture.worker.assignment.record_stop.lock().unwrap() = Some(Arc::clone(&fixture.store));
    let changed = change(&fixture, &fork, Some(SECOND)).await.unwrap();
    assert!(changed.stops_runtime);
    let new_route = route(&fixture, &fork);
    assert_eq!(new_route.placement.name, SECOND);
    assert!(new_route.attempt.is_none());
    let saved = fixture.store.workspace_by_id(&fork.id).unwrap().unwrap();
    assert_eq!(saved.codex_thread_id, fork.codex_thread_id);
    assert_eq!(saved.parent_thread_id, source.codex_thread_id);
    assert_eq!(saved.worktree_path, fork.worktree_path);
    assert_eq!(saved.context, fork.context);
    assert_eq!(
        fs::read_to_string(worktree.join("kept.txt")).unwrap(),
        "fork work"
    );

    let attached = fixture
        .coordinator
        .attach_workspace(WorkspaceAttachParams {
            workspace: fork.id.clone(),
            scope: RepositoryScope::repository(fixture.source.clone()),
            client: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(attached.launch, WorkspaceAttachLaunch::Resume { thread_id, .. } if thread_id == fork_thread)
    );
    assert!(
        attached
            .execution_environment
            .is_some_and(|env| env.remote && &env.cwd == worktree)
    );

    let mutations: Vec<_> = fixture
        .worker
        .calls()
        .into_iter()
        .skip(calls_before)
        .filter(|call| {
            matches!(
                call,
                WorkerCall::Unsubscribe { .. }
                    | WorkerCall::StopExecution { .. }
                    | WorkerCall::Resume { .. }
                    | WorkerCall::Fork { .. }
                    | WorkerCall::Thread { .. }
                    | WorkerCall::Turn { .. }
            )
        })
        .collect();
    assert!(
        matches!(mutations.as_slice(), [
        WorkerCall::Unsubscribe { thread_id: released },
        WorkerCall::StopExecution { workspace_id: first_stop },
        WorkerCall::StopExecution { workspace_id: confirmed_stop },
        WorkerCall::Resume { thread_id: resumed, .. },
    ] if released == fork_thread && first_stop == &fork.id && confirmed_stop == &fork.id && resumed == fork_thread),
        "{mutations:?}"
    );
    assert!(matches!(
        fixture
            .worker
            .read_thread(source_thread)
            .await
            .unwrap()
            .status,
        CodexThreadStatus::Active { .. }
    ));
}

#[tokio::test]
async fn fork_can_switch_from_unused_home_execution_and_back_without_starting_an_executor() {
    let (fixture, _, fork) = saved_fork(None, false).await;
    assert!(
        !change(&fixture, &fork, Some(FIRST))
            .await
            .unwrap()
            .stops_runtime
    );
    assert!(route(&fixture, &fork).attempt.is_none());
    assert!(!change(&fixture, &fork, None).await.unwrap().stops_runtime);
    assert!(fixture.store.remote_route(&fork.id).unwrap().is_none());
    let saved = fixture.store.workspace_by_id(&fork.id).unwrap().unwrap();
    assert_eq!(saved.codex_thread_id, fork.codex_thread_id);
    assert_eq!(saved.parent_thread_id, fork.parent_thread_id);
    assert_eq!(saved.worktree_path, fork.worktree_path);
    assert!(!fixture.worker.calls().iter().any(|call| matches!(
        call,
        WorkerCall::StopExecution { .. } | WorkerCall::Turn { .. } | WorkerCall::Resume { .. }
    )));
}

#[tokio::test]
async fn fork_with_pending_compaction_has_no_assignment_preview() {
    let (fixture, _, fork) = saved_fork(None, true).await;
    let calls_before = fixture.worker.calls();
    let error = change(&fixture, &fork, Some(FIRST)).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("finish the workspace's context compaction")
    );
    assert!(fixture.store.remote_route(&fork.id).unwrap().is_none());
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert_eq!(fixture.worker.calls(), calls_before);
}

#[tokio::test]
async fn unverified_ancestry_or_descendants_block_switch_before_touching_either_executor() {
    let (fixture, source, fork) = saved_fork(Some(FIRST), false).await;
    let attempt = start_attempt(&fixture, &fork);
    let thread = fork.codex_thread_id.as_deref().unwrap();
    let mut native = fixture.worker.read_thread(thread).await.unwrap();
    let calls_before = fixture.worker.calls().len();
    for wrong_parent in [None, Some("unrelated-source".into())] {
        native.forked_from_id = wrong_parent;
        fixture.worker.remember_native_thread(native.clone());
        let error = change(&fixture, &fork, Some(SECOND)).await.unwrap_err();
        assert!(error.to_string().contains("recorded conversation ancestry"));
    }
    native.forked_from_id = source.codex_thread_id;
    fixture.worker.remember_native_thread(native);
    fixture
        .worker
        .set_descendants(thread, &["owned-descendant"]);
    let error = change(&fixture, &fork, Some(SECOND)).await.unwrap_err();
    assert!(error.to_string().contains("native descendant threads"));
    assert_eq!(route(&fixture, &fork).attempt, Some(attempt));
    assert_eq!(route(&fixture, &fork).placement.name, FIRST);
    assert!(fixture.worker.assignment.checked.lock().unwrap().is_empty());
    assert!(
        !fixture
            .worker
            .calls()
            .iter()
            .skip(calls_before)
            .any(|call| matches!(
                call,
                WorkerCall::Unsubscribe { .. } | WorkerCall::StopExecution { .. }
            ))
    );
}
