use clap::Parser as _;

use super::*;
use crate::cli::Cli;
use crate::cli::args::Command;

#[test]
fn move_accepts_exactly_one_destination_form() {
    let cli =
        Cli::try_parse_from(["coco", "/repo", "move", "fix/login", "--to", "homelab"]).unwrap();
    let Command::Move(args) = cli.command else {
        panic!("expected move");
    };
    assert_eq!(args.workspace.as_deref(), Some("fix/login"));
    assert_eq!(args.to.as_deref(), Some("homelab"));
    assert!(args.to_ssh.is_none());
    assert!(args.transfer_id.is_none());
    let cli = Cli::try_parse_from(["coco", "move", "fix/login", "--to-ssh", "move.host"]).unwrap();
    let Command::Move(args) = cli.command else {
        panic!("expected move");
    };
    assert!(args.to.is_none());
    assert_eq!(args.to_ssh.as_deref(), Some("move.host"));
    for invalid in [
        vec!["coco", "move", "fix/login"],
        vec![
            "coco",
            "move",
            "fix/login",
            "--to",
            "lab",
            "--to-ssh",
            "legacy",
        ],
        vec!["coco", "move", "fix/login", "--to-ssh", "user@host"],
    ] {
        assert!(Cli::try_parse_from(invalid).is_err());
    }
    for (flag, value) in [
        ("--to", "-F"),
        ("--to", "login@host"),
        ("--anchor", "main"),
        ("--transfer-id", "00000000-0000-0000-0000-000000000000"),
    ] {
        let args = if flag == "--to" {
            vec!["coco", "move", "fix/login", flag, value]
        } else {
            vec!["coco", "move", "fix/login", "--to", "homelab", flag, value]
        };
        assert!(Cli::try_parse_from(args).is_err());
    }
    assert!(
        Cli::try_parse_from(["coco", "move", "fix/login", "--to", "homelab", "--cancel"]).is_err()
    );
}

#[test]
fn move_allows_an_omitted_workspace_only_for_fresh_selection() {
    let cli = Cli::try_parse_from(["coco", "move", "--to", "homelab"]).unwrap();
    let Command::Move(args) = cli.command else {
        panic!("expected move");
    };
    assert!(args.workspace.is_none());
    let transfer = Uuid::new_v4().to_string();
    let retry = [
        "coco",
        "move",
        "--to",
        "homelab",
        "--transfer-id",
        &transfer,
    ];
    assert!(Cli::try_parse_from(retry).is_err());
    assert!(Cli::try_parse_from([&retry[..], &["--cancel"]].concat()).is_err());
}

#[test]
fn move_dry_run_only_accepts_fresh_moves() {
    let cli = Cli::try_parse_from(["coco", "move", "--to", "homelab", "--dry-run"]).unwrap();
    let Command::Move(args) = cli.command else {
        panic!("expected move");
    };
    assert!(args.dry_run && args.workspace.is_none());
    let id = Uuid::new_v4().to_string();
    let retry = [
        "coco",
        "move",
        "fix/login",
        "--to",
        "homelab",
        "--dry-run",
        "--transfer-id",
        &id,
    ];
    assert!(Cli::try_parse_from(retry).is_err());
    assert!(Cli::try_parse_from([&retry[..], &["--cancel"]].concat()).is_err());
}

#[test]
fn lost_reservation_can_reconstruct_a_separate_stable_target_id() {
    let transfer = Uuid::parse_str("c3d93029-35d1-4f63-8d82-135d47475a7b").unwrap();
    assert_ne!(target_workspace_id(transfer), transfer);
    assert_eq!(target_workspace_id(transfer), target_workspace_id(transfer));
    assert_ne!(
        target_workspace_id(transfer),
        target_workspace_id(Uuid::new_v4())
    );
}
