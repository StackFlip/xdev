//! Password-protected iTunes backup keybags. Decrypt only with the supplied password.
use crate::error::{DeviceError, Result};
use aes::{
    Aes256,
    cipher::{BlockDecrypt, KeyInit},
};
use plist::Dictionary;
use ring::pbkdf2;
use std::num::NonZeroU32;
use zeroize::Zeroizing;

pub(super) type Key = Zeroizing<[u8; 32]>;
pub(super) fn bad() -> DeviceError {
    DeviceError::invalid(
        "Cannot decrypt this backup. Check the password and use a complete local backup.",
    )
}
fn number(bytes: &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| bad())?))
}
fn iterations(bytes: &[u8]) -> Result<NonZeroU32> {
    NonZeroU32::new(number(bytes)?)
        .filter(|n| n.get() <= 20_000_000)
        .ok_or_else(bad)
}
#[derive(Default)]
struct Parameters<'a> {
    salt: Option<&'a [u8]>,
    rounds: Option<NonZeroU32>,
    extra_salt: Option<&'a [u8]>,
    extra_rounds: Option<NonZeroU32>,
}
impl Parameters<'_> {
    fn derive(&self, password: &[u8]) -> Result<Key> {
        let mut intermediate = Key::default();
        let secret = match (self.extra_salt, self.extra_rounds) {
            (Some(s), Some(n)) => {
                pbkdf2::derive(
                    pbkdf2::PBKDF2_HMAC_SHA256,
                    n,
                    s,
                    password,
                    intermediate.as_mut(),
                );
                intermediate.as_slice()
            }
            (None, None) => password,
            _ => return Err(bad()),
        };
        let mut result = Key::default();
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA1,
            self.rounds.ok_or_else(bad)?,
            self.salt.ok_or_else(bad)?,
            secret,
            result.as_mut(),
        );
        Ok(result)
    }
}
pub(super) struct Bag<'a> {
    wrapping: Key,
    classes: Vec<(u32, &'a [u8])>,
}
impl<'a> Bag<'a> {
    pub(super) fn open(mut input: &'a [u8], password: &[u8]) -> Result<Self> {
        let mut params = Parameters::default();
        let mut classes = Vec::new();
        let mut class = None;
        let mut wrap = None;
        for _ in 0..1024 {
            if input.is_empty() {
                return Ok(Self {
                    wrapping: params.derive(password)?,
                    classes,
                });
            }
            let (tag, rest) = input.split_at_checked(4).ok_or_else(bad)?;
            let (len, rest) = rest.split_at_checked(4).ok_or_else(bad)?;
            let (value, next) = rest
                .split_at_checked(usize::try_from(number(len)?).map_err(|_| bad())?)
                .ok_or_else(bad)?;
            input = next;
            match tag {
                b"SALT" if value.len() <= 64 => params.salt = Some(value),
                b"ITER" => params.rounds = Some(iterations(value)?),
                b"DPSL" if value.len() <= 64 => params.extra_salt = Some(value),
                b"DPIC" => params.extra_rounds = Some(iterations(value)?),
                b"UUID" => {
                    class = None;
                    wrap = None;
                }
                b"CLAS" => class = Some(number(value)?),
                b"WRAP" => wrap = Some(number(value)?),
                b"WPKY" if wrap == Some(2) => classes.push((class.take().ok_or_else(bad)?, value)),
                _ => {}
            }
        }
        Err(bad())
    }
    pub(super) fn key(&self, bytes: &[u8]) -> Result<Key> {
        let (prefix, wrapped) = bytes.split_at_checked(4).ok_or_else(bad)?;
        let class = u32::from_le_bytes(prefix.try_into().map_err(|_| bad())?);
        let (_, key) = self
            .classes
            .iter()
            .find(|(id, _)| *id == class)
            .ok_or_else(bad)?;
        let class_key = unwrap_key(&self.wrapping, key)?;
        unwrap_key(&class_key, wrapped)
    }
}
pub(super) fn data<'a>(dict: &'a Dictionary, name: &str) -> Result<&'a [u8]> {
    dict.get(name)
        .and_then(plist::Value::as_data)
        .ok_or_else(bad)
}
// RFC 3394 section 2.2.2, restricted to AES-256 and 32-byte content keys.
fn unwrap_key(key: &Key, bytes: &[u8]) -> Result<Key> {
    let (prefix, payload) = bytes.split_at_checked(8).ok_or_else(bad)?;
    let mut a = u64::from_be_bytes(prefix.try_into().map_err(|_| bad())?);
    let mut output = Key::new(payload.try_into().map_err(|_| bad())?);
    let cipher = Aes256::new_from_slice(key.as_slice()).map_err(|_| bad())?;
    let mut counter = 24_u64;
    for _ in 0..6 {
        for chunk in output.rchunks_exact_mut(8) {
            let mut block = aes::Block::default();
            let (left, right) = block.split_at_mut(8);
            left.copy_from_slice(&(a ^ counter).to_be_bytes());
            right.copy_from_slice(chunk);
            cipher.decrypt_block(&mut block);
            let (left, right) = block.split_at(8);
            a = u64::from_be_bytes(left.try_into().map_err(|_| bad())?);
            chunk.copy_from_slice(right);
            counter = counter.saturating_sub(1);
        }
    }
    if a != 0xa6a6_a6a6_a6a6_a6a6 {
        return Err(bad());
    }
    Ok(output)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_stage_derivation_matches_openssl() {
        // OpenSSL 3 PBKDF2 with the first 32-byte result passed as raw bytes to SHA-1.
        let params = Parameters {
            salt: Some(b"second"),
            rounds: NonZeroU32::new(3),
            extra_salt: Some(b"salt"),
            extra_rounds: NonZeroU32::new(2),
        };
        assert_eq!(
            params.derive(b"password").unwrap().as_slice(),
            b"\x4a\x50\x9d\x27\x58\x3a\xc0\x3b\xaf\x1c\xf0\x89\x6b\x5b\x75\xf5\
              \x93\xaa\xec\x14\x83\x47\x97\x0c\x95\xa9\x83\xb3\x46\xec\xf9\x25"
        );
    }

    #[test]
    fn rfc3394_section_4_6() {
        let key = Key::new(std::array::from_fn(|i| u8::try_from(i).unwrap()));
        let wrapped = [
            0x28, 0xc9, 0xf4, 0x04, 0xc4, 0xb8, 0x10, 0xf4, 0xcb, 0xcc, 0xb3, 0x5c, 0xfb, 0x87,
            0xf8, 0x26, 0x3f, 0x57, 0x86, 0xe2, 0xd8, 0x0e, 0xd3, 0x26, 0xcb, 0xc7, 0xf0, 0xe7,
            0x1a, 0x99, 0xf4, 0x3b, 0xfb, 0x98, 0x8b, 0x9b, 0x7a, 0x02, 0xdd, 0x21,
        ];
        let clear = unwrap_key(&key, &wrapped).unwrap();
        assert_eq!(
            clear[..16],
            [
                0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255
            ]
        );
        assert_eq!(clear[16..], key[..16]);
        assert!(unwrap_key(&Key::default(), &wrapped).is_err());
    }
    #[test]
    fn rfc6070_first_vector() {
        let params = Parameters {
            salt: Some(b"salt"),
            rounds: NonZeroU32::new(1),
            ..Default::default()
        };
        assert_eq!(
            params.derive(b"password").unwrap()[..20],
            [
                12, 96, 200, 15, 150, 31, 14, 113, 243, 169, 181, 36, 175, 96, 18, 6, 47, 224, 55,
                166
            ]
        );
        assert!(Bag::open(b"ITER\0\0\0\x04\xff\xff\xff\xff", b"password").is_err());
    }
}
