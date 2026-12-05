use super::*;

#[test]
fn ordinary_home_commands_reject_repo_provisioning_and_the_dedicated_receiver() {
    for args in [
        &["coco", "repo", "import"][..],
        &[
            "coco",
            "repo",
            "clone",
            "https://fixture.invalid/project.git",
        ][..],
        &["coco", "repo", "receive-import", "--root", "/tmp"][..],
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(scope::validate(&cli).is_err());
    }
}

fn parse(arguments: &[&str]) -> Cli {
    Cli::try_parse_from(std::iter::once("coco").chain(arguments.iter().copied())).unwrap()
}

#[test]
fn omitting_runtime_preserves_the_explicit_scope_and_arguments_after_separator() {
    let args = [
        "--home",
        "lab",
        "/a repository",
        "status",
        "--runtime",
        "--",
        "--runtime",
    ];
    let argv = args.map(OsString::from);
    assert_eq!(
        status_without_runtime(&argv).unwrap(),
        [
            "--home",
            "lab",
            "/a repository",
            "status",
            "--",
            "--runtime"
        ]
    );
}

#[test]
fn homes_can_only_be_selected_by_explicit_name() {
    let config = config::Config::parse(
        r#"
        default_home = "primary"
        [homes.primary]
        ssh = "home-a"
        [homes.other]
        ssh = "home-b"
        coco = "/somewhere/bin/coco"
        "#,
    )
    .unwrap();
    assert_eq!(config.destination("primary").unwrap().address.ssh, "home-a");
    assert_eq!(
        config.destination("other").unwrap().address.coco.as_deref(),
        Some("/somewhere/bin/coco")
    );
    assert!(config.destination("local").is_err());
    assert!(config.destination("missing").is_err());
}

