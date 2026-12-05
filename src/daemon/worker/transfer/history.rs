//! Reproduce the existing canonical JSON-array seal from bounded native
//! full-item turn pages, without collecting the entire turn projection.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{blocked, request};
use crate::codex::{CodexClient, DEFAULT_MAX_MESSAGE_BYTES};
use crate::coordinator::WorkerError;
use crate::domain::workspace_transfer::{ArchivedConversation, NativeHistorySeal};

// Bound the metadata kept for duplicate detection, not the number of turns
// or the total size of their streamed content.
const TRACKING_BUDGET_BYTES: usize = DEFAULT_MAX_MESSAGE_BYTES;
const MAX_CURSOR_BYTES: usize = 4096;
const MAX_TURN_ID_BYTES: usize = 256;
const DEADLINE: Duration = Duration::from_secs(18);

pub(super) async fn read_seal(
    client: &CodexClient,
    thread: &str,
    rollout_bytes: u64,
) -> Result<NativeHistorySeal, WorkerError> {
    // Legacy Codex replays the rollout for each page. Batch small histories;
    // for larger ones, do not combine potentially large turns in one reply.
    // The existing transport still bounds each response, including one turn.
    let limit = if rollout_bytes <= 1024 * 1024 { 32 } else { 1 };
    tokio::time::timeout(
        DEADLINE,
        read_pages(thread, limit, TRACKING_BUDGET_BYTES, |params| {
            request(client, "thread/turns/list", params)
        }),
    )
    .await
    .map_err(|_| blocked("native Move history verification timed out"))?
}

pub(super) async fn require_seal(
    client: &CodexClient,
    conversation: &ArchivedConversation,
    rollout_bytes: u64,
) -> Result<(), WorkerError> {
    if read_seal(client, &conversation.id, rollout_bytes).await? != conversation.turns {
        return Err(blocked(
            "native target turns differ from the sealed source projection",
        ));
    }
    Ok(())
}

async fn read_pages<F, R>(
    thread: &str,
    limit: usize,
    mut tracking_budget: usize,
    mut read_page: F,
) -> Result<NativeHistorySeal, WorkerError>
where
    F: FnMut(Value) -> R,
    R: Future<Output = Result<Value, WorkerError>>,
{
    let mut digest = Sha256::new();
    digest.update(b"[");
    let mut count = 0;
    let mut cursor = None::<String>;
    let mut seen_cursors = HashSet::new();
    let mut seen_turns = HashSet::new();
    loop {
        let mut page = read_page(json!({
            "threadId": thread, "cursor": cursor, "limit": limit,
            "sortDirection": "asc", "itemsView": "full",
        }))
        .await?;
        let next = match page.get("nextCursor") {
            Some(Value::Null) => None,
            Some(Value::String(next))
                if !next.trim().is_empty() && next.len() <= MAX_CURSOR_BYTES =>
            {
                Some(next.clone())
            }
            _ => {
                return Err(blocked(
                    "native Move history page has no valid continuation",
                ));
            }
        };
        let turns = page
            .get_mut("data")
            .and_then(Value::as_array_mut)
            .filter(|turns| turns.len() <= limit)
            .ok_or_else(|| blocked("native Move history page is invalid"))?;
        if turns.is_empty() && (next.is_some() || cursor.is_some()) {
            return Err(blocked(
                "native Move history ended at an empty continuation",
            ));
        }
        for turn in turns {
            let id = turn["id"]
                .as_str()
                .filter(|id| !id.trim().is_empty() && id.len() <= MAX_TURN_ID_BYTES)
                .ok_or_else(|| blocked("native Move history has an invalid turn ID"))?;
            remember(
                &mut seen_turns,
                id,
                &mut tracking_budget,
                "native Move history repeated a turn",
            )?;
            if turn["itemsView"] != "full"
                || !turn["items"].is_array()
                || !matches!(
                    turn["status"].as_str(),
                    Some("completed" | "interrupted" | "failed")
                )
            {
                return Err(blocked(
                    "native Move history did not return a full terminal turn",
                ));
            }
            if count > 0 {
                digest.update(b",");
            }
            turn.sort_all_objects();
            let canonical = serde_json::to_vec(turn)
                .map_err(|_| blocked("could not encode the native transfer projection"))?;
            digest.update(canonical);
            count += 1;
        }
        let Some(next) = next else {
            digest.update(b"]");
            return Ok(NativeHistorySeal {
                count,
                digest: digest.finalize().into(),
            });
        };
        remember(
            &mut seen_cursors,
            &next,
            &mut tracking_budget,
            "native Move history repeated a continuation",
        )?;
        cursor = Some(next);
    }
}

fn remember(
    seen: &mut HashSet<String>,
    key: &str,
    remaining: &mut usize,
    duplicate: &'static str,
) -> Result<(), WorkerError> {
    let cost = std::mem::size_of::<String>() + key.len();
    *remaining = remaining
        .checked_sub(cost)
        .ok_or_else(|| blocked("native Move history exceeded its tracking budget"))?;
    if !seen.insert(key.to_owned()) {
        return Err(blocked(duplicate));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
