//! Small OpenSSH signature adapter for the private handoff pilot. Compute
//! all signature messages from typed state; never accept a shell command.

use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use uuid::Uuid;

use crate::domain::workspace_transfer::{
    CancellationProof, HandoffProof, PeerHello, SignedCancellation, SignedHandoff, SignedPeerHello,
};

const MAX_SIGNATURE: usize = 4096;
// Match the control-frame budget: a valid 4 KiB repository path can nearly
// double in JSON, and a handoff carries more fields than a peer hello.
const MAX_MESSAGE: usize = 16 * 1024;
const CANCELLATION_NAMESPACE: &str = "coco-workspace-cancelled-v1";
const PEER_NAMESPACE: &str = "coco-workspace-peer-v1";

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Ready,
    Released,
    Active,
}

impl Purpose {
    fn namespace(self) -> &'static str {
        match self {
            Self::Ready => "coco-workspace-ready-v1",
            Self::Released => "coco-workspace-release-v1",
            Self::Active => "coco-workspace-active-v1",
        }
    }

    fn signer(self, proof: &HandoffProof) -> Uuid {
        match self {
            Self::Ready | Self::Active => proof.identity.target.coordinator,
            Self::Released => proof.identity.source.coordinator,
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferKeys(PathBuf);

impl TransferKeys {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self(data_dir.join("workspace-transfer-keys"))
    }

    pub(crate) fn require_local_key(&self) -> anyhow::Result<()> {
        self.require_key_dir()?;
        let file = crate::transfer_files::open(&self.0.join("signing"))?;
        let metadata = file.metadata()?;
        #[cfg(unix)]
        ensure!(
            metadata.permissions().mode() & 0o777 == 0o600,
            "transfer signing key must be private"
        );
        ensure!(metadata.len() <= 16384, "transfer signing key is too large");
        Ok(())
    }

    pub(crate) async fn sign(
        &self,
        proof: HandoffProof,
        purpose: Purpose,
    ) -> anyhow::Result<SignedHandoff> {
        let signature = self
            .sign_encoded(encode(&proof)?, purpose.namespace())
            .await?;
        Ok(SignedHandoff { proof, signature })
    }

    pub(crate) async fn sign_cancellation(
        &self,
        proof: CancellationProof,
    ) -> anyhow::Result<SignedCancellation> {
        let signature = self
            .sign_encoded(encode(&proof)?, CANCELLATION_NAMESPACE)
            .await?;
        Ok(SignedCancellation { proof, signature })
    }

    async fn sign_encoded(&self, message: Vec<u8>, namespace: &str) -> anyhow::Result<String> {
        self.local_public_key().await?;
        let mut command = Command::new("ssh-keygen");
        command
            .args(["-Y", "sign", "-n", namespace, "-f"])
            .arg(self.0.join("signing"));
        let bytes = execute(command, message).await?;
        let signature = String::from_utf8(bytes)?;
        check_signature(&signature)?;
        Ok(signature)
    }

    pub(crate) async fn verify(
        &self,
        receipt: &SignedHandoff,
        purpose: Purpose,
    ) -> anyhow::Result<()> {
        self.verify_encoded(
            encode(&receipt.proof)?,
            &receipt.signature,
            purpose.signer(&receipt.proof),
            purpose.namespace(),
        )
        .await
    }

    pub(crate) async fn verify_cancellation(
        &self,
        receipt: &SignedCancellation,
    ) -> anyhow::Result<()> {
        self.verify_encoded(
            encode(&receipt.proof)?,
            &receipt.signature,
            receipt.proof.identity.source.coordinator,
            CANCELLATION_NAMESPACE,
        )
        .await
    }

    pub(crate) async fn sign_peer_hello(
        &self,
        proof: PeerHello,
    ) -> anyhow::Result<SignedPeerHello> {
        let signature = self.sign_encoded(encode(&proof)?, PEER_NAMESPACE).await?;
        Ok(SignedPeerHello { proof, signature })
    }

    pub(crate) async fn verify_peer_hello(&self, hello: &SignedPeerHello) -> anyhow::Result<()> {
        self.verify_encoded(
            encode(&hello.proof)?,
            &hello.signature,
            hello.proof.target,
            PEER_NAMESPACE,
        )
        .await
    }

    pub(crate) fn require_peer(&self, peer: Uuid) -> anyhow::Result<()> {
        self.peer(&peer.to_string()).map(|_| ())
    }

    pub(crate) async fn public_signing_key(&self) -> anyhow::Result<String> {
        Ok(format!("ssh-ed25519 {}", self.local_public_key().await?))
    }

    async fn verify_encoded(
        &self,
        message: Vec<u8>,
        signature_text: &str,
        signer: Uuid,
        namespace: &str,
    ) -> anyhow::Result<()> {
        self.require_key_dir()?;
        check_signature(signature_text)?;
        let signer = signer.to_string();
        let key = self.peer(&signer)?;
        ensure!(
            key != self.local_public_key().await?,
            "peer and local signing keys must differ"
        );
        let mut allowed = tempfile::NamedTempFile::new_in(&self.0)?;
        let mut signature = tempfile::NamedTempFile::new_in(&self.0)?;
        writeln!(allowed, "{signer} ssh-ed25519 {key}")?;
        signature.write_all(signature_text.as_bytes())?;
        let mut command = Command::new("ssh-keygen");
        command
            .args(["-Y", "verify", "-n", namespace, "-I", &signer, "-f"])
            .arg(allowed.path())
            .arg("-s")
            .arg(signature.path());
        execute(command, message).await?;
        Ok(())
    }

    fn peer(&self, signer: &str) -> anyhow::Result<String> {
        let path = self.0.join(format!("{signer}.pub"));
        let file = crate::transfer_files::open(&path).context("no pinned transfer peer key")?;
        let mut bytes = Vec::new();
        file.take(513).read_to_end(&mut bytes)?;
        public_key(&bytes)
    }

    async fn local_public_key(&self) -> anyhow::Result<String> {
        self.require_local_key()?;
        let mut command = Command::new("ssh-keygen");
        command.args(["-y", "-f"]).arg(self.0.join("signing"));
        public_key(&execute(command, Vec::new()).await?)
    }

    fn require_key_dir(&self) -> anyhow::Result<()> {
        let metadata = self.0.symlink_metadata()?;
        ensure!(
            metadata.is_dir(),
            "transfer key directory must not redirect"
        );
        #[cfg(unix)]
        ensure!(
            metadata.permissions().mode() & 0o777 == 0o700,
            "transfer key directory must be private"
        );
        Ok(())
    }
}

fn public_key(bytes: &[u8]) -> anyhow::Result<String> {
    let text = std::str::from_utf8(bytes)?.trim_end_matches('\n');
    let mut fields = text.split_ascii_whitespace();
    ensure!(
        bytes.len() <= 512 && !text.contains(['\n', '\r']) && fields.next() == Some("ssh-ed25519"),
        "expected a pinned Ed25519 transfer peer key"
    );
    let key = fields
        .next()
        .context("missing transfer peer key material")?;
    ensure!(
        key.len() <= 128
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
        "invalid transfer peer key"
    );
    Ok(key.to_owned())
}

fn encode(proof: &impl serde::Serialize) -> anyhow::Result<Vec<u8>> {
    let data = serde_json::to_vec(proof)?;
    ensure!(
        data.len() <= MAX_MESSAGE,
        "transfer signature payload is too large"
    );
    Ok(data)
}

fn check_signature(signature: &str) -> anyhow::Result<()> {
    ensure!(
        signature.len() <= MAX_SIGNATURE
            && signature.starts_with("-----BEGIN SSH SIGNATURE-----\n")
            && signature.ends_with("-----END SSH SIGNATURE-----\n"),
        "invalid transfer signature"
    );
    Ok(())
}

async fn execute(mut command: Command, message: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    command
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_ASKPASS")
        .env_remove("DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut child = command
            .spawn()
            .context("could not start OpenSSH transfer verifier")?;
        let mut stdin = child.stdin.take().context("missing signature input")?;
        stdin.write_all(&message).await?;
        drop(stdin);
        let mut out = Vec::new();
        child
            .stdout
            .take()
            .context("missing signature output")?
            .take((MAX_SIGNATURE + 1) as u64)
            .read_to_end(&mut out)
            .await?;
        ensure!(
            out.len() <= MAX_SIGNATURE,
            "the signature output exceeded its limit"
        );
        ensure!(
            child.wait().await?.success(),
            "transfer signature operation rejected"
        );
        Ok(out)
    })
    .await
    .context("transfer signature operation timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::workspace_transfer::{Participant, TransferIdentity, TransferRepository};

    #[test]
    fn maximum_escaped_route_path_fits_the_signed_handoff() {
        let part = || Participant {
            coordinator: Uuid::new_v4(),
            workspace: Uuid::new_v4().to_string(),
        };
        let repository = TransferRepository {
            id: "r".repeat(128),
            path: format!("/{}", "\"".repeat(255)).repeat(16).into(),
        };
        assert!(repository.is_valid());
        let proof = HandoffProof {
            identity: TransferIdentity {
                id: Uuid::new_v4(),
                source: part(),
                target: part(),
                target_repository: Some(repository),
                codex_version: crate::domain::workspace_transfer::MoveCodexVersion::V175,
            },
            digest: [0; 32],
            verification_id: Uuid::new_v4(),
            mapping_id: Uuid::new_v4(),
        };
        let encoded = encode(&proof).unwrap();
        assert!(encoded.len() > 4096 && encoded.len() + MAX_SIGNATURE + 256 < 16 * 1024);
    }
}
