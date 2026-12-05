//! An isolated real OpenSSH peer. Only its encrypted exec connection travels
//! through the controllable transport; stop/control still uses real SSH.

use std::os::unix::fs::MetadataExt as _;

use tokio::net::TcpListener;

use super::*;

#[path = "host/wire.rs"]
mod wire;

pub(super) const ALIAS: &str = "coco-ssh-fixture";
const USER: &str = "coco-fixture";
const CONTROL_FAULT: &str = "control-fault";
const BRIDGE_OFFLINE: &str = "bridge-offline";

pub(super) enum ControlFault {
    NoSubmission,
    LostReply,
}

pub(super) struct Host {
    pub(super) peer: Peer,
    child: Child,
    _wire: wire::Wire,
}

pub(super) struct Peer {
    pub(super) directory: PathBuf,
}

impl Host {
    pub(super) async fn start(
        root: &Path,
        shared: &Path,
        worker: &Path,
        binary: &Path,
    ) -> Result<Self> {
        let peer = Peer::new(root);
        let directory = &peer.directory;
        fs::create_dir(directory)?;
        let home = directory.join("home");
        fs::create_dir(&home)?;
        let uid = fs::metadata(root)?.uid();
        let gid = fs::metadata(root)?.gid();
        let passwd = directory.join("passwd");
        fs::write(
            &passwd,
            format!(
                "root:x:0:0:root:/root:/bin/sh\n{USER}:x:{uid}:{gid}:fixture:{}:/bin/sh\n",
                home.display()
            ),
        )?;
        let host_key = make_key(directory, "host").await?;
        let user_key = make_key(directory, "client").await?;
        let authorized = home.join("authorized_keys");
        fs::copy(user_key.with_extension("pub"), &authorized)?;
        let nss = directory.join("nsswitch.conf");
        fs::write(
            &nss,
            "passwd: files\ngroup: files\nshadow: files\nhosts: files\n",
        )?;
        let force = worker_command(directory, worker, binary, uid)?;

        let port = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = port.local_addr()?;
        fs::write(directory.join("port"), address.port().to_string())?;
        let wire = wire::Wire::start(directory, address)?;
        let config = directory.join("sshd_config");
        fs::write(
            &config,
            format!(
                "ListenAddress {address}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\n\
             AllowUsers {USER}\nAuthenticationMethods publickey\nPermitRootLogin no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\n\
             DisableForwarding yes\nPermitTTY no\nPermitUserEnvironment no\nPrintMotd no\nLogLevel VERBOSE\n\
             ForceCommand {}\n",
                quote(&host_key),
                quote(&directory.join("sshd.pid")),
                quote(&authorized),
                shell_word(&force)
            ),
        )?;
        // The fixture's SSH client still uses all production SSH options.
        // These private ProxyCommands carry only encrypted OpenSSH traffic.
        configure_client(directory, address.port(), &host_key, &user_key)?;

        let log = directory.join("server.log");
        let mut command = mount_namespace(root, shared);
        if Path::new("/var/run/nscd").is_dir() {
            // Use the test passwd database rather than querying the host cache.
            command
                .arg("--tmpfs")
                .arg(fs::canonicalize("/var/run/nscd")?);
        }
        command
            .arg("--ro-bind")
            .arg(&nss)
            .arg(fs::canonicalize("/etc/nsswitch.conf")?)
            .arg("--ro-bind")
            .arg(&passwd)
            .arg("/etc/passwd")
            .arg("--")
            .arg(find_binary("sshd")?)
            .args(["-D", "-e", "-f"])
            .arg(&config)
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&log)?))
            .kill_on_drop(true);
        drop(port);
        let mut child = command.spawn().context("start isolated OpenSSH server")?;
        wait_for_ssh(&mut child, &log)
            .await
            .with_context(|| format!("isolated sshd: {}", read_log(&log)))?;
        Ok(Self {
            peer,
            child,
            _wire: wire,
        })
    }

    pub(super) async fn stop(mut self) -> Result<()> {
        self.child
            .kill()
            .await
            .context("stop isolated OpenSSH server")
    }
}

impl Peer {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            directory: root.join("openssh"),
        }
    }

    pub(super) async fn verify_login(&self, installation: &str) -> Result<()> {
        let mut child = Command::new(self.directory.join("ssh"))
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "--",
                ALIAS,
                "exec cocod --worker-mode request",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let request = json!({"version":1,"id":uuid::Uuid::new_v4(),"worker":installation,"action":{"type":"hello"}});
        let mut input = child.stdin.take().context("missing SSH proof input")?;
        input.write_all(&serde_json::to_vec(&request)?).await?;
        drop(input);
        let output = timeout(Duration::from_secs(5), child.wait_with_output()).await??;
        ensure!(
            output.status.success(),
            "isolated SSH login or worker hello failed: {}; sshd: {}",
            String::from_utf8_lossy(&output.stderr),
            read_log(&self.directory.join("server.log"))
        );
        let reply: Value = serde_json::from_slice(&output.stdout)?;
        ensure!(
            reply["id"] == request["id"]
                && reply["worker"] == installation
                && reply["outcome"]["Ok"]["type"] == "provenWorker",
            "wrong worker verification reply"
        );
        Ok(())
    }

    pub(super) async fn cut_bridge(&self) -> Result<()> {
        wire::cut(&self.directory).await
    }

    pub(super) fn bridge_available(&self, available: bool) -> Result<()> {
        let path = self.directory.join(BRIDGE_OFFLINE);
        if available {
            fs::remove_file(path)?;
        } else {
            fs::write(path, b"")?;
        }
        Ok(())
    }

    pub(super) fn control_fault(&self, fault: Option<ControlFault>) -> Result<()> {
        let path = self.directory.join(CONTROL_FAULT);
        match fault {
            Some(ControlFault::NoSubmission) => fs::write(path, "no-submission\n")?,
            Some(ControlFault::LostReply) => fs::write(path, "lost-reply\n")?,
            None => fs::remove_file(path)?,
        }
        Ok(())
    }
}

