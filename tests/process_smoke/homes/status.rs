use super::*;
use fixture::TestHome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_runtime_status_falls_back_to_the_same_repository() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = TestHome::start(&directory.path().join("home")).await?;
    home.create("fix/selected").await?;
    let other = directory.path().join("another checkout");
    prepare_repository(&other)?;
    run_cli(&home.paths, &other, &["create", "fix/outside"]).await?;

    let client = Client::new(directory.path(), &home.paths, false).await?;
    let repository = home.repository.to_str().context("test repository path")?;
    let args = ["--home", "lab", repository, "status", "--runtime"];
    let current = client.run(&args).await?;
    let current = std::str::from_utf8(&current.stdout)?;
    assert!(
        current.contains("RUNTIME") && current.contains("fix/selected"),
        "{current}"
    );
    assert!(!current.contains("fix/outside"), "{current}");

    // Simulate a Home that does not answer the newer probe purpose. This CLI
    // would still render RUNTIME if the fallback accidentally sent the flag.
    client.lose_reply("__home-probe-v1")?;
    let legacy = client.run(&args).await?;
    let table = std::str::from_utf8(&legacy.stdout)?;
    assert!(table.contains("fix/selected"), "{table}");
    assert!(
        !table.contains("RUNTIME") && !table.contains("fix/outside"),
        "{table}"
    );
    assert!(std::str::from_utf8(&legacy.stderr)?.contains("requesting ordinary status"));
    let status = client
        .run(&["--home", "lab", repository, "status", "--runtime", "--json"])
        .await?;
    assert!(status.stderr.is_empty(), "{}", client.diagnostic(&status));
    let value = cli_json(&status)?;
    let rows = value["workspaces"]
        .as_array()
        .context("missing overview rows")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "fix/selected");
    home.stop().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_shows_the_saved_worker_separately_from_the_home() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right =
        TestHome::start_with_worker(&directory.path().join("right"), uuid::Uuid::new_v4()).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    left.create("fix/local").await?;
    run_cli(
        &right.paths,
        &right.repository,
        &["create", "fix/remote", "--worker", "caller-machine"],
    )
    .await?;

    let table = client.run(&["status", "--sort", "name"]).await?;
    let table = std::str::from_utf8(&table.stdout)?;
    assert!(table.lines().next().unwrap().contains("WORKER"), "{table}");
    assert!(
        !table.lines().next().unwrap().contains("RUNTIME"),
        "{table}"
    );
    let remote = table
        .lines()
        .find(|line| line.contains("fix/remote"))
        .context("missing remote row")?;
    assert!(
        remote.starts_with("other") && remote.contains("caller-machine"),
        "{table}"
    );

    let overview = cli_json(&client.run(&["status", "--sort", "name", "--json"]).await?)?;
    let rows = overview["workspaces"]
        .as_array()
        .context("missing overview rows")?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["home"], "lab");
    assert_eq!(rows[0]["execution"], json!({"kind": "home"}));
    assert_eq!(rows[1]["home"], "other");
    let worker = json!({"kind": "worker", "name": "caller-machine"});
    assert_eq!(rows[1]["execution"], worker);
    assert_eq!(rows[1]["executorStatus"], "inactive");
    let table = client.run(&["status", "--runtime", "-t"]).await?;
    let table = std::str::from_utf8(&table.stdout)?;
    assert!(
        table.contains("Home: other") && table.contains("RUNTIME") && table.contains("Inactive"),
        "{table}"
    );

    let detail = cli_json(&client.run(&["status", "fix/remote", "--json"]).await?)?;
    assert_eq!(detail["home"], "other");
    assert_eq!(detail["execution"], worker);
    assert_eq!(detail["workspace"]["phase"], "prepared");
    assert_eq!(detail["executorStatus"], "inactive");
    for (name, expected) in [
        ("fix/remote", "Worker caller-machine"),
        ("fix/local", "Execution on home"),
    ] {
        let detail = client.run(&["status", name]).await?;
        let detail = std::str::from_utf8(&detail.stdout)?;
        assert!(detail.contains(expected));
        assert!(detail.contains("Runtime "), "{detail}");
    }
    verify_legacy_status_replies(&right, &detail["workspace"]["id"]).await?;
    left.stop().await?;
    right.stop().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn verify_legacy_status_replies(home: &TestHome, workspace_id: &Value) -> Result<()> {
    let list = cli_json(&run_cli(&home.paths, &home.repository, &["list", "--json"]).await?)?;
    assert_eq!(list["workspaces"][0]["id"], *workspace_id);
    assert!(list["workspaces"][0].get("execution").is_none());
    assert!(list["workspaces"][0].get("executorStatus").is_none());

    // Neither unrequested projection changes the legacy reply.
    let projection = json!({"resources": false, "usage": false, "quota": false, "clients": false});
    let request = json!({"projection": projection, "include": [], "exclude": [], "json": true});
    let frame = hex::encode(serde_json::to_vec(&request)?);
    let overview =
        cli_json(&run_cli(&home.paths, &home.repository, &["__home-status-v1", &frame]).await?)?;
    assert_eq!(overview["workspaces"][0]["id"], *workspace_id);
    assert!(overview["workspaces"][0].get("execution").is_none());
    assert!(overview["workspaces"][0].get("executorStatus").is_none());

    let mut placement_only = request.clone();
    placement_only["projection"]["execution"] = true.into();
    let frame = hex::encode(serde_json::to_vec(&placement_only)?);
    let placement =
        cli_json(&run_cli(&home.paths, &home.repository, &["__home-status-v1", &frame]).await?)?;
    assert_eq!(
        placement["workspaces"][0]["execution"]["name"],
        "caller-machine"
    );
    assert!(placement["workspaces"][0].get("executorStatus").is_none());

    let request = json!({"workspace_id": workspace_id, "projection": projection, "json": true, "follow": false});
    let frame = hex::encode(serde_json::to_vec(&request)?);
    let detail = cli_json(
        &run_cli(
            &home.paths,
            &home.repository,
            &["__home-status-detail-v1", &frame],
        )
        .await?,
    )?;
    assert_eq!(detail["status"]["workspace"]["id"], *workspace_id);
    assert!(detail["status"].get("execution").is_none());
    assert!(detail["status"].get("executorStatus").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unscoped_status_combines_homes_without_hiding_missing_coverage() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;

    let empty = cli_json(&client.run(&["status", "--json"]).await?)?;
    assert_eq!(empty["complete"], true);
    assert_eq!(empty["workspaces"], json!([]));
    assert_eq!(
        empty["homes"],
        json!([
            {"name": "lab", "available": true},
            {"name": "other", "available": true},
        ])
    );

    left.create("fix/z").await?;
    right.create("fix/a").await?;
    verify_projection(&client).await?;
    verify_scope(&client, &left.repository).await?;
    left.stop().await?;
    verify_partial_overview(&client, "lab", "other", "fix/a").await?;

    let filtered = client
        .capture(&["status", "--exclude-state", "prepared"], false)
        .await?;
    assert!(!filtered.status.success());
    assert_eq!(
        std::str::from_utf8(&filtered.stdout)?.trim(),
        "No matching workspaces on reachable homes."
    );
    assert_eq!(
        std::str::from_utf8(&filtered.stderr)?.trim(),
        "Could not check homes: lab"
    );
    right.stop().await?;

    let unavailable = client.capture(&["status"], false).await?;
    assert!(!unavailable.status.success());
    assert!(unavailable.stdout.is_empty());
    assert_eq!(
        std::str::from_utf8(&unavailable.stderr)?.trim(),
        "Could not check homes: lab, other"
    );
    Ok(())
}

async fn verify_projection(client: &Client) -> Result<()> {
    let output = client
        .run(&[
            "status", "-aruq", "--state", "prepared", "--sort", "name", "--json",
        ])
        .await?;
    assert!(output.stderr.is_empty(), "{}", client.diagnostic(&output));
    let json = cli_json(&output)?;
    assert_eq!(json["complete"], true);
    let [first, second] = json["workspaces"].as_array().unwrap().as_slice() else {
        bail!("expected two workspace rows");
    };
    assert_eq!(
        (&first["name"], &first["home"]),
        (&json!("fix/a"), &json!("other"))
    );
    assert_eq!(
        (&second["name"], &second["home"]),
        (&json!("fix/z"), &json!("lab"))
    );
    for workspace in [first, second] {
        assert_eq!(workspace["phase"], "prepared");
        assert!(workspace["usage"]["cost"].is_object());
        assert!(workspace["clients"].is_array());
    }
    assert_eq!(json["homes"][0]["accountQuota"]["status"], "available");
    assert_eq!(json["homes"][1]["accountQuota"]["status"], "available");
    assert!(json.get("accountQuota").is_none());

    let table = client.run(&["status", "-ru", "--sort", "name"]).await?;
    let table = std::str::from_utf8(&table.stdout)?;
    assert!(table.lines().next().unwrap().starts_with("HOME"));
    for header in ["REPOSITORY", "WORKSPACE", "STATE", "MEMORY", "TOKENS"] {
        assert!(table.lines().next().unwrap().contains(header), "{table}");
    }
    assert!(
        table.find("fix/a").unwrap() < table.find("fix/z").unwrap(),
        "{table}"
    );
    let tree = client.run(&["status", "--tree"]).await?;
    let tree = std::str::from_utf8(&tree.stdout)?;
    let (lab, other) = tree
        .split_once("Home: other")
        .context("missing second tree")?;
    assert!(
        lab.starts_with("Home: lab\n") && lab.contains("fix/z"),
        "{tree}"
    );
    assert!(other.contains("fix/a"), "{tree}");
    Ok(())
}

async fn verify_scope(client: &Client, repository: &Path) -> Result<()> {
    let target = repository.to_str().unwrap();
    let before = fs::read_to_string(&client.ssh_log)?.lines().count();
    for (args, expected) in [
        (&["--home", "other", "status", "--json"][..], "fix/a"),
        (&["--home", "lab", target, "status", "--json"], "fix/z"),
    ] {
        let selected = cli_json(&client.run(args).await?)?;
        assert_eq!(selected["workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(selected["workspaces"][0]["name"], expected);
        assert!(selected.get("homes").is_none());
    }
    assert_eq!(
        fs::read_to_string(&client.ssh_log)?.lines().count(),
        before + 2
    );
    Ok(())
}

pub(super) async fn verify_partial_overview(
    client: &Client,
    missing: &str,
    available: &str,
    workspace: &str,
) -> Result<()> {
    let partial = client.capture(&["status", "--json"], false).await?;
    assert_eq!(partial.status.code(), Some(1));
    assert!(partial.stderr.is_empty(), "{}", client.diagnostic(&partial));
    let json = cli_json(&partial)?;
    assert_eq!(json["complete"], false);
    let homes = json["homes"].as_array().unwrap();
    assert_eq!(homes.len(), 2);
    assert!(homes.contains(&json!({"name": missing, "available": false})));
    assert!(homes.contains(&json!({"name": available, "available": true})));
    let workspaces = json["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["home"], available);
    assert_eq!(workspaces[0]["name"], workspace);
    Ok(())
}
