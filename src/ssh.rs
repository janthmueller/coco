//! Shared OpenSSH invocation for opt-in CoCo peer connections. User SSH
//! configuration selects the endpoint; never reuse a general login session.

use tokio::process::Command;

pub(crate) fn valid_alias(alias: &str) -> bool {
    alias.len() <= 253
        && alias
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn command(alias: &str, remote_command: &str) -> Command {
    with_terminal(alias, remote_command, false)
}

pub(crate) fn with_terminal(alias: &str, remote_command: &str, terminal: bool) -> Command {
    let mut command = Command::new("ssh");
    command.arg(if terminal { "-tt" } else { "-T" });
    if terminal {
        command.args(["-e", "none"]);
    }
    command.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "UpdateHostKeys=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "Tunnel=no",
        "-o",
        "AddKeysToAgent=no",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ForwardX11=no",
        "-o",
        "PermitLocalCommand=no",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "CheckHostIP=no",
        "-o",
        "ForkAfterAuthentication=no",
        "-o",
        "ConnectTimeout=3",
        "--",
        alias,
        remote_command,
    ]);
    command
}
