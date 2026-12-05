use super::super::*;
use sha2::{Digest, Sha256};

pub(super) struct Executor {
    child: Child,
    pub label: String,
    pub cwd: PathBuf,
    endpoint: String,
    token: String,
}

impl Executor {
    pub async fn spawn(paths: &TestPaths, binary: &Path, label: &str) -> Result<Self> {
        let cwd = paths.data_dir.join(label);
        let home = paths.data_dir.join(format!("{label}-home"));
        fs::create_dir_all(&cwd)?;
        fs::create_dir_all(&home)?;
        fs::write(cwd.join("seed.txt"), format!("seed:{label}\n"))?;
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let mut child = Command::new(binary)
            .args([
                "exec-server",
                "--listen",
                "ws://127.0.0.1:0",
                "--ws-auth",
                "capability-token",
                "--ws-token-sha256",
                &digest,
            ])
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("COCO_EXECUTOR_PROOF", label)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(fs::File::create(
                paths.data_dir.join(format!("{label}.log")),
            )?))
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout =
            BufReader::new(child.stdout.take().context("executor stdout missing")?).lines();
        let endpoint = timeout(Duration::from_secs(10), stdout.next_line())
            .await??
            .context("executor exited before publishing endpoint")?;
        let address = endpoint
            .strip_prefix("ws://")
            .context("executor endpoint is not ws")?
            .parse::<std::net::SocketAddr>()?;
        ensure!(
            address.ip().is_loopback() && address.port() != 0,
            "nonlocal executor endpoint"
        );
        Ok(Self {
            child,
            label: label.to_owned(),
            cwd,
            endpoint,
            token,
        })
    }

    pub fn registration(&self) -> Value {
        json!({"environmentId": self.label, "execServerUrl": self.endpoint,
            "authBearerToken": self.token, "connectTimeoutMs": 5000})
    }

    pub fn selection(&self) -> Value {
        json!({"environmentId": self.label, "cwd": self.cwd, "runtimeWorkspaceRoots": [&self.cwd]})
    }

    #[cfg(target_os = "linux")]
    pub fn pid(&self) -> Result<u32> {
        self.child.id().context("executor already stopped")
    }

    pub async fn stop(mut self) -> Result<()> {
        self.child.start_kill()?;
        timeout(Duration::from_secs(5), self.child.wait()).await??;
        Ok(())
    }
}
