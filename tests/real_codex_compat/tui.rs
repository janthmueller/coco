use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use super::{COMPATIBILITY_TIMEOUT, FORK_WORKSPACE_NAME, POLL_INTERVAL, TestPaths, shell_word};

const SESSION: &str = "coco-real-tui";
const EXIT_MARKER: &str = "__COCO_REAL_TUI_EXIT__=";
const INHERITED_HISTORY_MARKER: &str = "coco-native-history";

#[path = "tui/clients.rs"]
mod clients;

#[path = "tui/temporary.rs"]
mod temporary;

#[path = "tui/ai.rs"]
mod ai;

#[path = "tui/statusline.rs"]
mod statusline;

pub(super) async fn verify_inherited_context_resume(
    paths: &TestPaths,
    codex_binary: &Path,
    repository: &Path,
) -> Result<()> {
    ensure_tmux_available().await?;
    let first = TmuxServer::new(paths.data_dir.join("real-tui-first.tmux.sock"));
    let second = TmuxServer::new(paths.data_dir.join("real-tui-second.tmux.sock"));
    let command = jump_command(paths, codex_binary, repository);
    start_jump(&first, &command).await?;
    wait_for_inherited_history(&first, "first").await?;
    let original = clients::verify(paths, codex_binary, repository, 1).await?;
    start_jump(&second, &command).await?;
    wait_for_inherited_history(&second, "second").await?;
    let both = clients::verify(paths, codex_binary, repository, 2).await?;
    ensure!(
        both[0]["metadata"]["integration"]["scope"] != both[1]["metadata"]["integration"]["scope"],
        "native TUI clients in separate tmux servers had the same scope"
    );

    ensure_tui_is_open(&first, "first").await?;
    close_tui(&first, "first").await?;
    let remaining = clients::verify(paths, codex_binary, repository, 1).await?;
    ensure!(
        remaining[0]["id"] != original[0]["id"],
        "closing the first TUI removed the wrong client"
    );
    ensure_tui_is_open(&second, "second after the first exited").await?;
    close_tui(&second, "second").await?;
    clients::verify(paths, codex_binary, repository, 0).await?;
    Ok(())
}

async fn start_jump(server: &TmuxServer, command: &str) -> Result<()> {
    // A long environment/prompt can exceed the terminal's canonical input
    // buffer before Bash sees it. Send only a short private script path.
    let script = server.socket.with_extension("launch.sh");
    fs::write(&script, command)?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o600))?;
    let launch = format!(
        "env -u BASH_ENV -u ENV bash --noprofile --norc {}",
        shell_word(&script)
    );
    server.start().await?;
    server.send_literal(&launch).await?;
    server.send_keys(&["Enter"]).await
}

async fn wait_for_inherited_history(server: &TmuxServer, label: &str) -> Result<()> {
    let deadline = Instant::now() + COMPATIBILITY_TIMEOUT;
    let screen = loop {
        let screen = server.capture().await?;
        if let Some(status) = exit_status(&screen) {
            bail!(
                "the {label} real Codex TUI exited before rendering inherited history with status \
                 {status}:\n{screen}"
            );
        }
        if screen.contains(INHERITED_HISTORY_MARKER) {
            break screen;
        }
        if Instant::now() >= deadline {
            bail!(
                "the {label} real Codex TUI did not render inherited history before timeout:\n{screen}"
            );
        }
        sleep(POLL_INTERVAL).await;
    };
    ensure!(
        screen.contains(FORK_WORKSPACE_NAME),
        "the {label} real Codex TUI rendered history without the inherited workspace name:\n{screen}"
    );
    Ok(())
}

async fn ensure_tui_is_open(server: &TmuxServer, label: &str) -> Result<()> {
    let screen = server.capture().await?;
    ensure!(
        exit_status(&screen).is_none() && screen.contains(INHERITED_HISTORY_MARKER),
        "the {label} real Codex TUI was no longer attached:\n{screen}"
    );
    Ok(())
}

