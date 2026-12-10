use super::*;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use uuid::Uuid;

#[cfg(unix)]
#[tokio::test]
async fn verifier_preflight_checks_the_actual_executable_again_after_replacement() {
    use crate::coordinator::WorkerRuntime as _;
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = tempfile::tempdir().unwrap();
    let binary = scratch.path().join("codex");
    let write = |version| {
        std::fs::write(&binary, format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 4\nprintf '%s\\n' 'codex-cli {version}'\n")).unwrap();
    };
    write("0.175.0");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (client, _events, _stream) = crate::codex::CodexClient::test_io_pair(4096).await;
    client.pin_test_server_version("0.175.0");
    let worker = CodexWorker::new(client, None).with_transfer_probe_binary(&binary);
    assert_eq!(
        worker.transfer_probe_version().await.unwrap(),
        MoveCodexVersion::V175
    );
    write("0.171.0");
    let error = worker.transfer_probe_version().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not match its running App Server"),
        "{error}"
    );
    write("0.175.0");
    assert_eq!(
        worker.transfer_probe_version().await.unwrap(),
        MoveCodexVersion::V175
    );
}

struct Fixture {
    home: tempfile::TempDir,
    thread: String,
    rollout: PathBuf,
}

impl Fixture {
    fn new(bytes: u64) -> Self {
        let home = tempfile::tempdir().unwrap();
        let thread = Uuid::new_v4().to_string();
        let sessions = home.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let rollout = sessions.join(format!("rollout-fixture-{thread}.jsonl"));
        // Deliberately not a readable JSONL history. Only the metadata
        // inspection can return success for this synthetic file.
        std::fs::File::create(&rollout)
            .unwrap()
            .set_len(bytes)
            .unwrap();
        Self {
            home,
            thread,
            rollout,
        }
    }

    async fn worker(&self, version: &'static str) -> (CodexWorker, tokio::task::JoinHandle<()>) {
        let (client, _events, stream) = crate::codex::CodexClient::test_io_pair(4096).await;
        client.pin_test_server_version(version);
        let thread = self.thread.clone();
        let path = self.rollout.clone();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(stream);
            let line = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "thread/read");
            assert_eq!(
                request["params"],
                json!({ "threadId": thread, "includeTurns": false })
            );
            let frame = json!({
                "id": request["id"],
                "result": { "thread": { "id": thread, "cwd": "/worktree", "path": path,
                    "status": { "type": "notLoaded" } } }
            });
            write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        });
        (CodexWorker::new(client, None), server)
    }
}

#[tokio::test]
async fn dry_run_reports_rollout_metadata_at_the_limit_without_loading_turns() {
    let fixture = Fixture::new(MAX_MOVE_ROLLOUT_BYTES);
    for version in ["0.171.0", "0.175.0"] {
        let (worker, server) = fixture.worker(version).await;
        let size = worker
            .inspect_transfer_history_size(
                &fixture.thread,
                Path::new("/worktree"),
                fixture.home.path(),
            )
            .await
            .unwrap();
        assert_eq!(size, MAX_MOVE_ROLLOUT_BYTES);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn oversized_rollout_blocks_capture_before_requesting_the_projection() {
    let bytes = MAX_MOVE_ROLLOUT_BYTES + 1;
    let fixture = Fixture::new(bytes);
    let (worker, server) = fixture.worker("0.171.0").await;
    let result = worker
        .read_transfer_history(
            &fixture.thread,
            Path::new("/worktree"),
            fixture.home.path(),
            false,
        )
        .await;
    assert!(
        matches!(result, Err(WorkerError::TransferHistoryTooLarge { actual_bytes }) if actual_bytes == bytes)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn preflight_refuses_a_history_outside_its_own_sessions_directory() {
    let fixture = Fixture::new(1);
    let other_home = tempfile::tempdir().unwrap();
    std::fs::create_dir(other_home.path().join("sessions")).unwrap();
    let (worker, server) = fixture.worker("0.171.0").await;
    let error = worker
        .inspect_transfer_history_size(&fixture.thread, Path::new("/worktree"), other_home.path())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("outside the sessions directory"));
    server.await.unwrap();
}
