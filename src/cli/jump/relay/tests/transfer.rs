use super::*;

#[tokio::test]
async fn local_transfer_relay_preserves_binding_on_reconnect_and_rejects_revoked_lease() {
    timeout(Duration::from_secs(5), prove_scoped_local_reconnect())
        .await
        .expect("scoped relay fixture did not finish");
}

async fn prove_scoped_local_reconnect() {
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = format!("ws://{}", upstream.local_addr().unwrap());
    let upstream = tokio::spawn(serve_two_generations(upstream));
    let temporary = tempdir().unwrap();
    let socket = temporary.path().join("cocod.sock");
    let held = Arc::new(AtomicBool::new(false));
    let server = RpcServer::bind(
        &socket,
        Arc::new(LeaseOnlyRpc {
            held: Arc::clone(&held),
            adoption_attempts: Arc::default(),
            cleanup_disarms: Arc::default(),
        }),
    )
    .await
    .unwrap();
    let (shutdown, receiver) = watch::channel(false);
    let server = tokio::spawn(server.run(receiver));
    let relay = PreparedRelay::start(
        RpcClient::new(&socket),
        "local-workspace".into(),
        "local-lease".into(),
        ThreadBinding {
            thread_id: Some("local-thread".into()),
            temporary: false,
            scope_worktree: Some(temporary.path().into()),
        },
        &endpoint,
        "test-upstream-token",
        None,
    )
    .await
    .unwrap();

    let mut first = connect(&relay).await;
    check_admission(&mut first).await;
    assert!(matches!(
        first.next().await.unwrap().unwrap(),
        Message::Close(_)
    ));
    let mut second = connect(&relay).await;
    check_admission(&mut second).await;
    held.store(true, Ordering::SeqCst);
    second
        .send(Message::Text(
            json!({
                "id":3, "method":"thread/resume", "params":{"threadId":"local-thread"}
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    assert!(!matches!(
        second.next().await,
        Some(Ok(Message::Text(_) | Message::Binary(_)))
    ));
    assert!(
        relay
            .finish()
            .await
            .unwrap_err()
            .to_string()
            .contains("renew the TUI lease")
    );
    upstream.await.unwrap();
    shutdown.send(true).unwrap();
    server.await.unwrap().unwrap();
}

async fn connect(relay: &PreparedRelay) -> WebSocketStream<TcpStream> {
    let mut request = relay.endpoint_url().into_client_request().unwrap();
    request.headers_mut().insert(
        AUTHORIZATION,
        format!("Bearer {}", relay.capability_token())
            .parse()
            .unwrap(),
    );
    let stream = TcpStream::connect(websocket_address(relay.endpoint_url()).unwrap())
        .await
        .unwrap();
    client_async_with_config(request, stream, Some(relay_websocket_config()))
        .await
        .unwrap()
        .0
}

async fn check_admission(client: &mut WebSocketStream<TcpStream>) {
    let refused = test_reply(
        client,
        json!(1),
        "thread/resume",
        json!({"threadId":"different-thread"}),
    )
    .await;
    assert_eq!(refused["error"]["code"], -32600);
    assert_eq!(
        test_request(
            client,
            json!(2),
            "thread/resume",
            json!({"threadId":"local-thread"})
        )
        .await,
        json!({"thread":{"id":"local-thread"}})
    );
}

async fn serve_two_generations(listener: TcpListener) {
    for generation in 0..2 {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let request = socket.next().await.unwrap().unwrap();
        assert_eq!(
            message_json(&request).unwrap(),
            json!({
                "id":2, "method":"thread/resume", "params":{"threadId":"local-thread"}
            })
        );
        socket
            .send(Message::Text(
                json!({
                    "id":2, "result":{"thread":{"id":"local-thread"}}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        if generation == 0 {
            socket.close(None).await.unwrap();
        } else {
            // The relay must drop the next admitted message when the daemon
            // refuses renewal, before it reaches the native socket.
            assert!(!matches!(
                socket.next().await,
                Some(Ok(Message::Text(_) | Message::Binary(_)))
            ));
        }
    }
}
