#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

const DAEMON: &str = env!("CARGO_BIN_EXE_cocod");

#[path = "worker_agent/native.rs"]
mod native;
#[path = "worker_agent/setup.rs"]
mod setup;

#[test]
fn worker_identity_only_reads_an_existing_private_installation() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.state.join("executor.db");
    let original = fs::read(&path)?;
    let read = || {
        fixture
            .command(false)
            .args(["--worker-mode", "identity"])
            .output()
    };
    let output = read()?;
    assert!(output.status.success());
    assert_eq!(
        std::str::from_utf8(&output.stdout)?.trim(),
        fixture.worker.to_string()
    );
    assert_eq!(fs::read(&path)?, original);

    let empty = fixture.root.path().canonicalize()?.join("empty-worker");
    fs::create_dir(&empty)?;
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700))?;
    let read_alternate = || {
        fixture
            .command(false)
            .env("COCO_WORKER_STATE_DIR", &empty)
            .args(["--worker-mode", "identity"])
            .output()
    };
    assert!(!read_alternate()?.status.success());
    assert_eq!(fs::read_dir(&empty)?.count(), 0);

    std::os::unix::fs::symlink(&path, empty.join("executor.db"))?;
    assert!(!read_alternate()?.status.success());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    let rejected = read()?;
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert_eq!(fs::read(&path)?, original);
    Ok(())
}

