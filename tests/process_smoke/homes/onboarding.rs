use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_import_picker_lists_only_eligible_homes_and_probes_the_chosen_one() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::pair(root, &offline, &offline).await?;
    fs::write(
        root.join("client/homes.toml"),
        r#"
include_local = true
default_home = 'alpha'
[homes.alpha]
ssh = 'lab-home'
repo_import_ssh = 'alpha-import'
[homes.ordinary-only]
ssh = 'ordinary'
[homes.zulu]
ssh = 'other-home'
repo_import_ssh = 'zulu-import'
"#,
    )?;

    let picked = client
        .respond(&["repo", "import", "."], &[(&["Import to home"], "2")])
        .await?;
    let text = client.diagnostic(&picked);
    assert!(!picked.status.success(), "{text}");
    assert!(
        text.contains("Import to home") && text.contains("alpha") && text.contains("zulu"),
        "{text}"
    );
    assert!(
        !text.contains("ordinary-only") && !text.contains(") local"),
        "{text}"
    );
    assert!(
        text.contains("could not check repository import for home 'zulu'"),
        "{text}"
    );
    assert!(
        fs::read_to_string(&client.ssh_log)?
            .lines()
            .eq(["-T other-home"])
    );

    let direct = client
        .capture(&["--home", "alpha", "repo", "import", "."], true)
        .await?;
    let text = client.diagnostic(&direct);
    assert!(!direct.status.success(), "{text}");
    assert!(!text.contains("Import to home"), "{text}");
    assert!(
        text.contains("could not check repository import for home 'alpha'"),
        "{text}"
    );
    assert!(
        fs::read_to_string(&client.ssh_log)?
            .lines()
            .eq(["-T other-home", "-T lab-home"])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_import_without_a_destination_never_guesses_or_probes_before_selection() -> Result<()>
{
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::new(root, &offline, false).await?;
    let unavailable = client.capture(&["repo", "import"], true).await?;
    assert!(!unavailable.status.success());
    assert!(
        client
            .diagnostic(&unavailable)
            .contains("no homes are configured for repository import")
    );

    fs::write(
        root.join("client/homes.toml"),
        "[homes.only]\nssh = 'lab-home'\nrepo_import_ssh = 'only-import'\n",
    )?;
    let cancelled = client
        .respond(&["repo", "import", "."], &[(&["Import to home"], "\u{1b}")])
        .await?;
    let text = client.diagnostic(&cancelled);
    assert!(!cancelled.status.success(), "{text}");
    assert!(
        text.contains("only") && text.contains("selection cancelled"),
        "{text}"
    );

    for (args, tty) in [
        (&["repo", "import"][..], false),
        (&["--no-input", "repo", "import"][..], true),
    ] {
        let report = client.capture(args, tty).await?;
        let text = client.diagnostic(&report);
        assert!(!report.status.success(), "{text}");
        assert!(!text.contains("Import to home"), "{text}");
        assert!(
            text.contains("requires --home NAME without interactive input"),
            "{text}"
        );
    }
    assert_error(
        &client,
        &["--home", "local", "repo", "import"],
        "needs a remote home",
    )
    .await?;
    assert!(!client.ssh_log.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_import_guides_worktree_selection_and_cancels_before_ssh() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let (client, project) = import_picker_fixture(root).await?;
    let linked = root.join("separate-checkout");
    run_git(
        &project,
        &[
            "worktree",
            "add",
            "-b",
            "fix/login",
            linked.to_str().unwrap(),
        ],
    )?;
    fs::write(linked.join("draft.txt"), "draft text\n")?;
    let client = client.in_checkout(&project);
    let output = client
        .respond(
            &["repo", "import"],
            &[
                (&["Source checkout"], "2"),
                (&["Import to home"], "1"),
                (&["Local changes"], "2"),
                (&["Review repository import"], "\r"),
            ],
        )
        .await?;
    let text = client.diagnostic(&output);
    assert!(
        !output.status.success() && text.contains("repository import cancelled"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Checkout") && line.contains("separate-checkout")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Revision") && line.contains("fix/login")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Repository") && line.contains("source-project")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Changes") && line.contains("non-ignored untracked")),
        "{text}"
    );
    assert!(!client.ssh_log.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_import_accepts_a_path_from_outside_a_checkout_and_reviews_before_probing()
-> Result<()> {
    let temporary = tempfile::tempdir()?;
    let (client, project) = import_picker_fixture(temporary.path()).await?;
    let path = format!("{}\r", project.display());
    let report = client
        .respond(
            &["--home", "lab", "repo", "import"],
            &[
                (&["Checkout path"], &path),
                (&["Review repository import"], "1"),
            ],
        )
        .await?;
    let text = client.diagnostic(&report);
    assert!(
        !report.status.success()
            && text.contains("could not check repository import for home 'lab'"),
        "{text}"
    );
    assert!(
        text.contains("source-project") && text.contains("Committed history only"),
        "{text}"
    );
    assert!(
        !text.contains("Import to home") && !text.contains("Local changes"),
        "{text}"
    );
    assert!(
        fs::read_to_string(&client.ssh_log)?
            .lines()
            .eq(["-T lab-home"])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_import_interactive_path_and_carry_flags_are_presets() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let (client, project) = import_picker_fixture(temporary.path()).await?;
    fs::write(project.join("draft.txt"), "draft text\n")?;
    let path = project.to_str().unwrap();
    let output = client
        .respond(
            &["--home", "lab", "repo", "import", path, "-i", "-d"],
            &[
                (&["Source checkout"], "\r"),
                (&["Local changes"], "\r"),
                (&["Review repository import"], "\r"),
            ],
        )
        .await?;
    let text = client.diagnostic(&output);
    assert!(
        !output.status.success() && text.contains("repository import cancelled"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Changes") && line.contains("non-ignored untracked")),
        "{text}"
    );
    assert!(
        !text.contains("Import to home") && !client.ssh_log.exists(),
        "{text}"
    );
    assert_error(
        &client,
        &["--no-input", "--home", "lab", "repo", "import", path, "-i"],
        "--interactive cannot be used with --no-input",
    )
    .await?;
    assert!(!client.ssh_log.exists());
    Ok(())
}

async fn import_picker_fixture(root: &Path) -> Result<(Client, PathBuf)> {
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::new(root, &offline, false).await?;
    fs::write(
        root.join("client/homes.toml"),
        "[homes.lab]\nssh = 'lab-home'\nrepo_import_ssh = 'lab-import'\n",
    )?;
    let project = root.join("source-project");
    prepare_repository(&project)?;
    Ok((client, project))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_list_shows_offline_sources_and_keeps_conflicting_names_unroutable() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::new(root, &offline, false).await?;
    let client_dir = root.join("client");
    fs::write(
        client_dir.join("homes.toml"),
        r#"
include_local = true
[homes.manual]
ssh = 'manual-host'
[homes.both]
ssh = 'same-host'
[homes.clash]
ssh = 'clash-host'
coco = '/manual/coco'
"#,
    )?;
    fs::write(
        client_dir.join("homes.toml.managed"),
        r#"
[homes.saved]
ssh = 'saved-host'
[homes.both]
ssh = 'same-host'
[homes.clash]
ssh = 'clash-host'
coco = '/saved/coco'
"#,
    )?;
    let result = cli_json(&client.run(&["home", "ls", "--json"]).await?)?;
    assert_eq!(
        result["homes"],
        json!([
            {"name":"both","ssh":"same-host","source":"both","conflict":false},
            {"name":"clash","ssh":"clash-host","coco":"/manual/coco","source":"manual","conflict":true},
            {"name":"clash","ssh":"clash-host","coco":"/saved/coco","source":"saved","conflict":true},
            {"name":"manual","ssh":"manual-host","source":"manual","conflict":false},
            {"name":"saved","ssh":"saved-host","source":"saved","conflict":false},
        ])
    );
    let table = String::from_utf8(client.run(&["home", "list"]).await?.stdout)?;
    assert!(
        table.contains("Manual + saved") && table.contains("Saved (conflict)"),
        "{table}"
    );
    assert_error(
        &client,
        &["--home", "clash", "repo", "list"],
        "already configured differently",
    )
    .await?;
    assert!(!client.ssh_log.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_remove_forgets_only_the_saved_link_even_if_the_home_is_offline() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::new(root, &offline, false).await?;
    let manual = root.join("client/homes.toml");
    let original = fs::read(&manual)?;
    let managed = root.join("client/homes.toml.managed");
    fs::write(
        &managed,
        "[homes.homelab]\nssh = 'lab-home'\n[homes.backup]\nssh = 'offline-home'\n",
    )?;

    assert_error(
        &client,
        &["--home", "lab", "home", "remove", "homelab"],
        "omit --home",
    )
    .await?;
    let output = client.run(&["home", "remove", "homelab"]).await?;
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        "Forgot home homelab on this client"
    );
    assert_error(
        &client,
        &["--home", "homelab", "repo", "list"],
        "not configured",
    )
    .await?;

    let preserved = fs::read_to_string(&managed)?;
    let records: toml::Value = toml::from_str(&preserved)?;
    assert_eq!(records["homes"].as_table().unwrap().len(), 1);
    assert_eq!(
        records["homes"]["backup"]["ssh"].as_str(),
        Some("offline-home")
    );
    assert_error(&client, &["home", "rm", "lab"], "configured manually").await?;
    assert_eq!(fs::read_to_string(&managed)?, preserved);
    client.run(&["home", "rm", "backup"]).await?;
    assert_error(
        &client,
        &["home", "remove", "backup"],
        "not configured on this client",
    )
    .await?;
    assert_eq!(fs::read(&manual)?, original);
    assert!(!client.ssh_log.exists());
    assert!(!offline.socket.exists());
    assert!(!root.join("client/no-client-daemon.sock").exists());
    Ok(())
}

const MANUAL: &str =
    "# Generated elsewhere\ninclude_local = false\n[homes.saved]\nssh = 'other-home'\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_add_checks_the_exact_remote_and_saves_only_on_the_client() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path();
    let home = TestHome::start(&root.join("lab")).await?;
    let no_daemon = TestHome::prepare(&root.join("other"))?;
    let client = Client::pair(root, &home.paths, &no_daemon).await?;
    let manual = root.join("client/homes.toml");
    let saved = root.join("client/homes.toml.managed");
    let declarative = root.join("declarative-homes.toml");
    fs::write(&declarative, MANUAL)?;
    fs::set_permissions(&declarative, fs::Permissions::from_mode(0o444))?;
    fs::remove_file(&manual)?;
    std::os::unix::fs::symlink(&declarative, &manual)?;
    let remote_bin = home.paths.home.join("CoCo client's remote binary");
    let remote_bin = remote_bin.to_str().context("expected UTF-8 fixture path")?;
    assert_failed_probes(&client, root, remote_bin).await?;
    assert!(!saved.exists());

    let added = client
        .respond(
            &[
                "home",
                "add",
                "--coco",
                remote_bin,
                "--move-ssh",
                "transfer-home",
                "--move-source-ssh",
                "source-home",
            ],
            &[
                (&["Home name:"], "homelab\n"),
                (&["SSH alias for the home:"], "lab-home\n"),
            ],
        )
        .await?;
    let report = client.diagnostic(&added);
    assert!(
        added.status.success() && report.contains("Added home homelab"),
        "{report}"
    );
    assert!(manual.is_symlink());
    assert_eq!(fs::read_to_string(&manual)?, MANUAL);
    assert!(!no_daemon.socket.exists());
    assert!(!fs::read_to_string(&client.ssh_log)?.contains("transfer-home"));
    assert!(!fs::read_to_string(&client.ssh_log)?.contains("source-home"));
    let listing = cli_json(&client.run(&["home", "list", "--json"]).await?)?;
    let named = &listing["homes"][0];
    assert_eq!(named["name"], "homelab");
    assert_eq!(named["move_ssh"], "transfer-home");
    assert_eq!(named["move_source_ssh"], "source-home");
    let output = client
        .run(&["--home", "homelab", "repo", "list", "--json"])
        .await?;
    assert_eq!(
        cli_json(&output)?["repositories"][0]["rootPath"],
        json!(home.repository)
    );

    let before = fs::read(&client.ssh_log)?;
    let repeat = client
        .run(&[
            "home",
            "add",
            "homelab",
            "--ssh",
            "lab-home",
            "--coco",
            remote_bin,
            "--move-ssh",
            "transfer-home",
            "--move-source-ssh",
            "source-home",
        ])
        .await?;
    assert_eq!(
        String::from_utf8(repeat.stdout)?.trim(),
        "Home homelab is already configured"
    );
    assert_error(
        &client,
        &["home", "add", "homelab", "--ssh", "other-home"],
        "already configured differently",
    )
    .await?;
    assert_error(
        &client,
        &["home", "add", "saved", "--ssh", "offline-home"],
        "already configured differently",
    )
    .await?;
    assert_eq!(fs::read(&client.ssh_log)?, before);
    assert!(!root.join("client/no-client-daemon.sock").exists());
    home.stop().await
}

async fn assert_failed_probes(client: &Client, root: &Path, remote_bin: &str) -> Result<()> {
    assert_error(
        client,
        &["--home", "local", "home", "add", "bad", "--ssh", "lab-home"],
        "omit --home",
    )
    .await?;
    assert_error(
        client,
        &["home", "add", "local", "--ssh", "lab-home"],
        "local is reserved",
    )
    .await?;
    assert!(!client.ssh_log.exists());
    assert_error(
        client,
        &["home", "add", "unreachable", "--ssh", "offline-home"],
        "could not check home",
    )
    .await?;
    assert_error(
        client,
        &[
            "home",
            "add",
            "stopped",
            "--ssh",
            "other-home",
            "--coco",
            remote_bin,
        ],
        "could not check home",
    )
    .await?;
    let old = root.join("old-coco");
    fs::write(
        &old,
        "#!/bin/sh\nprintf '%s\\n' '{\"version\":\"0.0.0\"}'\n",
    )?;
    fs::set_permissions(&old, fs::Permissions::from_mode(0o700))?;
    assert_error(
        client,
        &[
            "home",
            "add",
            "old",
            "--ssh",
            "lab-home",
            "--coco",
            old.to_str().unwrap(),
        ],
        "different CoCo CLI version",
    )
    .await
}

async fn assert_error(client: &Client, args: &[&str], expected: &str) -> Result<()> {
    let output = client.capture(args, false).await?;
    let report = client.diagnostic(&output);
    assert!(
        !output.status.success() && report.contains(expected),
        "{report}"
    );
    Ok(())
}
