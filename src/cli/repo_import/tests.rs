use super::*;
use crate::cli::args::{Cli, Command, RepoCommand};
use clap::Parser as _;

#[test]
fn import_flags_use_the_same_carry_modes_as_create() {
    for (flags, expected) in [
        (&[][..], Some(Carry::Committed)),
        (&["--carry-changes"][..], Some(Carry::Tracked)),
        (
            &["--carry-changes", "--carry-untracked"][..],
            Some(Carry::Dirty),
        ),
        (&["-d"][..], Some(Carry::Dirty)),
        (&["--carry-untracked"][..], None),
    ] {
        let cli = Cli::try_parse_from(
            ["coco", "--home", "lab", "repo", "import", "my-repo"]
                .into_iter()
                .chain(flags.iter().copied()),
        )
        .unwrap();
        let Command::Repo {
            command: RepoCommand::Import(args),
        } = cli.command
        else {
            panic!("not a repo import")
        };
        assert_eq!(args.source.as_deref(), Some(Path::new("my-repo")));
        assert_eq!(args.carry().ok(), expected);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn body_must_match_its_declared_size_seal_and_end() {
    use super::receiver::read_body;
    let good = b"synthetic pack";
    let request = Request {
        instance: Uuid::new_v4(),
        name: "fixture".into(),
        bytes: good.len(),
        sha256: Sha256::digest(good).into(),
    };
    assert_eq!(
        read_body(&mut good.as_slice(), &request).await.unwrap(),
        good
    );
    for (mut body, marker) in [
        (&b"short"[..], "truncated"),
        (&b"synthetic pack!"[..], "trailing"),
        (&b"synthetic crap"[..], "checksum"),
    ] {
        let error = read_body(&mut body, &request).await.unwrap_err();
        assert!(error.to_string().contains(marker), "{error}");
    }
}
