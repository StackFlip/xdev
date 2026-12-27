//! Acquire the AFC sync lock before allowing a backup to change files.
use crate::error::{DeviceError, ErrorCode, Result};
use crate::management::wire::{Wire, invalid};
use crate::session::{Session, within};
use idevice::notification_proxy::NotificationProxyClient;

pub(super) struct Sync {
    afc: Wire,
    proxy: NotificationProxyClient,
    fd: u64,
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
    async fn afc(&mut self, seq: u64, op: u64, payload: &[u8]) -> Result<u64> {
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
            (1, 0) if op != 13 => Ok(0),
            _ => Err(DeviceError::new(
                ErrorCode::Rejected,
                "Could not obtain the device sync lock. Finish other sync operations and retry.",
            )),
        }
    }
    async fn lock(&mut self, seq: u64, mode: u64) -> Result<()> {
        self.afc(
            seq,
            27,
            &[self.fd.to_le_bytes(), mode.to_le_bytes()].concat(),
        )
        .await?;
        Ok(())
    }
    pub(super) async fn acquire(session: &mut Session) -> Result<Self> {
        let proxy = session.service().await?;
        let afc = Wire {
            device: session.raw_service("com.apple.afc").await?,
            timeout: session.timeout(),
        };
        let mut sync = Self { afc, proxy, fd: 0 };
        sync.notify("syncWillStart").await?;
        let mut path = 2u64.to_le_bytes().to_vec();
        path.extend(b"/com.apple.itunes.lock_sync\0");
        sync.fd = sync.afc(0, 13, &path).await?;
        sync.notify("syncLockRequest").await?;
        sync.lock(1, 6).await?;
        sync.notify("syncDidStart").await?;
        Ok(sync)
    }
    pub(super) async fn finish(mut self) -> Result<()> {
        let unlock = self.lock(2, 12).await;
        let close = self.afc(3, 20, &self.fd.to_le_bytes()).await;
        self.notify("syncDidFinish").await?;
        unlock?;
        close?;
        Ok(())
    }
}
