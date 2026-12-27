//! Pairing peers and stored records that are wrong on purpose.
use super::{
    DeviceError, ErrorCode, Result,
    framing::Checked,
    identity,
    identity::Peer,
    records,
    wire::{Fields, Wire},
};
use crate::session::Link;
use idevice::remote_pairing::{RpPairingFile, RpPairingSocket, RpPairingSocketProvider as _};

/// Repeatable byte changes: xorshift64 with a fixed seed.
struct Changes(u64);

impl Changes {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(below).unwrap()).unwrap()
    }

    /// Overwrites, removes, inserts or cuts bytes in one to four places.
    fn apply(&mut self, input: &[u8]) -> Vec<u8> {
        let mut bytes = input.to_vec();
        for _ in 0..=self.next(4) {
            let at = self.next(bytes.len().max(1));
            let value = u8::try_from(self.next(256)).unwrap();
            match self.next(4) {
                0 if at < bytes.len() => bytes[at] = value,
                1 if at < bytes.len() => drop(bytes.remove(at)),
                2 => bytes.insert(at, value),
                _ => bytes.truncate(at),
            }
        }
        bytes
    }
}

#[test]
fn changed_identities_and_records_never_panic_or_pass_as_the_peer() {
    let mut changes = Changes(0x9E37_79B9_7F4A_7C15);
    let mut file = RpPairingFile::generate("phone");
    let key = file.e_public_key;
    let name = file.identifier.clone();
    let identity = identity::local(b"session", true, &file, [4; 16]).unwrap();
    let peer = Peer {
        id: b"peer".to_vec(),
        key,
    };
    let record = records::encode(&file, &peer).unwrap();
    assert!(identity::remote(b"session", true, &mut file, &identity).is_ok());
    assert!(records::decode(&record).is_ok());
    for _ in 0..300 {
        let changed = changes.apply(&identity);
        drop(Fields::parse(&changed));
        // The unsigned description may change, the signed name and key may not.
        if let Ok((_, peer)) = identity::remote(b"session", true, &mut file, &changed) {
            assert_eq!(peer.id, name.as_bytes());
            assert_eq!(peer.key, key);
        }
        drop(records::decode(&changes.apply(&record)));
    }
}

#[tokio::test]
async fn changed_frames_end_with_an_error_or_a_message() {
    let mut changes = Changes(0x2545_F491_4F6C_DD1D);
    let body = br#"{"message":{"plain":{"_0":{"event":{"_0":{"a":[1,"b"]}}}}},"sequenceNumber":1}"#;
    let mut frame = b"RPPairing".to_vec();
    frame.extend(u16::try_from(body.len()).unwrap().to_be_bytes());
    frame.extend(body);
    for _ in 0..300 {
        let changed = changes.apply(&frame);
        let mut socket = Checked(RpPairingSocket::new(std::io::Cursor::new(changed)));
        drop(socket.recv_plain().await);
    }
}

/// Answers like a device that only wants a tap on its screen, then waits for the next message.
async fn approve_without_code(stream: tokio::io::DuplexStream) -> bool {
    let mut peer = Wire {
        io: Checked(RpPairingSocket::new_device(stream)),
        seq: 0,
    };
    peer.recv().await.unwrap();
    peer.send(serde_json::json!({"response":{"_1":{"handshake":{"_0":{}}}}}))
        .await
        .unwrap();
    peer.data(1).await.unwrap();
    peer.send(serde_json::json!({"event":{"_0":{"awaitingUserConsent":{}}}}))
        .await
        .unwrap();
    let refused = peer.send_data(false, 2, &[(2, &[1; 16]), (3, &[0])]).await;
    refused.is_ok() && peer.data(3).await.is_ok()
}

async fn pair_without_code(link: Link) -> (Result<(String, Peer)>, bool) {
    let (near, far) = tokio::io::duplex(32768);
    let client = async move {
        let mut client = Wire {
            io: Checked(RpPairingSocket::new(near)),
            seq: 0,
        };
        let mut file = RpPairingFile::generate("host");
        client
            .initiate(&mut file, link, || async {
                Err(DeviceError::invalid("No code was requested."))
            })
            .await
    };
    tokio::join!(client, approve_without_code(far))
}

#[tokio::test]
async fn a_network_peer_cannot_skip_the_pairing_code() {
    let (outcome, proof_sent) = pair_without_code(Link::Network).await;
    let error = outcome.err().unwrap();
    assert_eq!(error.code(), ErrorCode::Rejected);
    assert!(error.message().contains("pairing code"), "{error}");
    assert!(error.hint().unwrap().contains("cable"));
    assert!(!proof_sent);
    // Over a cable the approval on the screen is accepted. This peer then fails the proof
    // because its public value is zero.
    let (outcome, _) = pair_without_code(Link::Usb).await;
    assert!(
        !outcome
            .err()
            .unwrap()
            .message()
            .contains("pairing code, so")
    );
}
