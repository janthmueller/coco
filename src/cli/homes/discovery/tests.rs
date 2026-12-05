use super::*;
use crate::cli::homes::Destination;
use crate::cli::homes::config::SshHome;
use crate::cli::prompt::ReviewField;
use crate::domain::WorkspacePhase;
use crate::protocol::HomePickerDetails;

#[derive(Default)]
struct Picker {
    interactive: bool,
    index: usize,
    shown: Vec<Choice>,
    notices: Vec<String>,
}

impl Interaction for Picker {
    fn is_interactive(&self) -> bool {
        self.interactive
    }

    fn select(&mut self, _title: &str, choices: &[Choice]) -> Result<usize> {
        assert!(self.interactive);
        self.shown = choices.to_vec();
        Ok(self.index)
    }

    fn notice(&mut self, message: &str) -> Result<()> {
        self.notices.push(message.to_owned());
        Ok(())
    }

    fn select_with_review(&mut self, _: &str, _: &[ReviewField], _: &[Choice]) -> Result<usize> {
        unreachable!("home discovery uses the ordinary picker")
    }

    fn confirm(&mut self, _: &str) -> Result<bool> {
        unreachable!()
    }
    fn text(&mut self, _: &str) -> Result<String> {
        unreachable!()
    }
}

fn remote(name: &str) -> Home {
    Home::Remote(Destination {
        name: name.to_owned(),
        address: SshHome {
            ssh: name.to_owned(),
            coco: None,
            move_ssh: None,
            move_routes: Vec::new(),
            move_source_ssh: None,
            repo_import_ssh: None,
        },
    })
}

fn entry<'a>(home: &'a Home, name: &str, recency_at_ms: Option<i64>) -> Located<'a> {
    Located {
        home,
        generation: "fixture-generation".to_owned(),
        candidate: HomeJumpCandidate {
            workspace_id: Uuid::new_v4(),
            name: name.to_owned(),
            repository_path: "/repos/web".into(),
            recency_at_ms,
            picker: None,
        },
    }
}

#[test]
fn a_unique_name_auto_selects_only_with_complete_discovery() {
    let lab = remote("lab");
    let offline = remote("offline");
    let mut inventory = Inventory {
        located: vec![entry(&lab, "fix/login", None)],
        unavailable: Vec::new(),
    };
    let mut picker = Picker::default();
    let selected = inventory
        .select(Some("fix/login"), WorkspaceSort::Recent, &mut picker)
        .unwrap();
    assert_eq!(selected.home.name(), "lab");
    assert!(picker.shown.is_empty());
    inventory.unavailable.push(&offline);
    assert!(
        inventory
            .select(Some("fix/login"), WorkspaceSort::Recent, &mut picker)
            .err()
            .unwrap()
            .to_string()
            .contains("--home NAME")
    );
    picker.interactive = true;
    inventory
        .select(Some("fix/login"), WorkspaceSort::Recent, &mut picker)
        .unwrap();
    assert_eq!(picker.shown.len(), 1);
    assert!(picker.notices[0].contains("offline"));
}

#[test]
fn duplicate_names_offer_exact_rows_with_visible_locations() {
    let alpha = remote("alpha");
    let beta = remote("beta");
    let mut inventory = Inventory {
        located: vec![
            entry(&beta, "fix/login", None),
            entry(&alpha, "fix/login", None),
        ],
        unavailable: vec![],
    };
    let mut picker = Picker::default();
    let error = inventory
        .select(Some("fix/login"), WorkspaceSort::Name, &mut picker)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("ambiguous")
            && error.contains("alpha · /repos/web")
            && error.contains("beta · /repos/web")
    );
    picker.interactive = true;
    picker.index = 1;
    assert_eq!(
        inventory
            .select(Some("fix/login"), WorkspaceSort::Name, &mut picker)
            .unwrap()
            .home
            .name(),
        "beta"
    );
    assert_eq!(
        picker.shown[1].detail.as_ref().unwrap().as_str(),
        "web · beta"
    );
}

#[test]
fn picker_uses_the_same_compact_branch_rules_with_or_without_saved_state() {
    let lab = remote("lab");
    let mut selected = entry(&lab, "fix/login", None);
    let locations = Locations::new([("lab", std::path::Path::new("/repos/web"))]);
    for (branch_name, worktree_mode, phase, expected) in [
        (
            Some("fix/login"),
            WorktreeMode::NewBranch,
            Some(WorkspacePhase::Idle),
            "web · lab · Idle",
        ),
        (
            Some("other"),
            WorktreeMode::ExistingBranch,
            None,
            "web · lab · other",
        ),
        (
            None,
            WorktreeMode::Detached,
            Some(WorkspacePhase::Prepared),
            "web · lab · Prepared · detached",
        ),
    ] {
        selected.candidate.picker = Some(HomePickerDetails {
            branch_name: branch_name.map(str::to_owned),
            worktree_mode,
            phase,
        });
        assert_eq!(
            selected.choice(0, &locations).detail.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn the_combined_picker_preserves_recency_order_and_name_override() {
    let alpha = remote("alpha");
    let beta = remote("beta");
    let mut inventory = Inventory {
        located: vec![
            entry(&alpha, "fix/a", Some(10)),
            entry(&beta, "fix/b", Some(20)),
        ],
        unavailable: vec![],
    };
    let mut picker = Picker {
        interactive: true,
        ..Picker::default()
    };
    assert_eq!(
        inventory
            .select(None, WorkspaceSort::Recent, &mut picker)
            .unwrap()
            .home
            .name(),
        "beta"
    );
    assert_eq!(
        inventory
            .select(None, WorkspaceSort::Name, &mut picker)
            .unwrap()
            .home
            .name(),
        "alpha"
    );
}

#[test]
fn a_partial_miss_is_not_reported_as_definitively_missing() {
    let offline = remote("offline");
    let mut inventory = Inventory::default();
    let mut picker = Picker::default();
    let error = inventory
        .select(Some("x"), WorkspaceSort::Recent, &mut picker)
        .err()
        .unwrap();
    assert!(error.to_string().contains("on configured homes"));
    inventory.unavailable.push(&offline);
    let error = inventory
        .select(Some("x"), WorkspaceSort::Recent, &mut picker)
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("reachable homes; could not check: offline")
    );
}

#[test]
fn uuid_queries_never_fall_back_to_a_human_name() {
    let id = Uuid::new_v4();
    assert!(
        matches!(query(Some(&id.to_string())).unwrap(), HomeJumpQuery::Id { workspace_id } if workspace_id == id)
    );
    assert!(
        matches!(query(Some("fix/login")).unwrap(), HomeJumpQuery::Name { name } if name == "fix/login")
    );
    assert!(query(Some("fix/login\n")).is_err());
}
