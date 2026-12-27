//! RFC 5246 sections 6.2 and 6.3. A direction has its own key and counter.
use super::{Result, invalid, mac, random};
use aes::Aes256;
use cbc::cipher::{
    BlockDecryptMut as _, BlockEncryptMut as _, KeyIvInit as _, block_padding::NoPadding,
};
use subtle::{Choice, ConstantTimeEq as _};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::Zeroizing;

pub(super) const LIMIT: usize = 16384;
pub(super) struct Direction {
    auth: Zeroizing<[u8; 48]>,
    key: Zeroizing<[u8; 32]>,
    seq: u64,
}

pub(super) async fn read(
    stream: &mut (impl AsyncRead + Unpin),
    max: usize,
) -> Result<(u8, Vec<u8>)> {
    let kind = stream.read_u8().await?;
    let version = stream.read_u16().await?;
    let len = usize::from(stream.read_u16().await?);
    if version != 0x303 || len == 0 || len > max {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data).await?;
    Ok((kind, data))
}

fn header(kind: u8, len: usize) -> Result<[u8; 5]> {
    let [a, b] = u16::try_from(len).map_err(|_| invalid())?.to_be_bytes();
    Ok([kind, 3, 3, a, b])
}

pub(super) async fn write(
    stream: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    data: &[u8],
) -> Result<()> {
    stream.write_all(&header(kind, data.len())?).await?;
    stream.write_all(data).await?;
    stream.flush().await
}

impl Direction {
    pub(super) fn new(auth: [u8; 48], key: [u8; 32]) -> Self {
        Self {
            auth: Zeroizing::new(auth),
            key: Zeroizing::new(key),
            seq: 0,
        }
    }
    fn tag(&self, kind: u8, data: &[u8]) -> Result<[u8; 48]> {
        mac(
            &*self.auth,
            &[&self.seq.to_be_bytes(), &header(kind, data.len())?, data],
        )
    }
    fn advance(&mut self) -> Result<()> {
        self.seq = self.seq.checked_add(1).ok_or_else(invalid)?;
        Ok(())
    }
    fn seal(&mut self, kind: u8, data: &[u8]) -> Result<Vec<u8>> {
        if data.len() > LIMIT {
            return Err(invalid());
        }
        let iv = random::<16>()?;
        let mut buf = iv.to_vec();
        buf.extend(data);
        buf.extend(self.tag(kind, data)?);
        let pad = 15_usize.saturating_sub(buf.len() % 16);
        buf.resize(
            buf.len().saturating_add(pad).saturating_add(1),
            u8::try_from(pad).map_err(|_| invalid())?,
        );
        let body = buf.get_mut(16..).ok_or_else(invalid)?;
        cbc::Encryptor::<Aes256>::new((&*self.key).into(), (&iv).into())
            .encrypt_padded_mut::<NoPadding>(body, body.len())
            .map_err(|_| invalid())?;
        self.advance()?;
        Ok(buf)
    }
    fn unseal(&mut self, kind: u8, buf: &mut [u8]) -> Result<usize> {
        let (iv, body) = buf.split_at_mut_checked(16).ok_or_else(invalid)?;
        cbc::Decryptor::<Aes256>::new_from_slices(&*self.key, iv)
            .map_err(|_| invalid())?
            .decrypt_padded_mut::<NoPadding>(body)
            .map_err(|_| invalid())?;
        let length = self.authenticate(kind, body)?;
        self.advance()?;
        Ok(length)
    }
    fn authenticate(&self, kind: u8, body: &[u8]) -> Result<usize> {
        // Evaluate every possible padding length. Neither HMAC work nor memory
        // access depends on the decrypted padding byte.
        let mut valid = Choice::from(0);
        let last = *body.last().ok_or_else(invalid)?;
        let mut padding = Choice::from(1);
        for (pad, byte) in (0..=u8::MAX).zip(body.iter().rev()) {
            padding &= last.ct_eq(byte);
            let Some(n) = body.len().checked_sub(49 + usize::from(pad)) else {
                break;
            };
            let (data, tail) = body.split_at_checked(n).ok_or_else(invalid)?;
            let tag = tail.get(..48).ok_or_else(invalid)?;
            valid |= padding & last.ct_eq(&pad) & self.tag(kind, data)?.as_slice().ct_eq(tag);
        }
        if !bool::from(valid) {
            return Err(invalid());
        }
        body.len()
            .checked_sub(49 + usize::from(last))
            .filter(|n| *n <= LIMIT)
            .ok_or_else(invalid)
    }
    pub(super) async fn send(
        &mut self,
        stream: &mut (impl AsyncWrite + Unpin),
        kind: u8,
        data: &[u8],
    ) -> Result<()> {
        write(stream, kind, &self.seal(kind, data)?).await
    }
    pub(super) async fn receive(
        &mut self,
        stream: &mut (impl AsyncRead + Unpin),
    ) -> Result<(u8, Vec<u8>)> {
        let (kind, mut buf) = read(stream, LIMIT + 320).await?;
        // One bounded job per direction. CBC authentication must not monopolize
        // the single-threaded runtime that also drives TCP acknowledgements.
        let mut receiver = Self {
            auth: self.auth.clone(),
            key: self.key.clone(),
            seq: self.seq,
        };
        let (mut buf, n) = tokio::task::spawn_blocking(move || {
            let n = receiver.unseal(kind, &mut buf)?;
            Ok::<_, std::io::Error>((buf, n))
        })
        .await
        .map_err(|_| invalid())??;
        self.advance()?;
        buf.copy_within(16..16 + n, 0);
        buf.truncate(n);
        Ok((kind, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_mac_padding_replay_and_exhaustion() {
        let new = || Direction::new([1; 48], [2; 32]);
        let buf = new().seal(23, b"hello world").unwrap();
        for at in [0, 16, buf.len() - 17] {
            let mut bad = buf.clone();
            bad[at] ^= 1;
            assert_eq!(
                new().unseal(23, &mut bad).unwrap_err().to_string(),
                invalid().to_string()
            );
        }
        let mut rx = new();
        assert_eq!(rx.unseal(23, &mut buf.clone()).unwrap(), 11);
        assert!(rx.unseal(23, &mut buf.clone()).is_err());
        rx.seq = u64::MAX;
        assert!(rx.seal(23, b"").is_err());
    }
}
