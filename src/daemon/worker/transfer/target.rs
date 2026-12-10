//! Verify an isolated target history without loading it into the live App
//! Server. The checkout is still empty: no transferred config is active.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::{blocked, history::require_seal, request, validate_rollout};
use crate::codex::{CodexClient, CodexClientOptions};
use crate::coordinator::WorkerRuntime as _;
use crate::daemon::worker::{CodexWorker, WorkerError};
use crate::diagnostics::{capture_command, parse_version};
use crate::domain::workspace_transfer::{ArchivedConversation, MoveCodexVersion};

type Result<T> = std::result::Result<T, WorkerError>;
static VERSION_PROBES: Semaphore = Semaphore::const_new(4);

impl CodexWorker {
    pub(in crate::daemon::worker) async fn checked_native_transfer_probe_version(
        &self,
    ) -> Result<MoveCodexVersion> {
        let version = self
            .transfer_version()
            .ok_or_else(|| blocked("the destination requires verified Codex 0.171.0 or 0.175.0"))?;
        let binary = self
            .transfer_probe_binary
            .as_ref()
            .ok_or_else(|| blocked("the destination's native Move verifier is unavailable"))?;
        let _slot = VERSION_PROBES
            .try_acquire()
            .map_err(|_| blocked("the destination's Move verifier checks are busy; retry"))?;
        let home = tempfile::tempdir().map_err(WorkerError::runtime)?;
        let mut command = Command::new(binary);
        command
            .env_clear()
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("PATH", "")
            .arg("--version");
        let output = capture_command(command)
            .await
            .map_err(|_| blocked("could not read the destination's Move verifier version"))?;
        if parse_version(&output, "codex-cli ").as_deref() != Some(version.release()) {
            return Err(blocked(
                "the destination's Codex Move verifier does not match its running App Server; restart cocod with the intended Codex release",
            ));
        }
        Ok(version)
    }

    pub(in crate::daemon::worker) async fn probe_native_transfer_history(
        &self,
        stage: &Path,
        cwd: &Path,
        conversation: &ArchivedConversation,
    ) -> Result<()> {
        let version = self
            .transfer_version()
            .ok_or_else(|| blocked("the pinned native target verifier is unavailable"))?;
        let binary = self
            .transfer_probe_binary
            .as_ref()
            .ok_or_else(|| blocked("the pinned native target verifier is unavailable"))?;
        let stage = stage.canonicalize().map_err(WorkerError::runtime)?;
        let home = stage.join("codex-home");
        let path = home.join("sessions").join(&conversation.relative_path);
        let bytes = tokio::fs::read(path).await.map_err(WorkerError::runtime)?;
        let provider = validate_rollout(&bytes, &conversation.id, &conversation.source_cwd)?;
        let rollout_bytes = bytes.len() as u64;
        drop(bytes);
        write_probe_config(&home, &provider).await?;
        let probe = Probe {
            binary,
            version,
            cwd: cwd.canonicalize().map_err(WorkerError::runtime)?,
            home,
            environment_home: stage.join("probe-home"),
            conversation,
            provider,
            rollout_bytes,
        };
        probe.verify().await
    }
}

struct Probe<'a> {
    binary: &'a Path,
    version: MoveCodexVersion,
    cwd: PathBuf,
    home: PathBuf,
    environment_home: PathBuf,
    conversation: &'a ArchivedConversation,
    provider: String,
    rollout_bytes: u64,
}

