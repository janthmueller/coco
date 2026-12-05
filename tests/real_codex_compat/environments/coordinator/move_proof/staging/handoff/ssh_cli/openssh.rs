use super::*;
use tokio::net::TcpListener;

const ALIAS: &str = "move-destination";

pub(super) struct Peer {
    root: PathBuf,
    _daemon: Child,
}

impl Peer {
    pub(super) async fn start(root: &Path, target: &Endpoint, source: &str) -> Result<Self> {
        let root = root.join("move-sshd");
        fs::create_dir(&root)?;
        let host = key(&root, "host").await?;
        let client = key(&root, "client").await?;
        let launcher = root.join("receive");
        let path = env::var("PATH")?;
        executable(
            &launcher,
            &format!(
                "#!/bin/sh\nexec env -i PATH={} HOME={} TERM=dumb COCO_DATA_DIR={} COCO_SOCKET_PATH={} SSH_ORIGINAL_COMMAND=\"$SSH_ORIGINAL_COMMAND\" {} move-peer receive --source {} --repository {}\n",
                quote(&path),
                word(&target.paths.home),
                word(&target.paths.data_dir),
                word(&target.paths.socket),
                quote(env!("CARGO_BIN_EXE_coco")),
                quote(source),
                word(&target.repo)
            ),
        )?;
        let authorized = root.join("authorized_keys");
        fs::write(
            &authorized,
            format!(
                "restrict,command=\"{}\" {}",
                word(&launcher),
                fs::read_to_string(client.with_extension("pub"))?
            ),
        )?;
        let bind = TcpListener::bind("127.0.0.1:0").await?;
        let address = bind.local_addr()?;
        let config = root.join("sshd.conf");
        let log = root.join("sshd.log");
        fs::write(
            &config,
            format!(
                "ListenAddress {address}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\n\
            AllowUsers move-fixture\nStrictModes no\nAuthenticationMethods publickey\n\
            PasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nPermitTTY no\n\
            PermitUserEnvironment no\nPermitUserRC no\nDisableForwarding yes\n",
                word(&host),
                word(&root.join("pid")),
                word(&authorized)
            ),
        )?;
        configure_client(&root, address.port(), &host, &client)?;
        let mut command = Command::new(binary("sshd")?);
        command
            .args(["-D", "-e", "-f"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .kill_on_drop(true);
        drop(bind);
        let mut daemon = command.spawn()?;
        timeout(Duration::from_secs(6), async {
            loop {
                ensure!(daemon.try_wait()?.is_none(), "sshd: {}", read_log(&log));
                if tokio::net::TcpStream::connect(address).await.is_ok() {
                    return Ok(());
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await??;
        Ok(Self {
            root,
            _daemon: daemon,
        })
    }

    pub(super) async fn check_shell_denied(&self) -> Result<()> {
        let denied = timeout(
            Duration::from_secs(5),
            Command::new(self.root.join("ssh"))
                .args([ALIAS, "echo shell-allowed"])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            !denied.status.success() && denied.stdout.is_empty(),
            "fixture key granted a shell"
        );
        ensure!(
            String::from_utf8_lossy(&denied.stderr)
                .contains("only accepts the configured CoCo transfer command")
        );
        Ok(())
    }

    pub(super) fn lose_activation_reply(&self) -> Result<()> {
        fs::write(self.root.join("drop-activation"), b"")?;
        Ok(())
    }

    pub(super) fn fault_pending(&self) -> bool {
        self.root.join("drop-activation").exists()
    }

    pub(super) async fn move_cli(
        &self,
        source: &Endpoint,
        binary: &Path,
        transfer: Option<Uuid>,
    ) -> Result<std::process::Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coco"));
        command.env_clear();
        source.paths.apply(&mut command, binary);
        let path = env::join_paths(
            std::iter::once(self.root.clone())
                .chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())),
        )?;
        command
            .env("PATH", path)
            .current_dir(&source.repo)
            .kill_on_drop(true)
            .args(["move", REMOTE, "--to-ssh", ALIAS]);
        if let Some(transfer) = transfer {
            command.args(["--transfer-id", &transfer.to_string()]);
        }
        Ok(timeout(Duration::from_secs(55), command.output()).await??)
    }
}

fn configure_client(root: &Path, port: u16, host: &Path, client: &Path) -> Result<()> {
    let known = root.join("known_hosts");
    fs::write(
        &known,
        format!(
            "{ALIAS} {}",
            fs::read_to_string(host.with_extension("pub"))?
        ),
    )?;
    let config = root.join("client.conf");
    fs::write(
        &config,
        format!(
            "Host {ALIAS}\n HostName 127.0.0.1\n Port {port}\n User move-fixture\n\
        HostKeyAlias {ALIAS}\n IdentityFile {}\n UserKnownHostsFile {}\n GlobalKnownHostsFile /dev/null\n\
        IdentitiesOnly yes\n IdentityAgent none\n StrictHostKeyChecking yes\n BatchMode yes\n",
            word(client),
            word(&known)
        ),
    )?;
    let ssh = word(&binary("ssh")?);
    let config = word(&config);
    let drop = word(&root.join("drop-activation"));
    // Allow the real receiver to commit. Conceal exactly its final reply
    // from the client once, without changing any request sent over SSH.
    executable(
        &root.join("ssh"),
        &format!(
            r#"#!/bin/sh
if [ ! -f {drop} ]; then exec {ssh} -F {config} "$@"; fi
{ssh} -F {config} "$@" | while IFS= read -r line; do
    case "$line" in
        *'"state":"active"'*) rm -- {drop};;
        *) printf '%s\n' "$line";;
    esac
done
"#
        ),
    )
}

async fn key(root: &Path, name: &str) -> Result<PathBuf> {
    let path = root.join(name);
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&path)
        .kill_on_drop(true)
        .status()
        .await?;
    ensure!(status.success(), "could not generate a disposable SSH key");
    Ok(path)
}

fn executable(path: &Path, body: &str) -> Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn quote(text: &str) -> String {
    shlex::try_quote(text)
        .expect("fixture text contains no NUL")
        .into_owned()
}

fn word(path: &Path) -> String {
    quote(path.to_str().expect("fixture path is UTF-8"))
}

fn binary(name: &str) -> Result<PathBuf> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .find_map(|directory| {
            let path = directory.join(name);
            path.is_file().then_some(path)
        })
        .with_context(|| format!("missing {name} in the isolated SSH proof"))?
        .canonicalize()
        .map_err(Into::into)
}
