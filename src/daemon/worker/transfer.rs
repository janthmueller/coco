//! The exact native history adapter is intentionally versioned separately
//! from thread status projection and from stop evidence.

use std::time::Duration;

use serde_json::Value;

use super::{
    CodexThreadStatus, CodexWorker, Path, PathBuf, ThreadReadResponse, ThreadReadWire, WorkerError,
    json,
};
use crate::codex::CodexClient;
use crate::domain::workspace_transfer::{
    MAX_MOVE_ROLLOUT_BYTES, MoveCodexVersion, NativeHistorySeal, TransferHistory,
};

mod adoption;
mod history;
pub(super) mod target;
#[cfg(test)]
mod tests;

impl CodexWorker {
    pub(super) async fn inspect_transfer_history_size(
        &self,
        thread: &str,
        cwd: &Path,
        codex_home: &Path,
    ) -> Result<u64, WorkerError> {
        let saved = self.read_bound_transfer_thread(thread, cwd).await?;
        check_rollout_size(codex_home, rollout_path(&saved)?, thread).await
    }

    pub(super) async fn read_transfer_history(
        &self,
        thread: &str,
        cwd: &Path,
        codex_home: &Path,
        require_unloaded: bool,
    ) -> Result<Option<TransferHistory>, WorkerError> {
        let metadata = self.read_bound_transfer_thread(thread, cwd).await?;
        if require_unloaded && metadata.status == CodexThreadStatus::Idle {
            return Ok(None);
        }
        let size = check_rollout_size(codex_home, rollout_path(&metadata)?, thread).await?;
        let turns = history::read_seal(&self.client, thread, size).await?;
        let saved = self.read_bound_transfer_thread(thread, cwd).await?;
        if require_unloaded
            && (saved.status == CodexThreadStatus::Idle
                || self.read_native_thread_loaded(thread).await?)
        {
            return Ok(None);
        }
        if saved.path != metadata.path {
            return Err(blocked(
                "the native rollout location changed during the Move check",
            ));
        }
        let path = saved
            .path
            .ok_or_else(|| blocked("native source has no rollout"))?;
        let root = codex_home.to_owned();
        let cwd = cwd.to_owned();
        let thread = thread.to_owned();
        let name = saved.name;
        tokio::task::spawn_blocking(move || copy_history(&root, &path, &thread, &cwd, name, turns))
            .await
            .map_err(WorkerError::runtime)?
            .map(Some)
    }

    async fn read_bound_transfer_thread(
        &self,
        thread: &str,
        cwd: &Path,
    ) -> Result<ThreadReadWire, WorkerError> {
        if MoveCodexVersion::from_server(self.client.server_version()).is_none() {
            return Err(blocked(
                "source history requires a verified Codex Move release",
            ));
        }
        let response = self
            .client
            .request(
                "thread/read",
                json!({"threadId": thread, "includeTurns": false}),
            )
            .await
            .map_err(WorkerError::runtime)?;
        let response: ThreadReadResponse = serde_json::from_value(response)
            .map_err(|_| blocked("native source history metadata is invalid"))?;
        let saved = response.thread;
        if saved.id != thread || saved.cwd != cwd || saved.forked_from_id.is_some() {
            return Err(blocked(
                "native source thread has a different binding or fork dependency",
            ));
        }
        if !matches!(
            saved.status,
            CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded
        ) {
            return Err(blocked("native source thread is not quiescent"));
        }
        Ok(saved)
    }

    pub(super) async fn read_native_thread_loaded(
        &self,
        thread: &str,
    ) -> Result<bool, WorkerError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            data: Vec<String>,
            next_cursor: Option<String>,
        }
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..super::MAX_THREAD_PAGES {
            let result = self
                .client
                .request(
                    "thread/loaded/list",
                    json!({"cursor": cursor, "limit": super::THREAD_PAGE_LIMIT}),
                )
                .await
                .map_err(WorkerError::runtime)?;
            let page: Page = serde_json::from_value(result)
                .map_err(|_| blocked("native loaded-thread list is unavailable"))?;
            if page.data.iter().any(|id| id == thread) {
                return Ok(true);
            }
            let Some(next) = page.next_cursor else {
                return Ok(false);
            };
            if !seen.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }
        Err(blocked("native loaded-thread list could not be exhausted"))
    }
}

fn copy_history(
    home: &Path,
    path: &Path,
    thread: &str,
    cwd: &Path,
    name: Option<String>,
    turns: NativeHistorySeal,
) -> Result<TransferHistory, WorkerError> {
    let (sessions, relative) = bound_rollout(home, path, thread)?;
    let file = crate::transfer_files::read(&sessions, relative, MAX_MOVE_ROLLOUT_BYTES as usize)
        .map_err(WorkerError::runtime)?
        .ok_or_else(|| blocked("native source rollout disappeared"))?;
    validate_rollout(&file.bytes, thread, cwd)?;
    Ok(TransferHistory {
        name,
        sessions_relative_path: PathBuf::from(relative),
        bytes: file.bytes,
        turns,
    })
}

