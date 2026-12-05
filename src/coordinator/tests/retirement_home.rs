use super::retirement::close_params;
use super::*;
use crate::protocol::{HomeLifecycleParams, LifecycleParams};

pub(super) fn pinned<T>(fixture: &Fixture, workspace: &Workspace, params: T) -> LifecycleParams<T> {
    LifecycleParams::Home(HomeLifecycleParams {
        selection: HomeWorkspaceSelection {
            generation: fixture.coordinator.runtime_generation.clone(),
            workspace_id: workspace.id.parse().unwrap(),
        },
        params,
    })
}

#[tokio::test]
async fn home_confirmation_pins_the_repository_and_daemon_through_apply() {
    let fixture = Fixture::new_persistent(FakeWorker::default());
    fixture.register().await;
    let other = Fixture::new(FakeWorker::default());
    fixture
        .coordinator
        .register_repository(RepositoryRegisterParams {
            path: other.source.clone(),
        })
        .await
        .unwrap();
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let mut params = close_params(&fixture, &workspace);
    let scope = params.scope.clone();
    params.dry_run = true;
    params.scope = RepositoryScope::repository(other.source.clone());
    assert!(matches!(
        fixture
            .coordinator
            .close_workspace(pinned(&fixture, &workspace, params.clone()))
            .await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    params.scope = scope;
    let reviewed = fixture
        .coordinator
        .close_workspace(pinned(&fixture, &workspace, params.clone()))
        .await
        .unwrap();
    params.dry_run = false;
    assert!(
        matches!(fixture.coordinator.close_workspace(pinned(&fixture, &workspace, params.clone())).await,
        Err(CoordinatorError::InvalidParams(message)) if message.contains("review"))
    );
    params.expected_plan = Some(reviewed.plan);

    let restarted = fixture.recovery_coordinator(Arc::clone(&fixture.worker), "restarted");
    assert!(
        matches!(restarted.close_workspace(pinned(&fixture, &workspace, params.clone())).await,
        Err(CoordinatorError::InvalidParams(message)) if message.contains("restarted"))
    );
    assert!(workspace.worktree_path.as_ref().unwrap().is_dir());
    assert!(
        fixture
            .coordinator
            .close_workspace(pinned(&fixture, &workspace, params))
            .await
            .unwrap()
            .applied
    );
}

#[tokio::test]
async fn missing_home_uuid_never_becomes_a_workspace_name() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let old = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let scope = RepositoryScope::repository(fixture.source.clone());
    fixture
        .coordinator
        .delete_workspace(WorkspaceDeleteParams {
            scope: scope.clone(),
            workspace: old.id.clone(),
            delete_thread: false,
            delete_branch: true,
            discard_changes: false,
            discard_unretained_commits: false,
            dry_run: false,
            expected_plan: None,
        })
        .await
        .unwrap();
    let alias = fresh_create_params(fixture.source.clone(), &old.id, "alias-for-old-id");
    let replacement = fixture
        .coordinator
        .create_workspace(alias)
        .await
        .unwrap()
        .workspace;
    fixture
        .coordinator
        .close_workspace(close_params(&fixture, &replacement))
        .await
        .unwrap();
    assert!(matches!(
        fixture
            .coordinator
            .reopen_workspace(pinned(
                &fixture,
                &old,
                WorkspaceReopenParams {
                    scope,
                    workspace: old.id.clone(),
                }
            ))
            .await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    assert!(!replacement.worktree_path.unwrap().exists());
}
