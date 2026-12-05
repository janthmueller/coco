use std::path::Path;

use super::*;
use crate::domain::hooks::HookDeliveryState;
use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity};
use crate::domain::workspace_transfer::{
    Participant, SourceTransferPhase, TargetTransferPhase, TransferDestination, TransferIdentity,
};
use crate::store::tests::{ready_workspace, repository};

mod recovery;

#[test]
fn durable_release_and_activation_replay_without_reopening_either_hold() {
    let directory = tempfile::tempdir().unwrap();
    let source_path = directory.path().join("source.sqlite");
    let target_path = directory.path().join("target.sqlite");
    let source = Store::open(&source_path).unwrap();
    let target = Store::open(&target_path).unwrap();
    let repository_source = source
        .register_repository(&repository(Path::new("/fixture-source")))
        .unwrap();
    let repository_target = target
        .register_repository(&repository(Path::new("/fixture-target")))
        .unwrap();
    let workspace = ready_workspace(&source, &repository_source.id, "source");
    let target_workspace = Uuid::new_v4();
    let identity = TransferIdentity {
        id: Uuid::new_v4(),
        source: Participant {
            coordinator: source.transfer_authority().unwrap(),
            workspace: workspace.id.clone(),
        },
        target: Participant {
            coordinator: target.transfer_authority().unwrap(),
            workspace: target_workspace.to_string(),
        },
        target_repository: None,
    };
    source
        .reserve_transfer_source(
            identity.id,
            &workspace,
            TransferDestination {
                coordinator_id: identity.target.coordinator,
                workspace_id: target_workspace,
                repository: None,
            },
            None,
        )
        .unwrap();
    let intent = source
        .begin_local_transfer_stop(identity.id, &workspace.id, scope())
        .unwrap();
    let digest = [7; 32];
    target.claim_transfer_target(&identity, digest).unwrap();
    let verification = target
        .verify_transfer_target(&identity, digest, [8; 32])
        .unwrap();
    let proof = HandoffProof {
        identity,
        verification_id: verification,
        digest,
        mapping_id: Uuid::new_v4(),
    };
    let mapping = TargetMapping {
        id: proof.mapping_id,
        repository_id: repository_target.id,
        name: "mapped".to_owned(),
        anchor: "a".repeat(40),
        head: "b".repeat(40),
        cwd: "/fixture-target/work".into(),
        thread_id: Some(Uuid::new_v4().to_string()),
    };
    assert!(
        source
            .record_source_release(&proof, intent.stop_id)
            .is_err()
    );
    source.confirm_transfer_stop(&intent).unwrap();
    source.seal_local_transfer_source(&intent, digest).unwrap();
    target
        .claim_target_mapping(&proof, &mapping, &workspace.profile)
        .unwrap();
    assert!(target.activate_mapped_target(&proof).is_err());
    target.ready_target_mapping(&proof).unwrap();
    assert!(target.activate_mapped_target(&proof).is_err());
    release_with_parked_delivery(&source, &proof, intent.stop_id);
    drop((source, target));

    let source = Store::open(&source_path).unwrap();
    let target = Store::open(&target_path).unwrap();
    assert_eq!(source.recover_hook_deliveries().unwrap(), 0);
    assert_eq!(delivery_state(&source), HookDeliveryState::Cancelled);
    assert!(source.source_was_released(&proof).unwrap());
    source
        .record_source_release(&proof, intent.stop_id)
        .unwrap();
    let mut changed = proof.clone();
    changed.mapping_id = Uuid::new_v4();
    assert!(source.source_was_released(&changed).is_err());
    let mut grant = SignedHandoff {
        proof: changed,
        signature: "signed-grant-fixture".into(),
    };
    assert!(target.begin_target_adoption(&grant).is_err());
    assert!(source.require_workspace_authority(&workspace.id).is_err());
    assert_eq!(
        source
            .committed_release_proof(proof.identity.id, &workspace.id)
            .unwrap(),
        proof
    );
    grant.proof = proof.clone();

    check_activation_after_grant_restart(target, &target_path, &grant);
}

