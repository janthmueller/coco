use crate::daemon::worker_agent::contract::CodexVersion;
use crate::diagnostics::{ProbeError, capture_command, parse_version};
use crate::protocol::{DiagnosticCheck, DiagnosticStatus};
pub(super) use crate::ssh::command as ssh_command;

// Transcript for the fixed SSH probe, independent of the worker helper protocol.
const HEADER: &str = "coco-worker/2";
const PROBE_SCRIPT: &str = include_str!("probe/worker.sh");

pub(super) async fn check(alias: &str, home_version: Option<&str>) -> Vec<DiagnosticCheck> {
    match capture_command(ssh_command(alias, &probe_command())).await {
        Ok(output) => parse(&output, home_version)
            .unwrap_or_else(|| vec![probe_error(ProbeError::InvalidOutput)]),
        Err(error) => vec![probe_error(error)],
    }
}

fn probe_command() -> String {
    // SSH runs the string through the account's shell. Quote one fixed
    // argument and select a POSIX shell for the actual probe.
    let script = shlex::try_quote(PROBE_SCRIPT).expect("fixed worker probe script");
    format!("/bin/sh -c {script}")
}

fn parse(output: &str, home_version: Option<&str>) -> Option<Vec<DiagnosticCheck>> {
    let lines: Vec<_> = output.lines().collect();
    let [HEADER, os, codex, git, launcher] = lines.as_slice() else {
        return None;
    };
    let codex = parse_tool(codex, "codex-cli ", "codex unavailable")?;
    let git = parse_tool(git, "git version ", "git unavailable")?;
    Some(vec![
        DiagnosticCheck::new("worker.ssh", "SSH", DiagnosticStatus::Ok, "Connected"),
        if *os == "Linux" {
            DiagnosticCheck::new("worker.platform", "Platform", DiagnosticStatus::Ok, "Linux")
        } else {
            DiagnosticCheck::new(
                "worker.platform",
                "Platform",
                DiagnosticStatus::Error,
                "The worker must run Linux",
            )
        },
        codex_check(codex, home_version),
        match git {
            Some(version) => {
                DiagnosticCheck::new("worker.git", "SSH Git", DiagnosticStatus::Ok, version)
            }
            None => DiagnosticCheck::new(
                "worker.git",
                "SSH Git",
                DiagnosticStatus::Error,
                "Git is not available in the worker's SSH environment",
            ),
        },
        launcher_check(*os == "Linux", launcher)?,
    ])
}

fn launcher_check(linux: bool, result: &str) -> Option<DiagnosticCheck> {
    let (status, message, hint) = match (linux, result) {
        (true, "launcher git available") => (
            DiagnosticStatus::Ok,
            "Executable Git found on the systemd user service PATH",
            None,
        ),
        (true, "launcher git missing") => (
            DiagnosticStatus::Error,
            "Git is missing from the systemd user service PATH",
            Some(
                "Make Git available to the worker's systemd user services, not just its SSH login.",
            ),
        ),
        (true, "manager unavailable") => (
            DiagnosticStatus::Error,
            "Could not read the systemd user manager environment",
            Some("Check that the worker account has a running user manager accessible from SSH."),
        ),
        (true, "launcher path unverified") => (
            DiagnosticStatus::Error,
            "Could not verify the systemd user service PATH",
            Some("Check that the user manager exports an explicit PATH with absolute directories."),
        ),
        (false, "launcher skipped") => (
            DiagnosticStatus::Skipped,
            "The systemd user service check requires Linux",
            None,
        ),
        _ => return None,
    };
    let check = DiagnosticCheck::new("worker.launcher.git", "Service Git", status, message);
    Some(match hint {
        Some(hint) => check.hint(hint),
        None => check,
    })
}

fn parse_tool(line: &str, prefix: &str, unavailable: &str) -> Option<Option<String>> {
    if line == unavailable {
        Some(None)
    } else {
        parse_version(line, prefix).map(Some)
    }
}

fn codex_check(version: Option<String>, home_version: Option<&str>) -> DiagnosticCheck {
    match version {
        Some(version) if CodexVersion::from_release(Some(&version)).is_none() => {
            DiagnosticCheck::new(
                "worker.codex",
                "Codex",
                DiagnosticStatus::Error,
                format!(
                    "{version}; expected {} for worker execution",
                    CodexVersion::SUPPORTED
                ),
            )
        }
        Some(version) if home_version.is_none_or(|home| home == version) => {
            DiagnosticCheck::new("worker.codex", "Codex", DiagnosticStatus::Ok, version)
        }
        Some(version) => DiagnosticCheck::new(
            "worker.codex",
            "Codex",
            DiagnosticStatus::Error,
            format!(
                "Worker: {version}; Home: {}",
                home_version.unwrap_or("unknown")
            ),
        )
        .hint("Use the same supported Codex release on the Home and Worker."),
        None => DiagnosticCheck::new(
            "worker.codex",
            "Codex",
            DiagnosticStatus::Error,
            "Codex is not available on the worker",
        ),
    }
}

fn probe_error(error: ProbeError) -> DiagnosticCheck {
    let message = match error {
        ProbeError::Busy => "Another diagnostic check is still running",
        ProbeError::Unavailable => "Could not start the SSH client",
        ProbeError::Failed => "SSH did not complete the worker check",
        ProbeError::TimedOut => "The worker check timed out",
        ProbeError::InvalidOutput => "The worker returned an invalid check response",
    };
    let check = DiagnosticCheck::new("worker.ssh", "SSH", DiagnosticStatus::Error, message)
        .hint("Check the configured SSH alias, its trusted host key and non-interactive login.");
    if error == ProbeError::TimedOut {
        check.timed_out()
    } else {
        check
    }
}

#[cfg(test)]
mod tests;
