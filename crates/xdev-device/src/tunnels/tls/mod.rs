//! TLS 1.2 with PSK-AES256-CBC-SHA384 only (RFCs 4279, 5246 and 5487).
//! One full handshake. No resumption, compression or renegotiation.
mod record;
mod stream;
use hmac::{Hmac, Mac as _};
use record::Direction;
use sha2::{Digest as _, Sha384};
use std::io::{Error, ErrorKind, Result};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::Zeroizing;

fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "TLS authentication failed.")
}
fn random<const N: usize>() -> Result<[u8; N]> {
    let mut data = [0; N];
    getrandom::fill(&mut data).map_err(|_| invalid())?;
    Ok(data)
}
fn mac(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 48]> {
    let mut h = Hmac::<Sha384>::new_from_slice(key).map_err(|_| invalid())?;
    for part in parts {
        h.update(part);
    }
    Ok(h.finalize().into_bytes().into())
}
fn prf<const N: usize>(key: &[u8], label: &[u8], seed: &[u8]) -> Result<Zeroizing<[u8; N]>> {
    let mut out = Zeroizing::new([0; N]);
    let mut a = Zeroizing::new(mac(key, &[label, seed])?);
    for chunk in out.chunks_mut(48) {
        let block = Zeroizing::new(mac(key, &[&*a, label, seed])?);
        chunk.copy_from_slice(block.get(..chunk.len()).ok_or_else(invalid)?);
        *a = mac(key, &[&*a])?;
    }
    Ok(out)
}
fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = src.split_at_checked(n).ok_or_else(invalid)?;
    *src = rest;
    Ok(part)
}
fn array<const N: usize>(src: &mut &[u8]) -> Result<[u8; N]> {
    take(src, N)?.try_into().map_err(|_| invalid())
}
fn vector<'a>(src: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = u16::from_be_bytes(array(src)?);
    take(src, usize::from(n))
}
fn hello(mut src: &[u8]) -> Result<([u8; 32], bool)> {
    if array(&mut src)? != [3, 3] {
        return Err(invalid());
    }
    let random = array(&mut src)?;
    let [len] = array(&mut src)?;
    if len > 32 {
        return Err(invalid());
    }
    take(&mut src, len.into())?;
    if array(&mut src)? != [0, 0xaf, 0] {
        return Err(invalid());
    }
    let mut extended = false;
    let mut reneg = false;
    if !src.is_empty() {
        let mut ext = vector(&mut src)?;
        if !src.is_empty() {
            return Err(invalid());
        }
        while !ext.is_empty() {
            match (array(&mut ext)?, vector(&mut ext)?) {
                ([0xff, 1], [0]) if !reneg => reneg = true,
                ([0, 23], []) if !extended => extended = true,
                _ => return Err(invalid()),
            }
        }
    }
    Ok((random, extended))
}

fn message(kind: u8, data: &[u8]) -> Result<Vec<u8>> {
    let [hi, lo] = u16::try_from(data.len())
        .map_err(|_| invalid())?
        .to_be_bytes();
    let mut bytes = vec![kind, 0, hi, lo];
    bytes.extend(data);
    Ok(bytes)
}
async fn next(
    stream: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    hash: &mut Sha384,
) -> Result<(u8, Vec<u8>)> {
    loop {
        if let [kind, hi, a, b, ..] = buf.as_slice() {
            let len = usize::from(u16::from_be_bytes([*a, *b]));
            if *hi != 0 || len > 4096 {
                return Err(invalid());
            }
            if let Some(frame) = buf.get(..4 + len) {
                hash.update(frame);
                let data = (*kind, frame.get(4..).ok_or_else(invalid)?.to_vec());
                drop(buf.drain(..4 + len));
                return Ok(data);
            }
        }
        let (kind, bytes) = record::read(stream, record::LIMIT).await?;
        if kind != 22 {
            return Err(invalid());
        }
        buf.extend(bytes);
    }
}
async fn negotiate(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    hash: &mut Sha384,
    client: &[u8; 32],
) -> Result<([u8; 32], bool)> {
    let mut offer = vec![3, 3];
    offer.extend(client);
    offer.extend([0, 0, 4, 0, 0xaf, 0, 0xff, 1, 0, 0, 4, 0, 23, 0, 0]);
    let msg = message(1, &offer)?;
    hash.update(&msg);
    record::write(stream, 22, &msg).await?;
    let mut buf = Vec::new();
    let (2, data) = next(stream, &mut buf, hash).await? else {
        return Err(invalid());
    };
    let server = hello(&data)?;
    let mut reply = next(stream, &mut buf, hash).await?;
    if reply.0 == 12 {
        let mut hint = reply.1.as_slice();
        if vector(&mut hint)?.len() > 128 || !hint.is_empty() {
            return Err(invalid());
        }
        reply = next(stream, &mut buf, hash).await?;
    }
    if reply.0 != 14 || !reply.1.is_empty() || !buf.is_empty() {
        return Err(invalid());
    }
    Ok(server)
}

