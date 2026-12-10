//! An SSH connection carries exactly one transfer command (and at most one
//! bounded snapshot). The operator binds the connection to an allowed source
//! and repository via a forced command. No generic RPC is accepted here.

use std::env;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::timeout;
use uuid::Uuid;

use super::{Handed, Handoff, local};
use crate::cli::transfer_wire as wire;
use crate::domain::workspace_transfer::{
    MoveCodexVersion, PeerHello, SignedCancellation, SignedHandoff, TransferRepository,
};
use crate::paths::CocoPaths;
use crate::protocol::{
    LocalTransferPeerAction as Action, LocalTransferPeerParams, TransferPeerCheck,
    TransferPeerPreparation, TransferPeerResult as Reply,
};
use crate::rpc::RpcClient;
use crate::transfer_archive::{Archive, MAX_ARCHIVE};

pub(super) mod source;
#[cfg(test)]
mod wire_tests;

const SSH_COMMAND: &str = "coco-move-v2";
const HELLO_DEADLINE: Duration = Duration::from_secs(15);
const DEADLINE: Duration = Duration::from_secs(180);

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Hello {
        nonce: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<TransferRepository>,
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            rename = "checkOnly"
        )]
        check_only: bool,
    },
    Open {
        hello: PeerHello,
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            rename = "checkOnly"
        )]
        check_only: bool,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Operation {
    Check {
        check: TransferPeerCheck,
    },
    Prepare {
        request: TransferPeerPreparation,
        size: u64,
    },
    Control {
        action: Control,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Control {
    Activate { grant: SignedHandoff },
    Cancel { receipt: SignedCancellation },
}

pub(super) struct Peer<'a> {
    client: &'a RpcClient,
    alias: String,
    source: Uuid,
    check_only: bool,
    pub(super) id: Uuid,
    pub(super) codex_version: MoveCodexVersion,
    pub(super) repository: Option<TransferRepository>,
}

impl<'a> Peer<'a> {
    pub(super) async fn connect(
        client: &'a RpcClient,
        alias: &str,
        source: Uuid,
        expected: Option<Uuid>,
        repository: Option<TransferRepository>,
        check_only: bool,
    ) -> Result<Self> {
        let nonce = Uuid::new_v4();
        let (id, codex_version) = timeout(HELLO_DEADLINE, async {
            let mut shell = Session::start(
                alias,
                &Request::Hello {
                    nonce,
                    check_only,
                    repository: repository.clone(),
                },
            )
            .await?;
            shell.input.take();
            let identity = authenticate(
                client,
                shell.read().await?,
                nonce,
                source,
                expected,
                repository.as_ref(),
                false,
            )
            .await?;
            shell.finish().await?;
            Ok::<_, anyhow::Error>(identity)
        })
        .await
        .context("the transfer SSH peer did not respond")??;
        Ok(Self {
            client,
            alias: alias.to_owned(),
            source,
            check_only,
            id,
            codex_version,
            repository,
        })
    }

    pub(super) async fn check(&self, check: TransferPeerCheck) -> Result<()> {
        ensure!(
            self.check_only,
            "move check requires a read-only peer session"
        );
        let reply = self
            .exchange(Operation::Check { check }, HELLO_DEADLINE)
            .await
            .context("move destination check failed")?;
        ensure!(
            matches!(reply, Reply::Checked),
            "destination did not confirm the move check"
        );
        Ok(())
    }

    pub(super) async fn prepare(
        &self,
        data: &Path,
        request: TransferPeerPreparation,
    ) -> Result<SignedHandoff> {
        let transfer = request.transfer_id;
        let digest = request.sha256.clone();
        let file = data
            .join("workspace-transfers")
            .join(format!("{}.source", transfer.simple()));
        let (source, target) = (self.source, self.id);
        let version = self.codex_version;
        let repository = self.repository.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let mut expected = [0; 32];
            hex::decode_to_slice(digest, &mut expected)?;
            let bytes = crate::transfer_archive::read_incoming(&file, expected)?;
            let id = Archive::parse(&bytes)?.header.identity;
            ensure!(
                id.id == transfer
                    && id.source.coordinator == source
                    && id.target.coordinator == target
                    && id.codex_version == version
                    && id.target_repository == repository,
                "sealed copy does not belong to this source and destination"
            );
            Ok::<_, anyhow::Error>(bytes)
        })
        .await??;
        let operation = Operation::Prepare {
            request,
            size: bytes.len() as u64,
        };
        timeout(DEADLINE, async {
            let mut shell = self.authenticated_session().await?;
            let mut input = shell.input.take().context("missing SSH snapshot channel")?;
            wire::write(&mut input, &operation).await?;
            input
                .write_all(&bytes)
                .await
                .context("SSH snapshot transfer stopped")?;
            drop(input);
            let reply = shell.read().await?;
            shell.finish().await?;
            match reply {
                Reply::Ready { receipt }
                    if receipt.proof.identity.id == transfer
                        && receipt.proof.identity.target.coordinator == target
                        && receipt.proof.identity.codex_version == version
                        && receipt.proof.identity.target_repository == self.repository =>
                {
                    Ok(receipt)
                }
                _ => bail!("destination did not confirm readiness for this move"),
            }
        })
        .await
        .context("timed out preparing the destination over SSH")?
    }

    pub(super) async fn activate(&self, grant: SignedHandoff) -> Result<SignedHandoff> {
        let proof = grant.proof.clone();
        ensure!(
            grant.proof.identity.target.coordinator == self.id
                && grant.proof.identity.codex_version == self.codex_version
                && grant.proof.identity.target_repository == self.repository,
            "release belongs to another destination"
        );
        let reply = self
            .exchange(
                Operation::Control {
                    action: Control::Activate { grant },
                },
                DEADLINE,
            )
            .await
            .context("the remote transfer outcome is unconfirmed")?;
        match reply {
            Reply::Active { receipt } if receipt.proof == proof => Ok(receipt),
            _ => bail!("destination activation was not confirmed"),
        }
    }

    async fn exchange(&self, operation: Operation, deadline: Duration) -> Result<Reply> {
        timeout(deadline, async {
            self.authenticated_session()
                .await?
                .exchange(operation)
                .await
        })
        .await
        .context("timed out waiting for the transfer SSH peer")?
    }

    async fn authenticated_session(&self) -> Result<Session> {
        // A previous connection verified availability, not this session's
        // endpoint. Send neither snapshot details nor signed receipts yet.
        Session::open(
            self.client,
            &self.alias,
            &PeerHello {
                nonce: Uuid::new_v4(),
                source: self.source,
                target: self.id,
                repository: self.repository.clone(),
                codex_version: self.codex_version,
                cancellation_only: false,
            },
            self.check_only,
        )
        .await
    }
}

