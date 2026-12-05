use super::*;
use std::sync::mpsc;

#[tokio::test]
async fn a_timed_out_mount_keeps_its_slot_until_the_operation_finishes() {
    let fs = Arc::new(Filesystem::default());
    let slot = Arc::new(Mutex::new(()));
    let (release, stalled) = mpsc::channel::<()>();
    let (started, entered) = oneshot::channel();
    let check = {
        let fs = Arc::clone(&fs);
        let slot = Arc::clone(&slot);
        tokio::spawn(async move {
            fs.check_with_deadline(&slot, Duration::from_millis(50), move || {
                started.send(()).unwrap();
                stalled.recv()?;
                Ok(())
            })
            .await
        })
    };
    entered.await.unwrap();
    assert!(
        check
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    assert_eq!(fs.checks.available_permits(), MAX_CONCURRENT - 1);
    assert!(
        fs.check::<()>(&slot, || panic!("must not overlap the timed-out operation"))
            .await
            .is_err()
    );
    assert_eq!(
        fs.check(&Arc::new(Mutex::new(())), || Ok(42))
            .await
            .unwrap(),
        42
    );
    release.send(()).unwrap();
    let _released = timeout(Duration::from_secs(1), slot.lock()).await.unwrap();
}

#[tokio::test]
async fn a_stalled_cleanup_does_not_hold_a_check_permit() {
    let fs = Filesystem::default();
    let (release, stalled) = mpsc::channel::<()>();
    let (started, entered) = oneshot::channel();
    fs.cleanup(move || {
        started.send(()).unwrap();
        stalled.recv().unwrap();
    });
    entered.await.unwrap();
    assert_eq!(fs.cleanup.available_permits(), 0);
    assert_eq!(fs.checks.available_permits(), MAX_CONCURRENT);
    assert_eq!(
        fs.check(&Arc::new(Mutex::new(())), || Ok(42))
            .await
            .unwrap(),
        42
    );
    release.send(()).unwrap();
    let _complete = timeout(Duration::from_secs(1), fs.cleanup.acquire())
        .await
        .unwrap()
        .unwrap();
}
