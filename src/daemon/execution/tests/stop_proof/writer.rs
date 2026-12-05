//! Model-free writer and independent kernel observations for the stop proof.

use std::io::ErrorKind;
use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::{WebSocketStream, client_async};

use super::*;

type Connection = WebSocketStream<TcpStream>;
const WAIT: Duration = Duration::from_secs(8);
const WRITER: &str = r#"set -eu
printf '%s\n' "$$" > "$1/writer.pid"
attempts=400
while [ ! -f "$1/release" ] && [ "$attempts" -gt 0 ]; do
    sleep 0.05
    attempts=$((attempts - 1))
done
[ -f "$1/release" ]
printf '%s\n' "$$" > continued.txt
"#;

pub(super) struct Writer {
    pub(super) supervisor: u32,
    pub(super) cgroup: PathBuf,
    pub(super) unit: String,
    pid: u32,
    control: PathBuf,
    marker: PathBuf,
    // Keep the native client attached through the test. Do not mistake a
    // transport-driven process exit for a successful workspace stop.
    _connection: Connection,
}

impl Writer {
    pub(super) async fn arm(
        executors: &WorkspaceExecutors,
        root: &Path,
        name: &str,
        cwd: &Path,
    ) -> Result<Self> {
        let slot = executors
            .existing_entry(name)
            .await
            .context("missing runtime entry")?;
        let (supervisor, cgroup, unit, mut connection) = {
            let entry = slot.lock().await;
            let runtime = entry.runtime.as_ref().context("missing real executor")?;
            let connection =
                connect(&runtime.endpoint, &runtime.authentication.bearer_token).await?;
            (
                runtime.process_id,
                runtime
                    .containment
                    .cgroup_path()
                    .context("missing cgroup")?
                    .to_owned(),
                runtime
                    .containment
                    .unit()
                    .context("missing scope name")?
                    .to_owned(),
                connection,
            )
        };
        let control = root.join(format!("{name}-control"));
        fs::create_dir(&control)?;
        start_writer(&mut connection, cwd, &control).await?;
        let pid = timeout(WAIT, async {
            loop {
                if let Ok(pid) = fs::read_to_string(control.join("writer.pid"))
                    && let Ok(pid) = pid.trim().parse::<u32>()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("native writer did not publish its PID")?;
        Ok(Self {
            supervisor,
            cgroup,
            unit,
            pid,
            control,
            marker: cwd.join("continued.txt"),
            _connection: connection,
        })
    }

    pub(super) fn verify_waiting(&self) -> Result<()> {
        let cgroup = self.cgroup.strip_prefix("/sys/fs/cgroup")?;
        let expected = format!("0::/{}", cgroup.display());
        let proc = fs::read_to_string(format!("/proc/{}/cgroup", self.pid))?;
        ensure!(
            proc.lines().any(|line| line == expected),
            "writer did not run in the exact workspace scope"
        );
        ensure!(self.populated()?, "workspace cgroup was not live");
        ensure!(!self.wrote(), "writer was not waiting at the test barrier");
        Ok(())
    }

    pub(super) fn verify_stopped(&self) -> Result<()> {
        ensure!(
            !self.populated()?,
            "the source cgroup still has tasks after stop"
        );
        Ok(())
    }

    fn populated(&self) -> Result<bool> {
        let events = match fs::read_to_string(self.cgroup.join("cgroup.events")) {
            Ok(events) => events,
            Err(error) if error.kind() == ErrorKind::NotFound && !self.cgroup.try_exists()? => {
                return Ok(false);
            }
            Err(error) => return Err(error).context("cannot verify workspace cgroup"),
        };
        match events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => anyhow::bail!("cgroup.events lacks a valid populated observation"),
        }
    }

    pub(super) fn release(&self) -> Result<()> {
        fs::write(self.control.join("release"), b"release fixture writer")?;
        Ok(())
    }

    pub(super) fn wrote(&self) -> bool {
        self.marker.exists()
    }

    pub(super) async fn wait_for_write(&self) -> Result<()> {
        timeout(WAIT, async {
            loop {
                if let Ok(marker) = fs::read_to_string(&self.marker)
                    && marker.trim().parse::<u32>().ok() == Some(self.pid)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("the original peer writer did not execute after the source stop")?;
        Ok(())
    }
}

async fn connect(endpoint: &str, token: &str) -> Result<Connection> {
    let address: SocketAddr = endpoint
        .strip_prefix("ws://")
        .context("executor not using a local WebSocket")?
        .parse()?;
    ensure!(
        address.ip().is_loopback() && address.port() != 0,
        "executor fixture endpoint was not loopback"
    );
    let mut request = endpoint.into_client_request()?;
    request
        .headers_mut()
        .insert(AUTHORIZATION, format!("Bearer {token}").parse()?);
    let stream = timeout(WAIT, TcpStream::connect(address)).await??;
    let (connection, _) = timeout(WAIT, client_async(request, stream)).await??;
    Ok(connection)
}

async fn start_writer(connection: &mut Connection, cwd: &Path, control: &Path) -> Result<()> {
    let cwd = cwd.to_str().context("non-UTF-8 fixture cwd")?;
    ensure!(
        cwd.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_/".contains(&byte)),
        "fixture cwd cannot be put in a native file URI"
    );
    request(
        connection,
        1,
        "initialize",
        json!({"clientName":"coco-stop-proof"}),
    )
    .await?;
    send(
        connection,
        json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
    )
    .await?;
    let reply = request(
        connection,
        2,
        "process/start",
        json!({
            "processId":"waiting-writer",
            "argv":["/bin/sh", "-c", WRITER, "coco-stop-proof", control],
            "cwd":format!("file://{cwd}"),
            "env":{"PATH":std::env::var("PATH")?}, "tty":false, "pipeStdin":false,
        }),
    )
    .await?;
    ensure!(
        reply["processId"] == "waiting-writer",
        "native writer did not start"
    );
    Ok(())
}

async fn send(connection: &mut Connection, frame: Value) -> Result<()> {
    timeout(
        WAIT,
        connection.send(Message::Text(frame.to_string().into())),
    )
    .await??;
    Ok(())
}

async fn request(
    connection: &mut Connection,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    send(
        connection,
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )
    .await?;
    timeout(WAIT, async {
        loop {
            let frame = connection
                .next()
                .await
                .context("native executor closed the fixture connection")??;
            if let Message::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text)?;
                if frame["id"] == id {
                    ensure!(
                        frame["error"].is_null(),
                        "native executor rejected {method}: {}",
                        frame["error"]
                    );
                    return Ok(frame["result"].clone());
                }
            }
        }
    })
    .await
    .context("timed out waiting for the native executor")?
}
