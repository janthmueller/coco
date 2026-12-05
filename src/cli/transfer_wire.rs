use std::fs::File;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::net::UnixStream;

use anyhow::{Result, bail, ensure};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
    AsyncWriteExt as _, BufReader,
};
use tokio::net::unix::pipe;

const MAX_FRAME: usize = 16 * 1024;

pub(super) async fn read<T: DeserializeOwned>(
    input: &mut (impl AsyncBufRead + Unpin),
) -> Result<T> {
    let mut record = Vec::new();
    input
        .take((MAX_FRAME + 1) as u64)
        .read_until(b'\n', &mut record)
        .await?;
    ensure!(
        record.len() <= MAX_FRAME && record.last() == Some(&b'\n'),
        "invalid transfer frame length or boundary"
    );
    Ok(serde_json::from_slice(&record)?)
}

pub(super) async fn write(
    output: &mut (impl AsyncWrite + Unpin),
    frame: &impl Serialize,
) -> Result<()> {
    let mut record = serde_json::to_vec(frame)?;
    ensure!(record.len() < MAX_FRAME, "transfer frame is too large");
    record.push(b'\n');
    output.write_all(&record).await?;
    output.flush().await?;
    Ok(())
}

pub(super) async fn eof(input: &mut (impl AsyncBufRead + Unpin)) -> Result<()> {
    ensure!(
        input.fill_buf().await?.is_empty(),
        "unexpected trailing transfer data"
    );
    Ok(())
}

// Tokio's ordinary stdin uses an uncancellable blocking read. The forced
// command must exit at its deadline even if its peer never closes the input.
type Input = BufReader<Box<dyn AsyncRead + Send + Unpin>>;
type Output = Box<dyn AsyncWrite + Send + Unpin>;

pub(super) fn stdio() -> Result<(Input, Output)> {
    let input = stdin()?;
    let output = File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    let kind = output.metadata()?.file_type();
    let output: Output = if kind.is_fifo() {
        Box::new(pipe::Sender::from_file(output)?)
    } else if kind.is_socket() {
        Box::new(async_socket(output)?)
    } else {
        bail!("the transfer receiver requires a pipe or socket on stdout");
    };
    Ok((input, output))
}

pub(super) fn stdin() -> Result<Input> {
    let input = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let kind = input.metadata()?.file_type();
    let stream: Box<dyn AsyncRead + Send + Unpin> = if kind.is_fifo() {
        Box::new(pipe::Receiver::from_file(input)?)
    } else if kind.is_socket() {
        Box::new(async_socket(input)?)
    } else {
        bail!("the transfer receiver requires a pipe or socket on stdin");
    };
    Ok(BufReader::new(stream))
}

fn async_socket(file: File) -> Result<tokio::net::UnixStream> {
    let socket = UnixStream::from(OwnedFd::from(file));
    socket.set_nonblocking(true)?;
    Ok(tokio::net::UnixStream::from_std(socket)?)
}

#[cfg(test)]
pub(super) const MAX_FRAME_TEST_BYTES: usize = MAX_FRAME;
