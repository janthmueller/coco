use super::*;

fn request(method: &str, params: Value) -> Message {
    Message::Text(
        json!({"id":17,"method":method,"params":params})
            .to_string()
            .into(),
    )
}

#[test]
fn remote_jump_rejects_unrouted_commands_and_foreign_threads() {
    let mut filter = Connection::new(Some("pinned"), Path::new("/worktree"), false);
    for method in [
        "thread/shellCommand",
        "command/exec",
        "review/start",
        "thread/compact/start",
        "thread/start",
        "thread/fork",
        "thread/settings/update",
        "thread/goal/set",
        "fs/writeFile",
        "plugin/install",
        "thread/delete",
        "future/method",
    ] {
        let result = filter.restrict_request(&mut request(method, json!({"threadId":"pinned"})));
        let reply = message_json(&result.unwrap_err().unwrap()).unwrap();
        assert_eq!(reply["id"], 17);
        assert_eq!(reply["error"]["message"], DENIED);
    }
    for method in [
        "thread/resume",
        "thread/read",
        "thread/turns/list",
        "turn/start",
        "turn/interrupt",
    ] {
        assert!(filter.restrict_request(&mut request(method, json!({"threadId":"elsewhere","turnId":"turn","input":[{"type":"text","text":"hello"}]}))).is_err());
    }
    assert!(
        filter
            .restrict_request(&mut Message::Text("[]".into()))
            .is_err()
    );
    assert!(
        filter
            .restrict_request(&mut request(
                "turn/start",
                json!({"threadId":"pinned","input":[{"type":"localImage","path":"/elsewhere"}]})
            ))
            .is_err()
    );
    assert!(
        filter
            .restrict_request(&mut request(
                "turn/interrupt",
                json!({"threadId":"pinned","turnId":""})
            ))
            .is_err()
    );
}

#[test]
fn remote_jump_uses_coordinator_thread_and_environment_settings() {
    let mut filter = Connection::new(Some("pinned"), Path::new("/worktree"), false);
    let mut config = request(
        "config/read",
        json!({"cwd":"/elsewhere","includeLayers":true}),
    );
    filter.restrict_request(&mut config).unwrap();
    assert_eq!(
        message_json(&config).unwrap()["params"],
        json!({"cwd":"/worktree","includeLayers":true})
    );
    let mut resume = request(
        "thread/resume",
        json!({
            "threadId":"pinned", "path":"/elsewhere", "history":[], "cwd":"/outside",
            "config":{"features.goals":true}, "excludeTurns":true, "initialTurnsPage":{"limit":10}
        }),
    );
    filter.restrict_request(&mut resume).unwrap();
    assert_eq!(
        message_json(&resume).unwrap()["params"],
        json!({
            "threadId":"pinned", "excludeTurns":true, "initialTurnsPage":{"limit":10}
        })
    );
    let input = json!([{"type":"text","text":"Hello"}]);
    let mut turn = request(
        "turn/start",
        json!({
            "threadId":"pinned", "input":input, "cwd":"/elsewhere", "runtimeWorkspaceRoots":["/elsewhere"],
            "environments":[{"environmentId":"local"}], "approvalPolicy":"never", "additionalContext":{}
        }),
    );
    filter.restrict_request(&mut turn).unwrap();
    let environment = super::super::WorkspaceExecutionEnvironment {
        environment_id: "worker-generation".into(),
        cwd: "/worktree".into(),
        runtime_workspace_roots: vec!["/worktree".into()],
        remote: true,
    };
    super::super::inject_execution_environment(&mut turn, Some(&environment)).unwrap();
    assert_eq!(
        message_json(&turn).unwrap()["params"],
        json!({
            "threadId":"pinned", "input":input, "cwd":"/worktree", "runtimeWorkspaceRoots":["/worktree"],
            "environments":[{"environmentId":"worker-generation", "cwd":"/worktree", "runtimeWorkspaceRoots":["/worktree"]}]
        })
    );
}