async fn close_tui(server: &TmuxServer, label: &str) -> Result<()> {
    server.send_keys(&["C-d"]).await?;
    let deadline = Instant::now() + COMPATIBILITY_TIMEOUT;
    loop {
        let screen = server.capture().await?;
        if let Some(status) = exit_status(&screen) {
            ensure!(
                status == 0,
                "the {label} real Codex TUI exited unsuccessfully after Ctrl+D:\n{screen}"
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("the {label} real Codex TUI did not exit after Ctrl+D:\n{screen}");
        }
        sleep(POLL_INTERVAL).await;
    }
}

pub(super) fn install_dummy_auth(paths: &TestPaths) -> Result<()> {
    let auth = paths.codex_home.join("auth.json");
    fs::write(
        &auth,
        r#"{"OPENAI_API_KEY":"sk-coco-compat-test","tokens":null,"last_refresh":null}"#,
    )?;
    fs::set_permissions(auth, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

pub(super) fn trust_projects(paths: &TestPaths, projects: &[&Path]) -> Result<()> {
    let config_path = paths.codex_home.join("config.toml");
    let mut config: toml::Table = match fs::read_to_string(&config_path) {
        Ok(config) => toml::from_str(&config)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(error) => return Err(error.into()),
    };
    let configured_projects = config
        .entry("projects")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .context("test config projects must be a table")?;
    for project in projects {
        let project = project
            .canonicalize()
            .with_context(|| format!("could not canonicalize {}", project.display()))?;
        configured_projects.insert(
            project
                .to_str()
                .context("test project path is not UTF-8")?
                .to_owned(),
            toml::Value::Table(toml::Table::from_iter([(
                "trust_level".to_owned(),
                toml::Value::String("trusted".to_owned()),
            )])),
        );
    }
    fs::write(config_path, toml::to_string(&config)?)?;
    Ok(())
}

async fn ensure_tmux_available() -> Result<()> {
    let output = timeout(
        COMPATIBILITY_TIMEOUT,
        Command::new("tmux").arg("-V").output(),
    )
    .await
    .context("timed out while checking tmux")?
    .context("the real TUI compatibility check requires tmux on PATH")?;
    ensure!(
        output.status.success(),
        "the real TUI compatibility check requires a working tmux: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn jump_command(paths: &TestPaths, codex_binary: &Path, repository: &Path) -> String {
    jump_command_for(paths, codex_binary, repository, FORK_WORKSPACE_NAME)
}

fn jump_command_for(
    paths: &TestPaths,
    codex_binary: &Path,
    repository: &Path,
    workspace: &str,
) -> String {
    let coco = Path::new(env!("CARGO_BIN_EXE_coco"));
    let assignments = [
        ("HOME", paths.home.as_path()),
        ("CODEX_HOME", paths.codex_home.as_path()),
        ("COCO_CODEX_BINARY", codex_binary),
        ("COCO_DATA_DIR", paths.data_dir.as_path()),
        ("COCO_DATABASE_PATH", paths.database.as_path()),
        ("COCO_SOCKET_PATH", paths.socket.as_path()),
        ("COCO_CODEX_ENDPOINT_PATH", paths.endpoint.as_path()),
        ("COCO_CODEX_TOKEN_PATH", paths.token.as_path()),
        ("COCO_WORKTREES_DIR", paths.worktrees.as_path()),
    ]
    .into_iter()
    .map(|(name, value)| format!("{name}={}", shell_word(value)))
    .collect::<Vec<_>>()
    .join(" ");
    format!(
        "cd {} && env -u OPENAI_API_KEY -u CODEX_API_KEY -u OPENAI_BASE_URL TERM=xterm-256color RUST_LOG=warn {assignments} {} jump {}; \
         status=$?; printf '\\n{EXIT_MARKER}%s\\n' \"$status\"",
        shell_word(repository),
        shell_word(coco),
        shell_word(Path::new(workspace)),
    )
}

pub(super) async fn verify_remote_worker_jump(
    paths: &TestPaths,
    binary: &Path,
    repository: &Path,
    workspace: &str,
) -> Result<()> {
    ensure_tmux_available().await?;
    let server = TmuxServer::new(paths.data_dir.join("worker-jump.tmux.sock"));
    start_jump(
        &server,
        &jump_command_for(paths, binary, repository, workspace),
    )
    .await?;
    wait_for_screen(&server, "Isolated routing verified.").await?;
    server.send_literal("Verify attachment routing").await?;
    sleep(std::time::Duration::from_millis(160)).await;
    server.send_keys(&["Enter"]).await?;
    wait_for_screen(&server, "Worker TUI routing verified.").await?;
    close_tui(&server, "routed worker").await?;

    let shell = TmuxServer::new(paths.data_dir.join("worker-shell.tmux.sock"));
    start_jump(
        &shell,
        &jump_command_for(paths, binary, repository, workspace),
    )
    .await?;
    wait_for_screen(&shell, "Worker TUI routing verified.").await?;
    let forbidden = paths.data_dir.join("unrouted-shell-output");
    shell.send_literal("!").await?;
    sleep(std::time::Duration::from_millis(160)).await;
    shell
        .send_literal(&format!("printf 'unrouted' > {}", shell_word(&forbidden)))
        .await?;
    sleep(std::time::Duration::from_millis(160)).await;
    shell.send_keys(&["Enter"]).await?;
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let screen = shell.capture().await?;
        if let Some(status) = exit_status(&screen) {
            ensure!(
                status != 0 && screen.contains("thread/shellCommand failed in TUI"),
                "direct shell was not denied:\n{screen}"
            );
            ensure!(
                !forbidden.exists(),
                "direct shell executed outside the worker route"
            );
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "the exact native TUI did not report a direct-shell failure:\n{screen}"
        );
        sleep(POLL_INTERVAL).await;
    }
}

#[cfg(target_os = "linux")]
pub(super) struct WorkerJump(TmuxServer);

#[cfg(target_os = "linux")]
impl WorkerJump {
    pub(super) async fn open(
        paths: &TestPaths,
        binary: &Path,
        repo: &Path,
        workspace: &str,
    ) -> Result<Self> {
        Self::open_with_marker(
            paths,
            binary,
            repo,
            workspace,
            "Isolated routing verified.",
            std::time::Duration::from_secs(10),
        )
        .await
    }

    pub(super) async fn open_empty(
        paths: &TestPaths,
        binary: &Path,
        repo: &Path,
        workspace: &str,
    ) -> Result<Self> {
        // Unlike resuming a warm fixture, the first jump provisions a native
        // executor and saves a thread before tmux can show the prompt.
        Self::open_with_marker(
            paths,
            binary,
            repo,
            workspace,
            "for shortcuts",
            std::time::Duration::from_secs(35),
        )
        .await
    }

    pub(super) async fn open_with_marker(
        paths: &TestPaths,
        binary: &Path,
        repo: &Path,
        workspace: &str,
        marker: &str,
        budget: std::time::Duration,
    ) -> Result<Self> {
        ensure_tmux_available().await?;
        let server = TmuxServer::new(paths.data_dir.join("ssh-worker-tui.sock"));
        start_jump(&server, &jump_command_for(paths, binary, repo, workspace)).await?;
        wait_for_screen_within(&server, marker, budget).await?;
        Ok(Self(server))
    }

    pub(super) async fn close(self) -> Result<()> {
        close_tui(&self.0, "worker jump").await
    }

    pub(super) async fn send(&self, text: &str) -> Result<()> {
        self.0.send_literal(text).await?;
        sleep(std::time::Duration::from_millis(160)).await;
        self.0.send_keys(&["Enter"]).await
    }

    pub(super) async fn wait_for(&self, text: &str) -> Result<()> {
        wait_for_screen(&self.0, text).await
    }

    pub(super) async fn wait_for_within(
        &self,
        text: &str,
        budget: std::time::Duration,
    ) -> Result<()> {
        wait_for_screen_within(&self.0, text, budget).await
    }

    pub(super) async fn wait_for_worker_loss(&self) -> Result<()> {
        let deadline = Instant::now() + std::time::Duration::from_secs(12);
        let mut refused = false;
        loop {
            let screen = self.0.capture().await?;
            if let Some(status) = exit_status(&screen) {
                ensure!(
                    refused && status == 0,
                    "lost-worker jump did not report the routing failure:\n{screen}"
                );
                return Ok(());
            }
            if !refused && screen.contains("worker execution connection is unavailable") {
                // A rejected turn leaves the conversation open and may restore
                // the unsent text. Clear that draft, then leave the view.
                refused = true;
                self.0.send_keys(&["C-u", "C-d"]).await?;
            }
            ensure!(
                Instant::now() < deadline,
                "jump retained a lost worker attachment:\n{screen}"
            );
            sleep(POLL_INTERVAL).await;
        }
    }
}

async fn wait_for_screen(server: &TmuxServer, text: &str) -> Result<()> {
    wait_for_screen_within(server, text, std::time::Duration::from_secs(10)).await
}

async fn wait_for_screen_within(
    server: &TmuxServer,
    text: &str,
    budget: std::time::Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let screen = server.capture().await?;
        ensure!(
            exit_status(&screen).is_none(),
            "TUI exited while waiting for {text:?}:\n{screen}"
        );
        if screen.contains(text) {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "TUI did not display {text:?}:\n{screen}"
        );
        sleep(POLL_INTERVAL).await;
    }
}

fn exit_status(screen: &str) -> Option<i32> {
    screen
        .lines()
        .find_map(|line| line.trim().strip_prefix(EXIT_MARKER))
        .and_then(|status| status.parse().ok())
}

struct TmuxServer {
    socket: PathBuf,
}

impl TmuxServer {
    fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    async fn start(&self) -> Result<()> {
        self.run([
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            SESSION,
            "-x",
            "120",
            "-y",
            "40",
            "env HISTFILE=/dev/null bash --noprofile --norc",
        ])
        .await
        .map(|_| ())
    }

    async fn capture(&self) -> Result<String> {
        let output = self
            .run(["capture-pane", "-p", "-t", SESSION, "-S", "-"])
            .await?;
        String::from_utf8(output.stdout).context("tmux captured non-UTF-8 terminal output")
    }

    async fn send_keys(&self, keys: &[&str]) -> Result<()> {
        let mut arguments = vec!["send-keys", "-t", SESSION];
        arguments.extend_from_slice(keys);
        self.run(arguments).await.map(|_| ())
    }

    async fn send_literal(&self, value: &str) -> Result<()> {
        self.run(["send-keys", "-l", "-t", SESSION, value])
            .await
            .map(|_| ())
    }

    async fn run<I, S>(&self, arguments: I) -> Result<std::process::Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let output = timeout(
            COMPATIBILITY_TIMEOUT,
            Command::new("tmux")
                .arg("-S")
                .arg(&self.socket)
                .args(arguments)
                .output(),
        )
        .await
        .context("tmux command timed out")??;
        ensure!(
            output.status.success(),
            "tmux command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }
}

impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .arg("-S")
            .arg(&self.socket)
            .arg("kill-server")
            .output();
    }
}
