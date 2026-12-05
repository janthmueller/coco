use std::collections::VecDeque;
use std::future::ready;

use super::*;

#[cfg(unix)]
mod native;

fn turn(id: &str, text: &str) -> Value {
    json!({
        "itemsView": "full", "status": "completed", "id": id,
        "items": [{"type": "agentMessage", "text": text, "id": "fixture-item"}],
    })
}

fn page(turns: Vec<Value>, next: Option<&str>) -> Value {
    json!({"data": turns, "nextCursor": next})
}

async fn seal(pages: Vec<Value>, tracking_budget: usize) -> Result<NativeHistorySeal, WorkerError> {
    let mut replies = VecDeque::from(pages);
    read_pages("bound-thread", 1, tracking_budget, |params| {
        assert_eq!(params["threadId"], "bound-thread");
        assert_eq!(params["sortDirection"], "asc");
        assert_eq!(params["itemsView"], "full");
        assert_eq!(params["limit"], 1);
        ready(Ok(replies.pop_front().expect("unexpected extra request")))
    })
    .await
}

#[tokio::test]
async fn pages_reproduce_the_canonical_json_array_seal() {
    let one = turn("a", "line\n\"quote\" then Unicode π");
    let two = turn("b", "after the first");
    let mut original = json!([one, two]);
    original.sort_all_objects();
    let legacy: [u8; 32] = Sha256::digest(serde_json::to_vec(&original).unwrap()).into();
    let mut cursors = [None, Some("next")].into_iter();
    let mut replies = [
        page(vec![one.clone()], Some("next")),
        page(vec![two.clone()], None),
    ]
    .into_iter();
    let observed = read_pages("bound-thread", 1, TRACKING_BUDGET_BYTES, |params| {
        assert_eq!(params["cursor"].as_str(), cursors.next().unwrap());
        ready(Ok(replies.next().unwrap()))
    })
    .await
    .unwrap();
    assert_eq!(
        observed,
        NativeHistorySeal {
            count: 2,
            digest: legacy
        }
    );
    let reordered = seal(
        vec![page(vec![two], Some("next")), page(vec![one], None)],
        TRACKING_BUDGET_BYTES,
    )
    .await
    .unwrap();
    assert_ne!(observed, reordered);
}

#[tokio::test]
async fn empty_history_is_exact_but_partial_or_empty_continuations_fail() {
    let empty = seal(vec![page(vec![], None)], TRACKING_BUDGET_BYTES)
        .await
        .unwrap();
    let digest: [u8; 32] = Sha256::digest(b"[]").into();
    assert_eq!(empty, NativeHistorySeal { count: 0, digest });
    for pages in [
        vec![page(vec![], Some("unexpected"))],
        vec![
            page(vec![turn("a", "first")], Some("next")),
            page(vec![], None),
        ],
        vec![json!({"data": []})],
        vec![json!({"data": [], "nextCursor": 1})],
        vec![page(vec![turn("a", "first"), turn("b", "second")], None)],
    ] {
        assert!(seal(pages, TRACKING_BUDGET_BYTES).await.is_err());
    }
}

#[tokio::test]
async fn rejects_cycles_duplicate_turns_and_exhausted_budget() {
    let first = page(vec![turn("a", "first")], Some("next"));
    for (second, note) in [
        (
            page(vec![turn("b", "second")], Some("next")),
            "repeated a continuation",
        ),
        (page(vec![turn("a", "duplicate")], None), "repeated a turn"),
    ] {
        let error = seal(vec![first.clone(), second], TRACKING_BUDGET_BYTES)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(note));
    }
    // The turn ID fits, but remembering its continuation would exceed the
    // retained byte budget. The walk must stop without asking for more data.
    let error = seal(vec![first], std::mem::size_of::<String>() + 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exceeded its tracking budget"));
}

#[tokio::test]
async fn hundreds_of_small_pages_do_not_hit_a_turn_limit() {
    let turns = (0..300)
        .map(|index| turn(&format!("turn-{index}"), "short fixture"))
        .collect::<Vec<_>>();
    let pages = turns.iter().enumerate().map(|(index, turn)| {
        let next = (index + 1 < turns.len()).then(|| format!("page-{}", index + 1));
        page(vec![turn.clone()], next.as_deref())
    });
    let observed = seal(pages.collect(), TRACKING_BUDGET_BYTES).await.unwrap();
    let mut full = json!(turns);
    full.sort_all_objects();
    let digest: [u8; 32] = Sha256::digest(serde_json::to_vec(&full).unwrap()).into();
    assert_eq!(observed, NativeHistorySeal { count: 300, digest });
}

#[tokio::test]
async fn rejects_partial_turns_even_with_a_valid_cursor() {
    for (field, invalid) in [
        ("itemsView", json!("summary")),
        ("items", json!(null)),
        ("status", json!("inProgress")),
        ("id", json!("")),
    ] {
        let mut incomplete = turn("one", "fixture");
        incomplete[field] = invalid;
        assert!(
            seal(vec![page(vec![incomplete], None)], TRACKING_BUDGET_BYTES)
                .await
                .is_err()
        );
    }
}
