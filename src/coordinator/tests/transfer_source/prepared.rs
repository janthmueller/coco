use super::*;
use crate::domain::remote_worker::{Placement, Stage};
use crate::domain::transfer_stop::{SourceStop, StopBoundary, UnusedPlacement};
use crate::domain::workspace_transfer::MoveCodexVersion;
use crate::transfer_archive::Archive;

fn preview(source: &Source) -> LocalTransferSourceParams {
    LocalTransferSourceParams {
        transfer_id: Uuid::nil(),
        ..source.params(Action::Check { anchor: None })
    }
}

fn stop(source: &Source) -> LocalTransferStopParams {
    LocalTransferStopParams {
        scope: RepositoryScope::repository(&source.fixture.source),
        workspace: source.workspace.id.clone(),
        transfer_id: source.transfer,
    }
}

fn reopen(source: &Source) -> Coordinator {
    let store = Arc::new(Store::open(source.fixture._temp.path().join("coordinator.db")).unwrap());
    Coordinator::new(
        store,
        Git::default(),
        source.fixture.worker.clone(),
        source.fixture.worktrees.clone(),
        source.fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        "after-prepared-stop".into(),
    )
    .with_local_transfer_capture(&source.data)
}

#[tokio::test]
async fn move_version_mismatch_cannot_reserve_or_dispatch_after_restart() -> anyhow::Result<()> {
    let mut source = Source::new().await;
    source.destination.codex_version = MoveCodexVersion::V175;
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    assert!(!source.fixture.store.has_workspace_transfer_holds()?);
    assert!(!source.path().exists());

    *source.fixture.worker.transfer_version.lock().unwrap() = MoveCodexVersion::V175;
    assert_eq!(
        source.coordinator.transfer_source(source.reserve()).await?,
        Outcome::Reserved
    );
    *source.fixture.worker.transfer_version.lock().unwrap() = MoveCodexVersion::V171;
    let restored = reopen(&source);
    assert!(restored.stop_transfer_source(stop(&source)).await.is_err());
    assert!(matches!(
        restored
            .store
            .source_stop(source.transfer, &source.workspace.id)?,
        SourceStop::Held
    ));
    assert!(source.fixture.store.has_workspace_transfer_holds()?);
    assert_eq!(
        source
            .fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .dispatches,
        0
    );
    assert!(source.workspace.worktree_path.as_ref().unwrap().is_dir());
    Ok(())
}

#[tokio::test]
async fn prepared_move_seals_the_worktree_and_replays_without_native_calls() {
    let source = Source::prepared().await;
    let id = &source.workspace.id;
    let cwd = source.workspace.worktree_path.as_deref().unwrap();
    assert!(source.workspace.codex_thread_id.is_none());
    fs::write(cwd.join("payload.txt"), b"prepared work\n").unwrap();
    let store = &source.fixture.store;
    assert!(matches!(
        source
            .coordinator
            .transfer_source(preview(&source))
            .await
            .unwrap(),
        Outcome::Checked { .. }
    ));
    assert!(!store.has_workspace_transfer_holds().unwrap());
    assert!(!source.path().exists());
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Reserved
    );
    assert!(store.admit_home_execution(id, None).is_err());
    assert_eq!(
        source
            .coordinator
            .stop_transfer_source(stop(&source))
            .await
            .unwrap(),
        LocalTransferStopResult::Confirmed
    );
    let SourceStop::Confirmed(intent) = store.source_stop(source.transfer, id).unwrap() else {
        panic!("missing exact no-execution receipt");
    };
    assert!(
        matches!(intent.boundary, StopBoundary::Unused(boundary) if boundary.never_admitted == UnusedPlacement::Home)
    );
    let coordinator = reopen(&source);
    assert_eq!(
        coordinator
            .stop_transfer_source(stop(&source))
            .await
            .unwrap(),
        LocalTransferStopResult::Confirmed
    );
    assert!(matches!(
        coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        Outcome::Sealed { .. }
    ));
    let bytes = fs::read(source.path()).unwrap();
    let archive = Archive::parse(&bytes).unwrap();
    assert_eq!(archive.header.source_cwd(), Some(cwd));
    assert!(archive.header.thread_id().is_none());
    assert!(archive.rollout.is_empty());
    assert_eq!(
        archive.files["payload.txt"].as_ref().unwrap().bytes,
        b"prepared work\n"
    );
    assert!(
        source
            .fixture
            .worker
            .native_threads
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        source
            .fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .dispatches,
        0
    );
    assert_eq!(
        coordinator
            .transfer_source(source.params(Action::Cancel))
            .await
            .unwrap(),
        Outcome::Cancelled
    );
    assert!(coordinator.store.require_workspace_authority(id).is_ok());
    assert!(cwd.is_dir());
}

