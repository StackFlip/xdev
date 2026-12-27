//! Acquire the AFC sync lock before allowing a backup to change files.
use crate::error::{DeviceError, ErrorCode, Result};
use crate::management::wire::{Wire, invalid};
use crate::session::{Session, within};
use idevice::notification_proxy::NotificationProxyClient;

pub(super) struct Sync {
    afc: Wire,
    proxy: NotificationProxyClient,
    fd: u64,
    sequence: u64,
}
impl Sync {
    async fn notify(&mut self, name: &str) -> Result<()> {
        within(
            self.afc.timeout,
            self.proxy
                .post_notification(format!("com.apple.itunes-mobdev.{name}")),
        )
        .await
    }
    // These three operations always return a single 64-bit word.
    async fn afc(&mut self, op: u64, payload: &[u8]) -> Result<u64> {
        let seq = self.sequence;
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        let len = 40u64.saturating_add(payload.len() as u64);
        let mut packet = b"CFA6LPAA".to_vec();
        for n in [len, len, seq, op] {
            packet.extend(n.to_le_bytes());
        }
        packet.extend(payload);
        self.afc.write(&packet).await?;
        let data = self.afc.raw(48).await?;
        let word = |start: usize| -> Result<u64> {
            Ok(u64::from_le_bytes(
                data.get(start..start.saturating_add(8))
                    .ok_or_else(invalid)?
                    .try_into()
                    .map_err(|_| invalid())?,
            ))
        };
        if data.get(..8) != Some(b"CFA6LPAA")
            || word(8)? != 48
            || word(16)? != 48
            || word(24)? != seq
        {
            return Err(invalid());
        }
        match (word(32)?, word(40)?) {
            (14, fd) if op == 13 => Ok(fd),
            (1, 19) if op == 27 => Ok(19),
            (1, 0) if op != 13 => Ok(0),
            _ => Err(DeviceError::new(
                ErrorCode::Rejected,
                "Could not obtain the device sync lock. Finish other sync operations and retry.",
            )),
        }
    }
    async fn lock(&mut self, mode: u64) -> Result<()> {
        let payload = [self.fd.to_le_bytes(), mode.to_le_bytes()].concat();
        for _ in 0..50 {
            if self.afc(27, &payload).await? == 0 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(DeviceError::new(
            ErrorCode::Rejected,
            "The sync lock is busy. Finish other sync operations and retry.",
        ))
    }
    pub(super) async fn acquire(session: &mut Session) -> Result<Self> {
        let proxy = session.service().await?;
        let afc = Wire {
            device: session.raw_service("com.apple.afc").await?,
            timeout: session.timeout(),
        };
        Self {
            afc,
            proxy,
            fd: 0,
            sequence: 0,
        }
        .start()
        .await
    }
    async fn start(mut self) -> Result<Self> {
        self.notify("syncWillStart").await?;
        if let Err(e) = self.begin().await {
            let _finish = self.notify("syncDidFinish").await;
            return Err(e);
        }
        Ok(self)
    }
    async fn begin(&mut self) -> Result<()> {
        let mut path = 2u64.to_le_bytes().to_vec();
        path.extend(b"/com.apple.itunes.lock_sync\0");
        self.fd = self.afc(13, &path).await?;
        self.notify("syncLockRequest").await?;
        self.lock(6).await?;
        self.notify("syncDidStart").await
    }
    pub(super) async fn finish(mut self) -> Result<()> {
        let unlock = self.lock(12).await;
        let close = self.afc(20, &self.fd.to_le_bytes()).await;
        self.notify("syncDidFinish").await?;
        unlock?;
        close?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use idevice::Idevice;
    use std::time::Duration;
    use tokio::net::UnixStream;
    fn pair() -> (Wire, Wire) {
        let (a, b) = UnixStream::pair().unwrap();
        let wire = |s| Wire {
            device: Idevice::new(Box::new(s), "test"),
            timeout: Duration::from_secs(2),
        };
        (wire(a), wire(b))
    }
    async fn notification(w: &mut Wire, name: &str) {
        let packet = w.read().await.unwrap().into_dictionary().unwrap();
        assert_eq!(packet["Command"].as_string(), Some("PostNotification"));
        assert_eq!(
            packet["Name"].as_string().unwrap(),
            format!("com.apple.itunes-mobdev.{name}")
        );
    }
    async fn respond(w: &mut Wire, seq: u64, op: u64, payload: &[u8], reply: u64) {
        let len = 40 + payload.len() as u64;
        let mut expected = b"CFA6LPAA".to_vec();
        for n in [len, len, seq, op] {
            expected.extend(n.to_le_bytes());
        }
        expected.extend(payload);
        assert_eq!(w.raw(expected.len()).await.unwrap(), expected);
        let mut data = b"CFA6LPAA".to_vec();
        for n in [48, 48, seq, if op == 13 { 14 } else { 1 }, reply] {
            data.extend(n.to_le_bytes());
        }
        w.write(&data).await.unwrap();
    }
    #[tokio::test]
    async fn busy_lock_retries_then_closes_before_finish() {
        let (afc, mut peer) = pair();
        let (proxy, mut events) = pair();
        let sync = Sync {
            afc,
            proxy: NotificationProxyClient::new(proxy.device),
            fd: 0,
            sequence: 0,
        };
        let (result, ()) = tokio::join!(async { sync.start().await?.finish().await }, async {
            notification(&mut events, "syncWillStart").await;
            let mut path = 2u64.to_le_bytes().to_vec();
            path.extend(b"/com.apple.itunes.lock_sync\0");
            respond(&mut peer, 0, 13, &path, 7).await;
            notification(&mut events, "syncLockRequest").await;
            let lock = [7u64.to_le_bytes(), 6u64.to_le_bytes()].concat();
            respond(&mut peer, 1, 27, &lock, 19).await;
            respond(&mut peer, 2, 27, &lock, 0).await;
            notification(&mut events, "syncDidStart").await;
            respond(
                &mut peer,
                3,
                27,
                &[7u64.to_le_bytes(), 12u64.to_le_bytes()].concat(),
                0,
            )
            .await;
            respond(&mut peer, 4, 20, &7u64.to_le_bytes(), 0).await;
            notification(&mut events, "syncDidFinish").await;
        });
        result.unwrap();
    }
}
