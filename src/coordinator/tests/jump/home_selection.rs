use super::*;
use crate::domain::clients::ClientMetadata;
use crate::protocol::{
    HomeCatalogView, HomeJumpAttachParams, HomeJumpCatalogParams, HomeJumpQuery,
    HomeWorkspaceSelection,
};
use crate::store::NewThreadBinding;
use uuid::Uuid;

fn selection(generation: &str, workspace_id: Uuid) -> HomeJumpAttachParams {
    HomeJumpAttachParams {
        selection: HomeWorkspaceSelection {
            generation: generation.to_owned(),
            workspace_id,
        },
        client: ClientMetadata {
            kind: "native_tui".to_owned(),
            integration: None,
        },
    }
}

#[tokio::test]
async fn home_picker_uses_saved_branch_and_current_generation_state_only() {
    let fixture = Fixture::new(FakeWorker::default());
    let mut create = fixture.create_params();
    let WorkspaceWorktreeRequest::NewBranch { branch, .. } = &mut create.worktree else {
        panic!("expected a named branch");
    };
    *branch = Some("review/custom".into());
    let workspace = fixture
        .coordinator
        .create_workspace(create)
        .await
        .unwrap()
        .workspace;
    let coordinator = &fixture.coordinator;
    let request = HomeJumpCatalogParams {
        query: HomeJumpQuery::Name {
            name: workspace.name,
        },
        include_recency: false,
        view: HomeCatalogView::Jump,
        repository_path: None,
    };
    let read_picker = || async {
        coordinator
            .home_jump_catalog(request.clone())
            .await
            .unwrap()
            .workspaces
            .pop()
            .unwrap()
            .picker
            .unwrap()
    };
    let prepared = read_picker().await;
    assert_eq!(prepared.phase, Some(WorkspacePhase::Prepared));
    assert_eq!(prepared.branch_name.as_deref(), Some("review/custom"));

    fixture
        .store
        .bind_thread_with_event(
            &workspace.id,
            WorkspaceLifecycle::Ready,
            WorkspaceLifecycle::Ready,
            NewThreadBinding {
                thread_id: "thread".into(),
                parent_thread_id: None,
            },
            EventDraft::workspace(EventKind::AgentStarted, EventSource::Codex, json!({})),
        )
        .unwrap();
    assert_eq!(read_picker().await.phase, None);
    for (generation, expected) in [
        ("older-generation", None),
        (
            coordinator.runtime_generation.as_str(),
            Some(WorkspacePhase::WaitingForInput),
        ),
    ] {
        fixture
            .store
            .observe_thread_status_with_event(
                &workspace.id,
                CodexThreadStatus::Active {
                    active_flags: vec!["waitingOnUserInput".into()],
                },
                generation,
                EventDraft::workspace(
                    EventKind::ThreadStatusChanged,
                    EventSource::Codex,
                    json!({}),
                ),
            )
            .unwrap();
        assert_eq!(read_picker().await.phase, expected);
    }
    fixture.store.mark_thread_statuses_stale().unwrap();
    assert_eq!(read_picker().await.phase, None);
    let status = coordinator
        .home_jump_catalog(HomeJumpCatalogParams {
            view: HomeCatalogView::Status,
            ..request
        })
        .await
        .unwrap();
    assert!(status.workspaces[0].picker.is_none());
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn home_jump_never_reinterprets_a_missing_selected_uuid_as_a_name() {
    let fixture = Fixture::new(FakeWorker::default());
    let missing = Uuid::new_v4();
    let mut params = fixture.create_params();
    params.name = missing.to_string();
    let replacement = fixture
        .coordinator
        .create_workspace(params)
        .await
        .unwrap()
        .workspace;
    assert_ne!(replacement.id, missing.to_string());
    let catalog = fixture
        .coordinator
        .home_jump_catalog(HomeJumpCatalogParams {
            query: HomeJumpQuery::Name {
                name: replacement.name.clone(),
            },
            include_recency: false,
            view: HomeCatalogView::Jump,
            repository_path: None,
        })
        .await
        .unwrap();
    assert_eq!(
        catalog.workspaces[0].workspace_id.to_string(),
        replacement.id
    );
    let exact_missing = fixture
        .coordinator
        .home_jump_catalog(HomeJumpCatalogParams {
            query: HomeJumpQuery::Id {
                workspace_id: missing,
            },
            include_recency: false,
            view: HomeCatalogView::Jump,
            repository_path: None,
        })
        .await
        .unwrap();
    assert!(exact_missing.workspaces.is_empty());
    assert!(matches!(
        fixture
            .coordinator
            .home_jump_attach(selection(&catalog.generation, missing))
            .await,
        Err(CoordinatorError::WorkspaceNotFound { .. })
    ));
    assert!(fixture.worker.calls().is_empty());
}

#[tokio::test]
async fn a_home_selection_expires_when_the_daemon_generation_changes() {
    let fixture = Fixture::new(FakeWorker::default());
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let catalog = fixture
        .coordinator
        .home_jump_catalog(HomeJumpCatalogParams {
            query: HomeJumpQuery::Id {
                workspace_id: Uuid::parse_str(&workspace.id).unwrap(),
            },
            include_recency: false,
            view: HomeCatalogView::Jump,
            repository_path: None,
        })
        .await
        .unwrap();
    let selected_id = catalog.workspaces[0].workspace_id;
    let error = fixture
        .coordinator
        .home_jump_attach(selection("older-home", selected_id))
        .await
        .unwrap_err();
    assert!(
        matches!(error, CoordinatorError::InvalidParams(message) if message.contains("changed or restarted"))
    );
    assert!(fixture.worker.calls().is_empty());
    let attached = fixture
        .coordinator
        .home_jump_attach(selection(&catalog.generation, selected_id))
        .await
        .unwrap();
    assert_eq!(attached.workspace.id, workspace.id);
    assert!(matches!(
        attached.launch,
        WorkspaceAttachLaunch::Start { .. }
    ));
}