#[test]
fn worker_control_does_not_reprovision_or_replay_after_a_lost_reply() -> Result<()> {
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let attempt = fixture.attempt();
    let reserve = fixture.reserve(&attempt, "ab")?;
    assert!(
        fixture.raw(&reserve, false, Uuid::new_v4())?["outcome"]
            .get("Err")
            .is_some()
    );
    assert_eq!(fixture.ok(&reserve)?["phase"], "reserved");
    let mut different = reserve.clone();
    different["spec"]["authSha256"] = json!("cd".repeat(32));
    assert_eq!(
        fixture.raw(&different, false, fixture.worker)?["outcome"]["Err"],
        "bindingRejected"
    );
    assert_eq!(fixture.ok(&reserve)?["phase"], "reserved");

    let start = json!({"type":"start","attempt":attempt});
    let inspect = json!({"type":"inspect","attempt":attempt});
    let stop = json!({"type":"stop","attempt":attempt});
    fixture.lose(&start)?;
    assert_eq!(
        fixture.ok(&inspect)?,
        json!({"type":"runtime","phase":"reserved","port":null})
    );
    // Simulated supervisor accepted the job but a launcher hasn't admitted.
    assert_eq!(fixture.ok(&start)?["phase"], "reserved");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("submissions"))?,
        "submit\n"
    );
    fixture.lose(&stop)?;
    assert_eq!(fixture.ok(&inspect)?["phase"], "stopped");
    assert_eq!(fixture.ok(&start)?["phase"], "stopped");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("submissions"))?,
        "submit\n"
    );
    assert!(
        !fixture
            .command(false)
            .args(["--worker-mode", "provision"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn worker_rejects_the_wrong_checkout_or_an_unconfirmed_share() -> Result<()> {
    let fixture = Fixture::new()?;
    let attempt = fixture.attempt();
    let paths = fixture.paths();
    let nonce = Uuid::new_v4();
    let reserve = json!({"type":"reserve","attempt":attempt,"spec":{"paths":paths,"authSha256":"ab".repeat(32),"witness":nonce}});
    assert_eq!(
        fixture.raw(&reserve, false, fixture.worker)?["outcome"]["Err"],
        "bindingRejected"
    );
    let other = fixture.root.path().join("other-git");
    fs::create_dir(&other)?;
    let check = json!({"type":"checkShare","paths":{"worktree":fixture.repo,"commonDir":other},"nonce":nonce});
    assert_eq!(
        fixture.raw(&check, false, fixture.worker)?["outcome"]["Err"],
        "bindingRejected"
    );
    let checked = fixture.reserve(&attempt, "ab")?;
    let changed: Uuid = serde_json::from_value(checked["spec"]["witness"].clone())?;
    let folder = fixture
        .repo
        .join(format!(".coco-share-{}", changed.simple()));
    fs::remove_dir(folder.join("challenge"))?;
    assert_eq!(
        fixture.raw(&checked, false, fixture.worker)?["outcome"]["Err"],
        "bindingRejected"
    );
    let check = json!({"type":"checkShare","paths":paths,"nonce":nonce});
    assert_eq!(
        fixture.raw(&check, false, fixture.worker)?["outcome"]["Err"],
        "bindingRejected"
    );
    assert!(!fixture.root.path().join("submissions").exists());
    Ok(())
}

#[test]
fn mixed_codex_versions_do_not_dispatch_and_the_same_plan_can_be_retried() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let attempt = fixture.attempt();
    let reserve = fixture.reserve(&attempt, "ab")?;
    let start = json!({"type":"start","attempt":attempt});

    // An old Home reserved before the upgrade, but never dispatched Start.
    assert_eq!(fixture.ok(&reserve)?["phase"], "reserved");
    fixture.codex_version = Some("0.175.0");
    let result = fixture.raw(&reserve, false, fixture.worker)?;
    assert_eq!(result["outcome"]["Err"], "codexVersionMismatch");

    write_script(
        &fixture.codex,
        "test \"$*\" = --version; printf 'codex-cli 0.175.0\\n'",
    )?;
    fixture.codex_version = None;
    let result = fixture.raw(&reserve, false, fixture.worker)?;
    assert_eq!(result["outcome"]["Err"], "codexVersionMismatch");
    assert!(!fixture.root.path().join("submissions").exists());

    fixture.codex_version = Some("0.175.0");
    assert_eq!(fixture.ok(&reserve)?["phase"], "reserved");
    if Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        assert_eq!(fixture.ok(&start)?["phase"], "reserved");
        fixture.codex_version = None;
        let result = fixture.raw(&start, false, fixture.worker)?;
        assert_eq!(result["outcome"]["Err"], "bindingRejected");
        assert_eq!(
            fs::read_to_string(fixture.root.path().join("submissions"))?,
            "submit\n"
        );
    }
    Ok(())
}

struct Fixture {
    root: tempfile::TempDir,
    state: PathBuf,
    bin: PathBuf,
    repo: PathBuf,
    worker: Uuid,
    codex: PathBuf,
    codex_version: Option<&'static str>,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::with_native(None)
    }

    fn with_native(native: Option<PathBuf>) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let state = path.join("state");
        let bin = path.join("bin");
        let repo = path.join("repo");
        for directory in [&state, &bin, &repo] {
            fs::create_dir(directory)?;
        }
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .output()?;
        ensure!(init.status.success(), "scratch Git init failed");
        let codex = if let Some(native) = native {
            native.canonicalize()?
        } else {
            fake_supervisor(&bin)?;
            bin.join("codex")
        };
        let mut fixture = Self {
            root,
            state,
            bin,
            repo,
            worker: Uuid::nil(),
            codex,
            codex_version: None,
        };
        let output = fixture
            .command(false)
            .args(["--worker-mode", "provision"])
            .output()?;
        let result = decode(&output)?;
        fixture.worker = serde_json::from_value(result["worker"].clone())?;
        Ok(fixture)
    }

    fn command(&self, lose: bool) -> Command {
        let mut command = if lose {
            // This cut is after the real worker has processed the request.
            let mut shell = Command::new("/bin/sh");
            shell.args([
                "-ec",
                "\"$1\" --worker-mode request >/dev/null; exit 255",
                "fake-ssh",
                DAEMON,
            ]);
            shell
        } else {
            Command::new(DAEMON)
        };
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::env::join_paths(
            std::iter::once(self.bin.clone()).chain(std::env::split_paths(&existing)),
        )
        .unwrap();
        command
            .env("PATH", paths)
            .env("COCO_WORKER_STATE_DIR", &self.state)
            .env("COCO_CODEX_BINARY", &self.codex)
            .env(
                "COCO_TEST_WORKER_SUBMISSIONS",
                self.root.path().join("submissions"),
            );
        command
    }

    fn paths(&self) -> Value {
        json!({"worktree": self.repo, "commonDir": self.repo.join(".git")})
    }

    fn attempt(&self) -> Value {
        json!({"worker":self.worker,"coordinator":Uuid::new_v4(),"workspace":Uuid::new_v4(),"generation":1,"ticket":Uuid::new_v4()})
    }

    fn reserve(&self, attempt: &Value, digest: &str) -> Result<Value> {
        let nonce = Uuid::new_v4();
        let witness = [&self.repo, &self.repo.join(".git")]
            .map(|path| path.join(format!(".coco-share-{}", nonce.simple())));
        for path in &witness {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut private = fs::DirBuilder::new();
            private.mode(0o700);
            private.create(path)?;
            private.create(path.join("challenge"))?;
        }
        let paths = self.paths();
        assert_eq!(
            self.ok(&json!({"type":"checkShare","paths":paths,"nonce":nonce}))?["type"],
            "sharedPathsSeen"
        );
        for path in &witness {
            assert!(path.join(format!("seen-{}", self.worker.simple())).is_dir());
        }
        let status = Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=all"])
            .current_dir(&self.repo)
            .output()?;
        ensure!(
            status.status.success() && status.stdout.is_empty(),
            "share evidence dirtied the checkout"
        );
        Ok(
            json!({"type":"reserve","attempt":attempt,"spec":{"paths":paths,"authSha256":digest.repeat(32),"witness":nonce}}),
        )
    }

    fn ok(&self, action: &Value) -> Result<Value> {
        let result = self.raw(action, false, self.worker)?;
        result["outcome"]
            .get("Ok")
            .cloned()
            .with_context(|| format!("worker call rejected: {result}"))
    }

    fn lose(&self, action: &Value) -> Result<()> {
        let output = self.exchange(action, true, self.worker, Uuid::new_v4())?;
        ensure!(
            output.status.code() == Some(255) && output.stdout.is_empty(),
            "fixture did not cut the response"
        );
        Ok(())
    }

    fn raw(&self, action: &Value, lose: bool, worker: Uuid) -> Result<Value> {
        let id = Uuid::new_v4();
        let response = decode(&self.exchange(action, lose, worker, id)?)?;
        assert_eq!(response["id"], json!(id));
        assert_eq!(response["worker"], json!(worker));
        assert_eq!(response["version"], 1);
        Ok(response)
    }

    fn exchange(&self, action: &Value, lose: bool, worker: Uuid, id: Uuid) -> Result<Output> {
        let mut command = self.command(lose);
        if !lose {
            command.args(["--worker-mode", "request"]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut request = json!({"id":id,"worker":worker,"version":1,"action":action});
        if let Some(version) = self.codex_version
            && matches!(
                action["type"].as_str(),
                Some("reserve" | "start" | "inspect")
            )
        {
            request["codexVersion"] = json!(version);
        }
        child
            .stdin
            .take()
            .context("missing worker stdin")?
            .write_all(&serde_json::to_vec(&request)?)?;
        Ok(child.wait_with_output()?)
    }
}

fn decode(output: &Output) -> Result<Value> {
    ensure!(
        output.status.success(),
        "worker subprocess failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn write_script(path: &Path, script: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{script}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn fake_supervisor(bin: &Path) -> Result<()> {
    write_script(
        &bin.join("codex"),
        "test \"$#\" = 1 && test \"$1\" = --version; printf 'codex-cli 0.171.0\\n'",
    )?;
    write_script(
        &bin.join("systemd-run"),
        "printf 'submit\\n' >> \"$COCO_TEST_WORKER_SUBMISSIONS\"",
    )?;
    write_script(
        &bin.join("systemctl"),
        "test \"$3\" = show; printf 'LoadState=not-found\\nActiveState=inactive\\n'; exit 1",
    )
}
