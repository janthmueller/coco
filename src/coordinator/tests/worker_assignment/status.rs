use super::*;
use crate::protocol::WorkspaceExecutionTarget;
use crate::store::WorkspaceDeletionIntent;

async fn assert_assignment(
    fixture: &Fixture,
    workspace: &Workspace,
    expected: WorkspaceExecutionTarget,
) {
    let scope = RepositoryScope::repository(&fixture.source);
    let detail = fixture
        .coordinator
        .get_workspace(WorkspaceGetParams {
            scope: scope.clone(),
            workspace: workspace.id.clone(),
            include_resources: false,
            include_clients: false,
        })
        .await
        .unwrap();
    let rows = fixture
        .coordinator
        .list_workspaces(WorkspaceListParams {
            scope,
            phases: None,
            include_activity: true,
            include_resources: false,
            include_clients: false,
        })
        .await
        .unwrap();
    assert!(detail.execution.is_none());
    assert!(detail.executor_status.is_none());
    assert_eq!(rows.len(), 1);
    assert!(rows[0].execution.is_none());
    assert_eq!(
        fixture
            .coordinator
            .observe_workspace_execution(&rows[0].workspace.id, true)
            .0,
        Some(expected)
    );
    assert_eq!(detail.workspace.phase, WorkspacePhase::Prepared);
    assert_eq!(rows[0].workspace.id, workspace.id);
    assert!(
        fixture
            .store
            .remote_route(&workspace.id)
            .unwrap()
            .is_none_or(|route| route.attempt.is_none())
    );
}

#[tokio::test]
async fn status_uses_the_current_assignment_without_probing_or_starting_the_worker() {
    let (fixture, workspace) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let worker = |name: &str| WorkspaceExecutionTarget::Worker { name: name.into() };
    let original_checks = fixture.worker.assignment.checked.lock().unwrap().len();
    assert_assignment(&fixture, &workspace, worker(FIRST)).await;
    assert_eq!(
        fixture.worker.assignment.checked.lock().unwrap().len(),
        original_checks
    );
    for (destination, execution) in [
        (Some(SECOND), worker(SECOND)),
        (None, WorkspaceExecutionTarget::Home),
    ] {
        let review = fixture
            .coordinator
            .assign_worker(request(&fixture, &workspace, destination, None))
            .await
            .unwrap();
        fixture
            .coordinator
            .assign_worker(request(
                &fixture,
                &workspace,
                destination,
                Some(review.review),
            ))
            .await
            .unwrap();
        let checks = fixture.worker.assignment.checked.lock().unwrap().len();
        assert_assignment(&fixture, &workspace, execution).await;
        assert_eq!(
            fixture.worker.assignment.checked.lock().unwrap().len(),
            checks
        );
    }
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn a_removed_workspace_in_a_status_snapshot_has_no_execution_target() {
    let (fixture, workspace) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let snapshot = fixture.store.list_workspaces(None).unwrap().pop().unwrap();
    assert_eq!(snapshot.id, workspace.id);
    assert!(matches!(
        fixture
            .coordinator
            .observe_workspace_execution(&snapshot.id, true)
            .0,
        Some(WorkspaceExecutionTarget::Worker { .. })
    ));
    fixture
        .store
        .begin_workspace_deletion(
            &workspace.id,
            WorkspaceDeletionIntent {
                delete_thread: false,
                delete_branch: false,
                discard_unretained_commits: false,
                from_open: true,
            },
            None,
        )
        .unwrap();
    fixture
        .store
        .delete_workspace_record(&workspace.id)
        .unwrap();
    assert!(
        fixture
            .store
            .workspace_by_id(&snapshot.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .coordinator
            .observe_workspace_execution(&snapshot.id, true),
        (None, None)
    );
}

#[tokio::test]
async fn remote_resources_are_opt_in_and_discard_a_replaced_attempt_without_losing_other_rows() {
    let (fixture, a) = setup(WorkerState::enabled(), Some(FIRST)).await;
    let mut create = fixture.create_params();
    create.name = "second-workspace".into();
    create.operation_id = "create-second-workspace".into();
    create.worker = Some(WorkspaceWorkerRequest::Named(FIRST.into()));
    let b = fixture
        .coordinator
        .create_workspace(create)
        .await
        .unwrap()
        .workspace;
    let a_attempt = start_attempt(&fixture, &a);
    let b_attempt = start_attempt(&fixture, &b);
    let mut rows = fixture
        .coordinator
        .list_workspaces(WorkspaceListParams {
            scope: RepositoryScope::repository(&fixture.source),
            phases: None,
            include_activity: false,
            include_resources: false,
            include_clients: false,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);

    let (requested, received) = tokio::sync::oneshot::channel();
    let (send, reply) = tokio::sync::oneshot::channel();
    *fixture.worker.remote_resource_read.lock().unwrap() =
        Some(RemoteResourceRead { requested, reply });
    let flags = |resources| WorkspaceReadFlags {
        execution: true,
        executor: true,
        resources,
    };
    fixture
        .coordinator
        .enrich_workspace_reads(
            rows.iter_mut().map(WorkspaceReadView::from).collect(),
            flags(false),
        )
        .await;
    assert!(
        fixture
            .worker
            .remote_resource_read
            .lock()
            .unwrap()
            .is_some()
    );

    let observe = fixture.coordinator.enrich_workspace_reads(
        rows.iter_mut().map(WorkspaceReadView::from).collect(),
        flags(true),
    );
    let replace_while_sampling = async {
        let targets: HashMap<_, _> = received.await.unwrap().into_iter().collect();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[&a.id].attempt, Some(a_attempt));
        assert_eq!(targets[&b.id].attempt, Some(b_attempt));
        assert_eq!(
            targets[&a.id].placement.worker,
            targets[&b.id].placement.worker
        );

        fixture
            .store
            .advance_remote_attempt(&a.id, a_attempt, Stage::Stopped)
            .unwrap();
        assert_ne!(start_attempt(&fixture, &a), a_attempt);
        let reading = |memory| {
            serde_json::from_value(serde_json::json!({
                "backend": "exec_server", "state": "running", "scope": "cgroup_v2",
                "memoryCurrentBytes": memory,
            }))
            .unwrap()
        };
        send.send(HashMap::from([
            (a.id.clone(), reading(100)),
            (b.id.clone(), reading(200)),
        ]))
        .unwrap();
    };
    tokio::join!(observe, replace_while_sampling);
    let row_a = rows.iter().find(|row| row.workspace.id == a.id).unwrap();
    let row_b = rows.iter().find(|row| row.workspace.id == b.id).unwrap();
    assert!(row_a.runtime_resources.is_none());
    assert_eq!(
        row_b
            .runtime_resources
            .as_ref()
            .unwrap()
            .memory_current_bytes,
        Some(200)
    );
    assert_eq!(row_a.execution, row_b.execution);
}
