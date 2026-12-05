use super::*;

fn request() -> Request {
    Request {
        source_id: Uuid::new_v4(),
        workspace: "verify/fixture".into(),
        destination: "homelab".into(),
        transfer_id: Some(Uuid::new_v4()),
        repository: None,
        target_repository: None,
        action: Action::Start {
            target_id: Uuid::new_v4(),
            anchor: None,
        },
    }
}

#[test]
fn ssh_grant_is_the_only_repository_and_transfer_input_is_checked() {
    let allowed = Path::new("/owned/repository");
    let mut wrong = request();
    wrong.repository = Some("/other/repository".into());
    assert!(wrong.into_move(allowed).is_err());

    let mut asserted = request();
    asserted.repository = Some(allowed.to_owned());
    let id = asserted.transfer_id;
    let source = asserted.source_id;
    let Action::Start { target_id, .. } = asserted.action else {
        panic!("expected a new move")
    };
    let (args, origin) = asserted.into_move(allowed).unwrap();
    assert_eq!(args.named_remote_destination().unwrap(), "homelab");
    assert_eq!(args.transfer_id, id);
    assert_eq!(origin.source_id, source);
    assert_eq!(origin.start_target, Some(target_id));
}

#[test]
fn accepts_existing_retry_and_cancel_but_no_client_alias_or_invalid_identity() {
    let repo = Path::new("/owned/repository");
    for action in [
        Action::Resume {
            anchor: Some("F".repeat(40)),
        },
        Action::Cancel,
    ] {
        let mut intent = request();
        intent.action = action;
        let (args, origin) = intent.into_move(repo).unwrap();
        assert_eq!(origin.start_target, None);
        assert_eq!(args.anchor, (!args.cancel).then(|| "f".repeat(40)));
    }
    for name in ["ssh.host", "-F", "local", "operator@example"] {
        let mut intent = request();
        intent.destination = name.into();
        assert!(intent.into_move(repo).is_err(), "{name}");
    }
    let mut wrong = request();
    wrong.action = Action::Start {
        target_id: wrong.source_id,
        anchor: None,
    };
    assert!(wrong.into_move(repo).is_err());
    let mut wrong = request();
    wrong.transfer_id = Some(Uuid::nil());
    assert!(wrong.into_move(repo).is_err());
    let mut wrong = request();
    wrong.action = Action::Resume {
        anchor: Some("main".into()),
    };
    assert!(wrong.into_move(repo).is_err());
}

#[test]
fn check_has_its_own_action_and_never_carries_an_operation_id() {
    let mut intent = request();
    let repo = Path::new("/owned/repository");
    let target_id = Uuid::new_v4();
    intent.action = Action::Check {
        target_id,
        anchor: None,
    };
    assert!(intent.into_move(repo).is_err());
    let mut intent = request();
    intent.action = Action::Check {
        target_id,
        anchor: Some("A".repeat(40)),
    };
    intent.transfer_id = None;
    let (args, origin) = intent.into_move(repo).unwrap();
    assert!(args.dry_run && !args.cancel && args.transfer_id.is_none());
    assert_eq!(args.anchor, Some("a".repeat(40)));
    assert_eq!(origin.start_target, Some(target_id));
    let mut start = request();
    start.transfer_id = None;
    assert!(start.into_move(repo).is_err());
}

#[tokio::test]
async fn receiver_accepts_one_typed_frame_without_trailing_input() {
    let mut frame = Vec::new();
    wire::write(&mut frame, &request()).await.unwrap();
    assert!(read_request(&mut frame.as_slice()).await.is_ok());
    frame.extend_from_slice(b"{}\n");
    assert!(read_request(&mut frame.as_slice()).await.is_err());

    let mut raw = serde_json::to_value(request()).unwrap();
    raw["transferSsh"] = serde_json::json!("caller-selected-alias");
    let mut frame = Vec::new();
    wire::write(&mut frame, &raw).await.unwrap();
    assert!(read_request(&mut frame.as_slice()).await.is_err());
}