#[test]
fn configuration_rejects_ambiguous_names_and_invalid_destinations() {
    for invalid in [
        "include_local = 'yes'",
        "[homes.local]\nssh = 'host'",
        "[homes.Homelab]\nssh = 'host'",
        "[homes.home]\nssh = '-host'",
        "[homes.home]\nssh = 'user@host'",
        "[homes.home]\nssh = 'host'\nmove_ssh = '-transfer'",
        "[homes.home]\nssh = 'host'\nmove_ssh = 'user@host'",
        "[homes.home]\nssh = 'host'\nmove_source_ssh = '-source'",
        "[homes.home]\nssh = 'host'\ncoco = 'bin/coco'",
        "[homes.home]\nssh = 'host'\nunknown = 'value'",
    ] {
        assert!(config::Config::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn move_uses_exact_configured_home_or_the_old_alias_without_any_homes() {
    let empty = config::Config::parse("include_local = true").unwrap();
    assert!(empty.move_destination("legacy.ssh").unwrap().is_none());
    assert!(empty.move_destination("local").is_err());
    let config = config::Config::parse(
        "[homes.lab]\nssh = 'ssh.control'\nmove_ssh = 'ssh.transfer'\n[homes.other]\nssh = 'shared-alias'",
    )
    .unwrap();
    let home = config.move_destination("lab").unwrap().unwrap();
    assert_eq!(home.address.ssh, "ssh.control");
    assert_eq!(home.address.move_ssh.as_deref(), Some("ssh.transfer"));
    assert!(
        config
            .move_destination("ssh.control")
            .err()
            .unwrap()
            .to_string()
            .contains("--to-ssh")
    );
    assert!(config.move_destination("local").is_err());
    assert!(
        config
            .move_destination("other")
            .unwrap()
            .unwrap()
            .address
            .move_ssh
            .is_none()
    );
}

#[tokio::test]
async fn move_remains_unavailable_through_the_generic_home_receiver() {
    let arguments = ["--home", "lab", "move", "fix/login", "--to", "other"];
    let argv = arguments.map(OsString::from);
    let frame = encode(&argv).unwrap();
    let error = receive(&[frame.into()]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("not available through a workspace home")
    );
    let ordinary = parse(&["move", "fix/login", "--to", "other"]);
    assert!(route(&ordinary, &[]).await.unwrap().is_none());
    let direct = parse(&["--home", "lab", "move", "fix/login", "--to-ssh", "other"]);
    let error = route(&direct, &[]).await.unwrap_err();
    assert!(error.to_string().contains("requires --to HOME"));
}

#[test]
fn local_discovery_is_an_opt_in_not_a_default() {
    let home = "[homes.lab]\nssh = 'lab'";
    let only_remote = config::Config::parse(home).unwrap();
    assert!(matches!(
        only_remote.inventory_homes().as_slice(),
        [Home::Remote(_)]
    ));
    for settings in ["include_local = true", "default_home = 'local'"] {
        let local = config::Config::parse(&format!("{settings}\n{home}")).unwrap();
        assert!(matches!(
            local.inventory_homes().as_slice(),
            [Home::Local, Home::Remote(_)]
        ));
    }
    let override_legacy = config::Config::parse(&format!(
        "include_local = false\ndefault_home = 'local'\n{home}"
    ))
    .unwrap();
    assert!(matches!(
        override_legacy.inventory_homes().as_slice(),
        [Home::Remote(_)]
    ));
    assert!(
        config::Config::parse("")
            .unwrap()
            .inventory_homes()
            .is_empty()
    );
}

#[test]
fn home_command_round_trips_shell_punctuation_as_data() {
    let arguments = ["--home", "test", "send", "fix/login", "Quotes ' \" $;\nÄ"];
    let request = encode(&arguments.map(OsString::from)).unwrap();
    assert!(request.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(
        matches!(decode(&request).unwrap(), HomeCommandFrame::Arguments(decoded) if decoded == arguments)
    );
}

#[tokio::test]
async fn home_command_cannot_resolve_here_using_the_receivers_machine() {
    let arguments = ["--home", "lab", "worker", "assign", "fix/login", "--here"];
    let request = encode(&arguments.map(OsString::from)).unwrap();
    let error = receive(&[request.into()]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("resolved on the original client")
    );
}

#[tokio::test]
async fn home_create_requires_a_caller_worker_only_for_here() {
    let arguments = ["--home", "lab", "create", "fix/login", "--here"];
    let request = encode(&arguments.map(OsString::from)).unwrap();
    let error = receive(&[request.into()]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("resolved on the original client")
    );

    let caller_worker = Uuid::new_v4();
    let arguments = vec!["create".into(), "--here".into()];
    let frame = encode_frame(&CreateHereFrame {
        arguments: arguments.clone(),
        caller_worker,
    })
    .unwrap();
    assert!(
        matches!(decode(&frame).unwrap(), HomeCommandFrame::CreateHere(frame)
        if frame.arguments == arguments && frame.caller_worker == caller_worker)
    );
    for arguments in [
        vec!["create".into(), "fix/login".into()],
        vec!["status".into()],
    ] {
        let frame = encode_frame(&CreateHereFrame {
            arguments,
            caller_worker,
        })
        .unwrap();
        let error = receive(&[frame.into()]).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("resolved on the original client")
        );
    }
}

#[test]
fn malformed_or_oversized_home_requests_are_rejected() {
    assert!(decode("00").is_err());
    assert!(decode("fffg").is_err());
    assert!(decode(&hex::encode(br#"["status\u0000"]"#)).is_err());
    assert!(decode(&"a".repeat(2 * MAX_REQUEST_BYTES + 1)).is_err());
    assert!(encode(&[OsString::from("x".repeat(MAX_REQUEST_BYTES + 1))]).is_err());
    assert!(encode(&vec![OsString::from("x"); MAX_ARGUMENTS + 1]).is_err());
}

#[test]
fn home_scope_uses_its_inventory_not_the_login_directory() {
    for arguments in [&["status"][..], &["list"], &["status", "-a"]] {
        let mut cli = parse(arguments);
        scope::validate(&cli).unwrap();
        scope::apply(&mut cli);
        assert!(cli.requests_all_repositories());
        assert!(!cli.requests_global_search());
    }
    for arguments in [
        &["status", "fix/login"][..],
        &["send", "fix/login"],
        &["worker", "assign", "fix/login", "worker", "--dry-run"],
        &["limits", "show", "fix/login"],
        &["limits", "set", "fix/login", "--cpu-max", "1"],
        &["limits", "reset", "fix/login"],
        &["jump"],
    ] {
        let mut cli = parse(arguments);
        scope::validate(&cli).unwrap();
        scope::apply(&mut cli);
        assert!(cli.requests_global_search());
        assert!(!cli.requests_all_repositories());
    }
    let mut scoped = parse(&["/projects/one", "jump", "fix/login"]);
    scope::validate(&scoped).unwrap();
    scope::apply(&mut scoped);
    assert!(!scoped.requests_global_search());
}

#[test]
fn only_supported_commands_and_absolute_home_paths_are_forwarded() {
    for arguments in [
        &["relative", "create", "fix/login"][..],
        &["repo", "add", "."],
        &["create", "fix/login", "-i", "--no-input"],
        &["-a", "create", "fix/login"],
        &["delete", "fix/login"],
        &["path", "fix/login"],
        &["move", "fix/login", "--to", "other"],
    ] {
        assert!(scope::validate(&parse(arguments)).is_err(), "{arguments:?}");
    }
    scope::validate(&parse(&["repo", "add", "/projects/one"])).unwrap();
    scope::validate(&parse(&[
        "/projects/one",
        "create",
        "fix/login",
        "--worker",
        "compute",
    ]))
    .unwrap();
}

#[test]
fn tty_is_required_for_jump_and_not_used_for_json() {
    for arguments in [&["jump", "fix/login"][..], &["create", "fix/login", "-j"]] {
        let cli = parse(arguments);
        assert!(scope::terminal(&cli.command, false).is_err());
        assert!(scope::terminal(&cli.command, true).unwrap());
    }
    let status = parse(&["status", "--json"]);
    assert!(!scope::terminal(&status.command, true).unwrap());
    let limits = parse(&["limits", "set", "fix/login", "--cpu-max", "0.5", "--json"]);
    assert!(!scope::terminal(&limits.command, true).unwrap());
    let send = parse(&["send"]);
    assert!(scope::terminal(&send.command, true).unwrap());
}
