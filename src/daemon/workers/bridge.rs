//! A local endpoint that forwards native bytes only after the SSH peer proved
//! the pinned worker and the exact admitted attempt on that same stream.

use std::net::{Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use crate::daemon::worker_agent::SSH_BRIDGE;
use crate::daemon::worker_agent::contract::{
    Attempt, BridgeRequest, MAX_FRAME, Reply, Response, VERSION,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Bridge {
    address: SocketAddr,
    grants: mpsc::Sender<Grant>,
    task: JoinHandle<()>,
}

struct Grant {
    cancel: oneshot::Receiver<()>,
    attested: watch::Sender<bool>,
}

/// One disposable, attested byte stream. Dropping it closes the stream or
/// cancels an unused grant; a replacement cannot inherit any old bytes.
pub(super) struct Stream {
    _cancel: oneshot::Sender<()>,
    attested: watch::Receiver<bool>,
}

impl Stream {
    pub(super) fn live(&self) -> bool {
        attestation_is_live(&self.attested)
    }

    pub(super) fn observation(&self) -> watch::Receiver<bool> {
        self.attested.clone()
    }
}

pub(super) fn attestation_is_live(observed: &watch::Receiver<bool>) -> bool {
    *observed.borrow() && observed.has_changed().is_ok()
}

pub(super) async fn wait_for_close(observed: &mut watch::Receiver<bool>) {
    while observed.changed().await.is_ok() {}
}

impl Bridge {
    pub(super) async fn bind(alias: String, attempt: Attempt) -> Result<Self> {
        Self::bind_with(attempt, move |_| {
            super::probe::ssh_command(&alias, SSH_BRIDGE)
        })
        .await
    }

    pub(super) async fn bind_with(
        attempt: Attempt,
        command: impl Fn(&BridgeRequest) -> Command + Send + Sync + 'static,
    ) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        tracing::debug!(workspace_id = %attempt.workspace, %address, "worker execution bridge listening");
        let (grants, requests) = mpsc::channel(1);
        let task = tokio::spawn(serve(listener, attempt, command, requests));
        Ok(Self {
            address,
            grants,
            task,
        })
    }

    pub(super) fn endpoint(&self) -> String {
        format!("ws://{}", self.address)
    }

    pub(super) fn grant(&self) -> Result<Stream> {
        let (cancel, canceled) = oneshot::channel();
        let (attested, observation) = watch::channel(false);
        self.grants
            .try_send(Grant {
                cancel: canceled,
                attested,
            })
            .map_err(|_| anyhow::anyhow!("worker execution bridge is not available"))?;
        Ok(Stream {
            _cancel: cancel,
            attested: observation,
        })
    }

    pub(super) async fn retire(mut self) {
        self.task.abort();
        // Join before dispatching a worker stop: no fresh local bytes may be
        // forwarded by this listener once we begin fencing the worker.
        let _ = (&mut self.task).await;
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    listener: TcpListener,
    attempt: Attempt,
    command: impl Fn(&BridgeRequest) -> Command,
    mut grants: mpsc::Receiver<Grant>,
) {
    loop {
        let Grant {
            mut cancel,
            attested,
        } = tokio::select! {
            biased;
            grant = grants.recv() => {
                let Some(grant) = grant else { break; };
                grant
            },
            unapproved = listener.accept() => {
                // Keep the port but reject connections until the owner opens
                // a new probe. Native retrying must not itself reopen a route.
                if unapproved.is_err() { break; }
                continue;
            },
        };
        tokio::select! {
            biased;
            _ = &mut cancel => (),
            _ = accept_stream(&listener, attempt, &command, &attested) => (),
        }
        drop(attested);
        tracing::debug!(workspace_id = %attempt.workspace, "worker execution transport closed");
    }
}

async fn accept_stream(
    listener: &TcpListener,
    attempt: Attempt,
    command: &impl Fn(&BridgeRequest) -> Command,
    attested: &watch::Sender<bool>,
) -> Result<()> {
    let (stream, _) = listener.accept().await?;
    let request = BridgeRequest {
        version: VERSION,
        id: Uuid::new_v4(),
        attempt,
    };
    let reject_extras = async {
        // Do not queue unauthorised connections behind the active stream.
        loop {
            drop(listener.accept().await?);
        }
    };
    tokio::select! {
        biased;
        result = forward(stream, command(&request), request, attested) => result,
        result = reject_extras => result,
    }
}

async fn forward(
    mut local: TcpStream,
    mut command: Command,
    request: BridgeRequest,
    attested: &watch::Sender<bool>,
) -> Result<()> {
    let mut ssh = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = ssh.stdin.take().context("missing SSH stdin")?;
    let mut output = BufReader::new(ssh.stdout.take().context("missing SSH stdout")?);
    let mut frame = serde_json::to_vec(&request)?;
    frame.push(b'\n');
    timeout(HANDSHAKE_TIMEOUT, async {
        input.write_all(&frame).await?;
        let mut greeting = Vec::new();
        (&mut output)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut greeting)
            .await?;
        ensure!(
            greeting.len() <= MAX_FRAME && greeting.ends_with(b"\n"),
            "invalid worker bridge greeting"
        );
        let reply: Reply = serde_json::from_slice(&greeting)
            .map_err(|_| anyhow::anyhow!("invalid worker bridge greeting"))?;
        ensure!(
            reply.version == VERSION
                && reply.id == request.id
                && reply.worker == request.attempt.worker
                && matches!(reply.outcome, Ok(Response::BridgeReady)),
            "worker bridge could not prove its binding"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    // No native bytes (including the bearer) are read until the proof above.
    attested.send_replace(true);
    {
        let (mut from_app, mut to_app) = local.split();
        let upload = async move {
            tokio::io::copy(&mut from_app, &mut input).await?;
            // A pipe shutdown is not an EOF until this owned fd is closed.
            drop(input);
            Ok::<_, std::io::Error>(())
        };
        let download = async {
            tokio::io::copy(&mut output, &mut to_app).await?;
            to_app.shutdown().await
        };
        tokio::pin!(upload, download);
        tokio::select! {
            result = &mut upload => { result?; download.await?; },
            result = &mut download => result?,
        }
    }
    // A closed stream is lost, regardless of SSH's exit status. Dropping the
    // owned child tears down the tunnel, never the worker's executor scope.
    Ok(())
}

#[cfg(test)]
mod tests;