fn keys(master: &[u8], client: [u8; 32], server: [u8; 32]) -> Result<(Direction, Direction)> {
    let block = prf::<160>(master, b"key expansion", &[server, client].concat())?;
    let mut src = block.as_slice();
    let send = array(&mut src)?;
    let recv = array(&mut src)?;
    Ok((
        Direction::new(send, array(&mut src)?),
        Direction::new(recv, array(&mut src)?),
    ))
}
async fn handshake(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    psk: &[u8; 32],
) -> Result<(Direction, Direction)> {
    let client = random()?;
    let mut hash = Sha384::new();
    let (server, extended) = negotiate(stream, &mut hash, &client).await?;
    let exchange = message(16, &[0, 0])?;
    hash.update(&exchange);
    record::write(stream, 22, &exchange).await?;
    let mut secret = Zeroizing::new(vec![0, 32]);
    secret.resize(34, 0);
    secret.extend([0, 32]);
    secret.extend(psk);
    let master = if extended {
        prf::<48>(&secret, b"extended master secret", &hash.clone().finalize())?
    } else {
        prf::<48>(&secret, b"master secret", &[client, server].concat())?
    };
    let (mut tx, mut rx) = keys(&*master, client, server)?;
    record::write(stream, 20, &[1]).await?;
    let verify = prf::<12>(&*master, b"client finished", &hash.clone().finalize())?;
    let finished = message(20, &*verify)?;
    hash.update(&finished);
    tx.send(stream, 22, &finished).await?;
    if record::read(stream, 1).await? != (20, vec![1]) {
        return Err(invalid());
    }
    let expected = prf::<12>(&*master, b"server finished", &hash.finalize())?;
    let mut bytes = Vec::new();
    while bytes.len() < 16 {
        let (kind, part) = rx.receive(stream).await?;
        if kind != 22 || part.is_empty() || part.len() > 16 {
            return Err(invalid());
        }
        bytes.extend(part);
    }
    if !bool::from(bytes.ct_eq(&message(20, &*expected)?)) {
        return Err(invalid());
    }
    Ok((tx, rx))
}

async fn read_data(
    mut rx: Direction,
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    loop {
        let (kind, data) = rx.receive(&mut input).await?;
        match (kind, data.as_slice()) {
            (21, [1, 0]) => return Ok(()),
            (23, bytes) => output.write_all(bytes).await?,
            _ => return Err(invalid()),
        }
    }
}

pub(crate) async fn connect<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    psk: &[u8; 32],
) -> Result<stream::Stream> {
    let (mut tx, rx) = handshake(&mut stream, psk).await?;
    let (client, local) = tokio::io::duplex(65536);
    let (input, mut output) = tokio::io::split(stream);
    let (mut from_client, mut to_client) = tokio::io::split(local);
    let status = stream::Status::default();
    let terminal = std::sync::Arc::clone(&status);
    tokio::spawn(async move {
        let reader = async move {
            let result = read_data(rx, input, &mut to_client).await;
            // Publish the result before dropping the write end of the pipe.
            terminal
                .set(result.as_ref().copied().map_err(Error::kind))
                .map_err(|_| invalid())?;
            result
        };
        tokio::pin!(reader);
        let mut buf = vec![0; record::LIMIT];
        loop {
            let n = tokio::select! {
                result = &mut reader => {
                    result?;
                    break;
                }
                n = from_client.read(&mut buf) => n?,
            };
            if n == 0 {
                break;
            }
            let write = tx.send(&mut output, 23, buf.get(..n).ok_or_else(invalid)?);
            tokio::pin!(write);
            // Keep receiving while the socket is full. A close alert cannot
            // interrupt a record already on the wire.
            tokio::select! {
                result = &mut reader => {
                    result?;
                    tokio::time::timeout(std::time::Duration::from_secs(2), write).await??;
                    break;
                }
                result = &mut write => result?,
            }
        }
        tx.send(&mut output, 21, &[1, 0]).await?;
        output.shutdown().await
    });
    Ok(stream::Stream {
        pipe: client,
        status,
    })
}
#[cfg(test)]
pub(crate) mod tests;
