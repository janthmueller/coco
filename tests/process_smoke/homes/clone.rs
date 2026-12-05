use super::*;
use fixture::TestHome;
use std::os::unix::fs::DirBuilderExt as _;

const ORIGIN: &str = "ssh://git@forgejo-fixture";
const URL: &str = "ssh://git@forgejo-fixture/team/project.git";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_picks_a_home_and_confirms_before_opening_ssh() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let offline = TestHome::prepare(&root.join("offline"))?;
    let client = Client::new(root, &offline, false).await?;
    fs::write(
        root.join("client/homes.toml"),
        "include_local = true\n[homes.lab]\nssh = 'lab-home'\nrepo_import_ssh = 'lab-import'\n[homes.ordinary]\nssh = 'ordinary-home'\n",
    )?;

    let cancelled = client
        .respond(
            &["repo", "clone", URL],
            &[
                (&["Clone on home"], "1"),
                (&["Review repository clone"], "2"),
            ],
        )
        .await?;
    let text = client.diagnostic(&cancelled);
    assert!(!cancelled.status.success(), "{text}");
    assert!(
        text.contains(URL) && text.contains("lab") && text.contains("repository clone cancelled"),
        "{text}"
    );
    assert!(
        !text.contains("ordinary") && !text.contains(") local"),
        "{text}"
    );
    for (args, expected) in [
        (
            ["--no-input", "repo", "clone", URL].as_slice(),
            "requires --home NAME",
        ),
        (
            ["--home", "local", "repo", "clone", URL].as_slice(),
            "needs a remote home",
        ),
        (
            ["--home", "lab", "repo", "clone", "file:///fixture.git"].as_slice(),
            "explicit https://HOST",
        ),
    ] {
        let output = client.capture(args, false).await?;
        assert_failure(&client, &output, expected);
    }
    assert!(!client.ssh_log.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_uses_only_the_approved_home_and_registers_a_verified_native_checkout() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let home = TestHome::start(&root.join("home")).await?;
    let client = Client::new(root, &home.paths, false).await?;
    let paths = prepare_clone_fixture(root, &home.paths, &client)?;

    let clone = ["--no-input", "--home", "lab", "repo", "clone", URL];
    let error = client.capture(&clone, false).await?;
    assert_failure(
        &client,
        &error,
        "repository clone is not enabled on this home",
    );
    fs::write(&paths.allow, format!("{ORIGIN}\n"))?;

    let wrong = client
        .capture(
            &[
                "--home",
                "lab",
                "repo",
                "clone",
                "ssh://git@other-fixture/team/project.git",
            ],
            false,
        )
        .await?;
    assert_failure(&client, &wrong, "Git origin is not approved");
    let ordinary = client
        .capture(&["--home", "ordinary", "repo", "clone", URL], false)
        .await?;
    assert_failure(&client, &ordinary, "no repository clone SSH alias");
    assert!(!paths.fetches.exists());
    assert!(fs::read_dir(&paths.imports)?.next().is_none());

    let absent = client
        .capture(
            &[
                "--home",
                "lab",
                "repo",
                "clone",
                "ssh://git@forgejo-fixture/team/absent.git",
            ],
            false,
        )
        .await?;
    assert_failure(&client, &absent, "Git could not clone from this home");
    assert!(fs::read_dir(&paths.imports)?.next().is_none());

    let cloned = client.run(&clone).await?;
    let checkout = paths.imports.join("project");
    assert!(
        client
            .diagnostic(&cloned)
            .contains(checkout.to_str().unwrap())
    );
    assert_eq!(
        git(&checkout, &["rev-parse", "HEAD"])?,
        git(&paths.remote, &["rev-parse", "HEAD"])?
    );
    assert_eq!(
        git(&checkout, &["config", "--get", "remote.origin.url"])?.trim(),
        URL
    );
    assert_eq!(git(&checkout, &["status", "--porcelain"])?, "");
    assert!(git(&checkout, &["branch", "--remotes"])?.contains("origin/topic"));
    assert_eq!(git(&checkout, &["tag"])?.trim(), "fixture-tag");
    assert!(checkout.join("vendor/library").is_dir());
    assert!(!checkout.join("vendor/library/.git").exists());

    let inventory = cli_json(
        &client
            .run(&["--home", "lab", "repo", "list", "--json"])
            .await?,
    )?;
    assert!(
        inventory["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["rootPath"] == checkout.to_str().unwrap())
    );
    let duplicate = client.capture(&clone, false).await?;
    assert_failure(&client, &duplicate, "destination already exists");
    assert_eq!(fs::read_to_string(&paths.fetches)?.lines().count(), 2);
    assert_eq!(fs::read_dir(&paths.imports)?.count(), 1);
    assert!(!root.join("client/project").exists());
    home.stop().await
}

struct CloneFixture {
    allow: PathBuf,
    fetches: PathBuf,
    imports: PathBuf,
    remote: PathBuf,
}

fn prepare_clone_fixture(root: &Path, home: &TestPaths, client: &Client) -> Result<CloneFixture> {
    let paths = CloneFixture {
        allow: root.join("clone-origin"),
        fetches: root.join("fetches.log"),
        imports: root.join("imports"),
        remote: root.join("upstream"),
    };
    fs::DirBuilder::new().mode(0o700).create(&paths.imports)?;
    let directory = root.join("git-bin");
    fs::create_dir(&directory)?;
    seed_remote(&paths.remote)?;
    let upstream = quote(&paths.remote.join(".git"))?;
    let fetches = quote(&paths.fetches)?;
    executable(
        &directory.join("ssh"),
        &format!(
            r#"#!/bin/sh
set -eu
for arg; do command="$arg"; done
printf '%s\n' "$command" >> {fetches}
[ "$command" = "git-upload-pack '/team/project.git'" ] || exit 1
exec git upload-pack --strict {upstream}
"#
        ),
    )?;
    install_provisioning_alias(root, home, &paths, &directory, &client.ssh_log)?;
    Ok(paths)
}

fn seed_remote(path: &Path) -> Result<()> {
    prepare_repository(path)?;
    run_git(path, &["branch", "-M", "main"])?;
    let head = git(path, &["rev-parse", "HEAD"])?;
    fs::write(
        path.join(".gitmodules"),
        "[submodule \"library\"]\n\tpath = vendor/library\n\turl = https://fixture.invalid/library.git\n",
    )?;
    run_git(path, &["add", ".gitmodules"])?;
    let entry = format!("160000,{},vendor/library", head.trim());
    run_git(path, &["update-index", "--add", "--cacheinfo", &entry])?;
    run_git(
        path,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Add gitlink",
        ],
    )?;
    run_git(path, &["branch", "topic"])?;
    run_git(path, &["-c", "tag.gpgsign=false", "tag", "fixture-tag"])?;
    Ok(())
}

