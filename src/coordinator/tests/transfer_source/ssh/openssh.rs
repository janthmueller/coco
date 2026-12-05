//! Real OpenSSH for the network-namespace test only. No operator config,
//! login agent, unpinned host key, or program-specific remote shell command.

use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::super::keys::key;
use anyhow::{Context, Result, ensure};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const USER: &str = "move-fixture";
const ALIAS: &str = "move-proof";

pub(super) struct OpenSsh {
    config: PathBuf,
    log: PathBuf,
    _server: Child,
}

impl OpenSsh {
    pub(super) async fn start(directory: &Path, peers: [SocketAddr; 2]) -> Result<Self> {
        fs::create_dir(directory)?;
        let host = key(directory, "host").await?;
        let client = key(directory, "client").await?;
        let address = TcpListener::bind("127.0.0.1:0")?;
        let socket = address.local_addr()?;
        let server_config = directory.join("server.conf");
        let log = directory.join("server.log");
        fs::write(
            &server_config,
            format!(
                "ListenAddress {socket}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\n\
             AllowUsers {USER}\nAuthenticationMethods publickey\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPermitRootLogin no\nUsePAM no\nStrictModes no\n\
             PermitTTY no\nPermitUserRC no\nAllowTcpForwarding local\nAllowStreamLocalForwarding no\n\
             PermitOpen {} {}\nAllowAgentForwarding no\nX11Forwarding no\nSubsystem sftp internal-sftp\n",
                host.display(),
                directory.join("pid").display(),
                client.with_extension("pub").display(),
                peers[0],
                peers[1],
            ),
        )?;
        let config = client_config(directory, socket, &host, &client)?;
        let mut process = Command::new(binary("sshd")?);
        process
            .args(["-D", "-e", "-f"])
            .arg(server_config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .kill_on_drop(true);
        drop(address);
        let mut server = process.spawn()?;
        let ready = wait_for(&mut server, || async {
            tokio::net::TcpStream::connect(socket).await.is_ok()
        })
        .await;
        ready.with_context(|| {
            format!(
                "OpenSSH fixture: {}",
                fs::read_to_string(&log).unwrap_or_default()
            )
        })?;
        Ok(Self {
            config,
            log,
            _server: server,
        })
    }

    pub(super) async fn tunnel(&self, local: &Path, remote: SocketAddr) -> Result<Child> {
        let mut child = Command::new("ssh")
            .arg("-F")
            .arg(&self.config)
            .args(["-N", "-T", "-o", "ExitOnForwardFailure=yes", "-L"])
            .arg(format!("{}:{remote}", local.display()))
            .arg(ALIAS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let ready = wait_for(&mut child, || async { local.exists() }).await;
        ready.with_context(|| {
            format!(
                "OpenSSH tunnel: {}",
                fs::read_to_string(&self.log).unwrap_or_default()
            )
        })?;
        Ok(child)
    }

    pub(super) fn diagnostics(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    pub(super) async fn upload(&self, local: &Path, remote: &Path, slow: bool) -> Result<Child> {
        for path in [local, remote] {
            ensure!(
                path.to_str().is_some_and(|s| s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/.-_".contains(&b))),
                "use private simple fixture paths"
            );
        }
        let mut command = Command::new("sftp");
        command
            .args(["-q", "-F"])
            .arg(&self.config)
            .args(["-b", "-"]);
        if slow {
            command.args(["-l", "256"]);
        }
        let mut child = command
            .arg(ALIAS)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().context("SFTP batch input")?;
        input
            .write_all(format!("put {} {}\n", local.display(), remote.display()).as_bytes())
            .await?;
        drop(input);
        Ok(child)
    }
}

fn client_config(
    directory: &Path,
    socket: SocketAddr,
    host: &Path,
    client: &Path,
) -> Result<PathBuf> {
    let known = directory.join("known_hosts");
    let public_key = fs::read_to_string(host.with_extension("pub"))?;
    fs::write(&known, format!("{ALIAS} {}\n", public_key.trim()))?;
    let config = directory.join("client.conf");
    fs::write(
        &config,
        format!(
            "Host {ALIAS}\nHostName 127.0.0.1\nPort {}\nUser {USER}\nHostKeyAlias {ALIAS}\n\
         BatchMode yes\nStrictHostKeyChecking yes\nUpdateHostKeys no\n\
         IdentityFile {}\nIdentityAgent none\nIdentitiesOnly yes\n\
         UserKnownHostsFile {}\nGlobalKnownHostsFile /dev/null\n\
         ControlMaster no\nForwardAgent no\nConnectTimeout 3\n",
            socket.port(),
            client.display(),
            known.display(),
        ),
    )?;
    Ok(config)
}

fn binary(name: &str) -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("missing {name} for the opt-in OpenSSH proof"))?
        .canonicalize()
        .map_err(Into::into)
}

pub(super) async fn wait_for<F, Fut>(child: &mut Child, mut condition: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    timeout(Duration::from_secs(5), async {
        loop {
            ensure!(
                child.try_wait()?.is_none(),
                "fixture process exited before readiness"
            );
            if condition().await {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}