#[tokio::test]
async fn unused_move_keeps_a_supported_bound_conversation() {
    let mut source = Source::setup(
        FakeWorker {
            transfer_fixture: true,
            ..FakeWorker::default()
        },
        false,
    )
    .await;
    // Simulate a saved standalone conversation before executor admission.
    source.workspace = source
        .fixture
        .coordinator
        .materialize_workspace_thread(source.workspace)
        .await
        .unwrap();
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Reserved
    );
    assert_eq!(
        source
            .coordinator
            .stop_transfer_source(stop(&source))
            .await
            .unwrap(),
        LocalTransferStopResult::Confirmed
    );
    assert!(matches!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        Outcome::Sealed { .. }
    ));
    let bytes = fs::read(source.path()).unwrap();
    let archive = Archive::parse(&bytes).unwrap();
    assert_eq!(archive.header.thread_id(), Some(source.thread()));
    assert_eq!(archive.rollout, b"fixture complete native history\n");
}

#[tokio::test]
async fn prepared_move_refuses_nonportable_workspace_settings() {
    let source = Source::prepared().await;
    let store = &source.fixture.store;
    let id = &source.workspace.id;
    let mut profile = source.workspace.profile.clone();
    profile.model_override = Some("fixture-model".into());
    store.update_workspace_profile(id, &profile).unwrap();
    assert!(
        source
            .coordinator
            .transfer_source(preview(&source))
            .await
            .unwrap_err()
            .to_string()
            .contains("default profile and model")
    );
    profile.model_override = None;
    store.update_workspace_profile(id, &profile).unwrap();
    store
        .replace_workspace_resource_policy(
            id,
            0,
            &crate::domain::runtime::WorkspaceResourcePolicy {
                memory_max_bytes: Some(1024 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap_err()
            .to_string()
            .contains("resource limits")
    );
    assert!(!store.has_workspace_transfer_holds().unwrap());
}

#[tokio::test]
async fn prepared_move_does_not_infer_unused_home_execution() {
    for statement in [
        "DELETE FROM workspace_worker_assignment_state WHERE workspace_id = ?1",
        "UPDATE workspace_worker_assignment_state SET home_admitted = 1 WHERE workspace_id = ?1",
        "UPDATE workspace_worker_assignment_state SET revision = 'reassigned' WHERE workspace_id = ?1",
    ] {
        let source = Source::prepared().await;
        let store = &source.fixture.store;
        let writer =
            rusqlite::Connection::open(source.fixture._temp.path().join("coordinator.db")).unwrap();
        writer.execute(statement, [&source.workspace.id]).unwrap();
        assert!(
            store
                .unused_transfer_boundary(&source.workspace.id)
                .unwrap()
                .is_none()
        );
        assert!(
            source
                .coordinator
                .transfer_source(preview(&source))
                .await
                .is_err()
        );
        assert!(
            source
                .coordinator
                .transfer_source(source.reserve())
                .await
                .is_err()
        );
        assert!(!store.has_workspace_transfer_holds().unwrap());
    }
}

#[tokio::test]
async fn prepared_worker_move_distinguishes_planned_from_possibly_started() {
    let source = Source::prepared().await;
    let store = &source.fixture.store;
    let workspace = &source.workspace;
    let id = &workspace.id;
    let placement = Placement {
        name: "offline-worker".into(),
        worker: Uuid::new_v4(),
        coordinator: store.transfer_authority().unwrap(),
        worktree: workspace.worktree_path.clone().unwrap(),
        common_dir: store
            .repository_by_id(&workspace.repository_id)
            .unwrap()
            .unwrap()
            .git_common_dir,
    };
    store.bind_remote_fixture(id, &placement).unwrap();
    assert!(
        source
            .coordinator
            .transfer_source(preview(&source))
            .await
            .is_ok()
    );
    let planned = store.plan_remote_attempt(id).unwrap();
    assert!(
        source
            .coordinator
            .transfer_source(preview(&source))
            .await
            .is_ok()
    );
    store
        .advance_remote_attempt(id, planned, Stage::Requested)
        .unwrap();
    assert!(
        source
            .coordinator
            .transfer_source(preview(&source))
            .await
            .is_err()
    );
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    assert!(!store.has_workspace_transfer_holds().unwrap());
}
