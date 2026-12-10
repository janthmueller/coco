use super::*;
use crate::domain::transfer_stop::TransferStopIntent;
use crate::domain::workspace_transfer::{
    MoveCodexVersion, Participant, TransferIdentity, TransferRepository,
};

#[test]
fn a_scoped_reservation_survives_reopen_and_pins_repository_and_native_release() {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("move.sqlite");
    let store = Store::open(&db).unwrap();
    let repo = store
        .register_repository(&repository(Path::new("/fixture-source")))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "source");
    let transfer = Uuid::new_v4();
    let repository = TransferRepository {
        id: "repo-target".into(),
        path: "/fixture-target/repo".into(),
    };
    let mut target = TransferDestination {
        coordinator_id: Uuid::new_v4(),
        workspace_id: Uuid::new_v4(),
        repository: Some(repository.clone()),
        codex_version: MoveCodexVersion::V175,
    };
    assert!(
        store
            .reserve_transfer_source(transfer, &workspace, target.clone(), None)
            .unwrap()
    );
    drop(store);
    let store = Store::open(&db).unwrap();
    let (_, _, saved) = store
        .inspect_transfer_source(transfer, &workspace.id)
        .unwrap();
    assert_eq!(saved.target_repository.as_ref(), Some(&repository));
    assert_eq!(saved.codex_version, MoveCodexVersion::V175);
    assert_eq!(
        store
            .has_source_reservation(transfer, &workspace.id, &target)
            .unwrap(),
        Some(true)
    );
    target.codex_version = MoveCodexVersion::V171;
    assert!(matches!(
        store.has_source_reservation(transfer, &workspace.id, &target),
        Err(StoreError::WorkspaceTransferConflict)
    ));
    target.codex_version = MoveCodexVersion::V175;
    target.repository.as_mut().unwrap().path = "/fixture-target/another-checkout".into();
    assert!(
        store
            .has_source_reservation(transfer, &workspace.id, &target)
            .is_err()
    );
    target.repository = None;
    assert!(
        store
            .has_source_reservation(transfer, &workspace.id, &target)
            .is_err()
    );
}

fn seal(store: &Store) -> (TransferStopIntent, HandoffProof) {
    let repo = store
        .register_repository(&repository(Path::new("/fixture-source")))
        .unwrap();
    let workspace = ready_workspace(store, &repo.id, "source");
    let transfer = Uuid::new_v4();
    let destination = TransferDestination {
        coordinator_id: Uuid::new_v4(),
        workspace_id: Uuid::new_v4(),
        repository: None,
        codex_version: Default::default(),
    };
    store
        .reserve_transfer_source(transfer, &workspace, destination.clone(), None)
        .unwrap();
    let stop = store
        .begin_local_transfer_stop(transfer, &workspace.id, scope())
        .unwrap();
    assert!(store.cancel_stopped_transfer_source(&stop).is_err());
    store.confirm_transfer_stop(&stop).unwrap();
    let digest = [3; 32];
    store.seal_local_transfer_source(&stop, digest).unwrap();
    let proof = HandoffProof {
        identity: TransferIdentity {
            id: transfer,
            source: Participant {
                coordinator: store.transfer_authority().unwrap(),
                workspace: workspace.id,
            },
            target: Participant {
                coordinator: destination.coordinator_id,
                workspace: destination.workspace_id.to_string(),
            },
            target_repository: None,
            codex_version: destination.codex_version,
        },
        digest,
        verification_id: Uuid::new_v4(),
        mapping_id: Uuid::new_v4(),
    };
    assert!(
        store
            .committed_release_proof(transfer, &stop.workspace_id)
            .is_err()
    );
    (stop, proof)
}

#[test]
fn confirmed_cancel_and_release_have_one_authority_winner_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite");
    let store = Store::open(&path).unwrap();
    let (stop, proof) = seal(&store);
    drop(store);
    let cancel = Store::open(&path).unwrap();
    let release = Store::open(&path).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (cancelled, released) = std::thread::scope(|scope| {
        let cancellation = scope.spawn(|| {
            barrier.wait();
            cancel.cancel_stopped_transfer_source(&stop).is_ok()
        });
        barrier.wait();
        let released = release.record_source_release(&proof, stop.stop_id).is_ok();
        (cancellation.join().unwrap(), released)
    });
    assert_ne!(cancelled, released);
    let (phase, digest, _) = cancel
        .inspect_transfer_source(stop.transfer_id, &stop.workspace_id)
        .unwrap();
    assert_eq!(digest, Some(proof.digest));
    if released {
        assert_eq!(phase, SourceTransferPhase::Released);
        assert_eq!(
            release
                .committed_release_proof(stop.transfer_id, &stop.workspace_id)
                .unwrap(),
            proof
        );
        assert!(
            release
                .committed_release_proof(stop.transfer_id, "another-workspace")
                .is_err()
        );
        assert!(cancel.cancel_stopped_transfer_source(&stop).is_err());
        assert!(
            cancel
                .require_workspace_authority(&stop.workspace_id)
                .is_err()
        );
    } else {
        assert_eq!(phase, SourceTransferPhase::Cancelled);
        assert!(release.record_source_release(&proof, stop.stop_id).is_err());
        assert!(
            release
                .committed_release_proof(stop.transfer_id, &stop.workspace_id)
                .is_err()
        );
        cancel
            .require_workspace_authority(&stop.workspace_id)
            .unwrap();
    }
}
