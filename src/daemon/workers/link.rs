//! Bounded SSH control transport. A malformed, timed out or lost response is
//! unconfirmed, including when the worker may have committed an operation.

use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;
use uuid::Uuid;

use crate::daemon::worker_agent::SSH_REQUEST;
use crate::daemon::worker_agent::contract::{
    Action, CodexVersion, MAX_FRAME, Rejection, Reply, Request, Response, VERSION,
};

const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub(super) enum Error {
    #[error("worker response is unconfirmed")]
    Unconfirmed,
    #[error("worker rejected the operation: {0:?}")]
    Rejected(Rejection),
}

pub(super) async fn request(alias: &str, worker: Uuid, action: Action) -> Result<Response, Error> {
    request_version(alias, worker, action, CodexVersion::default()).await
}

pub(super) async fn request_version(
    alias: &str,
    worker: Uuid,
    action: Action,
    codex_version: CodexVersion,
) -> Result<Response, Error> {
    let deadline = match &action {
        Action::Hello => Duration::from_secs(3),
        Action::DiagnosePaths { .. } => Duration::from_secs(5),
        Action::ObserveResources { .. } => Duration::from_secs(2),
        Action::ObserveResourcePolicy { .. } => Duration::from_secs(4),
        _ => DEADLINE,
    };
    let request = Request {
        version: VERSION,
        id: Uuid::new_v4(),
        worker,
        codex_version,
        action,
    };
    let mut command = super::probe::ssh_command(alias, SSH_REQUEST);
    send(&mut command, request, deadline).await
}

async fn send(
    command: &mut Command,
    request: Request,
    deadline: Duration,
) -> Result<Response, Error> {
    let frame = serde_json::to_vec(&request).map_err(|_| Error::Unconfirmed)?;
    if frame.len() > MAX_FRAME {
        return Err(Error::Unconfirmed);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Error::Unconfirmed)?;
    let mut input = child.stdin.take().ok_or(Error::Unconfirmed)?;
    let mut output = child
        .stdout
        .take()
        .ok_or(Error::Unconfirmed)?
        .take((MAX_FRAME + 1) as u64);
    let mut bytes = Vec::new();
    let result = timeout(deadline, async {
        tokio::try_join!(
            async {
                input.write_all(&frame).await?;
                // The worker reads exactly one EOF-framed request.
                drop(input);
                Ok::<_, std::io::Error>(())
            },
            output.read_to_end(&mut bytes),
            child.wait()
        )
    })
    .await;
    match result {
        Ok(Ok(((), count, status))) if status.success() && count <= MAX_FRAME => {
            decode(&request, &bytes)
        }
        _ => {
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
            Err(Error::Unconfirmed)
        }
    }
}

fn decode(request: &Request, bytes: &[u8]) -> Result<Response, Error> {
    let reply: Reply = serde_json::from_slice(bytes).map_err(|_| Error::Unconfirmed)?;
    if reply.version != VERSION || reply.id != request.id || reply.worker != request.worker {
        return Err(Error::Unconfirmed);
    }
    reply.outcome.map_err(Error::Rejected)
}

#[cfg(test)]
mod tests;
