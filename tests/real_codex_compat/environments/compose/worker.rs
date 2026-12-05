use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use tokio::io::copy;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const DOCKER_SOCKET: &str = "unix:///var/run/docker.sock";
const COMPOSE_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/real_codex_compat/environments/compose/compose.yaml"
);
const WORKER_PORT: &str = "41771";

#[derive(Clone)]
pub(super) struct Worker {
    project: String,
    config: PathBuf,
    shared: PathBuf,
    binary: PathBuf,
    user: String,
    cwd: PathBuf,
    private: PathBuf,
    bearer: String,
}

impl Worker {
    pub fn new(root: &Path, binary: &Path, cwd: &Path, private: &Path) -> Result<Self> {
        let metadata = fs::metadata(root)?;
        let config = root.join("docker-config");
        fs::create_dir(&config)?;
        Ok(Self {
            project: format!("coco-exec-proof-{}", uuid::Uuid::new_v4().simple()),
            config,
            shared: root.join("shared"),
            binary: binary.to_owned(),
            user: format!("{}:{}", metadata.uid(), metadata.gid()),
            cwd: cwd.to_owned(),
            private: private.to_owned(),
            bearer: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
        })
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn private_file(&self, name: &str) -> PathBuf {
        self.private.join(name)
    }

    pub fn registration(&self, relay: &Relay) -> Value {
        json!({"environmentId": "compose-worker", "execServerUrl": relay.endpoint,
            "authBearerToken": self.bearer, "connectTimeoutMs": 2000})
    }

    pub fn selection(&self) -> Value {
        json!({"environmentId":"compose-worker", "cwd":self.cwd, "runtimeWorkspaceRoots":[self.cwd]})
    }

    fn command(&self) -> Command {
        let mut command = Command::new("docker");
        command
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .env("COCO_PROOF_USER", &self.user)
            .env("COCO_PROOF_SHARED", &self.shared)
            .env("COCO_PROOF_WORKTREE", &self.cwd)
            .env("COCO_PROOF_CODEX", &self.binary)
            .env("COCO_PROOF_PRIVATE", &self.private)
            .env(
                "COCO_PROOF_DIGEST",
                hex::encode(Sha256::digest(self.bearer.as_bytes())),
            )
            .arg("--config")
            .arg(&self.config)
            .args([
                "--host",
                DOCKER_SOCKET,
                "compose",
                "--env-file",
                "/dev/null",
                "--file",
                COMPOSE_FILE,
                "--project-name",
                &self.project,
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = timeout(Duration::from_secs(18), self.command().args(args).output())
            .await
            .with_context(|| format!("Compose {} timed out for {}", args[0], self.project))??;
        ensure!(
            output.status.success(),
            "Compose {} failed for {}: {}",
            args[0],
            self.project,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    pub async fn start(&self) -> Result<()> {
        let startup = self
            .run(&[
                "up",
                "--wait",
                "--wait-timeout",
                "10",
                "--no-build",
                "--pull",
                "never",
            ])
            .await;
        if let Err(error) = startup {
            let log = self
                .run(&["logs", "--no-color", "--tail", "12", "worker"])
                .await
                .unwrap_or_else(|_| "worker log unavailable".to_owned());
            return Err(error.context(format!("worker startup log: {log}")));
        }
        let version = self
            .run(&["exec", "-T", "worker", "/proof/codex", "--version"])
            .await?;
        ensure!(
            version.trim() == "codex-cli 0.171.0",
            "unexpected worker Codex version: {version:?}"
        );
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        self.run(&["down", "--timeout", "3"]).await?;
        let remaining = self.run(&["ps", "--all", "--quiet"]).await?;
        ensure!(
            remaining.trim().is_empty(),
            "test project {} still has containers",
            self.project
        );
        Ok(())
    }

    pub async fn instance_id(&self) -> Result<String> {
        let id = self.run(&["ps", "--quiet", "worker"]).await?;
        ensure!(
            id.trim().len() == 64 && id.trim().bytes().all(|byte| byte.is_ascii_hexdigit()),
            "expected one running worker in {}",
            self.project
        );
        Ok(id.trim().to_owned())
    }

    pub async fn read_private(&self, name: &str) -> Result<String> {
        let path = self.private_file(name);
        self.run(&[
            "exec",
            "-T",
            "worker",
            "cat",
            path.to_str().context("non-UTF-8 fixture path")?,
        ])
        .await
    }

    pub async fn sees_shared_directory(&self, directory: &Path) -> Result<bool> {
        let canonical = directory.canonicalize()?;
        let witness = tempfile::Builder::new()
            .prefix(".coco-path-proof-")
            .tempdir_in(&canonical)?;
        let challenge = uuid::Uuid::new_v4().to_string();
        fs::write(witness.path().join("challenge"), format!("{challenge}\n"))?;
        let output = self
            .run(&[
                "exec",
                "-T",
                "worker",
                "/bin/sh",
                "-euc",
                r#"
if ! cd -- "$1" || [ "$(pwd -P)" != "$1" ]; then
    printf 'not-shared\n'
elif ! grep -Fxq -- "$3" "$2/challenge"; then
    printf 'not-shared\n'
else
    printf 'worker:%s\n' "$3" > "$2/receipt"
    printf 'seen\n'
fi
"#,
                "coco-path-proof",
                canonical.to_str().context("non-UTF-8 directory")?,
                witness.path().to_str().context("non-UTF-8 witness")?,
                &challenge,
            ])
            .await?;
        match output.as_str() {
            "not-shared\n" => Ok(false),
            "seen\n" => {
                let receipt = fs::read_to_string(witness.path().join("receipt"))?;
                ensure!(
                    receipt == format!("worker:{challenge}\n"),
                    "worker reply not visible to the coordinator"
                );
                Ok(true)
            }
            _ => bail!("invalid path proof response"),
        }
    }

    pub async fn connect(&self) -> Result<Relay> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("ws://{}", listener.local_addr()?);
        let worker = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await?;
                worker.forward(stream).await?;
            }
        });
        Ok(Relay {
            endpoint,
            task: Some(task),
        })
    }

    async fn forward(&self, stream: TcpStream) -> Result<()> {
        // Move bytes only. The native bearer handshake still terminates in Codex.
        // A time limit also bounds the in-container nc if its Docker client dies.
        let mut child = self
            .command()
            .args([
                "exec",
                "-T",
                "worker",
                "timeout",
                "45",
                "nc",
                "127.0.0.1",
                WORKER_PORT,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().context("tunnel has no stdin")?;
        let mut stdout = child.stdout.take().context("tunnel has no stdout")?;
        let (mut read, mut write) = stream.into_split();
        tokio::select! {
            _ = copy(&mut read, &mut stdin) => {},
            _ = copy(&mut stdout, &mut write) => {},
        }
        child.start_kill()?;
        timeout(Duration::from_secs(3), child.wait()).await??;
        Ok(())
    }
}

pub(super) struct Relay {
    endpoint: String,
    task: Option<JoinHandle<Result<()>>>,
}

impl Relay {
    pub async fn disconnect(mut self) -> Result<()> {
        let task = self.task.take().context("no live test relay")?;
        task.abort();
        match task.await {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
