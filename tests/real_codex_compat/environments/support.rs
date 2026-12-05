use super::super::*;
use super::{
    MODEL,
    executor::Executor,
    provider::{self, Provider},
};

pub(super) struct Fixture {
    _temporary: tempfile::TempDir,
    paths: TestPaths,
    binary: PathBuf,
    pub coordinator: PathBuf,
    server: Option<RealAppServer>,
    pub executors: Vec<Executor>,
    pub provider: Provider,
}

impl Fixture {
    pub async fn new() -> Result<Self> {
        Self::with_integrations(false).await
    }

    pub async fn with_integrations(integrations: bool) -> Result<Self> {
        require_explicit_opt_in()?;
        ensure!(
            codex_compat::expected_version() == "codex-cli 0.171.0",
            "this proof is specific to native 0.171.0"
        );
        let binary = env::var_os(CODEX_BINARY_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| "codex".into());
        let temporary = tempfile::tempdir()?;
        let paths = TestPaths::new(temporary.path());
        for path in [&paths.home, &paths.codex_home, &paths.data_dir] {
            fs::create_dir_all(path)?;
        }
        verify_codex_version(&binary, &paths).await?;
        let coordinator = paths.data_dir.join("coordinator");
        prepare_repository(&coordinator)?;
        fs::write(coordinator.join("seed.txt"), "seed:coordinator\n")?;
        let provider = Provider::start(&paths).await?;
        if integrations {
            super::integrations::install(&paths, &coordinator)?;
        }
        let mut executors = Vec::new();
        for label in ["executor-a", "executor-b"] {
            executors.push(Executor::spawn(&paths, &binary, label).await?);
        }
        let mut fixture = Self {
            _temporary: temporary,
            paths,
            binary,
            coordinator,
            server: None,
            executors,
            provider,
        };
        fixture.restart().await?;
        Ok(fixture)
    }

