//! RFC 5246 sections 6.2 and 6.3. A direction has its own key and counter.
use super::{Result, invalid, mac, random};
use aes::Aes256;
use cbc::cipher::{
    BlockDecryptMut as _, BlockEncryptMut as _, KeyIvInit as _, block_padding::NoPadding,
};
use sha2::{Digest as _, Sha384};
use subtle::{Choice, ConditionallySelectable as _, ConstantTimeEq as _, ConstantTimeGreater as _};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::Zeroizing;

pub(super) const LIMIT: usize = 16384;
const MAC_LENGTH: usize = 48;
/// Block size of SHA-384. A message is followed by at least 17 bytes of padding and length.
const HASH_BLOCK: usize = 128;

/// Blocks that the inner hash of the MAC takes for a record after its 13-byte prefix.
const fn hashed_blocks(length: usize) -> usize {
    length.saturating_add(13 + 17).div_ceil(HASH_BLOCK)
}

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
        // The MAC is computed for bad padding too, and the number of hashed blocks depends only
        // on the record length. Timing therefore does not tell bad padding from a bad MAC.
        let last = *body.last().ok_or_else(invalid)?;
        let longest = body.len().checked_sub(MAC_LENGTH + 1).ok_or_else(invalid)?;
        let fits = Choice::from(u8::from(usize::from(last) <= longest));
        let pad = u8::conditional_select(&0, &last, fits);
        let mut valid = fits;
        for (index, byte) in (0..=u8::MAX).zip(body.iter().rev()) {
            valid &= index.ct_gt(&pad) | byte.ct_eq(&last);
        }
        let length = longest.saturating_sub(usize::from(pad));
        let (data, tail) = body.split_at_checked(length).ok_or_else(invalid)?;
        let tag = tail.get(..MAC_LENGTH).ok_or_else(invalid)?;
        valid &= self.tag(kind, data)?.as_slice().ct_eq(tag);
        let mut filler = Sha384::new();
        for _ in hashed_blocks(length)..hashed_blocks(longest) {
            filler.update([0; HASH_BLOCK]);
        }
        std::hint::black_box(filler);
        if !bool::from(valid) || length > LIMIT {
            return Err(invalid());
        }
        Ok(length)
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
        let n = self.unseal(kind, &mut buf)?;
        buf.copy_within(16..16 + n, 0);
        buf.truncate(n);
        Ok((kind, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tries every padding length, which is slow but obviously complete.
    fn reference(direction: &Direction, body: &[u8]) -> Option<usize> {
        (0..=u8::MAX).find_map(|pad| {
            let length = body.len().checked_sub(MAC_LENGTH + 1 + usize::from(pad))?;
            let (data, tail) = body.split_at(length);
            let (tag, padding) = tail.split_at(MAC_LENGTH);
            let good = padding.iter().all(|byte| *byte == pad);
            (good && direction.tag(23, data).unwrap() == tag).then_some(length)
        })
    }

    #[test]
    fn every_padding_length_and_change_agrees_with_an_exhaustive_check() {
        let direction = Direction::new([1; 48], [2; 32]);
        for length in [0, 1, 97, 98, 99, 200] {
            for pad in 0..=u8::MAX {
                let data = vec![pad; length];
                let mut body = data.clone();
                body.extend(direction.tag(23, &data).unwrap());
                body.resize(body.len() + 1 + usize::from(pad), pad);
                assert_eq!(direction.authenticate(23, &body).unwrap(), length);
                let at = usize::from(pad) * 7 % body.len();
                body[at] ^= 1;
                let expected = reference(&direction, &body);
                assert_eq!(direction.authenticate(23, &body).ok(), expected);
                *body.last_mut().unwrap() ^= 0x80;
                let expected = reference(&direction, &body);
                assert_eq!(direction.authenticate(23, &body).ok(), expected);
            }
        }
        assert!(direction.authenticate(23, &[0; 48]).is_err());
    }

    #[test]
    fn rejects_mac_padding_replay_and_exhaustion() {
        let new = || Direction::new([1; 48], [2; 32]);
        let mut buf = new().seal(23, b"hello world").unwrap();
        for at in [0, 16, buf.len() - 17] {
            let mut bad = buf.clone();
            bad[at] ^= 1;
            assert_eq!(
                new().unseal(23, &mut bad).unwrap_err().to_string(),
                invalid().to_string()
            );
        }
        for at in 0..buf.len() {
            for change in [1, 0x80, 0xff] {
                let mut bad = buf.clone();
                bad[at] ^= change;
                assert!(new().unseal(23, &mut bad).is_err());
            }
            assert!(new().unseal(23, &mut buf.clone()[..at]).is_err());
        }
        let mut rx = new();
        assert_eq!(rx.unseal(23, &mut buf.clone()).unwrap(), 11);
        assert!(rx.unseal(23, &mut buf).is_err());
        rx.seq = u64::MAX;
        assert!(rx.seal(23, b"").is_err());
    }
}
