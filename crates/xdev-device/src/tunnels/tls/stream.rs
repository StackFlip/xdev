//! Preserve the TLS reader's terminal status after draining buffered plaintext.
use std::{
    fmt, io,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

pub(super) type Status = Arc<OnceLock<Result<(), io::ErrorKind>>>;

pub(crate) struct Stream {
    pub(super) pipe: DuplexStream,
    pub(super) status: Status,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream").finish_non_exhaustive()
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let space = buf.remaining();
        ready!(Pin::new(&mut self.pipe).poll_read(cx, buf))?;
        if space == 0 || space != buf.remaining() {
            return Poll::Ready(Ok(()));
        }
        // The worker may have stopped before receiving any alert.
        let result = self
            .status
            .get()
            .copied()
            .unwrap_or(Err(io::ErrorKind::UnexpectedEof));
        Poll::Ready(result.map_err(io::Error::from))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}
