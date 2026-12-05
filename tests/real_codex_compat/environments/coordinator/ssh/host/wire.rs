//! Test-only byte relays across network namespaces. Only the execution stream
//! can be cut; the independent SSH control path still reaches the worker.

use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, copy_bidirectional};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

use super::*;

pub(super) const CONTROL: &str = "control.sock";
pub(super) const EXECUTION: &str = "execution.sock";
const CUT: &str = "cut.sock";

pub(super) struct Wire {
    control: JoinHandle<Result<()>>,
    execution: JoinHandle<Result<()>>,
}

impl Wire {
    pub(super) fn start(directory: &Path, upstream: SocketAddr) -> Result<Self> {
        ensure!(upstream.ip().is_loopback(), "test SSH peer must be local");
        let control = UnixListener::bind(directory.join(CONTROL))?;
        let execution = UnixListener::bind(directory.join(EXECUTION))?;
        let cuts = UnixListener::bind(directory.join(CUT))?;
        Ok(Self {
            control: tokio::spawn(serve(control, upstream, None)),
            execution: tokio::spawn(serve(execution, upstream, Some(cuts))),
        })
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.control.abort();
        self.execution.abort();
    }
}

async fn serve(
    listener: UnixListener,
    upstream: SocketAddr,
    cuts: Option<UnixListener>,
) -> Result<()> {
    loop {
        let (mut client, _) = listener.accept().await?;
        let mut server = TcpStream::connect(upstream).await?;
        if let Some(cuts) = &cuts {
            tokio::select! {
                _ = copy_bidirectional(&mut client, &mut server) => (),
                cut = cuts.accept() => {
                    drop(client);
                    drop(server);
                    let (mut acknowledgement, _) = cut?;
                    let _ = acknowledgement.write_all(b"1").await;
                }
            }
        } else {
            let _ = timeout(
                Duration::from_secs(20),
                copy_bidirectional(&mut client, &mut server),
            )
            .await;
        }
    }
}

pub(super) async fn cut(directory: &Path) -> Result<()> {
    let mut signal = UnixStream::connect(directory.join(CUT)).await?;
    let reply = timeout(Duration::from_secs(3), signal.read_u8())
        .await
        .context("no live encrypted connection to cut")??;
    ensure!(reply == b'1', "fixture did not cut the SSH stream");
    Ok(())
}
