use super::*;

fn frame() -> Request {
    Request {
        version: VERSION,
        id: Uuid::new_v4(),
        worker: Uuid::new_v4(),
        codex_version: CodexVersion::default(),
        action: Action::Hello,
    }
}

#[test]
fn only_the_new_release_extends_the_strict_legacy_frame() {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyRequest {
        version: u16,
        id: Uuid,
        worker: Uuid,
        action: Action,
    }

    let mut request = frame();
    let old = serde_json::to_value(&request).unwrap();
    let decoded: LegacyRequest = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(
        (decoded.version, decoded.id, decoded.worker),
        (request.version, request.id, request.worker)
    );
    assert!(matches!(decoded.action, Action::Hello));
    assert_eq!(
        serde_json::from_value::<Request>(old)
            .unwrap()
            .codex_version,
        CodexVersion::V171
    );
    request.codex_version = CodexVersion::V175;
    let mut new = serde_json::to_value(request).unwrap();
    assert_eq!(new["codexVersion"], "0.175.0");
    assert!(serde_json::from_value::<LegacyRequest>(new.clone()).is_err());
    assert_eq!(
        serde_json::from_value::<Request>(new.clone())
            .unwrap()
            .codex_version,
        CodexVersion::V175
    );
    new["codexVersion"] = serde_json::json!("0.175.0-alpha.1");
    assert!(serde_json::from_value::<Request>(new).is_err());
}

#[test]
fn accepts_only_an_exactly_correlated_reply() {
    let request = frame();
    let mut reply = Reply {
        version: VERSION,
        id: request.id,
        worker: request.worker,
        outcome: Ok(Response::ProvenWorker),
    };
    assert!(matches!(
        decode(&request, &serde_json::to_vec(&reply).unwrap()),
        Ok(Response::ProvenWorker)
    ));
    reply.worker = Uuid::new_v4();
    assert!(matches!(
        decode(&request, &serde_json::to_vec(&reply).unwrap()),
        Err(Error::Unconfirmed)
    ));
    reply.worker = request.worker;
    reply.id = Uuid::new_v4();
    assert!(matches!(
        decode(&request, &serde_json::to_vec(&reply).unwrap()),
        Err(Error::Unconfirmed)
    ));
    reply.id = request.id;
    reply.version += 1;
    assert!(matches!(
        decode(&request, &serde_json::to_vec(&reply).unwrap()),
        Err(Error::Unconfirmed)
    ));
    assert!(matches!(
        decode(&request, b"truncated response"),
        Err(Error::Unconfirmed)
    ));
}

#[tokio::test]
async fn written_request_with_lost_reply_is_unconfirmed_and_not_retried() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("input");
    let mut child = Command::new("/bin/sh");
    child
        .args(["-c", "cat >> \"$1\"; exit 255", "fake-ssh"])
        .arg(&log);
    let request = frame();
    let expected = serde_json::to_vec(&request).unwrap();
    assert!(matches!(
        send(&mut child, request, Duration::from_secs(2)).await,
        Err(Error::Unconfirmed)
    ));
    assert_eq!(std::fs::read(&log).unwrap(), expected);
}

#[tokio::test]
async fn bounds_output_and_timeout_without_parsing_a_partial_frame() {
    let mut oversized = Command::new("/bin/sh");
    oversized.args(["-c", "cat >/dev/null; exec head -c 20000 /dev/zero"]);
    assert!(matches!(
        send(&mut oversized, frame(), Duration::from_secs(2)).await,
        Err(Error::Unconfirmed)
    ));
    let mut stalled = Command::new("/bin/sh");
    stalled.args(["-c", "cat >/dev/null; exec sleep 30"]);
    assert!(matches!(
        send(&mut stalled, frame(), Duration::from_millis(100)).await,
        Err(Error::Unconfirmed)
    ));
}
