//! Drive tunnel sockets and TCP timers independently of the caller's event loop.
//! The adapter owns the lifetime signal, including while services outlive Session.
use super::{DeviceError, ErrorCode, Result};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::oneshot,
};

fn stopped() -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "Could not run the developer tunnel transport.",
    )
}

pub(crate) async fn drive<T, F>(
    open: impl FnOnce(oneshot::Sender<()>) -> F + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>>,
{
    let (mut ready, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("xdev-device-tcp".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                let (lease, closed) = oneshot::channel();
                let opened = tokio::select! {
                    ()=ready.closed()=>return,
                    value=Box::pin(open(lease))=>value,
                };
                if ready.send(opened).is_ok() {
                    drop(closed.await);
                }
            });
        })
        .map_err(|_| stopped())?;
    result.await.map_err(|_| stopped())?
}

#[derive(Debug)]
pub(crate) struct Transport<R> {
    pub(crate) stream: R,
    pub(crate) _lease: oneshot::Sender<()>,
}
impl<R: AsyncRead + Unpin> AsyncRead for Transport<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}
impl<R: AsyncWrite + Unpin> AsyncWrite for Transport<R> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_open_stops_the_driver() {
        let (started, opening) = oneshot::channel();
        let (guard, finished) = oneshot::channel::<()>();
        let task = tokio::spawn(drive(move |lease| async move {
            started.send(()).unwrap();
            std::future::pending::<()>().await;
            Ok((lease, guard))
        }));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            opening.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(finished.await.is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_the_transport_stops_background_tasks() {
        let (guard, finished) = oneshot::channel::<()>();
        let transport = drive(move |lease| async move {
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(guard);
            });
            Ok(Transport {
                stream: tokio::io::empty(),
                _lease: lease,
            })
        })
        .await
        .unwrap();
        drop(transport);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), finished)
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn driver_progresses_while_caller_is_blocked() {
        let (signal, wait) = std::sync::mpsc::sync_channel(1);
        let (start, run) = oneshot::channel();
        let lease = drive(move |lease| async move {
            tokio::spawn(async move {
                run.await.unwrap();
                tokio::task::yield_now().await;
                signal.send(()).unwrap();
            });
            Ok(lease)
        })
        .await
        .unwrap();
        start.send(()).unwrap();
        wait.recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        drop(lease);
    }
}
