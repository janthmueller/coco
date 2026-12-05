use std::sync::{Arc, Barrier};

use super::{Attempt, FenceError, Ledger, Phase};
use uuid::Uuid;

#[test]
fn worker_installation_is_pinned_and_not_synthesized_on_recovery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let ledger = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(ledger.worker());
    assert!(Ledger::provision(&path).is_err());
    assert!(matches!(
        Ledger::open(&path, Uuid::new_v4()),
        Err(FenceError::WrongWorker)
    ));
    drop(ledger);

    let vacant = root.path().join("replacement.db");
    assert!(Ledger::open(&vacant, attempt.worker).is_err());
    assert!(!vacant.exists());
    let mut replacement = Ledger::provision(&vacant).unwrap();
    assert!(matches!(
        replacement.reserve(attempt),
        Err(FenceError::WrongWorker)
    ));
    assert!(matches!(
        Ledger::open(&vacant, attempt.worker),
        Err(FenceError::WrongWorker)
    ));
}

#[test]
fn launch_requires_exact_owner_generation_ticket_and_containment() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let mut worker = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(worker.worker());
    assert!(matches!(
        worker.reserve(attempt.next()),
        Err(FenceError::WrongGeneration)
    ));
    assert_eq!(worker.reserve(attempt).unwrap(), Phase::Reserved);
    let other_owner = Attempt {
        coordinator: Uuid::new_v4(),
        ..attempt
    };
    assert!(matches!(
        worker.reserve(other_owner),
        Err(FenceError::WrongOwner)
    ));
    let other_ticket = Attempt {
        ticket: Uuid::new_v4(),
        ..attempt
    };
    assert!(matches!(
        worker.admit(other_ticket, &other_ticket.unit()),
        Err(FenceError::WrongTicket)
    ));
    assert!(matches!(
        worker.admit(attempt, &other_ticket.unit()),
        Err(FenceError::WrongScope)
    ));
    assert_eq!(worker.state(attempt).unwrap(), Phase::Reserved);

    worker.admit(attempt, &attempt.unit()).unwrap();
    drop(worker);
    let mut restored = Ledger::open(&path, attempt.worker).unwrap();
    assert_eq!(restored.reserve(attempt).unwrap(), Phase::Admitted);
    assert!(matches!(
        restored.admit(attempt, &attempt.unit()),
        Err(FenceError::Phase(Phase::Admitted))
    ));
    assert!(matches!(
        restored.reserve(attempt.next()),
        Err(FenceError::Phase(Phase::Admitted))
    ));
}

#[tokio::test]
async fn revocation_survives_failed_stop_lost_response_and_reopen() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let mut worker = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(worker.worker());
    worker.reserve(attempt).unwrap();
    assert!(matches!(
        worker
            .stop(attempt, |unit, _| async move {
                assert_eq!(unit, attempt.unit());
                anyhow::bail!("simulated lost supervisor response")
            })
            .await,
        Err(FenceError::StopUnconfirmed(_))
    ));
    drop(worker);

    let mut worker = Ledger::open(&path, attempt.worker).unwrap();
    assert_eq!(worker.state(attempt).unwrap(), Phase::Revoked);
    assert_eq!(worker.reserve(attempt).unwrap(), Phase::Revoked);
    assert!(matches!(
        worker.admit(attempt, &attempt.unit()),
        Err(FenceError::Phase(Phase::Revoked))
    ));
    assert!(matches!(
        worker.reserve(attempt.next()),
        Err(FenceError::Phase(Phase::Revoked))
    ));

    let db_path = &path;
    worker
        .stop(attempt, |unit, _| async move {
            assert_eq!(unit, attempt.unit());
            assert_eq!(
                Ledger::open(db_path, attempt.worker)
                    .unwrap()
                    .state(attempt)
                    .unwrap(),
                Phase::Revoked
            );
            Ok(())
        })
        .await
        .unwrap();
    drop(worker);
    let mut worker = Ledger::open(&path, attempt.worker).unwrap();
    assert_eq!(worker.state(attempt).unwrap(), Phase::Stopped);
    assert_eq!(worker.reserve(attempt).unwrap(), Phase::Stopped);
    assert!(matches!(
        worker.admit(attempt, &attempt.unit()),
        Err(FenceError::Phase(Phase::Stopped))
    ));
    worker
        .stop(attempt, |_, _| async {
            panic!("repeated stop ran the backend")
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn unknown_and_late_stop_cannot_address_the_current_generation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let mut worker = Ledger::provision(&path).unwrap();
    let first = Attempt::first(worker.worker());
    assert!(matches!(
        worker
            .stop(first, |_, _| async { panic!("no binding to stop") })
            .await,
        Err(FenceError::WrongGeneration)
    ));
    worker.reserve(first).unwrap();
    let next = first.next();
    assert_ne!(first.unit(), next.unit());
    let mut concurrent = Ledger::open(&path, first.worker).unwrap();
    let result = worker
        .stop(first, |unit, _| async move {
            // An old stop result arrives after a different request already proved
            // the same scope stopped and admitted the replacement.
            assert_eq!(unit, first.unit());
            concurrent
                .stop(first, |_, _| async { Ok(()) })
                .await
                .unwrap();
            assert!(matches!(
                concurrent.reserve(next.next()),
                Err(FenceError::WrongGeneration)
            ));
            concurrent.reserve(next).unwrap();
            concurrent.admit(next, &next.unit()).unwrap();
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(FenceError::WrongGeneration)));
    assert_eq!(worker.state(next).unwrap(), Phase::Admitted);
    assert!(matches!(
        worker.admit(first, &first.unit()),
        Err(FenceError::WrongGeneration)
    ));
    assert!(matches!(
        worker
            .stop(first, |_, _| async {
                panic!("old stop reached replacement")
            })
            .await,
        Err(FenceError::WrongGeneration)
    ));
}

#[test]
fn separate_connections_can_consume_one_start_ticket_only_once() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let mut worker = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(worker.worker());
    worker.reserve(attempt).unwrap();
    let ready = Arc::new(Barrier::new(2));
    let results = std::thread::scope(|scope| {
        let admissions = [0, 1].map(|_| {
            scope.spawn(|| {
                let mut worker = Ledger::open(&path, attempt.worker).unwrap();
                ready.wait();
                worker.admit(attempt, &attempt.unit())
            })
        });
        admissions.map(|thread| thread.join().unwrap())
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(FenceError::Phase(Phase::Admitted))))
            .count(),
        1
    );
}

#[tokio::test]
async fn dropping_the_stop_future_does_not_reopen_admission() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker.db");
    let mut worker = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(worker.worker());
    worker.reserve(attempt).unwrap();
    let mut stop = Box::pin(worker.stop(attempt, |_, _| std::future::pending()));
    assert!(futures_util::poll!(&mut stop).is_pending());
    drop(stop);
    drop(worker);
    let mut restarted = Ledger::open(&path, attempt.worker).unwrap();
    assert_eq!(restarted.state(attempt).unwrap(), Phase::Revoked);
    assert!(matches!(
        restarted.admit(attempt, &attempt.unit()),
        Err(FenceError::Phase(Phase::Revoked))
    ));
    assert!(matches!(
        restarted.reserve(attempt.next()),
        Err(FenceError::Phase(Phase::Revoked))
    ));
}
