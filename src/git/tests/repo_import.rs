use super::*;
use crate::transfer_archive::repository::{Archive, Carry};

fn output<const N: usize>(cwd: &Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

#[test]
fn repository_import_preserves_refs_and_separates_the_index_from_the_working_copy() {
    let fixture = Fixture::new();
    let source = &fixture.source;
    let git = Git::default();
    run(source, ["checkout", "-b", "local/not-pushed"]);
    fs::write(source.join("README.md"), "unpublished\n").unwrap();
    run(source, ["commit", "-am", "not on any remote"]);
    run(source, ["tag", "-am", "annotated local tag", "local-tag"]);
    run(source, ["checkout", "main"]);
    run(
        source,
        [
            "config",
            "remote.origin.url",
            "ssh://fixture.invalid/never-contact",
        ],
    );
    fs::write(source.join(".git/info/exclude"), "ignored-*\n").unwrap();
    fs::write(source.join("README.md"), "staged\n").unwrap();
    fs::write(source.join("added"), b"\0a\0").unwrap();
    run(source, ["add", "README.md", "added"]);
    fs::write(source.join("README.md"), "unstaged\n").unwrap();
    fs::remove_file(source.join("added")).unwrap();
    fs::write(source.join("ordinary-untracked"), "untracked\n").unwrap();
    fs::write(source.join("ignored-secret"), "irrelevant synthetic bytes").unwrap();
    fs::write(source.join(".worktreeinclude"), "ignored-secret\n").unwrap();

    let refs = output(source, ["show-ref", "--heads", "--tags"]);
    let source_index = fs::read(source.join(".git/index")).unwrap();
    for (mode, label) in [
        (Carry::Committed, "clean"),
        (Carry::Tracked, "tracked"),
        (Carry::Dirty, "dirty"),
    ] {
        let snapshot = git.capture_repository_import(source, mode).unwrap();
        assert_eq!(
            snapshot
                .omitted
                .contains(&"staged or unstaged tracked changes"),
            mode == Carry::Committed
        );
        assert_eq!(
            snapshot.omitted.contains(&"untracked files"),
            mode != Carry::Dirty
        );
        assert!(snapshot.omitted.contains(&"ignored files"));
        let imported = fixture._temp.path().join(label);
        fs::create_dir(&imported).unwrap();
        git.restore_repository_import(&imported, &Archive::parse(&snapshot.bytes).unwrap())
            .unwrap();
        assert_eq!(output(&imported, ["show-ref", "--heads", "--tags"]), refs);
        assert_eq!(
            output(&imported, ["symbolic-ref", "HEAD"]),
            "refs/heads/main"
        );
        assert_eq!(
            output(&imported, ["rev-parse", "HEAD"]),
            output(source, ["rev-parse", "HEAD"])
        );
        let tracked = mode != Carry::Committed;
        assert_eq!(
            output(&imported, ["show", ":README.md"]),
            if tracked { "staged" } else { "fixture" }
        );
        assert_eq!(
            fs::read_to_string(imported.join("README.md")).unwrap(),
            if tracked { "unstaged\n" } else { "fixture\n" }
        );
        assert_eq!(
            output(&imported, ["ls-files", "added"]),
            if tracked { "added" } else { "" }
        );
        assert!(!imported.join("added").exists());
        assert!(!imported.join("ignored-secret").exists());
        assert!(!imported.join(".git/hooks").exists());
        assert!(output(&imported, ["remote"]).is_empty());
        assert_eq!(
            imported.join("ordinary-untracked").exists(),
            mode == Carry::Dirty
        );
        assert_eq!(
            imported.join(".worktreeinclude").exists(),
            mode == Carry::Dirty
        );
    }
    assert_eq!(fs::read(source.join(".git/index")).unwrap(), source_index);
    assert_eq!(
        fs::read_to_string(source.join("README.md")).unwrap(),
        "unstaged\n"
    );
}

#[test]
fn repository_import_of_a_detached_linked_checkout_keeps_exact_head_and_no_sibling_files() {
    let fixture = Fixture::new();
    let local_checkout = fixture._temp.path().join("linked");
    run(
        &fixture.source,
        [
            "worktree",
            "add",
            "--detach",
            local_checkout.to_str().unwrap(),
        ],
    );
    fs::write(
        fixture.source.join("othercheckout"),
        "not in the selected checkout",
    )
    .unwrap();
    fs::write(local_checkout.join("only-here"), "draft").unwrap();
    run(
        &local_checkout,
        ["commit", "--allow-empty", "-m", "detached head"],
    );
    let head = output(&local_checkout, ["rev-parse", "HEAD"]);
    let git = Git::default();
    let snapshot = git
        .capture_repository_import(&local_checkout, Carry::Dirty)
        .unwrap();
    let checkouts = git.import_checkouts(&fixture.source).unwrap();
    assert_eq!(checkouts.len(), 2);
    assert_eq!(
        checkouts[0].path,
        fs::canonicalize(&fixture.source).unwrap()
    );
    assert_eq!(checkouts[0].branch.as_deref(), Some("refs/heads/main"));
    assert_eq!(checkouts[1], snapshot.checkout);
    assert_eq!(checkouts[1].branch, None);
    assert_eq!(snapshot.name, "source");
    let imported = fixture._temp.path().join("imported");
    fs::create_dir(&imported).unwrap();
    git.restore_repository_import(&imported, &Archive::parse(&snapshot.bytes).unwrap())
        .unwrap();
    assert_eq!(output(&imported, ["rev-parse", "HEAD"]), head);
    assert_eq!(
        output(&imported, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
    assert!(!git.discover(&imported).unwrap().is_linked_worktree);
    assert!(!imported.join("othercheckout").exists());
    assert!(imported.join("only-here").is_file());
}

#[test]
fn repository_import_omission_checks_do_not_run_the_clients_git_filters() {
    let fixture = Fixture::new();
    let source = &fixture.source;
    fs::write(source.join(".gitattributes"), "README.md filter=fixture\n").unwrap();
    run(source, ["config", "filter.fixture.clean", "exit 71"]);
    run(source, ["config", "filter.fixture.required", "true"]);
    fs::write(source.join("README.md"), "changed in the source\n").unwrap();
    let snapshot = Git::default()
        .capture_repository_import(source, Carry::Committed)
        .unwrap();
    assert!(
        snapshot
            .omitted
            .contains(&"staged or unstaged tracked changes")
    );
}

#[test]
fn repository_import_carries_both_file_and_directory_replacements() {
    let fixture = Fixture::new();
    let source = &fixture.source;
    fs::write(source.join("flat"), "original file\n").unwrap();
    fs::create_dir(source.join("group")).unwrap();
    fs::write(source.join("group/tracked"), "original child\n").unwrap();
    run(source, ["add", "flat", "group"]);
    run(source, ["commit", "-m", "original layout"]);
    fs::write(source.join("flat"), "staged file\n").unwrap();
    fs::write(source.join("group/tracked"), "staged child\n").unwrap();
    run(source, ["add", "flat", "group/tracked"]);
    let index = output(source, ["ls-files", "--stage"]);
    fs::remove_file(source.join("flat")).unwrap();
    fs::create_dir(source.join("flat")).unwrap();
    fs::write(source.join("flat/new"), "replacement child\n").unwrap();
    fs::remove_file(source.join("group/tracked")).unwrap();
    fs::remove_dir(source.join("group")).unwrap();
    fs::write(source.join("group"), "replacement file\n").unwrap();
    fs::write(source.join(".git/info/exclude"), "/flat/ignored\n").unwrap();
    fs::write(source.join("flat/ignored"), "leave on the client\n").unwrap();

    let git = Git::default();
    for (mode, name) in [(Carry::Tracked, "tracked"), (Carry::Dirty, "dirty")] {
        let copy = fixture._temp.path().join(name);
        fs::create_dir(&copy).unwrap();
        let snapshot = git.capture_repository_import(source, mode).unwrap();
        let archive = Archive::parse(&snapshot.bytes).unwrap();
        git.restore_repository_import(&copy, &archive).unwrap();
        assert_eq!(output(&copy, ["ls-files", "--stage"]), index);
        assert_eq!(output(&copy, ["show", ":flat"]), "staged file");
        assert_eq!(output(&copy, ["show", ":group/tracked"]), "staged child");
        assert!(!copy.join("flat/ignored").exists());
        if mode == Carry::Dirty {
            assert_eq!(
                fs::read(copy.join("flat/new")).unwrap(),
                b"replacement child\n"
            );
            assert_eq!(fs::read(copy.join("group")).unwrap(), b"replacement file\n");
        } else {
            assert!(!copy.join("flat").exists());
            assert!(!copy.join("group").exists());
        }
    }
    assert_eq!(output(source, ["ls-files", "--stage"]), index);
}

#[test]
fn repository_import_uses_effective_git_exclude_configuration() {
    const CHILD: &str = "COCO_TEST_REPO_IMPORT_EXCLUDES_CHECKOUT";
    if let Some(source) = std::env::var_os(CHILD) {
        let snapshot = Git::default()
            .capture_repository_import(Path::new(&source), Carry::Dirty)
            .unwrap();
        let archive = Archive::parse(&snapshot.bytes).unwrap();
        assert!(!archive.files.contains_key("ignored-dummy"));
        assert!(archive.files.contains_key("normal-draft"));
        assert!(snapshot.omitted.contains(&"ignored files"));
        return;
    }

    let fixture = Fixture::new();
    let excludes = fixture._temp.path().join("override-excludes");
    let gitconfig = fixture._temp.path().join("custom-gitconfig");
    fs::write(&excludes, "/ignored-dummy\n").unwrap();
    run(
        &fixture.source,
        [
            "config",
            "--file",
            gitconfig.to_str().unwrap(),
            "core.excludesFile",
            excludes.to_str().unwrap(),
        ],
    );
    fs::write(
        fixture.source.join("ignored-dummy"),
        "keep on this client\n",
    )
    .unwrap();
    fs::write(fixture.source.join("normal-draft"), "include this draft\n").unwrap();

    for overrides in [
        vec![("GIT_CONFIG_GLOBAL", gitconfig.as_os_str())],
        vec![
            ("GIT_CONFIG_COUNT", std::ffi::OsStr::new("1")),
            (
                "GIT_CONFIG_KEY_0",
                std::ffi::OsStr::new("core.excludesFile"),
            ),
            ("GIT_CONFIG_VALUE_0", excludes.as_os_str()),
        ],
    ] {
        // Use an isolated child environment rather than mutating the test
        // runner's process-global environment concurrently with other tests.
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "git::tests::repo_import::repository_import_uses_effective_git_exclude_configuration", "--nocapture"])
            .env(CHILD, &fixture.source)
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .envs(overrides)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child stdout: {}\nchild stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