pub(super) async fn cancel(
    client: &RpcClient,
    alias: &str,
    receipt: SignedCancellation,
) -> Result<()> {
    let identity = &receipt.proof.identity;
    let hello = PeerHello {
        nonce: Uuid::new_v4(),
        source: identity.source.coordinator,
        target: identity.target.coordinator,
        repository: identity.target_repository.clone(),
        codex_version: Default::default(),
        cancellation_only: true,
    };
    let reply = timeout(DEADLINE, async {
        Session::open(client, alias, &hello, false)
            .await?
            .exchange(Operation::Control {
                action: Control::Cancel { receipt },
            })
            .await
    })
    .await
    .context("timed out waiting for the target to acknowledge cancellation")??;
    ensure!(
        matches!(reply, Reply::Cancelled),
        "destination cancellation was not confirmed"
    );
    Ok(())
}

async fn authenticate(
    client: &RpcClient,
    reply: Reply,
    nonce: Uuid,
    source: Uuid,
    target: Option<Uuid>,
    repository: Option<&TransferRepository>,
    cancellation_only: bool,
) -> Result<(Uuid, MoveCodexVersion)> {
    let Reply::Hello { hello } = reply else {
        bail!("destination did not identify itself");
    };
    let actual = hello.proof.target;
    let version = hello.proof.codex_version;
    ensure!(
        hello.proof.nonce == nonce
            && hello.proof.source == source
            && target.is_none_or(|id| id == actual)
            && hello.proof.repository.as_ref() == repository
            && hello.proof.cancellation_only == cancellation_only,
        "transfer SSH peer identity does not match this connection"
    );
    ensure!(
        matches!(
            local(client, Handoff::VerifyPeer { hello }).await?,
            Handed::PeerVerified
        ),
        "destination signing key was not verified"
    );
    Ok((actual, version))
}

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Session {
    async fn open(
        client: &RpcClient,
        alias: &str,
        hello: &PeerHello,
        check_only: bool,
    ) -> Result<Self> {
        let mut shell = Self::start(
            alias,
            &Request::Open {
                hello: hello.clone(),
                check_only,
            },
        )
        .await?;
        let (_, version) = authenticate(
            client,
            shell.read().await?,
            hello.nonce,
            hello.source,
            Some(hello.target),
            hello.repository.as_ref(),
            hello.cancellation_only,
        )
        .await?;
        ensure!(
            hello.cancellation_only || version == hello.codex_version,
            "the destination's Codex version changed during Move"
        );
        Ok(shell)
    }

    async fn exchange(mut self, operation: Operation) -> Result<Reply> {
        let mut input = self.input.take().context("missing SSH control channel")?;
        wire::write(&mut input, &operation).await?;
        drop(input);
        let reply = self.read().await?;
        self.finish().await?;
        Ok(reply)
    }

    async fn start(alias: &str, request: &Request) -> Result<Self> {
        let mut child = crate::ssh::command(alias, SSH_COMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("could not open the transfer SSH connection")?;
        let mut input = child.stdin.take().context("missing transfer SSH input")?;
        let output = BufReader::new(child.stdout.take().context("missing transfer SSH output")?);
        wire::write(&mut input, request).await?;
        Ok(Self {
            child,
            input: Some(input),
            output,
        })
    }

    async fn read(&mut self) -> Result<Reply> {
        wire::read(&mut self.output)
            .await
            .context("could not confirm a reply from the transfer SSH peer")
    }

    async fn finish(mut self) -> Result<()> {
        wire::eof(&mut self.output).await?;
        ensure!(
            self.child.wait().await?.success(),
            "transfer SSH peer exited unsuccessfully"
        );
        Ok(())
    }
}

pub(super) async fn receive(
    paths: &CocoPaths,
    client: RpcClient,
    source: Uuid,
    repository: &Path,
) -> Result<()> {
    ensure!(
        env::var_os("SSH_ORIGINAL_COMMAND").as_deref() == Some(SSH_COMMAND.as_ref()),
        "move-peer receive only accepts the configured CoCo transfer command"
    );
    ensure!(
        repository.is_absolute(),
        "the forced command needs an absolute repository path"
    );
    let (mut reader, mut writer) = wire::stdio()?;
    let receiver = Receiver {
        data: &paths.data_dir,
        client,
        repository,
        source,
    };
    timeout(DEADLINE, receiver.handle(&mut reader, &mut writer))
        .await
        .context("SSH transfer receiver timed out")?
}

struct Receiver<'a> {
    data: &'a Path,
    client: RpcClient,
    repository: &'a Path,
    source: Uuid,
}

