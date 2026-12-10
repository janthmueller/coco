use super::*;

#[test]
fn missing_file_keeps_local_execution_without_creating_config() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workers.toml");
    let catalog = WorkerCatalog::load(&path).unwrap();
    assert_eq!(
        catalog.list(),
        vec![WorkerSummary {
            name: "local".into(),
            kind: WorkerKind::Local
        }]
    );
    assert!(!path.exists());
}

#[test]
fn catalog_is_ordered_and_does_not_expose_ssh_destinations() {
    let catalog = WorkerCatalog::parse(
        "[workers.workstation]\nssh = 'private-workstation.home'\n[workers.build-2]\nssh = 'build_private'",
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(catalog.list()).unwrap(),
        serde_json::json!([
            {"name": "local", "kind": "local"},
            {"name": "build-2", "kind": "ssh"},
            {"name": "workstation", "kind": "ssh"},
        ]),
    );
}

#[test]
fn worker_installation_lookup_uses_only_configured_pins_and_returns_all_aliases() {
    let shared = Uuid::new_v4();
    let different = Uuid::new_v4();
    let catalog = WorkerCatalog::parse(&format!(
        "[workers.laptop]\nssh = 'laptop'\ninstallation_id = '{shared}'\n
         [workers.workstation]\nssh = 'workstation'\ninstallation_id = '{shared}'\n
         [workers.other]\nssh = 'other'\ninstallation_id = '{different}'\n
         [workers.unpinned]\nssh = 'laptop'"
    ))
    .unwrap();
    assert_eq!(
        catalog
            .installations_with_id(shared)
            .into_iter()
            .map(|item| item.name)
            .collect::<Vec<_>>(),
        ["laptop", "workstation"]
    );
    assert_eq!(
        catalog.installations_with_id(different),
        [catalog.installation("other").unwrap()]
    );
    assert!(catalog.installations_with_id(Uuid::new_v4()).is_empty());
}

#[test]
fn rejects_reserved_names_ambiguous_aliases_and_unknown_fields() {
    for name in ["local", "", "-first", "last-", "Upper", "with_space"] {
        let input = format!("[workers.\"{name}\"]\nssh = 'worker'");
        assert!(matches!(
            WorkerCatalog::parse(&input),
            Err(CatalogError::InvalidName)
        ));
    }
    for alias in [
        "-option",
        "user@host",
        "host:22",
        "ssh://host",
        "x y",
        "x;y",
        "",
        "../../config",
    ] {
        let input = format!("[workers.build]\nssh = '{alias}'");
        assert!(
            matches!(WorkerCatalog::parse(&input), Err(CatalogError::InvalidAlias(ref name)) if name == "build")
        );
    }
    for input in [
        "[workers.build]\nssh = 'a'\n[workers.build]\nssh = 'b'",
        "[workers.build]\nssh = 'a'\ncommand = 'not supported'",
        "[workers.build]\nunknown = 'a'",
        "unknown = 'setting'",
    ] {
        assert!(matches!(
            WorkerCatalog::parse(input),
            Err(CatalogError::InvalidConfig)
        ));
    }
}

#[test]
fn excessive_inventory_and_non_regular_files_are_rejected() {
    use std::fmt::Write as _;

    let mut input = String::new();
    for index in 0..=MAX_WORKERS {
        writeln!(input, "[workers.build-{index}]\nssh = 'build-{index}'").unwrap();
    }
    assert!(matches!(
        WorkerCatalog::parse(&input),
        Err(CatalogError::TooMany)
    ));

    let directory = tempfile::tempdir().unwrap();
    assert!(matches!(
        WorkerCatalog::load(directory.path()),
        Err(CatalogError::InvalidFile)
    ));
    let path = directory.path().join("workers.toml");
    std::fs::write(
        &path,
        vec![b' '; usize::try_from(MAX_CONFIG_BYTES).unwrap() + 1],
    )
    .unwrap();
    assert!(matches!(
        WorkerCatalog::load(&path),
        Err(CatalogError::InvalidFile)
    ));
}

#[cfg(unix)]
#[test]
fn configuration_symlinks_must_point_at_an_existing_regular_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workers.toml");
    let source = directory.path().join("source.toml");
    std::os::unix::fs::symlink(&source, &path).unwrap();
    assert!(matches!(
        WorkerCatalog::load(&path),
        Err(CatalogError::Io(_))
    ));
    std::fs::write(source, "[workers.build]\nssh = 'build'").unwrap();
    assert_eq!(WorkerCatalog::load(&path).unwrap().list().len(), 2);
}

#[tokio::test]
async fn checks_reject_unconfigured_names_and_cap_concurrent_probes() {
    let catalog = WorkerCatalog::parse("[workers.build]\nssh = 'build'").unwrap();
    let _active = catalog.diagnostic_slot.try_acquire().unwrap();
    assert!(matches!(
        catalog.diagnose("missing", None).await,
        Err(LookupError::Unknown)
    ));
    assert!(matches!(
        catalog.diagnose("local", None).await,
        Err(LookupError::Local)
    ));
    assert!(matches!(
        catalog.diagnose("build", None).await,
        Err(LookupError::Busy)
    ));
}
