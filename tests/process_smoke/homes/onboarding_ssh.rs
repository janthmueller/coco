use super::*;
use fixture::{TestHome, WorkerPreview};

const WORKSPACE: &str = "verify/registration";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real OpenSSH; both encrypted links use disposable keys, private pipes and a scripted App Server"]
async fn openssh_home_onboarding_worker_registration_jump_and_removal() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let home = ssh_home(root).await?;
    let client = Client::new(root, &home.paths, true)
        .await?
        .with_worker_binary()?;
    fs::write(root.join("client/homes.toml"), "include_local = false\n")?;
    client
        .run(&["home", "add", "homelab", "--ssh", "lab-home"])
        .await?;
    let inventory = cli_json(&client.run(&["home", "list", "--json"]).await?)?;
    assert_eq!(
        inventory["homes"],
        json!([{"name":"homelab","ssh":"lab-home","source":"saved","conflict":false}])
    );
    client
        .run(&[
            "--home",
            "homelab",
            "worker",
            "setup",
            "laptop",
            "--ssh",
            "fixture-worker",
        ])
        .await?;
    let probes = root.join("worker-ssh/probes");
    assert_eq!(fs::read_to_string(&probes)?, "request\n");
    client
        .run(&[
            "--home",
            "homelab",
            home.repository.to_str().unwrap(),
            "create",
            WORKSPACE,
            "--here",
        ])
        .await?;
    let refused = client
        .capture(&["--home", "homelab", "worker", "remove", "laptop"], false)
        .await?;
    let report = client.diagnostic(&refused);
    assert!(
        !refused.status.success() && report.contains("WORKER_IN_USE"),
        "{report}"
    );

    // The real SSH request verified the Linux worker identity. The prepared
    // placement has no live executor; open the TUI after returning to the Home
    // so this fixture needs neither a systemd user scope nor model calls.
    client
        .run(&[
            "--home",
            "homelab",
            "worker",
            "assign",
            WORKSPACE,
            "--on-home",
            "--yes",
        ])
        .await?;
    let jumped = client
        .capture(&["--home", "homelab", "jump", WORKSPACE], true)
        .await?;
    ensure!(jumped.status.success(), "{}", client.diagnostic(&jumped));
    assert!(home.paths.jump_args.is_file());
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().last(),
        Some("-tt lab-home")
    );
    client
        .run(&["--home", "homelab", "worker", "remove", "laptop"])
        .await?;
    assert_eq!(fs::read_to_string(&probes)?, "request\n");

    let ssh_before = fs::read(&client.ssh_log)?;
    client.run(&["home", "remove", "homelab"]).await?;
    assert_eq!(fs::read(&client.ssh_log)?, ssh_before);
    assert_eq!(
        cli_json(&client.run(&["home", "ls", "--json"]).await?)?["homes"],
        json!([])
    );
    let retained = named_workspace_status(&home.paths, &home.repository, WORKSPACE).await?;
    assert_eq!(retained["workspace"]["name"], WORKSPACE);
    home.stop().await
}

async fn ssh_home(directory: &Path) -> Result<TestHome> {
    let worker_ssh = directory.join("worker-ssh");
    fs::create_dir(&worker_ssh)?;
    let receiver = worker_ssh.join("receive");
    let quote = |path: &Path| -> Result<String> {
        Ok(shlex::try_quote(path.to_str().context("test path is not UTF-8")?)?.into_owned())
    };
    fs::write(
        &receiver,
        format!(
            "#!/bin/sh\nset -eu\n[ \"$SSH_ORIGINAL_COMMAND\" = 'exec cocod --worker-mode request' ] || exit 97\n\
         printf 'request\\n' >> {}\nexec env -i HOME={} {} --worker-mode request\n",
            quote(&worker_ssh.join("probes"))?,
            quote(&directory.join("client"))?,
            quote(Path::new(env!("CARGO_BIN_EXE_cocod")))?,
        ),
    )?;
    fs::set_permissions(&receiver, fs::Permissions::from_mode(0o700))?;
    let exec = transport::ssh_exec(&worker_ssh, "fixture-worker", &receiver).await?;
    let root = directory.join("home");
    let paths = TestHome::prepare(&root)?;
    let preview = WorkerPreview::prepare(&root, &paths, "", &exec, true)?;
    TestHome::launch(&root, paths, Some(preview)).await
}