fn rollout_path(thread: &ThreadReadWire) -> Result<&Path, WorkerError> {
    thread
        .path
        .as_deref()
        .ok_or_else(|| blocked("native source has no rollout"))
}

async fn check_rollout_size(home: &Path, path: &Path, thread: &str) -> Result<u64, WorkerError> {
    let (home, path, thread) = (home.to_owned(), path.to_owned(), thread.to_owned());
    tokio::task::spawn_blocking(move || {
        let (sessions, relative) = bound_rollout(&home, &path, &thread)?;
        let size = crate::transfer_files::capture_file_size(&sessions, relative)
            .map_err(WorkerError::runtime)?
            .ok_or_else(|| blocked("native source rollout disappeared"))?;
        if size > MAX_MOVE_ROLLOUT_BYTES {
            return Err(WorkerError::TransferHistoryTooLarge { actual_bytes: size });
        }
        if size == 0 {
            return Err(blocked("native source rollout is empty"));
        }
        Ok(size)
    })
    .await
    .map_err(WorkerError::runtime)?
}

fn bound_rollout<'a>(
    home: &Path,
    path: &'a Path,
    thread: &str,
) -> Result<(PathBuf, &'a Path), WorkerError> {
    if uuid::Uuid::parse_str(thread).is_err() {
        return Err(blocked("native source thread ID is invalid"));
    }
    let sessions = home
        .canonicalize()
        .map_err(WorkerError::runtime)?
        .join("sessions");
    if !sessions
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(blocked("native sessions directory must not redirect"));
    }
    let relative = path
        .strip_prefix(&sessions)
        .map_err(|_| blocked("native source rollout is outside the sessions directory"))?;
    if !relative
        .file_name()
        .and_then(|segment| segment.to_str())
        .is_some_and(|name| {
            name.starts_with("rollout-") && name.ends_with(&format!("-{thread}.jsonl"))
        })
    {
        return Err(blocked(
            "native source rollout name does not match its thread",
        ));
    }
    Ok((sessions, relative))
}

fn validate_rollout(bytes: &[u8], thread: &str, cwd: &Path) -> Result<String, WorkerError> {
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return Err(blocked("native source rollout has an incomplete record"));
    };
    let mut lines = body.split(|byte| *byte == b'\n');
    let record = |line| {
        serde_json::from_slice::<serde_json::Value>(line)
            .map_err(|_| blocked("native source rollout contains an unreadable record"))
    };
    let first = record(lines.next().unwrap_or_default())?;
    let meta = &first["payload"];
    if first["type"] != "session_meta"
        || meta["id"].as_str() != Some(thread)
        || meta["cwd"].as_str().map(Path::new) != Some(cwd)
        || !meta["forked_from_id"].is_null()
        || !meta["parent_thread_id"].is_null()
        || !meta["history_base"].is_null()
    {
        return Err(blocked(
            "native rollout does not describe the standalone bound source thread",
        ));
    }
    let provider = meta["model_provider"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or_else(|| blocked("native rollout has no supported provider identity"))?;
    for line in lines {
        let row = record(line)?;
        let kind = row["type"].as_str();
        let supported = match kind {
            Some("response_item" | "turn_context" | "event_msg" | "token_usage_record") => {
                row["payload"].is_object()
            }
            // Pinned native replay uses this model-visible baseline for
            // ordinary turns. It is data, not authority to restore a runtime.
            Some("world_state") => {
                row["payload"]["full"].is_boolean() && row["payload"]["state"].is_object()
            }
            _ => false,
        };
        if !supported {
            return Err(blocked("native rollout uses an unverified record type"));
        }
    }
    Ok(provider.to_owned())
}

fn blocked(reason: &'static str) -> WorkerError {
    WorkerError::RuntimeStopBlocked(reason)
}

async fn request(
    client: &CodexClient,
    method: &'static str,
    params: Value,
) -> Result<Value, WorkerError> {
    // Native diagnostics may quote imported data; never forward them from
    // this internal copy verification boundary.
    tokio::time::timeout(Duration::from_secs(15), client.request(method, params))
        .await
        .map_err(|_| blocked("native Move verification request timed out"))?
        .map_err(|error| {
            if error.is_model_provider_mismatch() {
                blocked("native target probe could not match the recorded model provider")
            } else {
                WorkerError::InvalidResponse(method)
            }
        })
}
