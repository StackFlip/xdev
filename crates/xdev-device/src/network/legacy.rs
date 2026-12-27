//! Before iOS 14, lockdown authenticates Instruments with a TLS handshake.
//! The service then speaks DTX directly on the same connection.
use super::{DeviceError, ReadWrite, Result, Session, within};
use idevice::Idevice;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::oneshot,
};

const NAME: &str = "com.apple.instruments.remoteserver";
type Stream = Box<dyn ReadWrite>;
#[derive(Debug)]
struct Borrowed {
    stream: Option<Stream>,
    sender: Option<oneshot::Sender<Stream>>,
}
impl Borrowed {
    fn inner(&mut self) -> io::Result<Pin<&mut Stream>> {
        self.stream
            .as_mut()
            .map(Pin::new)
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }
}
impl AsyncRead for Borrowed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.inner()?.poll_read(cx, buf)
    }
}
impl AsyncWrite for Borrowed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner()?.poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner()?.poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner()?.poll_shutdown(cx)
    }
}
impl Drop for Borrowed {
    fn drop(&mut self) {
        if let (Some(sender), Some(stream)) = (self.sender.take(), self.stream.take()) {
            drop(sender.send(stream));
        }
    }
}
fn borrow(stream: Stream) -> (Idevice, oneshot::Receiver<Stream>) {
    let (tx, rx) = oneshot::channel();
    let socket = Borrowed {
        stream: Some(stream),
        sender: Some(tx),
    };
    (Idevice::new(Box::new(socket), "xdev-device"), rx)
}
pub(super) async fn open(session: &mut Session) -> Result<Idevice> {
    let Some(provider) = session.provider().cloned() else {
        return session.raw_service(NAME).await;
    };
    let mut lockdown = session.lockdown().await?;
    within(session.timeout(), async {
        let (port, tls) = lockdown.start_service(NAME).await?;
        let stream = provider.connect(port).await?;
        if !tls {
            return Ok::<_, DeviceError>(stream);
        }
        let pairing = provider.get_pairing_file().await?;
        let (mut client, rx) = borrow(
            stream
                .get_socket()
                .ok_or_else(|| DeviceError::protocol("missing legacy socket"))?,
        );
        client.start_session(&pairing, false).await?;
        drop(client);
        let stream = rx
            .await
            .map_err(|_| DeviceError::protocol("legacy Instruments transport closed"))?;
        Ok(Idevice::new(stream, "xdev-device"))
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;
    #[tokio::test]
    async fn returns_the_same_stream_after_authentication() {
        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let (mut client, rx) = borrow(Box::new(stream));
        client.send_raw(b"auth").await.unwrap();
        drop(client);
        let mut stream = rx.await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stream, b"DTX")
            .await
            .unwrap();
        let mut data = [0; 7];
        peer.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"authDTX");
    }
}
