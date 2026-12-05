use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn attempt() -> Attempt {
    Attempt {
        worker: Uuid::new_v4(),
        coordinator: Uuid::new_v4(),
        workspace: Uuid::new_v4(),
        generation: NonZeroU32::MIN,
        ticket: Uuid::new_v4(),
    }
}

fn greeting(request: &BridgeRequest, worker: Uuid) -> String {
    serde_json::to_string(&Reply {
        version: VERSION,
        id: request.id,
        worker,
        outcome: Ok(Response::BridgeReady),
    })
    .unwrap()
}

#[tokio::test]
async fn forwards_only_after_the_exact_stream_is_attested() {
    let attempt = attempt();
    let launched = Arc::new(AtomicUsize::new(0));
    let handshakes = Arc::clone(&launched);
    let bridge = Bridge::bind_with(attempt, move |request| {
        assert_eq!(request.attempt, attempt);
        handshakes.fetch_add(1, Ordering::Relaxed);
        let mut command = Command::new("/bin/sh");
        command.args([
            "-ec",
            "IFS= read -r frame; printf '%s\\n' \"$1\"; exec cat",
            "bridge-fixture",
            &greeting(request, attempt.worker),
        ]);
        command
    })
    .await
    .unwrap();
    let endpoint = bridge.address;
    assert!(endpoint.ip().is_loopback());
    for expected in 0..2 {
        assert_closed(endpoint).await;
        assert_eq!(launched.load(Ordering::Relaxed), expected);
        let grant = bridge.grant().unwrap();
        assert!(!grant.live());
        let mut local = TcpStream::connect(endpoint).await.unwrap();
        local.write_all(b"native message").await.unwrap();
        let mut bytes = [0; 14];
        timeout(Duration::from_secs(2), local.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"native message");
        assert!(grant.live());
        // Another TCP connection cannot inherit this grant (or wait behind
        // the live stream to take a future grant).
        assert_closed(endpoint).await;
        assert_eq!(launched.load(Ordering::Relaxed), expected + 1);
        local.shutdown().await.unwrap();
        wait_for_loss(&grant).await;
    }
    bridge.retire().await;
    assert!(TcpStream::connect(endpoint).await.is_err());
}

#[tokio::test]
async fn rebound_installation_never_receives_native_bytes() {
    let root = tempfile::tempdir().unwrap();
    let captured = root.path().join("captured");
    let destination = captured.clone();
    let bridge = Bridge::bind_with(attempt(), move |request| {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-ec",
                "IFS= read -r frame; printf '%s\\n' \"$1\"; exec cat > \"$2\"",
                "bridge-fixture",
                &greeting(request, Uuid::new_v4()),
            ])
            .arg(&destination);
        command
    })
    .await
    .unwrap();
    let grant = bridge.grant().unwrap();
    let mut local = TcpStream::connect(bridge.address).await.unwrap();
    local.write_all(b"synthetic bearer bytes").await.unwrap();
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(2), local.read_to_end(&mut response))
        .await
        .unwrap();
    assert!(response.is_empty());
    assert!(std::fs::read(captured).unwrap_or_default().is_empty());
    wait_for_loss(&grant).await;
    assert_closed(bridge.address).await;
}

#[tokio::test]
async fn retiring_an_active_bridge_closes_its_client_and_all_grants() {
    let attempt = attempt();
    let bridge = Bridge::bind_with(attempt, move |request| {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-ec",
            "IFS= read -r frame; printf '%s\n' \"$1\"; exec cat",
            "bridge-fixture",
            &greeting(request, attempt.worker),
        ]);
        command
    })
    .await
    .unwrap();
    let address = bridge.address;
    let grant = bridge.grant().unwrap();
    let mut local = TcpStream::connect(address).await.unwrap();
    local.write_all(b"live").await.unwrap();
    let mut received = [0; 4];
    timeout(Duration::from_secs(2), local.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&received, b"live");
    bridge.retire().await;
    wait_for_loss(&grant).await;
    assert_eq!(
        local.read_u8().await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    assert!(TcpStream::connect(address).await.is_err());
}

async fn assert_closed(address: SocketAddr) {
    let mut local = TcpStream::connect(address).await.unwrap();
    let outcome = timeout(Duration::from_secs(2), local.read_u8())
        .await
        .unwrap();
    assert!(
        matches!(outcome, Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof || error.kind() == std::io::ErrorKind::ConnectionReset)
    );
}

async fn wait_for_loss(stream: &Stream) {
    timeout(
        Duration::from_secs(2),
        wait_for_close(&mut stream.observation()),
    )
    .await
    .unwrap();
    assert!(!stream.live());
}
