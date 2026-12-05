//! Bounded typed requests and pull replies over non-interactive SSH.
//! EOF ends the session; callers decide which single operation is allowed.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Child;
use tokio::time::timeout;

use super::{Destination, encode_frame, remote_command};

pub(super) const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const POLL: u8 = b'?';

pub(super) struct Session(Child);

impl Session {
    pub(super) fn open(target: &Destination, mode: &str, request: &impl Serialize) -> Result<Self> {
        let child = remote_command(target, mode, &encode_frame(request)?, false)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self(child))
    }

    pub(super) async fn poll<T: DeserializeOwned>(&mut self) -> Result<T> {
        let stdin = self.0.stdin.as_mut().expect("piped home input");
        stdin.write_u8(POLL).await?;
        read_frame(self.0.stdout.as_mut().expect("piped home output")).await
    }

    pub(super) async fn exchange<T: DeserializeOwned>(
        &mut self,
        request: &impl Serialize,
    ) -> Result<T> {
        let stdin = self.0.stdin.as_mut().expect("piped home input");
        write_frame(stdin, request).await?;
        read_frame(self.0.stdout.as_mut().expect("piped home output")).await
    }
}

async fn read_frame<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let size = reader.read_u32().await? as usize;
    ensure!(
        (1..=MAX_FRAME_BYTES).contains(&size),
        "invalid workspace home frame size"
    );
    let mut payload = vec![0; size];
    reader.read_exact(&mut payload).await?;
    Ok(serde_json::from_slice(&payload)?)
}

async fn write_frame(output: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    ensure!(
        payload.len() <= MAX_FRAME_BYTES,
        "workspace home frame exceeds its bound"
    );
    output.write_u32(u32::try_from(payload.len())?).await?;
    output.write_all(&payload).await?;
    output.flush().await?;
    Ok(())
}

pub(super) struct Server {
    input: io::Stdin,
    output: io::Stdout,
}

impl Server {
    pub(super) fn new() -> Self {
        Self {
            input: io::stdin(),
            output: io::stdout(),
        }
    }

    pub(super) async fn request<T: DeserializeOwned>(&mut self) -> Result<T> {
        read_frame(&mut self.input).await
    }

    pub(super) async fn reply(&mut self, value: &impl Serialize) -> Result<()> {
        write_frame(&mut self.output, value).await
    }

    pub(super) async fn serve<T: Serialize>(
        &mut self,
        deadline: Duration,
        mut read: impl AsyncFnMut() -> Result<T>,
    ) -> Result<()> {
        loop {
            let mut marker = [0];
            if self.input.read(&mut marker).await? == 0 {
                return Ok(());
            }
            ensure!(marker[0] == POLL, "invalid workspace home poll");
            let snapshot = timeout(deadline, read()).await??;
            self.reply(&snapshot).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::status::CollectionSnapshot;

    #[tokio::test]
    async fn frame_read_checks_bounds_and_requires_a_complete_typed_reply() {
        for size in [0, MAX_FRAME_BYTES as u32 + 1] {
            let invalid_size = size.to_be_bytes();
            let error = read_frame::<CollectionSnapshot>(&mut invalid_size.as_slice())
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains("frame size"));
        }
        assert!(
            read_frame::<CollectionSnapshot>(&mut b"\0\0\0\x0a{}".as_slice())
                .await
                .is_err()
        );
        assert!(
            read_frame::<CollectionSnapshot>(&mut b"\0\0\0\x02{}".as_slice())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn consecutive_frames_are_decoded_independently() {
        let empty = CollectionSnapshot {
            workspaces: vec![],
            usage: None,
            quota: None,
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &empty).await.unwrap();
        let replies = frame.repeat(2);
        let mut reader = replies.as_slice();
        assert!(
            read_frame::<CollectionSnapshot>(&mut reader)
                .await
                .unwrap()
                .workspaces
                .is_empty()
        );
        assert!(
            read_frame::<CollectionSnapshot>(&mut reader)
                .await
                .unwrap()
                .workspaces
                .is_empty()
        );
        assert!(reader.is_empty());
    }
}
