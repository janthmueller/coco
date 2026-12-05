use super::*;

#[path = "openssh.rs"]
mod openssh;

#[cfg(target_os = "linux")]
pub(super) use openssh::ssh_exec;

const CHOOSE_PROMPTS: &[&str] = &[
    "Open workspace",
    "Send to workspace",
    "Create in repository",
];

pub(super) struct Client {
    root: PathBuf,
    cwd: PathBuf,
    search_path: std::ffi::OsString,
    pub(super) ssh_log: PathBuf,
    #[cfg(target_os = "linux")]
    worker_state: Option<PathBuf>,
}

impl Client {
    pub(super) async fn new(directory: &Path, home: &TestPaths, real_ssh: bool) -> Result<Self> {
        Self::configure(directory, home, None, real_ssh).await
    }

    pub(super) async fn pair(
        directory: &Path,
        home: &TestPaths,
        other: &TestPaths,
    ) -> Result<Self> {
        Self::configure(directory, home, Some(other), false).await
    }

    async fn configure(
        directory: &Path,
        home: &TestPaths,
        other: Option<&TestPaths>,
        real_ssh: bool,
    ) -> Result<Self> {
        let root = directory.join("client");
        fs::create_dir_all(&root)?;
        let search_path = std::env::join_paths(std::iter::once(root.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))?;
        let ssh_log = root.join("ssh.log");
        prepare_ssh(&root, home, other, &ssh_log, real_ssh).await?;
        let binary = home.home.join("CoCo client's remote binary");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_coco"), &binary)?;
        let binary = serde_json::to_string(&binary)?;
        let second = match other {
            Some(_) => format!("[homes.other]\nssh = 'other-home'\ncoco = {binary}\n"),
            None => "[homes.offline]\nssh = 'offline-home'\n".to_owned(),
        };
        fs::write(
            root.join("homes.toml"),
            format!(
                "default_home = 'lab'\n[homes.lab]\nssh = 'lab-home'\ncoco = {binary}\n{second}"
            ),
        )?;
        Ok(Self {
            cwd: root.clone(),
            root,
            search_path,
            ssh_log,
            #[cfg(target_os = "linux")]
            worker_state: None,
        })
    }

