use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use super::*;
use crate::store::tests::{ready_workspace, repository};

const SNAPSHOT: Digest = [7; 32];

struct Pair {
    _directory: tempfile::TempDir,
    source_database: PathBuf,
    target_database: PathBuf,
    move_intent: Intent,
}

impl Pair {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let source_database = directory.path().join("source.db");
        let target_database = directory.path().join("target.db");
        let source = participant(&source_database);
        let target = participant(&target_database);
        assert_ne!(source.coordinator, target.coordinator);
        Self {
            _directory: directory,
            source_database,
            target_database,
            move_intent: Intent {
                id: Uuid::new_v4(),
                source,
                target,
                target_repository: None,
                codex_version: Default::default(),
            },
        }
    }

    fn databases(&self) -> (Store, Store) {
        (
            Store::open(&self.source_database).unwrap(),
            Store::open(&self.target_database).unwrap(),
        )
    }

    fn verify_payload(&self) -> Verified {
        let (source, target) = self.databases();
        let intent = &self.move_intent;
        source.claim_transfer(intent, Side::Source).unwrap();
        target.claim_transfer(intent, Side::Target).unwrap();
        let stop = source.begin_stop(intent).unwrap();
        source.seal_source(intent, stop, SNAPSHOT).unwrap();
        target.verify_target(intent, SNAPSHOT).unwrap()
    }
}

fn participant(path: &Path) -> Participant {
    let store = Store::open(path).unwrap();
    let repo = store
        .register_repository(&repository(path.parent().unwrap()))
        .unwrap();
    let workspace = ready_workspace(&store, &repo.id, "move-fixture");
    Participant {
        coordinator: store.transfer_fixture_identity().unwrap(),
        workspace: workspace.id,
    }
}

fn held(store: &Store, participant: &Participant) {
    assert!(matches!(
        store.require_workspace_authority(&participant.workspace),
        Err(StoreError::WorkspaceTransferHeld)
    ));
}

#[test]
fn uncertain_stop_does_not_thaw_or_release_after_restart() {
    let pair = Pair::new();
    let intent = &pair.move_intent;
    let (source, target) = pair.databases();
    source.claim_transfer(intent, Side::Source).unwrap();
    target.claim_transfer(intent, Side::Target).unwrap();
    let stop = source.begin_stop(intent).unwrap();
    drop(source);
    drop(target);
    let (source, target) = pair.databases();
    held(&source, &intent.source);
    held(&target, &intent.target);
    assert_eq!(source.begin_stop(intent).unwrap(), stop);
    let verified = target.verify_target(intent, SNAPSHOT).unwrap();
    assert!(source.cancel_source(intent).is_err());
    assert!(source.release_source(&verified).is_err());
    assert!(
        source
            .seal_source(intent, Uuid::new_v4(), SNAPSHOT)
            .is_err()
    );
    source.seal_source(intent, stop, SNAPSHOT).unwrap();
    assert!(source.seal_source(intent, stop, [8; 32]).is_err());
    held(&source, &intent.source);
    held(&target, &intent.target);
}

#[test]
fn lost_release_and_activation_replies_replay_the_exact_handoff() {
    let pair = Pair::new();
    let intent = &pair.move_intent;
    let verified = pair.verify_payload();
    let (source, target) = pair.databases();
    let mut wrong = verified.clone();
    wrong.digest = [1; 32];
    assert!(source.release_source(&wrong).is_err());
    let lost = source.release_source(&verified).unwrap();
    drop(source);
    drop(target);
    let (source, target) = pair.databases();
    held(&source, &intent.source);
    held(&target, &intent.target);
    assert!(source.cancel_source(intent).is_err());
    assert_eq!(target.verify_target(intent, SNAPSHOT).unwrap(), verified);
    let receipt = source.release_source(&verified).unwrap();
    assert_eq!(receipt, lost);
    let mut wrong = receipt.clone();
    wrong.0.verification = Uuid::new_v4();
    assert!(target.activate_target(&wrong).is_err());
    wrong = receipt.clone();
    wrong.0.intent.target.workspace = Uuid::new_v4().to_string();
    assert!(target.activate_target(&wrong).is_err());
    target.activate_target(&receipt).unwrap();
    drop(source);
    drop(target);
    let (source, target) = pair.databases();
    target.activate_target(&receipt).unwrap();
    held(&source, &intent.source);
    target
        .require_workspace_authority(&intent.target.workspace)
        .unwrap();

    let next = Intent {
        id: Uuid::new_v4(),
        source: intent.target.clone(),
        target: intent.source.clone(),
        target_repository: None,
        codex_version: intent.codex_version,
    };
    target.claim_transfer(&next, Side::Source).unwrap();
    target.activate_target(&receipt).unwrap(); // old replay must not unlock a new move
    held(&target, &intent.target);
}