fn install_provisioning_alias(
    root: &Path,
    home: &TestPaths,
    paths: &CloneFixture,
    git_bin: &Path,
    log: &Path,
) -> Result<()> {
    let client = root.join("client");
    let original = client.join("ordinary-ssh");
    fs::rename(client.join("ssh"), &original)?;
    fs::write(
        client.join("homes.toml"),
        "[homes.lab]\nssh = 'lab-home'\nrepo_import_ssh = 'lab-provision'\n[homes.ordinary]\nssh = 'lab-home'\n",
    )?;
    let original = quote(&original)?;
    let log = quote(log)?;
    let allow = quote(&paths.allow)?;
    let imports = quote(&paths.imports)?;
    let home_dir = quote(&home.home)?;
    let socket = quote(&home.socket)?;
    let coco = quote(Path::new(env!("CARGO_BIN_EXE_coco")))?;
    let git_bin = quote(git_bin)?;
    executable(
        &client.join("ssh"),
        &format!(
            r#"#!/bin/sh
set -eu
alias= command=
for arg; do alias="$command"; command="$arg"; done
if [ "$alias" != lab-provision ]; then exec {original} "$@"; fi
printf -- '-T %s\n' "$alias" >> {log}
export COCO_SOCKET_PATH={socket} HOME={home_dir} PATH={git_bin}:"$PATH"
export SSH_ORIGINAL_COMMAND="$command"
set -- repo receive-import --root {imports}
if [ -f {allow} ]; then
  IFS= read -r origin < {allow}
  set -- "$@" --clone-origin "$origin"
fi
exec {coco} "$@"
"#
        ),
    )
}

fn assert_failure(client: &Client, output: &Output, expected: &str) {
    let text = client.diagnostic(output);
    assert!(
        !output.status.success() && text.contains(expected),
        "expected {expected}: {text}"
    );
}

fn executable(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn quote(path: &Path) -> Result<String> {
    Ok(shlex::try_quote(path.to_str().context("invalid test path")?)?.into_owned())
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git fixture check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