impl Probe<'_> {
    fn rollout(&self) -> PathBuf {
        self.home
            .join("sessions")
            .join(&self.conversation.relative_path)
    }

    async fn spawn(&self) -> Result<(CodexClient, tokio::task::JoinHandle<()>)> {
        let options = CodexClientOptions {
            codex_binary: self.binary.to_owned(),
            codex_home: Some(self.home.clone()),
            worker_placement_pilot: true,
            transfer_probe_home: Some(self.environment_home.clone()),
            ..Default::default()
        };
        let (client, mut events) =
            tokio::time::timeout(Duration::from_secs(15), CodexClient::spawn(options))
                .await
                .map_err(|_| blocked("isolated target App Server startup timed out"))?
                .map_err(|_| blocked("isolated Codex App Server could not start"))?;
        let events = tokio::spawn(async move { while events.recv().await.is_some() {} });
        if MoveCodexVersion::from_server(client.server_version()) != Some(self.version) {
            let _ = client.close().await;
            events.abort();
            return Err(blocked("isolated target Codex version changed"));
        }
        Ok((client, events))
    }

    async fn verify(&self) -> Result<()> {
        let (client, events) = self.spawn().await?;
        let result = self.resume(&client).await;
        finish(client, events, result).await?;
        let (client, events) = self.spawn().await?;
        let result = self.cold_read(&client).await;
        finish(client, events, result).await
    }

    async fn resume(&self, client: &CodexClient) -> Result<()> {
        let config = request(
            client,
            "config/read",
            json!({"includeLayers":false,"cwd":self.cwd}),
        )
        .await?;
        let effective = config["config"]
            .as_object()
            .ok_or_else(|| blocked("isolated verifier did not return effective configuration"))?;
        if effective.get("model_provider").and_then(Value::as_str) != Some(self.provider.as_str())
            || effective.get("mcp_servers").is_some_and(|servers| {
                !servers.is_null() && !servers.as_object().is_some_and(serde_json::Map::is_empty)
            })
        {
            return Err(blocked("host settings would affect the isolated verifier"));
        }
        let id = &self.conversation.id;
        let read = request(
            client,
            "thread/read",
            json!({"threadId":id,"includeTurns":false}),
        )
        .await?;
        self.binding(&read["thread"], &self.conversation.source_cwd)?;
        let reply = request(
            client,
            "thread/resume",
            json!({
                "threadId": id,
                "excludeTurns": true,
                "modelProvider": self.provider,
                "cwd": self.cwd,
                "runtimeWorkspaceRoots": [&self.cwd],
                "approvalPolicy": "never",
                "sandbox": "read-only"
            }),
        )
        .await?;
        if reply["cwd"].as_str().map(Path::new) != Some(&self.cwd) {
            return Err(blocked("native resume selected a different target cwd"));
        }
        self.binding(&reply["thread"], &self.cwd)?;
        require_seal(client, self.conversation, self.rollout_bytes).await?;
        if let Some(name) = &self.conversation.name {
            request(
                client,
                "thread/name/set",
                json!({"threadId":id,"name":name}),
            )
            .await?;
        }
        Ok(())
    }

    async fn cold_read(&self, client: &CodexClient) -> Result<()> {
        let reply = request(
            client,
            "thread/read",
            json!({"threadId":self.conversation.id,"includeTurns":false}),
        )
        .await?;
        let thread = &reply["thread"];
        if thread["status"]["type"] != "notLoaded"
            || thread["name"].as_str() != self.conversation.name.as_deref()
        {
            return Err(blocked(
                "cold native read did not retain the inactive title/binding",
            ));
        }
        self.binding(thread, &self.cwd)?;
        require_seal(client, self.conversation, self.rollout_bytes).await
    }

    fn binding(&self, thread: &Value, cwd: &Path) -> Result<()> {
        if thread["id"] != self.conversation.id
            || thread["cwd"].as_str().map(Path::new) != Some(cwd)
            || thread["path"].as_str().map(Path::new) != Some(self.rollout().as_path())
        {
            return Err(blocked(
                "unexpected native binding during target verification",
            ));
        }
        Ok(())
    }
}

async fn write_probe_config(home: &Path, provider: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;
    // Use only the recorded provider's identifier, not its real settings.
    let mut config = format!(
        r#"
model_provider = "{provider}"
model = "gpt-6.2-sol"
approval_policy = "never"
sandbox_mode = "read-only"
check_for_update_on_startup = false

[features]
remote_plugin = false
"#
    );
    if provider != "openai" {
        config.push_str(&format!(
            r#"
[model_providers.{provider}]
name = "CoCo transfer verification only"
base_url = "http://127.0.0.1:9/v1"
wire_api = "responses"
requires_openai_auth = false
"#
        ));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(home.join("config.toml"))
        .await
        .map_err(WorkerError::runtime)?;
    file.write_all(config.as_bytes())
        .await
        .map_err(WorkerError::runtime)
}

async fn finish(
    client: CodexClient,
    events: tokio::task::JoinHandle<()>,
    result: Result<()>,
) -> Result<()> {
    let closed = client
        .close()
        .await
        .map_err(|_| blocked("isolated target App Server did not close"));
    events.abort();
    result.and(closed)
}