#[test]
fn cancelled_source_can_work_but_stale_verification_cannot_release_it() {
    let pair = Pair::new();
    let intent = &pair.move_intent;
    let verified = pair.verify_payload();
    let (source, target) = pair.databases();
    source.cancel_source(intent).unwrap();
    source.claim_transfer(intent, Side::Source).unwrap(); // lost claim reply, not a new move
    assert!(source.release_source(&verified).is_err());
    source
        .require_workspace_authority(&intent.source.workspace)
        .unwrap();
    held(&target, &intent.target);
    let next = Intent {
        id: Uuid::new_v4(),
        ..intent.clone()
    };
    source.claim_transfer(&next, Side::Source).unwrap();
    source.cancel_source(intent).unwrap(); // no effect on new hold
    held(&source, &intent.source);
    assert!(target.claim_transfer(&next, Side::Target).is_err());
}

#[test]
fn concurrent_release_and_cancel_across_connections_have_one_winner() {
    let pair = Pair::new();
    let verified = pair.verify_payload();
    let (source, target) = pair.databases();
    let second = Store::open(&pair.source_database).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let peer = barrier.clone();
    let intent = pair.move_intent.clone();
    let cancelling = std::thread::spawn(move || {
        peer.wait();
        second.cancel_source(&intent)
    });
    barrier.wait();
    let released = source.release_source(&verified);
    let cancelled = cancelling.join().unwrap();
    assert_ne!(released.is_ok(), cancelled.is_ok());
    if let Ok(release) = released {
        target.activate_target(&release).unwrap();
        held(&source, &pair.move_intent.source);
    } else {
        held(&target, &pair.move_intent.target);
        source
            .require_workspace_authority(&pair.move_intent.source.workspace)
            .unwrap();
    }
}

#[test]
fn rejects_another_coordinator_and_keeps_the_source_row() {
    let pair = Pair::new();
    let intent = &pair.move_intent;
    let (source, target) = pair.databases();
    assert!(source.claim_transfer(intent, Side::Target).is_err());
    assert!(target.claim_transfer(intent, Side::Source).is_err());
    let verified = pair.verify_payload();
    source.release_source(&verified).unwrap();
    let mut wrong = intent.clone();
    wrong.target.coordinator = Uuid::new_v4();
    assert!(source.claim_transfer(&wrong, Side::Source).is_err());
    let connection = source.lock().unwrap();
    assert!(
        connection
            .execute(
                "DELETE FROM workspaces WHERE id = ?1",
                [&intent.source.workspace]
            )
            .is_err()
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT holds_workspace FROM workspace_transfers WHERE transfer_id = ?1",
                [intent.id.to_string()],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn migration_preserves_preexisting_workspace_admission() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("v24.db");
    let workspace = participant(&database).workspace;
    let store = Store::open(&database).unwrap();
    store
        .lock()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER workspace_transfer_prevents_removal;
         DROP TABLE workspace_transfers;
         PRAGMA user_version = 24;",
        )
        .unwrap();
    drop(store);

    let store = Store::open(&database).unwrap();
    assert!(store.workspace_by_id(&workspace).unwrap().is_some());
    store.require_workspace_authority(&workspace).unwrap();
    store.hold_workspace_transfer_fixture(&workspace).unwrap();
    assert!(matches!(
        store.require_workspace_authority(&workspace),
        Err(StoreError::WorkspaceTransferHeld)
    ));
}

#[test]
fn local_stop_confirmation_binds_the_exact_saved_attempt_before_sealing() {
    use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity, SourceStop};

    let pair = Pair::new();
    let intent = &pair.move_intent;
    let (source, _) = pair.databases();
    source.claim_transfer(intent, Side::Source).unwrap();
    let node = FileIdentity {
        device: 1,
        inode: 2,
    };
    let scope = ScopeIdentity {
        kernel: KernelIdentity {
            boot: Uuid::new_v4(),
            namespace: node,
            cgroup_mount: node,
            uid: 1000,
        },
        unit: "coco-test.scope".into(),
        path: "/sys/fs/cgroup/coco-test.scope".into(),
        group: node,
        invocation: Uuid::new_v4(),
    };
    let stop = source
        .begin_local_transfer_stop(intent.id, &intent.source.workspace, scope.clone())
        .unwrap();
    assert!(
        source
            .begin_local_transfer_stop(intent.id, &intent.source.workspace, scope)
            .is_err()
    );
    assert!(source.seal_source(intent, stop.stop_id, SNAPSHOT).is_err());
    drop(source);
    let (source, _) = pair.databases();
    assert_eq!(
        source.pending_transfer_stops().unwrap().as_slice(),
        std::slice::from_ref(&stop)
    );
    let mut stale = stop.clone();
    let crate::domain::transfer_stop::StopBoundary::Home(scope) = &mut stale.boundary else {
        panic!("expected home boundary")
    };
    scope.invocation = Uuid::new_v4();
    assert!(source.confirm_transfer_stop(&stale).is_err());
    stale = stop.clone();
    stale.stop_id = Uuid::new_v4();
    assert!(source.confirm_transfer_stop(&stale).is_err());
    source.confirm_transfer_stop(&stop).unwrap();
    source.confirm_transfer_stop(&stop).unwrap();
    assert!(
        matches!(source.source_stop(intent.id, &intent.source.workspace).unwrap(), SourceStop::Confirmed(confirmed) if confirmed == stop)
    );
    assert!(source.pending_transfer_stops().unwrap().is_empty());
    source.seal_source(intent, stop.stop_id, SNAPSHOT).unwrap();
    held(&source, &intent.source);
}
