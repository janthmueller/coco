//! The client and the forced receiver must agree on the exact Git origin.

use std::str::FromStr;

use anyhow::{Result, ensure};

use super::validate_name;

const MAX_URL: usize = 2048;
const ORIGIN_ERROR: &str =
    "use an explicit https://HOST or ssh://[USER@]HOST origin, optionally with a port";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloneOrigin(String);

impl FromStr for CloneOrigin {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let (scheme, authority) = input
            .split_once("://")
            .ok_or_else(|| anyhow::anyhow!(ORIGIN_ERROR))?;
        let ssh = scheme == "ssh";
        ensure!(ssh || scheme == "https", "{ORIGIN_ERROR}");
        let host = match authority.split_once('@') {
            Some((user, host)) => {
                ensure!(
                    ssh && valid_user(user),
                    "{ORIGIN_ERROR}; URL passwords are not supported"
                );
                host
            }
            None => authority,
        };
        let host = match host.split_once(':') {
            Some((host, port)) => {
                ensure!(
                    port.bytes().all(|byte| byte.is_ascii_digit())
                        && port.parse::<u16>().is_ok_and(|port| port > 0),
                    "{ORIGIN_ERROR}"
                );
                host
            }
            None => host,
        };
        ensure!(crate::ssh::valid_alias(host), "{ORIGIN_ERROR}");
        Ok(Self(input.to_owned()))
    }
}

#[derive(Debug)]
pub(crate) struct CloneSource {
    url: String,
    #[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
    origin: CloneOrigin,
    name: String,
}

impl CloneSource {
    pub(crate) fn parse(url: &str) -> Result<Self> {
        ensure!(url.len() <= MAX_URL, "Git URL is too long");
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| anyhow::anyhow!(ORIGIN_ERROR))?;
        let (authority, path) = rest
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("the Git URL needs a repository path"))?;
        let origin = format!("{scheme}://{authority}").parse()?;
        ensure!(
            path.split('/').all(valid_path_part),
            "use a Git URL with a plain repository path, without a query or fragment"
        );
        let leaf = path.rsplit('/').next().unwrap_or_default();
        let name = leaf.strip_suffix(".git").unwrap_or(leaf);
        validate_name(name)?;
        Ok(Self {
            url: url.to_owned(),
            origin,
            name: name.to_owned(),
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn is_allowed_by(&self, origins: &[CloneOrigin]) -> bool {
        origins.contains(&self.origin)
    }
}

fn valid_user(user: &str) -> bool {
    user.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        && user.len() <= 64
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn valid_path_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorizes_only_the_exact_scheme_host_user_and_port() {
        let allowed = ["ssh://git@forgejo:2222".parse().unwrap()];
        let source = CloneSource::parse("ssh://git@forgejo:2222/owner/project.git").unwrap();
        assert_eq!(source.name(), "project");
        assert!(source.is_allowed_by(&allowed));
        for url in [
            "ssh://git@forgejo/owner/project.git",
            "ssh://other@forgejo:2222/owner/project.git",
            "ssh://git@forgejo.example:2222/owner/project.git",
            "https://forgejo:2222/owner/project.git",
        ] {
            assert!(!CloneSource::parse(url).unwrap().is_allowed_by(&allowed));
        }
    }

    #[test]
    fn rejects_urls_that_use_other_transports_or_url_credentials() {
        for url in [
            "/tmp/project.git",
            "file:///tmp/project.git",
            "http://host/owner/project.git",
            "git@host:owner/project.git",
            "https://fixture@host/owner/project.git",
            "ssh://git:fixture@host/owner/project.git",
            "ssh://-host/owner/project.git",
            "ssh://git@host:0/owner/project.git",
            "https://host/../project.git",
            "https://host/owner/proj%65ct.git",
            "https://host/owner/project.git?x=y",
            "https://host/owner/project.git#main",
            "https://host/owner/.git",
            "https://host/owner//project.git",
            "https://host/owner/",
        ] {
            assert!(CloneSource::parse(url).is_err(), "{url}");
        }
    }
}
