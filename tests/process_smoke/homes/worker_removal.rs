use super::*;
use fixture::TestHome;
use worker_registration::{REGISTER, assert_error, registration_home, workers};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_removal_preserves_live_bindings_and_unregisters_only_on_the_selected_home()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let lab_root = root.join("lab");
    let probe_log = lab_root.join("worker-probes");
    let lab = registration_home(root, &lab_root, &probe_log).await?;
    let other = TestHome::start_with_worker(&root.join("other"), uuid::Uuid::new_v4()).await?;
    let client = Client::pair(root, &lab.paths, &other.paths)
        .await?
        .with_worker_binary()?;
    let remove = ["--home", "lab", "worker", "remove", "laptop"];
    assert_error(&client, &remove[2..], "worker remove requires --home").await?;
    assert!(!client.ssh_log.exists());
    assert_error(
        &client,
        &["--home", "other", "worker", "remove", "caller-machine"],
        "WORKER_REMOVAL_NOT_ALLOWED",
    )
    .await?;
    assert_error(
        &client,
        &["--home", "lab", "worker", "remove", "manual"],
        "WORKER_STATIC_CONFIGURATION",
    )
    .await?;
    client.run(REGISTER).await?;
    client
        .run(&[
            "--home",
            "lab",
            lab.repository.to_str().unwrap(),
            "create",
            "fix/bound",
            "--here",
        ])
        .await?;
    assert_error(&client, &remove, "WORKER_IN_USE").await?;
    assert_eq!(
        workers(&client, "lab").await?,
        ["local", "laptop", "manual"]
    );

    let original = named_workspace_status(&lab.paths, &lab.repository, "fix/bound").await?;
    client
        .run(&[
            "--home",
            "lab",
            "worker",
            "assign",
            "fix/bound",
            "--on-home",
            "--yes",
        ])
        .await?;
    let removed = client
        .run(&["--home", "lab", "worker", "rm", "laptop"])
        .await?;
    assert_eq!(
        String::from_utf8(removed.stdout)?.trim(),
        "Removed worker laptop"
    );
    assert_eq!(fs::read_to_string(&probe_log)?, "fixture-worker\n");
    assert_eq!(workers(&client, "lab").await?, ["local", "manual"]);
    assert_eq!(
        workers(&client, "other").await?,
        ["local", "caller-machine"]
    );
    let retained = named_workspace_status(&lab.paths, &lab.repository, "fix/bound").await?;
    assert_eq!(retained["workspace"]["id"], original["workspace"]["id"]);
    assert!(
        root.join("client/.local/share/coco/worker/executor.db")
            .is_file()
    );
    assert_error(&client, &remove, "WORKER_NOT_REGISTERED").await?;
    lab.stop().await?;
    let restarted = TestHome::restart(&lab_root).await?;
    assert_eq!(workers(&client, "lab").await?, ["local", "manual"]);
    restarted.stop().await?;
    other.stop().await
}
