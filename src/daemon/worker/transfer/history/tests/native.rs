use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::super::super::{MoveCodexVersion, request};
use super::super::read_seal;
use crate::codex::{CodexClient, CodexClientOptions};

const TURNS: usize = 300;
const STAMP: &str = "2026-01-05T12:00:00Z";

#[tokio::test]
#[ignore = "requires isolated Codex 0.171.0 or 0.175.0 via COCO_MOVE_TEST_CODEX_BINARY; no model"]
async fn many_short_native_turns_match_the_old_full_projection() -> Result<()> {
    let binary = PathBuf::from(
        std::env::var_os("COCO_MOVE_TEST_CODEX_BINARY").context("select the pinned fixture")?,
    );
    let version =
        std::env::var("COCO_MOVE_TEST_CODEX_VERSION").unwrap_or_else(|_| "0.171.0".into());
    ensure!(MoveCodexVersion::from_server(Some(&version)).is_some());
    ensure!(binary.is_absolute());
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().canonicalize()?;
    let home = root.join("codex");
    let environment = root.join("environment");
    let cwd = root.join("checkout");
    for path in [&home, &environment, &cwd] {
        fs::create_dir(path)?;
    }
    fs::write(
        home.join("config.toml"),
        "check_for_update_on_startup = false\n[features]\nremote_plugin = false\n",
    )?;
    let id = Uuid::new_v4().to_string();
    let size = write_rollout(&home, &cwd, &id)?;
    ensure!(size > 1024 * 1024, "fixture must use one turn per page");
    let (client, mut events) = tokio::time::timeout(
        Duration::from_secs(10),
        CodexClient::spawn(CodexClientOptions {
            codex_binary: binary,
            codex_home: Some(home),
            transfer_probe_home: Some(environment),
            worker_placement_pilot: true,
            ..Default::default()
        }),
    )
    .await??;
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let verified = async {
        ensure!(client.server_version() == Some(version.as_str()));
        // The old single reply fit the ordinary transport; do not allow
        // paging to make this valid history unmovable.
        let mut reference = request(
            &client,
            "thread/read",
            json!({"threadId": id, "includeTurns": true}),
        )
        .await?["thread"]["turns"]
            .take();
        ensure!(
            reference
                .as_array()
                .is_some_and(|turns| turns.len() == TURNS)
        );
        reference.sort_all_objects();
        let digest: [u8; 32] = Sha256::digest(serde_json::to_vec(&reference)?).into();
        let seal = read_seal(&client, &id, size).await?;
        ensure!(seal.count == TURNS && seal.digest == digest);
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let closed = client.close().await;
    drain.abort();
    verified?;
    closed?;
    Ok(())
}

fn write_rollout(home: &Path, cwd: &Path, id: &str) -> Result<u64> {
    let sessions = home.join("sessions/2026/01/05");
    fs::create_dir_all(&sessions)?;
    let path = sessions.join(format!("rollout-2026-01-05T12-00-00-{id}.jsonl"));
    let mut out = BufWriter::new(File::create_new(&path)?);
    record(
        &mut out,
        "session_meta",
        json!({
            "id": id, "session_id": id, "cwd": cwd, "timestamp": STAMP,
            "originator": "codex", "cli_version": "0.171.0", "source": "cli",
            "model_provider": "openai", "history_mode": "legacy",
        }),
    )?;
    let text = "x".repeat(2048);
    for index in 0..TURNS {
        let turn = Uuid::new_v4().to_string();
        let prompt = format!("fixture input {index}");
        record(
            &mut out,
            "event_msg",
            json!({"type": "task_started", "turn_id": turn}),
        )?;
        record(
            &mut out,
            "event_msg",
            json!({"type": "user_message", "message": prompt, "text_elements": [], "local_images": []}),
        )?;
        record(
            &mut out,
            "response_item",
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
        )?;
        record(
            &mut out,
            "event_msg",
            json!({"type": "agent_message", "message": text}),
        )?;
        record(
            &mut out,
            "event_msg",
            json!({"type": "task_complete", "turn_id": turn}),
        )?;
    }
    out.flush()?;
    Ok(path.metadata()?.len())
}

fn record(out: &mut BufWriter<File>, kind: &str, payload: Value) -> Result<()> {
    serde_json::to_writer(
        &mut *out,
        &json!({"timestamp": STAMP, "type": kind, "payload": payload}),
    )?;
    out.write_all(b"\n")?;
    Ok(())
}