    pub(super) fn in_checkout(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_owned();
        self
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn setup_local_worker(directory: &Path) -> Result<uuid::Uuid> {
        let root = directory.join("client");
        fs::create_dir(&root)?;
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cocod"), root.join("cocod"))?;
        let output = timeout(
            PROCESS_TIMEOUT,
            Command::new(env!("CARGO_BIN_EXE_coco"))
                .env_clear()
                .env("PATH", &root)
                .env("HOME", &root)
                .current_dir(&root)
                .args([
                    "worker",
                    "setup",
                    "caller-machine",
                    "--ssh",
                    "fixture-worker",
                ])
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "worker setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
        let id = config["workers"]["caller-machine"]["installation_id"]
            .as_str()
            .context("worker setup did not return an installation ID")?;
        Ok(id.parse()?)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn with_worker_binary(self) -> Result<Self> {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cocod"), self.root.join("cocod"))?;
        Ok(self)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn with_local_worker(mut self, state: PathBuf) -> Result<Self> {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cocod"), self.root.join("cocod"))?;
        self.worker_state = Some(state);
        Ok(self)
    }

    pub(super) async fn capture(&self, args: &[&str], tty: bool) -> Result<Output> {
        self.capture_terminal(args, tty.then_some(&[])).await
    }

    pub(super) async fn choose(&self, args: &[&str], key: &str) -> Result<Output> {
        self.respond(args, &[(CHOOSE_PROMPTS, key)]).await
    }

    pub(super) async fn choose_and_write(
        &self,
        args: &[&str],
        key: &str,
        text: &str,
    ) -> Result<Output> {
        let line = format!("{text}\n");
        self.respond(args, &[(CHOOSE_PROMPTS, key), (&["Message for "], &line)])
            .await
    }

    pub(super) async fn respond(&self, args: &[&str], steps: &[(&[&str], &str)]) -> Result<Output> {
        self.capture_terminal(args, Some(steps)).await
    }

    async fn capture_terminal(
        &self,
        args: &[&str],
        tty: Option<&[(&[&str], &str)]>,
    ) -> Result<Output> {
        let mut command = if let Some(steps) = tty {
            terminal_command(&serde_json::to_string(steps)?)
        } else {
            Command::new(env!("CARGO_BIN_EXE_coco"))
        };
        self.apply(&mut command, args);
        timeout(PROCESS_TIMEOUT, command.output())
            .await
            .with_context(|| format!("fixture command timed out: coco {}", args.join(" ")))?
            .map_err(Into::into)
    }

    pub(super) fn spawn_at_prompt(&self, args: &[&str], prompt: &str) -> Result<Child> {
        let mut command = terminal_command(&json!([[[prompt], null]]).to_string());
        self.apply(&mut command, args);
        Ok(command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    }

    pub(super) fn spawn_piped(&self, args: &[&str]) -> Result<Child> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coco"));
        self.apply(&mut command, args);
        Ok(command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    }

    fn apply(&self, command: &mut Command, args: &[&str]) {
        command
            .env_clear()
            .env("PATH", &self.search_path)
            .env("HOME", &self.root)
            .env("COCO_HOMES_PATH", self.root.join("homes.toml"))
            .env("COCO_SOCKET_PATH", self.root.join("no-client-daemon.sock"))
            .env("COCO_CODEX_BINARY", self.root.join("no-client-codex"))
            .env("TERM", "xterm-256color")
            .current_dir(&self.cwd)
            .args(args)
            .kill_on_drop(true);
        #[cfg(target_os = "linux")]
        if let Some(state) = &self.worker_state {
            command.env("COCO_WORKER_STATE_DIR", state);
        }
    }

    pub(super) async fn run(&self, args: &[&str]) -> Result<Output> {
        let output = self.capture(args, false).await?;
        ensure!(
            output.status.success(),
            "coco {} failed: {}",
            args[0],
            self.diagnostic(&output)
        );
        Ok(output)
    }

    pub(super) async fn status(&self) -> Result<Value> {
        cli_json(
            &self
                .run(&["--home", "lab", "status", WORKSPACE_NAME, "--json"])
                .await?,
        )
    }

    pub(super) fn diagnostic(&self, output: &Output) -> String {
        let sshd = fs::read_to_string(self.root.join("sshd.log")).unwrap_or_default();
        format!(
            "{}{}{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout),
            sshd
        )
    }

    pub(super) fn lose_reply(&self, mode: &str) -> Result<()> {
        fs::write(self.root.join("lose-reply"), format!("{mode}\n"))?;
        Ok(())
    }
}

fn terminal_command(steps: &str) -> Command {
    let mut python = Command::new("python3");
    python.args([
        "-c",
        include_str!("pty.py"),
        steps,
        env!("CARGO_BIN_EXE_coco"),
    ]);
    python
}

async fn prepare_ssh(
    root: &Path,
    home: &TestPaths,
    other: Option<&TestPaths>,
    log: &Path,
    real: bool,
) -> Result<()> {
    let receiver = root.join("receive");
    write_receiver(&receiver, home)?;
    let receiver = shlex::try_quote(receiver.to_str().unwrap())?;
    let connect = if real {
        openssh::setup(root).await?
    } else {
        let mut branches = format!("lab-home) receive {receiver} \"$command\" ;;\n");
        if let Some(other) = other {
            let path = root.join("receive-other");
            write_receiver(&path, other)?;
            branches.push_str(&format!(
                "other-home) receive {} \"$command\" ;;\n",
                shlex::try_quote(path.to_str().unwrap())?
            ));
        }
        format!("shift_to_command \"$@\"\ncase \"$destination\" in\n{branches}*) exit 255 ;;\nesac")
    };
    let log = shlex::try_quote(log.to_str().unwrap())?;
    let drop_marker = root.join("lose-reply");
    let drop_marker = shlex::try_quote(drop_marker.to_str().unwrap())?;
    write_script(
        &root.join("ssh"),
        &format!(
            r#"#!/bin/sh
set -eu
shift_to_command() {{
    mode="$1"
    while [ "$1" != -- ]; do shift; done
    shift
    [ "$#" -eq 2 ]
    command="$2"
    printf '%s %s\n' "$mode" "$1" >> {log}
    destination="$1"
}}
receive() {{
    if [ -f {drop_marker} ]; then
        IFS= read -r drop_mode < {drop_marker}
        case "$command" in
            *" $drop_mode "*)
                # Keep stdout open until the receiver has finished dispatching,
                # then disconnect without relaying its reply.
                "$@" > /dev/null
                exit 255
                ;;
        esac
    fi
    exec "$@"
}}
{connect}
"#
        ),
    )
}

fn write_receiver(path: &Path, home: &TestPaths) -> Result<()> {
    let mut command = Command::new("unused");
    home.apply(&mut command);
    command.env("COCO_TEST_EMPTY_TUI_EXIT", "0");
    let mut environment = Vec::new();
    for (name, value) in command.as_std().get_envs() {
        if let Some(value) = value {
            environment.push(format!(
                "{}={}",
                name.to_str().unwrap(),
                value.to_str().unwrap()
            ));
        }
    }
    let env = shlex::try_join(environment.iter().map(String::as_str))?;
    let cwd = shlex::try_quote(home.home.to_str().unwrap())?;
    write_script(
        path,
        &format!(
            r#"#!/bin/sh
set -eu
cd {cwd}
exec env -i {env} TERM="${{TERM:-dumb}}" /bin/sh -c "${{SSH_ORIGINAL_COMMAND:-${{1:-}}}}"
"#
        ),
    )
}

fn write_script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
