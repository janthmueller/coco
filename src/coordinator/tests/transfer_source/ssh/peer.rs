//! Scope the fixture's forwarded socket to the existing coordinator calls.
//! Only the fixture gates delivery, after commit and before any reply bytes.

use super::*;
use crate::rpc::{RpcClient, RpcErrorPayload, RpcHandler, RpcServer};
use std::net::SocketAddr;
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};

#[derive(Default)]
pub(super) struct ReleaseGate {
    pub(super) committed: Notify,
    pub(super) deliver: Notify,
}

pub(super) struct Peer {
    path: PathBuf,
    pub(super) address: SocketAddr,
    _shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
    bridge: JoinHandle<()>,
}

struct Handler {
    coordinator: Coordinator,
    gate: Option<Arc<ReleaseGate>>,
}

pub(super) struct Tunnel {
    pub(super) client: RpcClient,
    ssh: tokio::process::Child,
}

impl Tunnel {
    pub(super) async fn cut(mut self) -> Result<()> {
        self.ssh.kill().await?;
        Ok(())
    }
}

impl Peer {
    pub(super) async fn start(
        root: &Path,
        coordinator: Coordinator,
        gate: Option<Arc<ReleaseGate>>,
    ) -> Result<Self> {
        let path = root.join("coordinator.sock");
        let server = RpcServer::bind(&path, Arc::new(Handler { coordinator, gate })).await?;
        let (shutdown, receiver) = watch::channel(false);
        let task = tokio::spawn(async move { server.run(receiver).await.unwrap() });
        // Only a fixture relay: unprivileged sshd can refuse direct streamlocal.
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let bridge = tokio::spawn(relay(listener, path.clone()));
        Ok(Self {
            path,
            address,
            _shutdown: shutdown,
            task,
            bridge,
        })
    }

    pub(super) async fn tunnel(&self, ssh: &OpenSsh, generation: u32) -> Result<Tunnel> {
        let local = self
            .path
            .with_file_name(format!("forward-{generation}.sock"));
        let ssh = ssh.tunnel(&local, self.address).await?;
        Ok(Tunnel {
            client: RpcClient::new(local),
            ssh,
        })
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.bridge.abort();
        self.task.abort();
    }
}

async fn relay(listener: TcpListener, socket: PathBuf) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((mut tcp, _)) = accepted else { break; };
                let socket = socket.clone();
                connections.spawn(async move {
                    let mut unix = UnixStream::connect(socket).await?;
                    tokio::io::copy_bidirectional(&mut tcp, &mut unix).await
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => (),
        }
    }
}

#[async_trait::async_trait]
impl RpcHandler for Handler {
    async fn handle(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, RpcErrorPayload> {
        if method == Target::METHOD.as_str() {
            return output(self.coordinator.transfer_target(decode(params)?).await);
        }
        if method == Handoff::METHOD.as_str() {
            let request = decode(params)?;
            let hold_reply = matches!(&request, Handoff::Release { .. });
            let result = self.coordinator.transfer_handoff(request).await;
            if hold_reply
                && matches!(&result, Ok(Reply::Released { .. }))
                && let Some(gate) = &self.gate
            {
                gate.committed.notify_one();
                gate.deliver.notified().await;
            }
            return output(result);
        }
        if method == WorkspaceAttachParams::METHOD.as_str() {
            return output(self.coordinator.attach_workspace(decode(params)?).await);
        }
        Err(RpcErrorPayload::new(
            "UNKNOWN_METHOD",
            "outside this fixture's transfer surface",
        ))
    }
}

fn decode<T: serde::de::DeserializeOwned>(
    params: Value,
) -> std::result::Result<T, RpcErrorPayload> {
    serde_json::from_value(params)
        .map_err(|e| RpcErrorPayload::new("INVALID_FIXTURE_INPUT", e.to_string()))
}

fn output<T: serde::Serialize>(
    result: std::result::Result<T, CoordinatorError>,
) -> std::result::Result<Value, RpcErrorPayload> {
    let result = result.map_err(|e| RpcErrorPayload::new(e.code(), e.to_string()))?;
    Ok(serde_json::to_value(result).expect("serialize fixture RPC response"))
}
