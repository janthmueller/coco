use super::*;
use fixture::{TestHome, WorkerPreview};

const MANUAL: &str = "# Operator-managed entry\n[workers.manual]\nssh = 'manual-worker'\n";
pub(super) const REGISTER: &[&str] = &[
    "--home",
    "lab",
    "worker",
    "setup",
    "laptop",
    "--ssh",
    "fixture-worker",
];

const DESTINATION: &[&str] = &["Worker destination"];
const NAME: &[&str] = &["Worker name:"];
const MANUAL_ALIAS: &[&str] = &["SSH alias from the home:"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guided_worker_setup_picks_one_home_and_preserves_manual_setup() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    // The first Home is configured but has no daemon; selecting another
    // Home must not check or contact it.
    let lab = TestHome::prepare(&root.join("lab"))?;
    let other_root = root.join("other");
    let probe_log = other_root.join("worker-probes");
    let other = registration_home(root, &other_root, &probe_log).await?;
    let client = Client::pair(root, &lab, &other.paths)
        .await?
        .with_worker_binary()?;
    verify_unregistered_paths(root, &client).await?;

    let picked = client
        .respond(
            &["worker", "setup"],
            &[
                (DESTINATION, "3"),
                (NAME, "laptop\n"),
                (&["SSH alias from other:"], "fixture-worker\n"),
            ],
        )
        .await?;
    let text = client.diagnostic(&picked);
    assert!(
        picked.status.success() && text.contains("Worker laptop registered on other"),
        "{text}"
    );
    assert!(text.contains("Print TOML only"), "{text}");
    assert_eq!(fs::read_to_string(&client.ssh_log)?, "-T other-home\n");

    let explicit = client
        .respond(
            &["--home", "other", "worker", "setup", "laptop"],
            &[(&["SSH alias from other:"], "fixture-worker\n")],
        )
        .await?;
    let text = client.diagnostic(&explicit);
    assert!(
        explicit.status.success() && !text.contains(DESTINATION[0]) && !text.contains(NAME[0]),
        "{text}"
    );
    assert_eq!(fs::read_to_string(&probe_log)?, "fixture-worker\n");

    // No remote Home configured: go straight to the missing fields.
    fs::write(root.join("client/homes.toml"), "include_local = true\n")?;
    let no_home = client
        .respond(
            &["worker", "setup", "laptop"],
            &[(MANUAL_ALIAS, "fixture-worker\n")],
        )
        .await?;
    let text = client.diagnostic(&no_home);
    assert!(
        no_home.status.success()
            && text.contains("[workers.laptop]")
            && !text.contains(DESTINATION[0]),
        "{text}"
    );
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?,
        "-T other-home\n-T other-home\n"
    );
    other.stop().await
}