    pub async fn restart(&mut self) -> Result<()> {
        if let Some(server) = self.server.take() {
            server.stop().await?;
        }
        self.server = Some(
            RealAppServer::spawn_with_capabilities(
                &self.paths,
                &self.binary,
                &self.coordinator,
                "environment-proof",
                true,
            )
            .await?,
        );
        for index in 0..self.executors.len() {
            self.request("environment/add", self.executors[index].registration())
                .await?;
            self.request(
                "environment/info",
                json!({"environmentId": self.executors[index].label}),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.provider
            .watch(self.server.as_mut().unwrap().request(method, params))
            .await
    }

    #[cfg(target_os = "linux")]
    pub fn server_pid(&self) -> Result<u32> {
        self.server
            .as_ref()
            .context("server already stopped")?
            .child
            .id()
            .context("server PID missing")
    }

    pub async fn notification(&mut self, method: &str, thread: &str) -> Result<Value> {
        self.provider
            .watch(
                self.server
                    .as_mut()
                    .unwrap()
                    .wait_for_thread_notification(method, thread),
            )
            .await
    }

    pub async fn start_thread(&mut self, index: usize) -> Result<String> {
        let reply = self.request("thread/start", json!({
            "cwd": self.coordinator, "environments": [self.executors[index].selection()],
            "model": MODEL, "approvalPolicy": "never", "sandbox": "danger-full-access", "ephemeral": false,
            "config": {"bypass_hook_trust": true},
        })).await?;
        let id = reply["thread"]["id"]
            .as_str()
            .context("thread/start returned no id")?
            .to_owned();
        self.assert_selection(&id, Some(index)).await?;
        Ok(id)
    }

    pub async fn assert_selection(&mut self, thread: &str, index: Option<usize>) -> Result<()> {
        let reply = self
            .request(
                "thread/read",
                json!({"threadId": thread, "includeTurns": false}),
            )
            .await?;
        let actual = reply["thread"]["environments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let expected = index
            .map(|i| vec![self.executors[i].selection()])
            .unwrap_or_default();
        ensure!(
            actual == expected,
            "unexpected native environment selection: {actual:?}, expected {expected:?}"
        );
        Ok(())
    }

    pub async fn assert_default_selection(&mut self, thread: &str) -> Result<()> {
        let reply = self
            .request(
                "thread/read",
                json!({"threadId": thread, "includeTurns": false}),
            )
            .await?;
        let mut actual = reply["thread"]["environments"]
            .as_array()
            .context("missing default selection")?
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>();
        let mut expected = ["local", "executor-a", "executor-b"].map(|id| json!({
            "environmentId": id, "cwd": self.coordinator, "runtimeWorkspaceRoots": [&self.coordinator]
        }).to_string());
        actual.sort();
        expected.sort();
        ensure!(
            actual == expected,
            "resume/fork defaults changed: {actual:?}"
        );
        Ok(())
    }

    pub async fn select(&mut self, thread: &str, index: usize) -> Result<()> {
        let before = self.provider.count();
        self.request(
            "thread/settings/update",
            json!({"threadId": thread, "environments": [self.executors[index].selection()]}),
        )
        .await?;
        self.assert_selection(thread, Some(index)).await?;
        ensure!(
            self.provider.count() == before,
            "settings selection caused inference"
        );
        Ok(())
    }

    pub async fn probe(&mut self, thread: &str, index: usize, stage: &str) -> Result<()> {
        let actor = &self.executors[index].label;
        let command = format!(
            "set -eu; actor=${{COCO_EXECUTOR_PROOF:-coordinator}}; printf 'actor:%s\\n' \"$actor\"; cat seed.txt; grep \"seed:$actor\" seed.txt; printf '%s' \"$actor\" > {stage}.actor"
        );
        self.provider.push(provider::command(&command), None);
        self.provider.push(json!({"type": "custom_tool_call", "id": "env-patch", "call_id": "env-patch-call", "name": "apply_patch",
            "input": format!("*** Begin Patch\n*** Add File: {stage}.patch\n+patched:{actor}\n*** End Patch"), "status": "completed"}), Some(format!("actor:{actor}")));
        self.provider.push(
            provider::text("Environment proof complete."),
            Some(format!("{stage}.patch")),
        );
        self.request("turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": format!("Run isolated routing probe {stage}.")}]})).await?;
        let completed = self.notification("turn/completed", thread).await?;
        ensure!(
            completed["params"]["turn"]["status"] == "completed",
            "probe turn failed: {completed}"
        );
        for (candidate, executor) in self.executors.iter().enumerate() {
            if candidate == index {
                ensure!(
                    fs::read_to_string(executor.cwd.join(format!("{stage}.actor"))).with_context(
                        || format!(
                            "missing actor file for {stage}; coordinator content: {:?}",
                            fs::read_to_string(self.coordinator.join(format!("{stage}.actor")))
                                .ok()
                        )
                    )? == executor.label,
                    "command executed on wrong actor"
                );
                ensure!(
                    fs::read_to_string(executor.cwd.join(format!("{stage}.patch"))).with_context(
                        || format!(
                            "missing patch file for {stage}; coordinator content: {:?}",
                            fs::read_to_string(self.coordinator.join(format!("{stage}.patch")))
                                .ok()
                        )
                    )? == format!("patched:{}\n", executor.label),
                    "patch reached wrong cwd"
                );
            } else {
                ensure!(
                    !executor.cwd.join(format!("{stage}.actor")).exists()
                        && !executor.cwd.join(format!("{stage}.patch")).exists(),
                    "probe affected other executor"
                );
            }
        }
        ensure!(
            !self.coordinator.join(format!("{stage}.actor")).exists()
                && !self.coordinator.join(format!("{stage}.patch")).exists(),
            "tool silently executed on coordinator"
        );
        Ok(())
    }

    pub async fn finish(mut self, result: Result<()>) -> Result<()> {
        let mut cleanup = Ok(());
        if let Some(server) = self.server.take() {
            cleanup = server.stop().await;
        }
        for executor in self.executors.drain(..) {
            if let Err(error) = executor.stop().await {
                cleanup = Err(error);
            }
        }
        result?;
        self.provider.check()?;
        cleanup
    }
}
