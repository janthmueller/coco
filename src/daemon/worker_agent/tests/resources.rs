use std::fs;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior};

use super::{Attempt, Ledger};
use crate::daemon::worker_agent::contract::{Rejection, Response};
use crate::daemon::worker_agent::resources::{observe, read_confirmed_cgroup};

#[test]
fn read_only_worker_ledger_and_cgroup_counters_require_the_exact_admitted_attempt() {
    let root = tempfile::tempdir().unwrap();
    let ledger_path = root.path().join("executor.db");
    let mut ledger = Ledger::provision(&ledger_path).unwrap();
    let attempt = Attempt::first(ledger.worker());
    let cgroup = root.path().join(attempt.unit());
    fs::create_dir(&cgroup).unwrap();
    for (name, value) in [
        ("cgroup.events", "populated 1\n"),
        ("cgroup.procs", "32\n33\n"),
        ("cpu.stat", "usage_usec 890000\n"),
        ("memory.current", "12582912\n"),
        ("pids.current", "5\n"),
    ] {
        fs::write(cgroup.join(name), value).unwrap();
    }
    ledger.reserve(attempt).unwrap();
    ledger.admit_in_scope(attempt, &cgroup).unwrap();
    let observed = Ledger::open_read_only(&ledger_path, attempt.worker).unwrap();
    assert!(observed.resource_cgroup(attempt).unwrap().is_none());
    ledger.publish(attempt, 8123).unwrap();
    let before = fs::read(&ledger_path).unwrap();
    assert_eq!(
        observed.resource_cgroup(attempt).unwrap().as_ref(),
        Some(&cgroup)
    );
    assert!(observed.resource_cgroup(attempt.next()).is_err());
    let sample = read_confirmed_cgroup(&observed, attempt, &cgroup).unwrap();
    assert_eq!(sample.attempt, attempt);
    assert_eq!(sample.memory_bytes, Some(12 * 1024 * 1024));
    assert_eq!(sample.cpu_usec, Some(890_000));
    assert_eq!(sample.processes, Some(2));
    assert_eq!(sample.tasks, Some(5));
    fs::remove_file(cgroup.join("memory.current")).unwrap();
    let partial = read_confirmed_cgroup(&observed, attempt, &cgroup).unwrap();
    assert_eq!(partial.memory_bytes, None);
    assert_eq!(partial.processes, Some(2));
    fs::write(cgroup.join("cgroup.events"), "populated 0\n").unwrap();
    assert!(read_confirmed_cgroup(&observed, attempt, &cgroup).is_none());
    assert_eq!(fs::read(&ledger_path).unwrap(), before);
}

#[tokio::test]
async fn worker_resource_probe_does_not_wait_for_a_locked_ledger() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("executor.db");
    let ledger = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(ledger.worker());
    let mut writer = Connection::open(&path).unwrap();
    let lock = writer
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .unwrap();

    let started = Instant::now();
    assert!(matches!(
        observe(&path, attempt.worker, vec![attempt]).await,
        Err(Rejection::WorkerUnavailable)
    ));
    // Leave scheduling headroom, but detect rusqlite's default 5 s retry.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "waited {elapsed:?}");

    lock.rollback().unwrap();
    assert!(matches!(
        observe(&path, attempt.worker, vec![attempt]).await,
        Ok(Response::ResourcesObserved { readings }) if readings.is_empty()
    ));
}
