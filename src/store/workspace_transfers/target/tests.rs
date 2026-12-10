use super::*;
use crate::domain::workspace_transfer::Participant;

#[test]
fn cancelled_target_refuses_staging_and_retired_ids_without_a_mapping() {
    use crate::domain::workspace_transfer::{CancellationProof, TargetTransferPhase};
    let store = Store::in_memory().unwrap();
    let target = store.transfer_authority().unwrap();
    for already_staged in [false, true] {
        let identity = TransferIdentity {
            id: Uuid::new_v4(),
            source: Participant {
                coordinator: Uuid::new_v4(),
                workspace: Uuid::new_v4().to_string(),
            },
            target: Participant {
                coordinator: target,
                workspace: Uuid::new_v4().to_string(),
            },
            target_repository: None,
            codex_version: Default::default(),
        };
        let digest = [0x11; 32];
        if already_staged {
            store.claim_transfer_target(&identity, digest).unwrap();
        }
        let proof = CancellationProof {
            identity: identity.clone(),
            digest,
        };
        assert!(store.cancel_transfer_target(&proof).unwrap().is_none());
        assert_eq!(
            store.inspect_transfer_target(identity.id).unwrap().phase,
            TargetTransferPhase::Cancelled
        );
        assert!(store.claim_transfer_target(&identity, digest).is_err());
        assert!(store.transfer_target_stage(&identity, digest).is_err());
        assert!(
            store
                .workspace_by_id(&identity.target.workspace)
                .unwrap()
                .is_none()
        );
        let mut fresh_transfer = identity;
        fresh_transfer.id = Uuid::new_v4();
        assert!(
            store
                .claim_transfer_target(&fresh_transfer, digest)
                .is_err()
        );
    }
}

#[test]
fn target_claim_is_bound_and_survives_restart_without_a_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("target.db");
    let store = Store::open(&path).unwrap();
    let mut identity = TransferIdentity {
        id: Uuid::new_v4(),
        source: Participant {
            coordinator: Uuid::new_v4(),
            workspace: Uuid::new_v4().to_string(),
        },
        target: Participant {
            coordinator: Uuid::new_v4(),
            workspace: Uuid::new_v4().to_string(),
        },
        target_repository: None,
        codex_version: Default::default(),
    };
    let digest = [0x11; 32];
    assert!(store.claim_transfer_target(&identity, digest).is_err());
    identity.target.coordinator = store.transfer_authority().unwrap();
    store.claim_transfer_target(&identity, digest).unwrap();
    assert!(store.transfer_target_stage(&identity, [0x22; 32]).is_err());
    let mut conflicting = identity.clone();
    conflicting.id = Uuid::new_v4();
    assert!(store.claim_transfer_target(&conflicting, digest).is_err());
    drop(store);
    let store = Store::open(&path).unwrap();
    assert!(matches!(
        store.transfer_target_stage(&identity, digest).unwrap(),
        Some(TargetStage::Held)
    ));
    assert!(
        store
            .workspace_by_id(&identity.target.workspace)
            .unwrap()
            .is_none()
    );
    let id = store
        .verify_transfer_target(&identity, digest, [0x33; 32])
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert!(matches!(
        store.transfer_target_stage(&identity, digest).unwrap(),
        Some(TargetStage::Verified { id: saved, copy_digest }) if saved == id && copy_digest == [0x33; 32]
    ));
    assert!(matches!(
        store.require_workspace_authority(&identity.target.workspace),
        Err(StoreError::WorkspaceTransferHeld)
    ));
    assert!(
        store
            .verify_transfer_target(&identity, digest, [0x44; 32])
            .is_err()
    );
}
