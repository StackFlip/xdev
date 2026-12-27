//! Legacy unicast mDNS queries with bounded DNS compression parsing.
//! Unit tests use synthetic responses, never the local network.

use crate::error::{DeviceError, ErrorCode, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;
use tokio::net::UdpSocket;

const TYPES: [&str; 4] = [
    "_apple-mobdev2._tcp.local",
    "_remotepairing._tcp.local",
    "_remotepairing-manual-pairing._tcp.local",
    "_remoted._tcp.local",
];

/// A resolved Bonjour service.
#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, serde::Serialize)]
pub struct Endpoint {
    /// DNS service type.
    pub service: String,
    /// Address with numeric IPv6 interface scope where needed.
    pub address: SocketAddr,
}

fn query(service: &str) -> Vec<u8> {
    let mut packet = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service.split('.') {
        packet.push(u8::try_from(label.len()).unwrap_or_default());
        packet.extend_from_slice(label.as_bytes());
    }
    packet.extend_from_slice(&[0, 0, 12, 0, 1]);
    packet
}

fn take<'a>(packet: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(len)?;
    let data = packet.get(*pos..end)?;
    *pos = end;
    Some(data)
}

fn word(packet: &[u8], pos: &mut usize) -> Option<u16> {
    Some(u16::from_be_bytes(take(packet, pos, 2)?.try_into().ok()?))
}

fn name(packet: &[u8], pos: &mut usize) -> Option<String> {
    let mut cursor = *pos;
    let mut end = None;
    let mut labels = Vec::new();
    let mut length = 0usize;
    for _ in 0..64 {
        let size = *packet.get(cursor)?;
        if size >= 192 {
            let offset = usize::from(word(packet, &mut cursor)? & 0x3fff);
            if offset >= cursor.saturating_sub(2) {
                return None;
            }
            end.get_or_insert(cursor);
            cursor = offset;
            continue;
        }
        cursor = cursor.checked_add(1)?;
        if size == 0 {
            *pos = end.unwrap_or(cursor);
            return Some(labels.join("."));
        }
        length = length.checked_add(usize::from(size).checked_add(1)?)?;
        if size > 63 || length > 255 {
            return None;
        }
        let label = std::str::from_utf8(take(packet, &mut cursor, usize::from(size))?).ok()?;
        labels.push(label.to_ascii_lowercase());
    }
    None
}

#[derive(Default)]
struct Answers {
    services: BTreeMap<String, (&'static str, String, u16)>,
    hosts: BTreeSet<(String, IpAddr, u32)>,
}

impl Answers {
    fn parse(&mut self, packet: &[u8], scope: u32) -> Option<()> {
        let mut pos = 2;
        if word(packet, &mut pos)? & 0x800f != 0x8000 {
            return None;
        }
        let questions = word(packet, &mut pos)?;
        let records = word(packet, &mut pos)?
            .checked_add(word(packet, &mut pos)?)?
            .checked_add(word(packet, &mut pos)?)?;
        if questions > 16 || records > 128 {
            return None;
        }
        for _ in 0..questions {
            name(packet, &mut pos)?;
            take(packet, &mut pos, 4)?;
        }
        for _ in 0..records {
            self.parse_record(packet, &mut pos, scope)?;
        }
        Some(())
    }
    fn parse_record(&mut self, packet: &[u8], pos: &mut usize, scope: u32) -> Option<()> {
        let owner = name(packet, pos)?;
        let kind = word(packet, pos)?;
        let class = word(packet, pos)?;
        let ttl = take(packet, pos, 4)?;
        let length = word(packet, pos)?;
        let mut start = *pos;
        let data = take(packet, pos, usize::from(length))?;
        if class & 0x7fff != 1 || ttl == [0; 4] {
            return Some(());
        }
        match kind {
            33 if self.services.len() < 256 => {
                let Some(service) = TYPES
                    .iter()
                    .find(|ty| owner.strip_suffix(**ty).is_some_and(|v| v.ends_with('.')))
                else {
                    return Some(());
                };
                take(packet, &mut start, 4)?;
                let port = word(packet, &mut start)?;
                let host = name(packet, &mut start)?;
                if start != *pos || port == 0 {
                    return None;
                }
                self.services.insert(owner, (*service, host, port));
            }
            1 | 28 if self.hosts.len() < 512 => {
                let address = if kind == 1 {
                    IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?))
                } else {
                    IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?))
                };
                self.hosts.insert((owner, address, scope));
            }
            _ => {}
        }
        Some(())
    }

    fn endpoints(&self) -> Vec<Endpoint> {
        let mut result = BTreeSet::new();
        for (service, target, port) in self.services.values() {
            self.resolve(service, target, *port, &mut result);
        }
        result.into_iter().collect()
    }
    fn resolve(&self, service: &str, target: &str, port: u16, result: &mut BTreeSet<Endpoint>) {
        for (host, ip, scope) in &self.hosts {
            if target != host || result.len() >= 512 {
                continue;
            }
            let address = match ip {
                IpAddr::V6(ip) if ip.is_unicast_link_local() && *scope == 0 => continue,
                IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                    SocketAddr::V6(SocketAddrV6::new(*ip, port, 0, *scope))
                }
                _ => SocketAddr::new(*ip, port),
            };
            result.insert(Endpoint {
                service: service.to_owned(),
                address,
            });
        }
    }
}