impl Receiver<'_> {
    async fn request(
        &self,
        action: Action,
        repository: Option<&TransferRepository>,
    ) -> Result<Reply> {
        local(
            &self.client,
            LocalTransferPeerParams {
                repository: self.repository.to_owned(),
                source_id: self.source,
                expected_repository: repository.cloned(),
                action,
            },
        )
        .await
    }

    async fn handle(
        &self,
        input: &mut (impl AsyncBufRead + Unpin),
        output: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let request = timeout(HELLO_DEADLINE, wire::read(input))
            .await
            .context("missing SSH transfer request")??;
        let reply = match request {
            Request::Hello {
                nonce,
                check_only,
                repository,
            } => {
                wire::eof(input).await?;
                self.request(
                    Action::Hello {
                        nonce,
                        expected_target: None,
                        check_only,
                        cancellation_only: false,
                    },
                    repository.as_ref(),
                )
                .await?
            }
            Request::Open { hello, check_only } => {
                ensure!(
                    hello.source == self.source && !hello.target.is_nil(),
                    "invalid SSH transfer identity"
                );
                let reply = self
                    .request(
                        Action::Hello {
                            nonce: hello.nonce,
                            expected_target: Some(hello.target),
                            check_only,
                            cancellation_only: hello.cancellation_only,
                        },
                        hello.repository.as_ref(),
                    )
                    .await?;
                ensure!(
                    matches!(&reply, Reply::Hello { hello: reply }
                        if reply.proof.cancellation_only == hello.cancellation_only
                            && (hello.cancellation_only || reply.proof.codex_version == hello.codex_version)),
                    "the destination's Move session mode or Codex version changed"
                );
                wire::write(output, &reply).await?;
                let operation = wire::read(input).await?;
                ensure!(
                    operation_allowed(check_only, hello.cancellation_only, &operation),
                    "SSH transfer operation does not match the selected mode"
                );
                self.operation(input, operation, hello.repository.as_ref())
                    .await?
            }
        };
        wire::write(output, &reply).await
    }

    async fn operation(
        &self,
        input: &mut (impl AsyncBufRead + Unpin),
        operation: Operation,
        repository: Option<&TransferRepository>,
    ) -> Result<Reply> {
        match operation {
            Operation::Check { check } => {
                wire::eof(input).await?;
                self.request(Action::Check { check }, repository).await
            }
            Operation::Prepare { request, size } => {
                ensure!(
                    !request.transfer_id.is_nil() && (1..=MAX_ARCHIVE).contains(&size),
                    "invalid SSH upload identity or size"
                );
                let directory = self.data.join("workspace-transfers");
                let _upload_lock = lock_upload(&directory)?;
                self.prepare(input, &directory, request, size, repository)
                    .await
            }
            Operation::Control { action } => {
                wire::eof(input).await?;
                let action = match action {
                    Control::Activate { grant } => Action::Activate { grant },
                    Control::Cancel { receipt } => Action::Cancel { receipt },
                };
                self.request(action, repository).await
            }
        }
    }

    async fn prepare(
        &self,
        input: &mut (impl AsyncBufRead + Unpin),
        directory: &Path,
        request: TransferPeerPreparation,
        size: u64,
        repository: Option<&TransferRepository>,
    ) -> Result<Reply> {
        let upload_id = Uuid::new_v4();
        let candidate = directory.join(format!(
            "{}.upload-{}",
            request.transfer_id.simple(),
            upload_id.simple()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)?;
        let _candidate = tempfile::TempPath::try_from_path(candidate)?;
        let mut file = tokio::fs::File::from_std(file);
        let bytes = tokio::io::copy(&mut input.take(size + 1), &mut file).await?;
        ensure!(
            bytes == size,
            "the SSH snapshot upload was truncated or exceeded its declared size"
        );
        file.flush().await?;
        file.sync_all().await?;
        self.request(Action::Prepare { request, upload_id }, repository)
            .await
    }
}

fn operation_allowed(check_only: bool, cancellation_only: bool, operation: &Operation) -> bool {
    if cancellation_only {
        return !check_only
            && matches!(
                operation,
                Operation::Control {
                    action: Control::Cancel { .. }
                }
            );
    }
    check_only == matches!(operation, Operation::Check { .. })
}

fn lock_upload(directory: &Path) -> Result<std::fs::File> {
    crate::transfer_files::prepare_directory(directory)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(".ssh-upload.lock"))?;
    lock.try_lock()
        .context("another workspace snapshot is already arriving at this coordinator")?;
    Ok(lock)
}
