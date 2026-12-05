use super::*;
use crate::protocol::{HomeTurnStartParams, HomeWorkspaceSelection};
use uuid::Uuid;

fn selected(generation: &str, workspace_id: Uuid) -> HomeTurnStartParams {
    HomeTurnStartParams {
        selection: HomeWorkspaceSelection {
            generation: generation.to_owned(),
            workspace_id,
        },
        message: "fixture only".to_owned(),
        operation_id: format!("home-send-{workspace_id}"),
    }
}

#[tokio::test]
async fn home_send_rejects_a_stale_generation_and_does_not_resolve_ids_as_names() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let missing = Uuid::new_v4();
    let mut params = fixture.create_params();
    params.name = missing.to_string();
    let workspace = fixture
        .coordinator
        .create_workspace(params)
        .await
        .unwrap()
        .workspace;
    let id = Uuid::parse_str(&workspace.id).unwrap();

    let stale = fixture
        .coordinator
        .start_home_turn(selected("old-generation", id))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), "INVALID_PARAMS");
    assert!(stale.to_string().contains("changed or restarted"));
    let exact = fixture
        .coordinator
        .start_home_turn(selected(&fixture.coordinator.runtime_generation, missing))
        .await
        .unwrap_err();
    assert_eq!(exact.code(), "WORKSPACE_NOT_FOUND");
    let retry = fixture
        .coordinator
        .start_turn(TurnStartParams {
            scope: RepositoryScope::AllRepositories,
            workspace: missing.to_string(),
            message: "fixture only".to_owned(),
            operation_id: "scoped-retry".to_owned(),
        })
        .await
        .unwrap_err();
    assert_eq!(retry.code(), "WORKSPACE_NOT_FOUND");
    assert!(fixture.worker.calls().is_empty());
    assert!(
        fixture
            .store
            .operation_by_client_id("scoped-retry")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn home_send_rechecks_move_authority_at_dispatch() {
    let fixture = Fixture::new(FakeWorker::default());
    fixture.register().await;
    let workspace = fixture
        .coordinator
        .create_workspace(fixture.create_params())
        .await
        .unwrap()
        .workspace;
    let start = selected(
        &fixture.coordinator.runtime_generation,
        Uuid::parse_str(&workspace.id).unwrap(),
    );
    let operation = start.operation_id.clone();
    fixture
        .store
        .hold_workspace_transfer_fixture(&workspace.id)
        .unwrap();

    let error = fixture
        .coordinator
        .start_home_turn(start)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "WORKSPACE_TRANSFER_HELD");
    assert!(fixture.worker.calls().is_empty());
    assert!(
        fixture
            .store
            .operation_by_client_id(&operation)
            .unwrap()
            .is_none()
    );
}
