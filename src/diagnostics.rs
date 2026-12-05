//! Bounded read-only probes shared by diagnostic adapters. No raw subprocess
//! output is suitable for a report until its expected metadata is validated.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const REPORT_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const MAX_REPOSITORIES: usize = 32;
pub(crate) const MAX_WORKSPACES: usize = 64;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const REAP_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ACTIVE_PROBES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeError {
    Busy,
    Unavailable,
    Failed,
    TimedOut,
    InvalidOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CheckoutInspection {
    Matches,
    Mismatch,
    TimedOut,
    Unavailable,
}

#[derive(Default)]
pub(crate) struct ProbeBudget {
    active: Mutex<HashSet<PathBuf>>,
}

impl ProbeBudget {
    pub(crate) fn reserve(self: &Arc<Self>, path: &Path) -> Result<Arc<ProbePermit>, ProbeError> {
        let mut active = self.active.lock().expect("diagnostic probe budget");
        if active.len() >= MAX_ACTIVE_PROBES || !active.insert(path.to_owned()) {
            return Err(ProbeError::Busy);
        }
        Ok(Arc::new(ProbePermit {
            budget: Arc::clone(self),
            path: path.to_owned(),
        }))
    }
}

pub(crate) struct ProbePermit {
    budget: Arc<ProbeBudget>,
    path: PathBuf,
}

impl Drop for ProbePermit {
    fn drop(&mut self) {
        self.budget
            .active
            .lock()
            .expect("diagnostic probe budget")
            .remove(&self.path);
    }
}

pub(crate) async fn probe_filesystem<T: Send + 'static>(
    permit: Arc<ProbePermit>,
    operation: impl FnOnce() -> Result<T, ProbeError> + Send + 'static,
) -> Result<T, ProbeError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    // A hard mount can outlive the caller's deadline and the Tokio runtime.
    // The blocking thread, not the waiter, owns the admission permit.
    let _ = std::thread::Builder::new()
        .name("coco-diagnostic-fs".into())
        .spawn(move || {
            let result = operation();
            drop(permit);
            let _ = send.send(result);
        })
        .map_err(|_| ProbeError::Unavailable)?;
    receive.await.map_err(|_| ProbeError::Failed)?
}

pub(crate) async fn capture_command(command: Command) -> Result<String, ProbeError> {
    capture_command_with_timeout(command, PROBE_TIMEOUT).await
}

pub(crate) async fn capture_command_with_timeout(
    command: Command,
    probe_timeout: Duration,
) -> Result<String, ProbeError> {
    capture_command_with_limit(command, probe_timeout, MAX_OUTPUT_BYTES).await
}

pub(crate) async fn capture_command_with_limit(
    command: Command,
    probe_timeout: Duration,
    max_output_bytes: usize,
) -> Result<String, ProbeError> {
    capture_probe(command, probe_timeout, max_output_bytes, None).await
}

pub(crate) async fn capture_checkout_probe(
    command: Command,
    permit: Arc<ProbePermit>,
) -> Result<String, ProbeError> {
    capture_probe(command, PROBE_TIMEOUT, MAX_OUTPUT_BYTES, Some(permit)).await
}

async fn capture_probe(
    mut command: Command,
    probe_timeout: Duration,
    max_output_bytes: usize,
    permit: Option<Arc<ProbePermit>>,
) -> Result<String, ProbeError> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut owned = ProbeChild(
        Some(command.spawn().map_err(|_| ProbeError::Unavailable)?),
        permit,
    );
    let child = owned.0.as_mut().expect("owned diagnostic child");
    let stdout = child.stdout.take().expect("piped diagnostic stdout");
    let result = timeout(probe_timeout, async {
        let (status, output) =
            tokio::try_join!(child.wait(), read_output(stdout, max_output_bytes))?;
        Ok::<_, io::Error>((status, output))
    })
    .await;
    match result {
        Ok(Ok((status, output))) if status.success() => {
            String::from_utf8(output).map_err(|_| ProbeError::InvalidOutput)
        }
        Ok(Ok(_)) => Err(ProbeError::Failed),
        Ok(Err(_)) => {
            stop_child(child).await;
            Err(ProbeError::InvalidOutput)
        }
        Err(_) => {
            stop_child(child).await;
            Err(ProbeError::TimedOut)
        }
    }
}

struct ProbeChild(Option<Child>, Option<Arc<ProbePermit>>);

impl Drop for ProbeChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take().filter(|child| child.id().is_some()) else {
            return;
        };
        let _ = child.start_kill();
        // Keep the handle until wait finishes instead of relying solely on
        // Tokio's best-effort orphan queue after cancellation. kill_on_drop
        // remains the fallback when the runtime itself is shutting down.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let permit = self.1.take();
            runtime.spawn(async move {
                if let Some(_permit) = permit {
                    // SIGKILL need not reap a Git process stuck on a hard mount.
                    // Hold admission until the child actually exits.
                    let _ = child.wait().await;
                } else {
                    let _ = timeout(REAP_TIMEOUT, child.wait()).await;
                }
            });
        }
    }
}

async fn stop_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = timeout(REAP_TIMEOUT, child.wait()).await;
}

async fn read_output(reader: impl AsyncRead + Unpin, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut output)
        .await?;
    if output.len() > max_bytes {
        return Err(io::Error::other("diagnostic output exceeded its bound"));
    }
    Ok(output)
}

pub(crate) fn parse_version(output: &str, prefix: &str) -> Option<String> {
    let value = output.trim().strip_prefix(prefix)?;
    let value = if prefix == "git version " {
        // Apple Git appends its vendor/build identifier after the version.
        value.split_whitespace().next()?
    } else {
        value
    };
    valid_version(value).then(|| value.to_owned())
}

pub(crate) fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_digit()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
        && value.split(['-', '+']).next().is_some_and(|core| {
            let parts: Vec<_> = core.split('.').collect();
            parts.len() >= 3
                && parts
                    .iter()
                    .take(3)
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

#[cfg(test)]
mod tests;