pub(super) fn mount_namespace(root: &Path, shared: &Path) -> Command {
    let mut command = Command::new("bwrap");
    command
        .args([
            "--unshare-user",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--bind",
        ])
        .arg(root)
        .arg(root)
        .arg("--bind")
        .arg(shared)
        .arg(shared);
    command
}

async fn wait_for_ssh(child: &mut Child, log: &Path) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        loop {
            ensure!(
                child.try_wait()?.is_none(),
                "isolated sshd exited during startup"
            );
            if read_log(log).contains("Server listening on 127.0.0.1") {
                return Ok(());
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .context("isolated sshd did not start")?
}

fn worker_command(directory: &Path, worker: &Path, binary: &Path, uid: u32) -> Result<PathBuf> {
    let launch = directory.join("command");
    let runtime = PathBuf::from(format!("/run/user/{uid}"));
    let real_path = env::var_os("PATH").context("fixture PATH unavailable")?;
    write_script(
        &launch,
        &format!(
            r#"#!/bin/sh
set -eu
case "$SSH_ORIGINAL_COMMAND" in
  'exec cocod --worker-mode request') mode=request ;;
  'exec cocod --worker-mode bridge') mode=bridge ;;
  *) exit 64 ;;
esac
exec env -i PATH={} HOME={} XDG_RUNTIME_DIR={} COCO_WORKER_STATE_DIR={} COCO_CODEX_BINARY={} {} --worker-mode "$mode"
"#,
            shell_word(Path::new(&real_path)),
            shell_word(&directory.join("home")),
            shell_word(&runtime),
            shell_word(worker),
            shell_word(binary),
            shell_word(Path::new(env!("CARGO_BIN_EXE_cocod")))
        ),
    )?;
    Ok(launch)
}

fn configure_client(directory: &Path, port: u16, host_key: &Path, user_key: &Path) -> Result<()> {
    let known_hosts = directory.join("known_hosts");
    let public_key = fs::read_to_string(host_key.with_extension("pub"))?;
    fs::write(&known_hosts, format!("{ALIAS} {}\n", public_key.trim()))?;
    let config = directory.join("ssh_config");
    fs::write(
        &config,
        format!(
            "Host {ALIAS}\n HostName 127.0.0.1\n Port {port}\n User {USER}\n HostKeyAlias {ALIAS}\n \
         IdentityFile {}\n IdentitiesOnly yes\n IdentityAgent none\n UserKnownHostsFile {}\n \
         GlobalKnownHostsFile /dev/null\n",
            quote(user_key),
            quote(&known_hosts)
        ),
    )?;
    let real_ssh = find_binary("ssh")?;
    let nc = find_binary("nc")?;
    let proxy = |name| {
        format!(
            "ProxyCommand={} -N -U {}",
            shell_word(&nc),
            shell_word(&directory.join(name))
        )
    };
    write_script(
        &directory.join("ssh"),
        &format!(
            r#"#!/bin/sh
set -eu
export SHELL=/bin/sh
last=
for argument do last=$argument; done
if [ "$last" = 'exec cocod --worker-mode bridge' ]; then
    [ ! -f {bridge_offline} ] || exit 75
    exec {ssh} -F {config} -o {execution} "$@"
fi
if [ "$last" = 'exec cocod --worker-mode request' ] && [ -f {control_fault} ]; then
    IFS= read -r fault < {control_fault}
    if [ "$fault" = lost-reply ]; then
        {ssh} -F {config} -o {control} "$@" >/dev/null
    fi
    exit 75
fi
exec {ssh} -F {config} -o {control} "$@"
"#,
            ssh = shell_word(&real_ssh),
            config = shell_word(&config),
            execution = shlex::try_quote(&proxy(wire::EXECUTION))?,
            control = shlex::try_quote(&proxy(wire::CONTROL))?,
            bridge_offline = shell_word(&directory.join(BRIDGE_OFFLINE)),
            control_fault = shell_word(&directory.join(CONTROL_FAULT)),
        ),
    )
}

// All paths here are generated under the test's own temporary directory.
fn quote(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

fn write_script(path: &Path, script: &str) -> Result<()> {
    fs::write(path, script)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

async fn make_key(directory: &Path, name: &str) -> Result<PathBuf> {
    let key = directory.join(name);
    let status = timeout(
        Duration::from_secs(5),
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "coco-fixture", "-f"])
            .arg(&key)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    ensure!(status.success(), "could not generate ephemeral fixture key");
    Ok(key)
}

fn find_binary(name: &str) -> Result<PathBuf> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|path| path.join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("{name} must be installed for the opt-in SSH proof"))?
        .canonicalize()
        .map_err(Into::into)
}
