//! Validate incoming `RPPairing` framing before handing messages to idevice.
//! Its stock reader ignores the magic and unwraps a fallible plist conversion.

use idevice::remote_pairing::{RpPairingSocket, RpPairingSocketProvider};
use idevice::{IdeviceError, ReadWrite};
use std::pin::Pin;
use tokio::io::AsyncReadExt as _;

#[derive(Debug)]
pub(super) struct Checked<R: ReadWrite>(pub(super) RpPairingSocket<R>);

type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, IdeviceError>> + Send + 'a>>;

fn invalid() -> IdeviceError {
    IdeviceError::UnexpectedResponse("Invalid remote pairing frame.".into())
}

impl<R: ReadWrite> RpPairingSocketProvider for Checked<R> {
    fn send_plain(&mut self, value: impl serde::Serialize, seq: usize) -> Reply<'_, ()> {
        self.0.send_plain(value, seq)
    }
    fn send_encrypted(&mut self, ciphertext: Vec<u8>, seq: usize) -> Reply<'_, ()> {
        self.0.send_encrypted(ciphertext, seq)
    }
    fn recv_plain(&mut self) -> Reply<'_, plist::Value> {
        Box::pin(async move {
            let mut magic = [0u8; 9];
            self.0.inner.read_exact(&mut magic).await?;
            if &magic != b"RPPairing" {
                return Err(invalid());
            }
            let len = self.0.inner.read_u16().await?;
            if !(2..=16384).contains(&len) {
                return Err(invalid());
            }
            let mut bytes = vec![0u8; usize::from(len)];
            self.0.inner.read_exact(&mut bytes).await?;
            let frame: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if frame
                .pointer("/message/streamEncrypted/_0")
                .is_some_and(serde_json::Value::is_string)
                && frame.pointer("/message/plain").is_none()
            {
                return plist::to_value(&frame).map_err(|_| invalid());
            }
            let value = frame
                .pointer("/message/plain/_0")
                .filter(|v| v.is_object())
                .ok_or_else(invalid)?;
            plist::to_value(value).map_err(|_| invalid())
        })
    }
    fn serialize_bytes(bytes: &[u8]) -> plist::Value {
        RpPairingSocket::<R>::serialize_bytes(bytes)
    }
    fn deserialize_bytes(value: plist::Value) -> Option<Vec<u8>> {
        RpPairingSocket::<R>::deserialize_bytes(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;
    #[tokio::test]
    async fn rejects_wrong_magic_oversize_invalid_json_and_eof() {
        for data in [
            &b"XXXXXXXXX\0\x02{}"[..],
            b"RPPairing\xff\xff",
            b"RPPairing\0\x02[]",
            b"RPPairing\0\x02{x",
            b"RPPairing\0\x03{",
        ] {
            let (client, mut server) = tokio::io::duplex(1024);
            server.write_all(data).await.unwrap();
            drop(server);
            assert!(
                Checked(RpPairingSocket::new(client))
                    .recv_plain()
                    .await
                    .is_err()
            );
        }
    }
}