async fn verify_unregistered_paths(root: &Path, client: &Client) -> Result<()> {
    let cancelled = client
        .respond(&["worker", "setup"], &[(DESTINATION, "q")])
        .await?;
    assert!(
        !cancelled.status.success()
            && client
                .diagnostic(&cancelled)
                .contains("selection cancelled")
    );
    assert!(!root.join("client/.local").exists());

    let headless = client
        .capture(&["--no-input", "worker", "setup"], true)
        .await?;
    let text = client.diagnostic(&headless);
    assert!(
        !headless.status.success()
            && text.contains("worker name is required")
            && !text.contains(DESTINATION[0]),
        "{text}"
    );

    let manual = client
        .respond(
            &["worker", "setup"],
            &[
                (DESTINATION, "\r"),
                (NAME, "laptop\n"),
                (MANUAL_ALIAS, "fixture-worker\n"),
            ],
        )
        .await?;
    let text = client.diagnostic(&manual);
    assert!(
        manual.status.success() && text.contains("[workers.laptop]"),
        "{text}"
    );

    let scripted = client.run(&REGISTER[2..]).await?;
    let config: toml::Value = toml::from_str(std::str::from_utf8(&scripted.stdout)?)?;
    assert_eq!(
        config["workers"]["laptop"]["ssh"].as_str(),
        Some("fixture-worker")
    );
    assert!(!client.ssh_log.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_setup_registers_one_home_and_retry_survives_a_lost_reply() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let lab_root = root.join("lab");
    let probe_log = lab_root.join("worker-probes");
    let lab = registration_home(root, &lab_root, &probe_log).await?;
    let other = TestHome::start_with_worker(&root.join("other"), uuid::Uuid::new_v4()).await?;
    let client = Client::pair(root, &lab.paths, &other.paths)
        .await?
        .with_worker_binary()?;

    let mut denied = REGISTER.to_vec();
    denied[1] = "other";
    assert_error(&client, &denied, "WORKER_REGISTRATION_NOT_ALLOWED").await?;
    assert!(!workers(&client, "other").await?.contains(&"laptop".into()));
    let mut wrong_worker = REGISTER.to_vec();
    wrong_worker[6] = "wrong-worker";
    assert_error(&client, &wrong_worker, "WORKER_INSTALLATION_UNVERIFIED").await?;
    assert_eq!(workers(&client, "lab").await?, ["local", "manual"]);

    client.lose_reply("__home-worker-register-v1")?;
    assert_error(&client, REGISTER, "failed or was lost").await?;
    assert_eq!(
        workers(&client, "lab").await?,
        ["local", "laptop", "manual"]
    );
    fs::remove_file(root.join("client/lose-reply"))?;
    let repeat = client.run(REGISTER).await?;
    assert_eq!(
        String::from_utf8(repeat.stdout)?.trim(),
        "Worker laptop registered on lab"
    );

    let mut duplicate = REGISTER.to_vec();
    duplicate[4] = "different";
    assert_error(&client, &duplicate, "WORKER_REGISTRATION_CONFLICT").await?;
    let mut manual = REGISTER.to_vec();
    manual[4] = "manual";
    assert_error(&client, &manual, "WORKER_REGISTRATION_CONFLICT").await?;
    client
        .run(&[
            "--home",
            "lab",
            lab.repository.to_str().unwrap(),
            "create",
            "fix/registered",
            "--here",
        ])
        .await?;
    assert_eq!(
        fs::read_to_string(&probe_log)?,
        "wrong-worker\nfixture-worker\n"
    );
    assert!(lab.paths.workers.is_symlink());
    assert_eq!(fs::read_to_string(&lab.paths.workers)?, MANUAL);
    assert!(!lab.observations.lock().unwrap().iter().any(|request| {
        matches!(
            request["method"].as_str(),
            Some("thread/start" | "turn/start" | "environment/add")
        )
    }));

    lab.stop().await?;
    let restarted = TestHome::restart(&lab_root).await?;
    assert_eq!(
        workers(&client, "lab").await?,
        ["local", "laptop", "manual"]
    );
    restarted.stop().await?;
    other.stop().await
}

pub(super) async fn registration_home(root: &Path, lab: &Path, log: &Path) -> Result<TestHome> {
    let (incorrect_state, _) = fixture::provision_worker(root).await?;
    let quoted = |path: &Path| -> Result<String> {
        Ok(shlex::try_quote(path.to_str().context("fixture path isn't UTF-8")?)?.into_owned())
    };
    let log = quoted(log)?;
    let worker_home = quoted(&root.join("client"))?;
    let incorrect_state = quoted(&incorrect_state)?;
    let daemon = quoted(Path::new(env!("CARGO_BIN_EXE_cocod")))?;
    let script = format!(
        r#"while [ "$1" != -- ]; do shift; done
shift
[ "$#" -eq 2 ]
[ "$2" = 'exec cocod --worker-mode request' ]
printf '%s\n' "$1" >> {log}
case "$1" in
    fixture-worker) exec env -i HOME={worker_home} {daemon} --worker-mode request ;;
    wrong-worker) exec env -i COCO_WORKER_STATE_DIR={incorrect_state} {daemon} --worker-mode request ;;
    *) exit 97 ;;
esac"#,
    );
    let paths = TestHome::prepare(lab)?;
    let preview = WorkerPreview::prepare(lab, &paths, MANUAL, &script, true)?;
    let managed_path = lab.join("declarative-workers.toml");
    fs::rename(&paths.workers, &managed_path)?;
    fs::set_permissions(&managed_path, fs::Permissions::from_mode(0o444))?;
    std::os::unix::fs::symlink(managed_path, &paths.workers)?;
    TestHome::launch(lab, paths, Some(preview)).await
}

pub(super) async fn workers(client: &Client, home: &str) -> Result<Vec<String>> {
    let reply = cli_json(
        &client
            .run(&["--home", home, "worker", "list", "--json"])
            .await?,
    )?;
    Ok(reply["workers"]
        .as_array()
        .context("expected worker list")?
        .iter()
        .map(|worker| worker["name"].as_str().unwrap().to_owned())
        .collect())
}

pub(super) async fn assert_error(client: &Client, args: &[&str], error: &str) -> Result<()> {
    let result = client.capture(args, false).await?;
    let report = client.diagnostic(&result);
    assert!(
        !result.status.success() && report.contains(error),
        "{report}"
    );
    Ok(())
}
