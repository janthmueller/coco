use super::*;
use uuid::Uuid;

pub(super) struct TestHome {
    pub(super) paths: TestPaths,
    pub(super) repository: PathBuf,
    daemon: Child,
    app: tokio::task::JoinHandle<Result<()>>,
    completion: Option<oneshot::Sender<()>>,
    pub(super) observations: Arc<Mutex<Vec<Value>>>,
}

impl TestHome {
    pub(super) async fn start(root: &Path) -> Result<Self> {
        Self::launch(root, Self::prepare(root)?, None).await
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn start_with_worker(root: &Path, worker: Uuid) -> Result<Self> {
        let paths = Self::prepare(root)?;
        let config = format!(
            "[workers.caller-machine]\nssh = 'fixture-worker'\ninstallation_id = '{worker}'\n"
        );
        let preview = WorkerPreview::prepare(root, &paths, &config, "exit 97", false)?;
        Self::launch(root, paths, Some(preview)).await
    }

    pub(super) fn prepare(root: &Path) -> Result<TestPaths> {
        fs::create_dir(root)?;
        let paths = TestPaths::new(root);
        prepare_repository(&root.join("repository"))?;
        fs::create_dir(&paths.home)?;
        write_fake_codex(&paths.fake_codex)?;
        Ok(paths)
    }

    pub(super) async fn restart(root: &Path) -> Result<Self> {
        let mut paths = TestPaths::new(root);
        // The old marker is not evidence that the new App Server has started.
        paths.codex_args = root.join("restart-fake-codex.args");
        Self::launch(root, paths, None).await
    }

    pub(super) async fn launch(
        root: &Path,
        paths: TestPaths,
        preview: Option<WorkerPreview>,
    ) -> Result<Self> {
        let repository = root.join("repository");
        let log = root.join("daemon.log");
        let mut daemon = spawn_daemon_with(&paths, &log, |command| {
            command.env_remove("COCO_ALLOW_WORKER_REGISTRATION");
            if let Some(preview) = &preview {
                command
                    .env("COCO_EXPERIMENTAL_REMOTE_WORKERS", "1")
                    .env(
                        "COCO_ALLOW_WORKER_REGISTRATION",
                        if preview.registration { "1" } else { "0" },
                    )
                    .env("PATH", &preview.search_path);
                for (key, _) in std::env::vars_os()
                    .filter(|(key, _)| key.to_string_lossy().starts_with("CODEX_EXEC_SERVER_"))
                {
                    command.env_remove(key);
                }
            }
        })?;
        wait_for_file(&paths.codex_args, &mut daemon, &log).await?;
        let arguments = read_arguments(&paths.codex_args)?;
        let base_args = if preview.is_some() {
            ensure!(
                arguments
                    .get(..4)
                    .is_some_and(|args| args == ["--disable", "goals", "--disable", "hooks"]),
                "missing worker-placement App Server flags"
            );
            &arguments[4..]
        } else {
            arguments.as_slice()
        };
        let endpoint = verify_app_server_arguments(base_args, &paths.token)?;
        let listener = TcpListener::bind(endpoint.trim_start_matches("ws://")).await?;
        let (finish, completion) = oneshot::channel();
        let observations = Arc::new(Mutex::new(Vec::new()));
        let app = start_fixture(
            listener,
            observations.clone(),
            completion,
            preview.is_some().then_some("0.171.0"),
        );
        wait_for_file(&paths.socket, &mut daemon, &log).await?;
        run_cli(&paths, &repository, &["repo", "add", "."]).await?;
        Ok(Self {
            paths,
            repository,
            daemon,
            app,
            completion: Some(finish),
            observations,
        })
    }

    pub(super) async fn create(&self, name: &str) -> Result<Value> {
        run_cli(&self.paths, &self.repository, &["create", name]).await?;
        Ok(named_workspace_status(&self.paths, &self.repository, name).await?["workspace"].clone())
    }

    pub(super) async fn finish_turn(&mut self, name: &str) -> Result<()> {
        let status = wait_for_named_workspace_phase(
            &self.paths,
            &self.repository,
            name,
            "waiting_for_approval",
        )
        .await?;
        let decision = status["openDecisions"][0]["id"]
            .as_str()
            .context("missing test approval")?;
        run_cli(
            &self.paths,
            &self.repository,
            &["decide", decision, "--choice", "1"],
        )
        .await?;
        self.complete_turn(name).await
    }

    pub(super) async fn complete_turn(&mut self, name: &str) -> Result<()> {
        self.completion
            .take()
            .context("test turn is already done")?
            .send(())
            .map_err(|()| anyhow::anyhow!("fake turn was lost"))?;
        wait_for_named_workspace_phase(&self.paths, &self.repository, name, "idle").await?;
        Ok(())
    }

    pub(super) async fn stop(mut self) -> Result<()> {
        interrupt(&self.daemon).await?;
        assert!(
            timeout(PROCESS_TIMEOUT, self.daemon.wait())
                .await??
                .success()
        );
        timeout(PROCESS_TIMEOUT, self.app).await???;
        Ok(())
    }
}

pub(super) struct WorkerPreview {
    search_path: std::ffi::OsString,
    registration: bool,
}

impl WorkerPreview {
    #[cfg(target_os = "linux")]
    pub(super) fn prepare(
        root: &Path,
        paths: &TestPaths,
        config: &str,
        ssh_script: &str,
        registration: bool,
    ) -> Result<Self> {
        fs::write(&paths.workers, config)?;
        fs::create_dir_all(&paths.codex_home)?;
        fs::write(
            paths.codex_home.join("environments.toml"),
            "default = 'none'\ninclude_local = true\n",
        )?;
        let bin = root.join("fixture-bin");
        fs::create_dir(&bin)?;
        let ssh = bin.join("ssh");
        fs::write(&ssh, format!("#!/bin/sh\nset -eu\n{ssh_script}\n"))?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
        let search_path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))?;
        Ok(Self {
            search_path,
            registration,
        })
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn provision_worker(root: &Path) -> Result<(PathBuf, Uuid)> {
    use std::os::unix::fs::DirBuilderExt as _;

    let worker_state = root.canonicalize()?.join("worker-state");
    fs::DirBuilder::new().mode(0o700).create(&worker_state)?;
    let output = timeout(
        PROCESS_TIMEOUT,
        Command::new(env!("CARGO_BIN_EXE_cocod"))
            .kill_on_drop(true)
            .env_clear()
            .env("COCO_WORKER_STATE_DIR", &worker_state)
            .args(["--worker-mode", "provision"])
            .output(),
    )
    .await??;
    let output = cli_json(&output)?;
    let id = serde_json::from_value(output["worker"].clone())?;
    Ok((worker_state, id))
}
