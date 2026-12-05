use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufRead, AsyncReadExt as _, AsyncWrite};
use tokio::time::timeout;
use uuid::Uuid;

use crate::domain::Repository;
use crate::paths::CocoPaths;
use crate::protocol::{
    RepositoryProvisionParams as Provision, RepositoryProvisionResult as Provisioned,
};
use crate::repo_import::{CloneOrigin, CloneSource, Destination, MAX_BYTES, Staged};
use crate::rpc::RpcClient;

use super::clone::{CloneRequest, SSH_CLONE_COMMAND};
use super::{OPEN_TIMEOUT, Reply, Request, SSH_COMMAND, wire};

const BODY_TIMEOUT: Duration = Duration::from_secs(180);
const LOCAL_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CLONE_FILE_BYTES: u64 = 256 * 1024 * 1024;

pub(super) async fn run(root: &Path, allowed_clones: &[CloneOrigin]) -> Result<()> {
    match std::env::var("SSH_ORIGINAL_COMMAND").as_deref() {
        Ok(SSH_COMMAND) => import(root).await,
        Ok(SSH_CLONE_COMMAND) => {
            ensure!(
                !allowed_clones.is_empty(),
                "repository clone is not enabled on this home"
            );
            clone(root, allowed_clones).await
        }
        _ => bail!("repository provisioning requires a dedicated SSH forced command"),
    }
}

async fn import(root: &Path) -> Result<()> {
    let (mut input, mut output) = wire::stdio()?;
    let request: Request = timeout(OPEN_TIMEOUT, wire::read(&mut input)).await??;
    ensure!(
        !request.instance.is_nil() && (1..=MAX_BYTES).contains(&request.bytes),
        "invalid repository import size or Home identity"
    );
    let target = Registration::open(root, request.name.clone(), request.instance).await?;
    target.ready(&mut output).await?;
    let bytes = timeout(BODY_TIMEOUT, read_body(&mut input, &request))
        .await
        .context("timed out waiting for repository data")??;
    let (target, staged) = tokio::task::spawn_blocking(move || {
        let staged = target.destination.stage(&bytes)?;
        Ok::<_, anyhow::Error>((target, staged))
    })
    .await??;
    let repository = target.publish(staged).await?;
    registered(&mut output, repository).await
}

async fn clone(root: &Path, allowed_clones: &[CloneOrigin]) -> Result<()> {
    let (mut input, mut output) = wire::stdio()?;
    let request: CloneRequest = timeout(OPEN_TIMEOUT, async {
        let request = wire::read(&mut input).await?;
        wire::eof(&mut input).await?;
        Ok::<_, anyhow::Error>(request)
    })
    .await??;
    let source = CloneSource::parse(&request.url)?;
    ensure!(
        source.is_allowed_by(allowed_clones),
        "this Git origin is not approved for cloning on the home"
    );
    let target = Registration::open(root, source.name().to_owned(), request.instance).await?;
    limit_clone_files()?;
    target.ready(&mut output).await?;
    let staged = target.destination.stage_clone(&source).await?;
    let repository = target.publish(staged).await?;
    registered(&mut output, repository).await
}

fn limit_clone_files() -> Result<()> {
    // This is the one-shot forced command, not cocod. Git and its helpers
    // inherit the per-file ceiling; never loosen a limit set by the operator.
    let current = getrlimit(Resource::Fsize);
    let cap = |value: Option<u64>| {
        Some(
            value
                .unwrap_or(MAX_CLONE_FILE_BYTES)
                .min(MAX_CLONE_FILE_BYTES),
        )
    };
    setrlimit(
        Resource::Fsize,
        Rlimit {
            current: cap(current.current),
            maximum: cap(current.maximum),
        },
    )?;
    Ok(())
}

struct Registration {
    destination: Destination,
    instance: Uuid,
    path: PathBuf,
    client: RpcClient,
}

impl Registration {
    async fn open(root: &Path, name: String, instance: Uuid) -> Result<Self> {
        ensure!(!instance.is_nil(), "invalid Home identity");
        let destination = Destination::open(root, name)?;
        let path = destination.path().to_owned();
        let client = RpcClient::new(CocoPaths::from_env()?.socket_path);
        let target = Self {
            destination,
            instance,
            path,
            client,
        };
        target.check().await?;
        Ok(target)
    }

    async fn check(&self) -> Result<()> {
        let reply = timeout(
            LOCAL_TIMEOUT,
            self.client.request(Provision::Check {
                instance: self.instance,
                path: self.path.clone(),
            }),
        )
        .await
        .context("cocod did not check the repository destination")??;
        ensure!(
            matches!(reply, Provisioned::Available),
            "invalid repository preflight reply"
        );
        Ok(())
    }

    async fn ready(&self, output: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        timeout(
            OPEN_TIMEOUT,
            wire::write(
                output,
                &Reply::Ready {
                    path: self.path.clone(),
                },
            ),
        )
        .await??;
        Ok(())
    }

    async fn publish(self, staged: Staged) -> Result<Repository> {
        self.check().await?;
        self.destination.publish(staged)?;
        async {
            self.destination.sync()?;
            let reply = timeout(LOCAL_TIMEOUT, self.client.request(Provision::Register {
                instance: self.instance, path: self.path.clone(),
            })).await??;
            let Provisioned::Registered { repository } = reply else {
                bail!("invalid registration reply");
            };
            Ok(repository)
        }.await.with_context(|| format!(
            "verified checkout retained at {}; registration was not confirmed. Check repo list and resolve any destination conflict before registering it",
            self.path.display()
        ))
    }
}

async fn registered(output: &mut (impl AsyncWrite + Unpin), repository: Repository) -> Result<()> {
    timeout(
        OPEN_TIMEOUT,
        wire::write(output, &Reply::Registered { repository }),
    )
    .await??;
    Ok(())
}

pub(super) async fn read_body(
    input: &mut (impl AsyncBufRead + Unpin),
    request: &Request,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut *input)
        .take(request.bytes as u64)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() == request.bytes, "truncated repository import");
    wire::eof(input).await?;
    ensure!(
        Sha256::digest(&bytes)[..] == request.sha256,
        "repository import checksum mismatch"
    );
    Ok(bytes)
}