/// Queries four Apple service types. Specify an interface index to use IPv6.
///
/// # Errors
/// Returns an error if multicast is unavailable.
pub async fn browse(scope: Option<u32>, timeout: Duration) -> Result<Vec<Endpoint>> {
    let (bind, target) = match scope {
        None => ("0.0.0.0:0", SocketAddr::from(([224, 0, 0, 251], 5353))),
        Some(id) => (
            "[::]:0",
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb),
                5353,
                0,
                id,
            )),
        ),
    };
    let error = |_| {
        DeviceError::new(
            ErrorCode::LocalIo,
            "Could not use multicast DNS. Check the network interface.",
        )
    };
    let socket = UdpSocket::bind(bind).await.map_err(error)?;
    for service in TYPES {
        socket
            .send_to(&query(service), target)
            .await
            .map_err(error)?;
    }
    let mut packet = vec![0u8; 9000];
    let mut answers = Answers::default();
    let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(600));
    for _ in 0..512 {
        let Ok(result) = tokio::time::timeout_at(deadline, socket.recv_from(&mut packet)).await
        else {
            break;
        };
        let (size, source) = result.map_err(error)?;
        if source.port() != 5353 {
            continue;
        }
        let mut parsed = Answers::default();
        if parsed
            .parse(
                packet.get(..size).unwrap_or_default(),
                scope.unwrap_or_default(),
            )
            .is_some()
        {
            answers.services.extend(
                parsed
                    .services
                    .into_iter()
                    .take(256usize.saturating_sub(answers.services.len())),
            );
            answers.hosts.extend(
                parsed
                    .hosts
                    .into_iter()
                    .take(512usize.saturating_sub(answers.hosts.len())),
            );
        }
    }
    Ok(answers.endpoints())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_answer_and_compression() {
        let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        packet.extend_from_slice(b"\x01x\x08_remoted\x04_tcp\x05local\0");
        packet
            .extend_from_slice(&[0, 33, 0, 1, 0, 0, 0, 60, 0, 9, 0, 0, 0, 0, 1, 2, 1, b'h', 0]);
        packet.extend_from_slice(b"\x01h\0");
        packet.extend_from_slice(&[0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        packet.extend_from_slice(&"fe80::1".parse::<Ipv6Addr>().unwrap().octets());
        let mut answers = Answers::default();
        answers.parse(&packet, 7).unwrap();
        assert_eq!(
            answers.endpoints()[0].address.to_string(),
            "[fe80::1%7]:258"
        );
        for end in 0..packet.len() {
            assert!(Answers::default().parse(&packet[..end], 0).is_none());
        }
        assert_eq!(name(b"\x01x\0\xc0\0", &mut 3).unwrap(), "x");
        assert!(name(&[192, 0], &mut 0).is_none());
        assert!(name(&[255, 255], &mut 0).is_none());
        assert!(Answers::default().parse(&[255; 12], 0).is_none());
    }
}