#[tokio::test]
async fn remote_replies_require_a_matching_native_request_on_this_connection() {
    let mut filter = Connection::new(Some("pinned"), Path::new("/worktree"), false);
    let mut reply = Message::Text(
        json!({"id":17,"result":{"decision":"accept"}})
            .to_string()
            .into(),
    );
    assert!(filter.restrict_request(&mut reply).is_err());
    assert!(!filter.allow_server_frame(&request(
        "item/commandExecution/requestApproval",
        json!({"threadId":"other"})
    )));
    assert!(!filter.allow_server_frame(&request("item/tool/call", json!({"threadId":"pinned"}))));
    assert!(filter.restrict_request(&mut reply).is_err());
    assert!(filter.allow_server_frame(&request(
        "item/commandExecution/requestApproval",
        json!({"threadId":"pinned"})
    )));
    assert!(
        Connection::new(Some("pinned"), Path::new("/worktree"), false)
            .restrict_request(&mut reply)
            .is_err()
    );
    let refused = filter
        .admit(&mut reply, Some(async { false }))
        .await
        .unwrap_err()
        .unwrap();
    let warning = message_json(&refused).unwrap();
    assert_eq!(warning["method"], "warning");
    assert_eq!(warning["params"]["threadId"], "pinned");
    assert!(
        warning["params"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Reply not sent")
    );
    // Readiness does not consume a reply before the send succeeds either.
    for _ in 0..2 {
        assert!(matches!(
            filter.admit(&mut reply, Some(async { true })).await,
            Ok(Admission::PromptReply(id)) if id == 17
        ));
    }
    filter.reply_forwarded(&json!(17));
    assert!(filter.restrict_request(&mut reply).is_err());
    let foreign = Message::Text(
        json!({"method":"turn/started","params":{"threadId":"other"}})
            .to_string()
            .into(),
    );
    assert!(!filter.allow_server_frame(&foreign));
}

#[test]
fn remote_read_stays_available_but_turns_require_live_execution() {
    let mut filter = Connection::new(Some("pinned"), Path::new("/worktree"), false);
    let mut read = request("thread/read", json!({"threadId":"pinned"}));
    assert!(matches!(
        filter.restrict_request(&mut read),
        Ok(Admission::Observe)
    ));
    let mut turn = request(
        "turn/start",
        json!({"threadId":"pinned","input":[{"type":"text","text":"new work"}]}),
    );
    assert!(matches!(
        filter.restrict_request(&mut turn),
        Ok(Admission::Turn)
    ));
    assert_eq!(
        message_json(&unavailable_reply(&turn).unwrap()).unwrap()["error"]["message"],
        WORKER_UNAVAILABLE
    );
}

#[test]
fn scoped_local_start_keeps_one_checkout_and_does_not_switch_threads() {
    let mut filter = Connection::new(None, Path::new("/worktree"), true);
    let turn = |thread: &str| {
        request(
            "turn/start",
            json!({"threadId":thread,"input":[{"type":"text","text":"local work"}]}),
        )
    };
    assert!(filter.restrict_request(&mut turn("remote-thread")).is_err());
    let mut start = request(
        "thread/start",
        json!({
            "cwd":"/other-tree", "runtimeWorkspaceRoots":["/other-tree"],
            "environments":[{"environmentId":"different"}], "ephemeral":false
        }),
    );
    assert!(matches!(
        filter.restrict_request(&mut start),
        Ok(Admission::InitialStart)
    ));
    assert_eq!(
        message_json(&start).unwrap()["params"],
        json!({"cwd":"/worktree","ephemeral":false})
    );
    assert!(filter.restrict_request(&mut start).is_err());

    filter.bind_started_thread("local-thread");
    assert!(matches!(
        filter.restrict_request(&mut turn("local-thread")),
        Ok(Admission::Turn)
    ));
    assert!(filter.restrict_request(&mut turn("remote-thread")).is_err());
    assert!(
        Connection::new(None, Path::new("/worktree"), false)
            .restrict_request(&mut start)
            .is_err(),
        "reconnect after an uncertain start may not create a second thread"
    );
}
