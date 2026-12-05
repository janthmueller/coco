use std::num::NonZeroU32;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

#[tokio::test]
async fn executor_status_observes_only_the_saved_attempt_and_its_existing_slot() {
    use WorkspaceExecutorStatus::{
        Connected, Disconnected, Inactive, Stopped, Unconfirmed, Unknown,
    };

    let root = tempfile::tempdir().unwrap();
    let (client, _events, _socket) = CodexClient::test_io_pair(4096).await;
    let runtime = RemoteExecutors::new(
        Arc::new(Store::in_memory().unwrap()),
        Arc::new(WorkerCatalog::parse("").unwrap()),
        client,
        root.path().to_owned(),
        true,
    );
    let id = Uuid::new_v4().to_string();
    let mut route = Route {
        placement: Placement {
            name: "test-worker".into(),
            worker: Uuid::new_v4(),
            coordinator: Uuid::new_v4(),
            worktree: root.path().join("tree"),
            common_dir: root.path().join("git"),
        },
        attempt: None,
    };
    assert_eq!(runtime.observe_executor(&id, &route), Inactive);
    let mut attempt = Attempt {
        generation: NonZeroU32::MIN,
        ticket: Uuid::new_v4(),
        witness: Uuid::new_v4(),
        stage: Stage::Planned,
    };
    for (stage, expected) in [
        (Stage::Planned, Inactive),
        (Stage::Requested, Unconfirmed),
        (Stage::Stopped, Stopped),
        (Stage::Registered, Unconfirmed),
    ] {
        attempt.stage = stage;
        route.attempt = Some(attempt);
        assert_eq!(runtime.observe_executor(&id, &route), expected);
    }
    assert!(
        runtime.0.entries.lock().await.is_empty(),
        "status allocated a slot"
    );
    let slot = runtime.0.slot(&id).await;
    let mut running = slot.running.lock().await;
    assert_eq!(runtime.observe_executor(&id, &route), Unknown);
    let (link, attestation) = tokio::sync::watch::channel(true);
    slot.publish_link(Some(ObservedLink {
        route: route.clone(),
        attestation,
    }));
    assert_eq!(runtime.observe_executor(&id, &route), Connected);
    // The operation lock remains held throughout the loss and reconnect.
    // Closing a confirmed stream, even before a lifecycle update, is visible.
    drop(link);
    assert_eq!(runtime.observe_executor(&id, &route), Disconnected);
    let (recovered, attestation) = tokio::sync::watch::channel(true);
    slot.publish_link(Some(ObservedLink {
        route: route.clone(),
        attestation,
    }));
    assert_eq!(runtime.observe_executor(&id, &route), Connected);
    // An observation from a newer assignment must not describe a stale row.
    let mut stale = route.clone();
    stale.attempt.as_mut().unwrap().ticket = Uuid::new_v4();
    assert_eq!(runtime.observe_executor(&id, &stale), Unknown);
    slot.retire(&mut running).await;
    // Intentional retirement clears old evidence even if it is still live.
    assert_eq!(runtime.observe_executor(&id, &route), Unknown);
    drop(running);
    assert_eq!(runtime.observe_executor(&id, &route), Unconfirmed);
    drop(recovered);
}

#[tokio::test]
async fn remote_registration_uses_only_the_attested_loopback_and_requires_native_ready() {
    let root = tempfile::tempdir().unwrap();
    let worker = Uuid::new_v4();
    let placement = Placement {
        name: "test-worker".into(),
        worker,
        coordinator: Uuid::new_v4(),
        worktree: root.path().join("tree"),
        common_dir: root.path().join("git"),
    };
    let catalog = WorkerCatalog::parse(&format!(
        "[workers.test-worker]\nssh='alias'\ninstallation_id='{worker}'"
    ))
    .unwrap();
    let (client, _events, socket) = CodexClient::test_io_pair(4096).await;
    let runtime = RemoteExecutors::new(
        Arc::new(Store::in_memory().unwrap()),
        Arc::new(catalog),
        client,
        root.path().to_owned(),
        true,
    );
    let id = Uuid::new_v4().to_string();
    let target = Target::new(&runtime.0, &id, &placement).unwrap();
    let attempt = Attempt {
        generation: NonZeroU32::MIN,
        ticket: Uuid::new_v4(),
        witness: Uuid::new_v4(),
        stage: Stage::Requested,
    };
    let bridge = Bridge::bind_with(target.wire_attempt(attempt), |_| {
        tokio::process::Command::new("unused-test-ssh")
    })
    .await
    .unwrap();
    let environment = WorkerExecutionEnvironment {
        environment_id: "remote-fixture".into(),
        cwd: placement.worktree.clone(),
        runtime_workspace_roots: vec![placement.worktree.clone()],
    };
    let endpoint = bridge.endpoint();
    let (reader, mut writer) = tokio::io::split(socket);
    let mut requests = BufReader::new(reader).lines();
    // The fake App Server validates the RPC contract independently from the
    // actual stream/agent tests. It must never see an SSH alias as a URL.
    let server = async {
        for method in ["environment/add", "environment/info", "environment/status"] {
            let frame: Value =
                serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(frame["method"], method);
            assert_eq!(frame["params"]["environmentId"], "remote-fixture");
            if method == "environment/add" {
                assert_eq!(frame["params"]["execServerUrl"], endpoint);
                assert_eq!(frame["params"]["authBearerToken"], "synthetic-capability");
            }
            let value = json!({"id":frame["id"],"result":{"status":"disconnected"}});
            writer
                .write_all(format!("{value}\n").as_bytes())
                .await
                .unwrap();
        }
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            target.register(&bridge, &environment, "synthetic-capability"),
            server
        )
    })
    .await
    .unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn registration_requires_attestation_even_when_native_status_says_ready() {
    let (client, _events, socket) = CodexClient::test_io_pair(4096).await;
    let attempt = wire::Attempt {
        worker: Uuid::new_v4(),
        workspace: Uuid::new_v4(),
        coordinator: Uuid::new_v4(),
        generation: NonZeroU32::MIN,
        ticket: Uuid::new_v4(),
    };
    let bridge = Bridge::bind_with(attempt, |_| panic!("probe cannot invent a socket"))
        .await
        .unwrap();
    let stream = bridge.grant().unwrap();
    let env = WorkerExecutionEnvironment {
        environment_id: "existing-environment".into(),
        cwd: PathBuf::from("/workspace"),
        runtime_workspace_roots: vec![PathBuf::from("/workspace")],
    };
    let (reader, mut writer) = tokio::io::split(socket);
    let mut requests = BufReader::new(reader).lines();
    let fake = async {
        for method in ["environment/info", "environment/status"] {
            let frame: Value =
                serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(frame["method"], method);
            assert_eq!(
                frame["params"],
                json!({"environmentId":"existing-environment"})
            );
            let reply = json!({"id":frame["id"],"result":{"status":"ready"}});
            writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            reconnect::confirm_registration(&client, &env, &stream),
            fake
        )
    })
    .await
    .unwrap();
    assert!(result.is_err());
}
