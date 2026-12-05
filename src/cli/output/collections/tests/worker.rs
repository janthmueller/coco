use super::*;

fn item(name: &str, execution: Option<WorkspaceExecutionTarget>) -> WorkspaceListItem {
    let mut item = workspace_item("repo", "project", name, WorkspacePhase::Prepared);
    item.execution = execution;
    item
}

#[test]
fn worker_column_distinguishes_home_assignment_and_missing_evidence() {
    let home = item("fix/local", Some(WorkspaceExecutionTarget::Home));
    let unknown = item("fix/unknown", None);
    let worker = item(
        "fix/remote",
        Some(WorkspaceExecutionTarget::Worker {
            name: "laptop".into(),
        }),
    );
    let table = |items: &[WorkspaceListItem], view| {
        render_workspace_list(items, false, false, view, None, 120, Palette::plain())
    };
    assert!(!table(&[home.clone(), unknown.clone()], WorkspaceView::STATUS).contains("WORKER"));
    let items = [home, worker, unknown];
    assert!(!table(&items, WorkspaceView::List).contains("WORKER"));
    let output = table(&items, WorkspaceView::STATUS);
    let mut lines = output
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>());
    assert_eq!(
        lines.next().unwrap(),
        ["WORKSPACE", "WORKER", "STATE", "MODEL", "BRANCH"]
    );
    for (name, worker) in [
        ("fix/local", "—"),
        ("fix/remote", "laptop"),
        ("fix/unknown", "?"),
    ] {
        let line = lines.next().unwrap();
        assert_eq!(&line[..2], &[name, worker], "{output}");
    }
    let tree = render_workspace_tree(
        &items,
        true,
        true,
        WorkspaceView::STATUS,
        None,
        120,
        Palette::plain(),
    );
    assert!(tree.contains("WORKER") && tree.contains("laptop"));
}
