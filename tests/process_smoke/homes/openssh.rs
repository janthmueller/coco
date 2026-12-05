//! Optional real encrypted PTY transport. Inetd-mode sshd runs over a private
//! proxy pipe under the test account. No server port, login configuration,
//! ambient key, or agent is used.

use super::*;

pub(super) async fn setup(root: &Path) -> Result<String> {
    let command = ssh_exec(root, "lab-home", &root.join("receive")).await?;
    Ok(format!(
        "shift_to_command \"$@\"\n[ \"$destination\" = lab-home ] || exit 255\n{command}"
    ))
}

pub(in crate::homes) async fn ssh_exec(
    root: &Path,
    alias: &str,
    receiver: &Path,
) -> Result<String> {
    let user = std::process::Command::new("id").arg("-un").output()?;
    ensure!(user.status.success(), "could not resolve the test SSH user");
    let user = std::str::from_utf8(&user.stdout)?.trim();
    ensure!(
        !user.is_empty()
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    );
    let host = generate_key(root, "host-key").await?;
    let client = generate_key(root, "client-key").await?;
    let authorized = root.join("authorized_keys");
    fs::copy(client.with_extension("pub"), &authorized)?;
    let known = root.join("known_hosts");
    let host_key = fs::read_to_string(host.with_extension("pub"))?;
    fs::write(&known, format!("{alias} {host_key}"))?;

    let server = root.join("sshd.conf");
    fs::write(
        &server,
        format!(
            "HostKey {}\nAuthorizedKeysFile {}\nForceCommand {}\nAllowUsers {user}\n\
         StrictModes no\nAuthenticationMethods publickey\nPasswordAuthentication no\n\
         PermitTTY yes\nPermitUserRC no\nDisableForwarding yes\n",
            quoted_config_path(&host)?,
            quoted_config_path(&authorized)?,
            shell_path(receiver)?,
        ),
    )?;
    let config = root.join("client.conf");
    fs::write(
        &config,
        format!(
            "Host {alias}\n HostName {alias}.invalid\n User {user}\n HostKeyAlias {alias}\n\
         IdentitiesOnly yes\n IdentityAgent none\n IdentityFile {}\n UserKnownHostsFile {}\n\
         GlobalKnownHostsFile /dev/null\n ProxyCommand {} -i -e -f {} 2>>{}\n",
            quoted_config_path(&client)?,
            quoted_config_path(&known)?,
            shell_path(&find_executable("sshd")?)?,
            shell_path(&server)?,
            shell_path(&root.join("sshd.log"))?,
        ),
    )?;
    Ok(format!(
        "exec {} -F {} \"$@\"",
        shell_path(&find_executable("ssh")?)?,
        shell_path(&config)?
    ))
}

async fn generate_key(root: &Path, name: &str) -> Result<PathBuf> {
    let path = root.join(name);
    let output = timeout(
        PROCESS_TIMEOUT,
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&path)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "could not generate test key: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(path)
}

fn find_executable(name: &str) -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("missing {name} for the optional OpenSSH proof"))?
        .canonicalize()
        .map_err(Into::into)
}

fn shell_path(path: &Path) -> Result<String> {
    Ok(shlex::try_quote(path.to_str().context("test path is not UTF-8")?)?.into_owned())
}

fn quoted_config_path(path: &Path) -> Result<String> {
    Ok(serde_json::to_string(path)?)
}