fn check_activation_after_grant_restart(target: Store, path: &Path, grant: &SignedHandoff) {
    let proof = &grant.proof;
    let transfer = proof.identity.id;
    let id = &proof.identity.target.workspace;
    let cancellation = crate::domain::workspace_transfer::CancellationProof {
        identity: proof.identity.clone(),
        digest: proof.digest,
    };
    assert_eq!(
        target.inspect_transfer_target(transfer).unwrap().phase,
        TargetTransferPhase::Ready
    );
    // Upgrade a v29 adoption interrupted before it could save its grant.
    target
        .lock()
        .unwrap()
        .execute_batch(
            "UPDATE workspace_transfer_mappings SET adoption_started = 1;
         ALTER TABLE workspace_transfer_mappings DROP COLUMN release_grant;
         PRAGMA user_version = 29;",
        )
        .unwrap();
    drop(target);
    let target = Store::open(path).unwrap();
    let legacy = target.inspect_transfer_target(transfer).unwrap();
    assert_eq!(legacy.phase, TargetTransferPhase::Adopting);
    assert!(!legacy.has_saved_grant);
    assert!(target.cancel_transfer_target(&cancellation).is_err());
    assert!(target.activate_mapped_target(proof).is_err());
    target.begin_target_adoption(grant).unwrap();
    drop(target);
    let target = Store::open(path).unwrap();
    let saved = target.mapped_transfer(transfer).unwrap().unwrap();
    assert_eq!(saved.release_grant.as_ref(), Some(grant));
    assert_eq!(
        target.inspect_transfer_target(transfer).unwrap().phase,
        TargetTransferPhase::Adopting
    );
    assert!(target.require_workspace_authority(id).is_err());
    let mut different = grant.clone();
    different.signature = "different-signature".into();
    assert!(target.begin_target_adoption(&different).is_err());
    target.begin_target_adoption(grant).unwrap();
    target.activate_mapped_target(proof).unwrap();
    assert!(target.cancel_transfer_target(&cancellation).is_err());
    assert_eq!(
        target.inspect_transfer_target(transfer).unwrap().phase,
        TargetTransferPhase::Active
    );
    target.require_workspace_authority(id).unwrap();
    target.hold_workspace_transfer_fixture(id).unwrap();
    target.activate_mapped_target(proof).unwrap();
    assert!(target.require_workspace_authority(id).is_err());
}

fn release_with_parked_delivery(source: &Store, proof: &HandoffProof, stop: Uuid) {
    // Model a delivery queued before the source was held. A failed release
    // must keep it parked; a committed release must end it exactly once.
    source.lock().unwrap().execute_batch(
        "INSERT INTO hook_events(id, kind, repository_id, workspace_id, occurred_at_ms, body_json)
         SELECT 'held-hook-event', 'signal.emitted', repository_id, workspace_id, 1, '{}'
         FROM workspace_transfers t JOIN workspaces w ON w.id = t.workspace_id
         WHERE t.phase = 'source_sealed';
         INSERT INTO hook_deliveries(id, event_id, hook_id, definition_hash, state,
                                    next_attempt_at_ms, created_at_ms)
         VALUES ('held-delivery', 'held-hook-event', 'notify', 'hash', 'pending', 1, 1);",
    ).unwrap();
    assert!(source.record_source_release(proof, Uuid::new_v4()).is_err());
    assert_eq!(delivery_state(source), HookDeliveryState::Pending);
    assert!(source.claim_hook_delivery(i64::MAX).unwrap().is_none());
    source.record_source_release(proof, stop).unwrap();
    assert_eq!(delivery_state(source), HookDeliveryState::Cancelled);

    // Model the queue left by a release in the previous schema version.
    source.lock().unwrap().execute_batch(
        "UPDATE hook_deliveries SET state = 'pending', next_attempt_at_ms = 1, finished_at_ms = NULL
         WHERE id = 'held-delivery';",
    ).unwrap();
    assert!(source.claim_hook_delivery(i64::MAX).unwrap().is_none());
}

fn delivery_state(store: &Store) -> HookDeliveryState {
    store.list_hook_deliveries(1).unwrap()[0].state
}

fn scope() -> ScopeIdentity {
    let identity = FileIdentity {
        device: 1,
        inode: 2,
    };
    ScopeIdentity {
        kernel: KernelIdentity {
            boot: Uuid::new_v4(),
            namespace: identity,
            cgroup_mount: identity,
            uid: 1000,
        },
        unit: "test.scope".into(),
        path: "/sys/fs/cgroup/test.scope".into(),
        group: identity,
        invocation: Uuid::new_v4(),
    }
}
