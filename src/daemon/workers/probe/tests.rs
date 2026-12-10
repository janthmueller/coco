use super::*;

const NATIVE_VERSION: &str = "0.171.0";

fn parse(output: &str) -> Option<Vec<DiagnosticCheck>> {
    super::parse(output, None)
}

#[test]
fn ssh_destination_is_separate_from_the_fixed_probe_and_no_forwarding_is_requested() {
    let probe = probe_command();
    assert!(probe.starts_with("/bin/sh -c "));
    let process = ssh_command("fixture-name", &probe);
    let args = process
        .as_std()
        .get_args()
        .map(|argument| argument.to_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(args[args.len() - 3..], ["--", "fixture-name", &probe]);
    for required in [
        "-T",
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "ClearAllForwardings=yes",
        "Tunnel=no",
        "AddKeysToAgent=no",
        "ForwardAgent=no",
        "ControlPath=none",
        "ForkAfterAuthentication=no",
        "CheckHostIP=no",
    ] {
        assert!(args.contains(&required));
    }
}

#[test]
fn parses_verified_version_and_preserves_only_safe_platform_and_tool_details() {
    let good = format!(
        "{HEADER}\nLinux\ncodex-cli {NATIVE_VERSION}\ngit version 2.51.0\nlauncher git available\n"
    );
    let checks = parse(&good).unwrap();
    assert_eq!(checks.len(), 5);
    assert!(
        checks
            .iter()
            .all(|check| check.status == DiagnosticStatus::Ok)
    );
    assert_eq!(checks[2].message, NATIVE_VERSION);

    let unsupported = parse(
        "coco-worker/2\nprivate-platform\ncodex-cli 0.166.0\ngit unavailable\nlauncher skipped\n",
    )
    .unwrap();
    assert_eq!(unsupported[0].status, DiagnosticStatus::Ok);
    assert!(
        unsupported[1..4]
            .iter()
            .all(|check| check.status == DiagnosticStatus::Error)
    );
    assert_eq!(unsupported[4].status, DiagnosticStatus::Skipped);
    assert!(
        !serde_json::to_string(&unsupported)
            .unwrap()
            .contains("private-platform")
    );
}

#[test]
fn compares_both_verified_releases_to_the_home() {
    for (worker, home, status) in [
        ("0.171.0", "0.171.0", DiagnosticStatus::Ok),
        ("0.175.0", "0.175.0", DiagnosticStatus::Ok),
        ("0.175.0", "0.171.0", DiagnosticStatus::Error),
        ("0.171.0", "0.175.0", DiagnosticStatus::Error),
        (
            "0.175.0-alpha.1",
            "0.175.0-alpha.1",
            DiagnosticStatus::Error,
        ),
    ] {
        let output = format!(
            "{HEADER}\nLinux\ncodex-cli {worker}\ngit version 2.51.0\nlauncher git available\n"
        );
        let checks = super::parse(&output, Some(home)).unwrap();
        assert_eq!(checks[2].status, status, "Worker {worker}, Home {home}");
        if worker != home {
            assert!(checks[2].message.contains(home) && checks[2].message.contains(worker));
        }
    }
}

#[test]
fn invalid_transcripts_are_not_rendered_and_timeout_is_distinct() {
    assert!(
        parse("secret banner\ncoco-worker/2\nLinux\ncodex unavailable\ngit version 2.51.0\nlauncher git missing\n")
            .is_none()
    );
    assert!(
        parse("coco-worker/2\nLinux\ncodex unavailable\nprivate-output\nlauncher git missing\n")
            .is_none()
    );
    assert!(parse("coco-worker/1\nLinux\ncodex unavailable\ngit unavailable\n").is_none());
    assert!(
        parse("coco-worker/2\nLinux\ncodex unavailable\ngit unavailable\nPRIVATE_MANAGER_PATH\n")
            .is_none()
    );
    assert!(
        parse("coco-worker/2\nLinux\ncodex unavailable\ngit unavailable\nlauncher skipped\n")
            .is_none()
    );
    let report = serde_json::to_value(probe_error(ProbeError::TimedOut)).unwrap();
    assert_eq!(report["status"], "error");
    assert_eq!(report["timedOut"], true);
}

#[cfg(unix)]
mod script {
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::process::Command;

    use super::*;

    const STUBS: &str = r#"
uname() { printf 'Linux\n'; }
codex() { printf 'codex-cli %s\n' "$COCO_PROBE_VERSION"; }
git() { printf 'git version 2.51.0\n'; }
systemctl() {
    [ "$*" = '--user --no-pager show-environment' ] || exit 99
    printf '%s\n' "$COCO_PROBE_MANAGER_OUTPUT"
    return "$COCO_PROBE_MANAGER_STATUS"
}
"#;

    async fn transcript(manager: &str, status: u8) -> String {
        transcript_with_codex(manager, status, None).await
    }

    async fn transcript_with_codex(
        manager: &str,
        status: u8,
        codex: Option<&std::path::Path>,
    ) -> String {
        let mut command = Command::new("/bin/sh");
        // Use the same quoting and selected shell that SSH sees, but replace
        // the external tools and user manager inside the probe shell.
        let script = format!("{STUBS}\n{PROBE_SCRIPT}");
        let quoted = shlex::try_quote(&script).unwrap();
        command.args(["-c", &format!("/bin/sh -c {quoted}")]);
        // Functions don't normally cross the /bin/sh process boundary; they
        // are defined within the one quoted script supplied to the inner sh.
        command
            .env("COCO_PROBE_VERSION", NATIVE_VERSION)
            .env("COCO_PROBE_MANAGER_OUTPUT", manager)
            .env("COCO_PROBE_MANAGER_STATUS", status.to_string())
            .env_remove("COCO_CODEX_BINARY");
        if let Some(codex) = codex {
            command.env("COCO_CODEX_BINARY", codex);
        }
        capture_command(command).await.unwrap()
    }

    #[tokio::test]
    async fn checks_the_explicit_worker_codex_override_as_one_executable() {
        let temporary = tempfile::tempdir().unwrap();
        let override_path = temporary.path().join("configured codex");
        std::fs::write(
            &override_path,
            "#!/bin/sh\n[ \"$1\" = --version ] || exit 91\nprintf 'codex-cli 0.1.2\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&override_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let override_output = transcript_with_codex("PATH=/bin", 0, Some(&override_path)).await;
        let checks = parse(&override_output).unwrap();
        assert_eq!(checks[2].status, DiagnosticStatus::Error);
        assert!(checks[2].message.contains("0.1.2"));
        assert!(!override_output.contains("configured codex"));
    }

    fn assert_result(output: &str, state: DiagnosticStatus, message: &str) {
        let checks = parse(output).unwrap();
        assert_eq!(checks[3].id, "worker.git");
        assert_eq!(checks[3].status, DiagnosticStatus::Ok);
        assert_eq!(checks[4].id, "worker.launcher.git");
        assert_eq!(checks[4].status, state);
        assert!(checks[4].message.contains(message), "{:?}", checks[4]);
        assert!(!output.contains("private-fixture-value"));
    }

    #[tokio::test]
    async fn launcher_git_is_independent_and_is_not_executed() {
        // Keep the PATH literal even when user TMPDIR is a quoted pathname.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let manager = format!(
            "PRIVATE_KEY=private-fixture-value\nPATH={}:{}",
            temp.path().join("absent").display(),
            bin.display()
        );
        let missing = transcript(&manager, 0).await;
        assert_result(&missing, DiagnosticStatus::Error, "Git is missing");

        let git = bin.join("git");
        // Executability is checked by metadata; running this isn't necessary.
        std::fs::write(&git, "#!/bin/sh\nexit 91\n").unwrap();
        let not_executable = transcript(&manager, 0).await;
        assert_result(&not_executable, DiagnosticStatus::Error, "Git is missing");

        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        let available = transcript(&manager, 0).await;
        assert_result(&available, DiagnosticStatus::Ok, "Executable Git found");
        assert!(!available.contains(bin.to_str().unwrap()));
    }

    #[tokio::test]
    async fn manager_failure_and_ambiguous_paths_are_distinct_and_redacted() {
        let unavailable = transcript("PATH=/bin\nPRIVATE_KEY=private-fixture-value", 1).await;
        assert_result(&unavailable, DiagnosticStatus::Error, "Could not read");
        for path in [
            "",
            "PATH=\n",
            "PATH=relative:/bin",
            "PATH=/bin::/usr/bin",
            "PATH=/usr/bin:",
            "PATH='/quoted path:/usr/bin'",
            "PATH=/bin\nPATH=/usr/bin",
        ] {
            let output = transcript(&format!("SECRET=private-fixture-value\n{path}"), 0).await;
            assert_result(&output, DiagnosticStatus::Error, "Could not verify");
        }
    }
}
