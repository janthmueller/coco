//! Independent worker-side evidence. Native readiness cannot fabricate it.

use super::*;

const RELEASED: &str = "original-writer-finished";

pub(super) struct GatedWriter {
    journal: PathBuf,
    gate: PathBuf,
    exit: PathBuf,
    namespace: PathBuf,
}

impl GatedWriter {
    pub(super) fn new(shared: &Path) -> Self {
        Self {
            journal: shared.join("reconnect-journal"),
            gate: shared.join("reconnect-release"),
            exit: shared.join("reconnect-exit"),
            namespace: shared.join("reconnect-netns"),
        }
    }

    pub(super) fn command(&self) -> Result<String> {
        let journal = shell_word(&self.journal);
        let gate = shell_word(&self.gate);
        let namespace = shell_word(&self.namespace);
        let program = format!(
            "set -eu; readlink /proc/self/ns/net > {namespace}; printf 'start:%s\\n' \"$$\" >> {journal}; printf 'original-writer-started\\n'; while [ ! -f {gate} ]; do sleep 0.1; done; printf 'end:%s\\n' \"$$\" >> {journal}; printf '{RELEASED}\\n'"
        );
        Ok(format!(
            "timeout 30 /bin/sh -c {}; code=$?; printf '%s\\n' \"$code\" > {}; exit \"$code\"",
            shlex::try_quote(&program)?,
            shell_word(&self.exit)
        ))
    }

    pub(super) fn started(&self) -> Result<Process> {
        let namespace = fs::read_to_string(&self.namespace)?;
        netns::verify_worker_namespace(Path::new(namespace.trim()))?;
        let evidence = fs::read_to_string(&self.journal)?;
        let pid = evidence
            .strip_prefix("start:")
            .context("missing original process marker")?
            .trim()
            .parse()?;
        let process = Process::read(pid)?;
        ensure!(
            process.group.contains("coco-worker-"),
            "original writer was not in the worker scope"
        );
        Ok(process)
    }

    pub(super) async fn release(&self, old: &Process) -> Result<()> {
        fs::write(&self.gate, "release original writer\n")?;
        timeout(Duration::from_secs(5), async {
            loop {
                if fs::read_to_string(&self.exit).is_ok_and(|value| value == "0\n") {
                    return self.verify_once(old);
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .context("original writer did not finish after reconnect")?
    }

    pub(super) fn verify_once(&self, old: &Process) -> Result<()> {
        ensure!(
            fs::read_to_string(&self.journal)? == format!("start:{0}\nend:{0}\n", old.pid),
            "original command was replayed or a different process finished it"
        );
        ensure!(
            fs::read_to_string(&self.exit)? == "0\n",
            "original command did not exit successfully on the worker"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Process {
    pid: u32,
    start: u64,
    pub(super) group: String,
}

impl Process {
    fn read(pid: u32) -> Result<Self> {
        ensure!(pid > 1, "invalid fixture pid");
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let (_, fields) = stat
            .rsplit_once(") ")
            .context("invalid fixture process stat")?;
        let start = fields
            .split_ascii_whitespace()
            .nth(19)
            .context("missing process start time")?
            .parse()?;
        let group = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        Ok(Self { pid, start, group })
    }

    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            Self::read(self.pid)? == *self,
            "old writer died or changed identity"
        );
        Ok(())
    }
}

pub(super) fn executor_process(binary: &Path, group: &str) -> Result<Process> {
    let relative = group
        .trim()
        .strip_prefix("0::/")
        .context("missing unified worker cgroup")?;
    let path = Path::new(relative);
    ensure!(
        path.components()
            .all(|part| matches!(part, std::path::Component::Normal(_))),
        "invalid fixture cgroup path"
    );
    let members = fs::read_to_string(Path::new("/sys/fs/cgroup").join(path).join("cgroup.procs"))?;
    let mut matching = members
        .lines()
        .filter_map(|line| line.parse::<u32>().ok())
        .filter(|pid| is_executor(*pid, binary));
    let pid = matching
        .next()
        .context("no native executor in the worker scope")?;
    ensure!(
        matching.next().is_none(),
        "more than one native executor in the worker scope"
    );
    Process::read(pid)
}

fn is_executor(pid: u32, binary: &Path) -> bool {
    match fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(executable) => executable == binary,
        Err(error) if netns::selected() && error.kind() == std::io::ErrorKind::PermissionDenied => {
            // The coordinator's user namespace cannot inspect the worker's
            // exe symlink. Match the known invocation in the fixture cgroup,
            // then compare the exact PID and process start time.
            fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|command| {
                let mut args = command.split(|byte| *byte == 0);
                args.next() == Some(binary.as_os_str().as_encoded_bytes())
                    && args.next() == Some(b"exec-server")
            })
        }
        _ => false,
    }
}
