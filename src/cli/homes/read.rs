//! Bounded, read-only fan-out. An unanswered slot is not an empty inventory.

use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use futures_util::{StreamExt, stream};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::timeout;

use super::{Destination, Home, encode_frame, remote_command};
use crate::diagnostics::capture_command_with_limit;

pub(super) const MAX_PARALLEL_READS: usize = 8;

pub(super) async fn collect<'a, T, F>(
    homes: &'a [Home],
    deadline: Duration,
    read: impl Fn(&'a Home) -> F,
) -> Vec<Option<T>>
where
    F: Future<Output = Result<T>>,
{
    let probes = homes.iter().enumerate().map(|(index, home)| {
        let probe = read(home);
        async move { (index, probe.await) }
    });
    let mut work = stream::iter(probes).buffer_unordered(MAX_PARALLEL_READS);
    let mut replies = std::iter::repeat_with(|| None)
        .take(homes.len())
        .collect::<Vec<_>>();
    let _ = timeout(deadline, async {
        while let Some((index, result)) = work.next().await {
            replies[index] = result.ok();
        }
    })
    .await;
    // Pending SSH children are killed and reaped on drop by the probe adapter.
    replies
}

pub(super) async fn remote<T: DeserializeOwned>(
    target: &Destination,
    mode: &str,
    request: &impl Serialize,
    deadline: Duration,
    max_bytes: usize,
) -> Result<T> {
    let command = remote_command(target, mode, &encode_frame(request)?, false)?;
    let response = capture_command_with_limit(command, deadline, max_bytes)
        .await
        .map_err(|_| anyhow::anyhow!("workspace home read unavailable"))?;
    Ok(serde_json::from_str(&response)?)
}
