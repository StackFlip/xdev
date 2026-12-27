//! Offline accessory, TLS endpoint, IPv6 peer and minimal `RemoteXPC` directory.
use super::{
    framing::Checked,
    identity::{self, Peer},
    wire::{Fields, Wire, crypt, derive, field, tlv},
};
use crate::session::{Network, Session};
use ed25519_dalek::Signer as _;
use idevice::{
    remote_pairing::{RpPairingFile, RpPairingSocket, RpPairingSocketProvider as _},
    tcp::packets::{Ipv6Packet, ProtocolNumber, TcpFlags, TcpPacket},
    xpc::XPCMessage,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream},
    net::{TcpListener, TcpStream},
};
use x25519_dalek::{X25519_BASEPOINT_BYTES, x25519};

type Socket = Checked<TcpStream>;
async fn incoming(listener: &TcpListener) -> Wire<Socket> {
    let (socket, _) = listener.accept().await.unwrap();
    Wire {
        io: Checked(RpPairingSocket::new_device(socket)),
        seq: 0,
    }
}
async fn verify(wire: &mut Wire<Socket>, phone: &RpPairingFile, host: &Peer) -> [u8; 32] {
    let hello = wire.recv().await.unwrap();
    assert_eq!(
        field(
            &hello,
            &[
                "request",
                "_0",
                "handshake",
                "_0",
                "hostOptions",
                "attemptPairVerify"
            ]
        )
        .unwrap()
        .as_boolean(),
        Some(true)
    );
    wire.send(
        serde_json::json!({"response":{"_1":{"handshake":{"_0":{"wireProtocolVersion":19}}}}}),
    )
    .await
    .unwrap();
    let fields = wire.data(1).await.unwrap();
    let client = fields.get(3).unwrap();
    let public = x25519([13; 32], X25519_BASEPOINT_BYTES);
    let secret = x25519([13; 32], client.try_into().unwrap());
    let key = derive(
        &secret,
        b"Pair-Verify-Encrypt-Salt",
        b"Pair-Verify-Encrypt-Info",
    )
    .unwrap();
    let id = phone.identifier.as_bytes();
    let sig = phone
        .e_private_key
        .sign(&[public.as_slice(), id, client].concat());
    let data = tlv(&[(1, id), (10, &sig.to_bytes())]).unwrap();
    let payload = crypt(&key, b"\0\0\0\0PV-Msg02", &data, true).unwrap();
    wire.send_data(true, 2, &[(3, &public), (5, &payload)])
        .await
        .unwrap();
    let response = wire.data(3).await.unwrap();
    let plain = crypt(&key, b"\0\0\0\0PV-Msg03", response.get(5).unwrap(), false).unwrap();
    let identity = Fields::parse(&plain).unwrap();
    identity.check(1, &host.id).unwrap();
    identity::verify(&host.key, &[client, &host.id, &public].concat(), &identity).unwrap();
    wire.send_data(true, 4, &[]).await.unwrap();
    secret
}
async fn listener(wire: &mut Wire<Socket>, secret: &[u8], port: u16) {
    let msg = wire.recv().await.unwrap();
    let data = field(&msg, &["message", "streamEncrypted", "_0"]).unwrap();
    let key = derive(secret, b"", b"ClientEncrypt-main").unwrap();
    let bytes = crypt(
        &key,
        &[0; 12],
        &Socket::deserialize_bytes(data.clone()).unwrap(),
        false,
    )
    .unwrap();
    let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        request["request"]["_0"]["createListener"]["transportProtocolType"],
        "tcp"
    );
    let response = serde_json::json!({"response":{"_1":{"createListener":{"port":port}}}});
    let key = derive(secret, b"", b"ServerEncrypt-main").unwrap();
    let encrypted = crypt(&key, &[0; 12], response.to_string().as_bytes(), true).unwrap();
    wire.io.send_encrypted(encrypted, 3).await.unwrap();
}
fn directory(id: &str) -> Vec<u8> {
    let plist = plist::plist!({"MessagingProtocolVersion":7,"UUID":"fake","Properties":{"UniqueDeviceID":id,"OSVersion":"18.2"},"Services":{"echo":{"Entitlement":"test","Port":"4242"}}});
    let message = XPCMessage::new(None, Some(plist.into()), None)
        .encode(1)
        .unwrap();
    let mut frame = vec![0];
    frame.extend(u16::try_from(message.len()).unwrap().to_be_bytes());
    frame.extend([0, 0, 0, 0, 0, 1]);
    frame.extend(message);
    frame
}
async fn negotiate(stream: &mut DuplexStream) {
    let mut magic = [0; 8];
    stream.read_exact(&mut magic).await.unwrap();
    assert_eq!(&magic, b"CDTunnel");
    let len = stream.read_u16().await.unwrap();
    let mut body = vec![0; usize::from(len)];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["type"],
        "clientHandshakeRequest"
    );
    let reply=br#"{"clientParameters":{"address":"fd00::2","mtu":1500},"serverAddress":"fd00::1","serverRSDPort":58783}"#;
    let mut response = magic.to_vec();
    response.extend(u16::try_from(reply.len()).unwrap().to_be_bytes());
    response.extend(reply);
    stream.write_all(&response).await.unwrap();
}
async fn network(mut stream: DuplexStream, id: &str) {
    negotiate(&mut stream).await;
    let mut sent = false;
    let mut calls = 0;
    for _ in 0..100 {
        let ip = Ipv6Packet::from_reader(&mut stream, &None).await.unwrap();
        let tcp = TcpPacket::parse(&ip.payload).unwrap();
        let mut flags = TcpFlags::from_byte(16);
        let mut payload = Vec::new();
        if tcp.flags.syn {
            flags.syn = true;
        } else if tcp.payload.is_empty() {
            continue;
        } else if tcp.destination_port == 58783 && !sent {
            assert!(tcp.payload.starts_with(b"PRI * HTTP/2.0"));
            sent = true;
            payload = directory(id);
        } else if tcp.destination_port == 4242 {
            assert_eq!(tcp.payload, b"ping");
            payload = b"pong".to_vec();
        }
        let ack = tcp
            .sequence_number
            .wrapping_add(u32::try_from(tcp.payload.len()).unwrap())
            .wrapping_add(u32::from(flags.syn));
        let seq = if flags.syn {
            1234
        } else {
            tcp.acknowledgment_number
        };
        let bytes = TcpPacket::create(
            ip.destination.into(),
            ip.source.into(),
            tcp.destination_port,
            tcp.source_port,
            seq,
            ack,
            flags,
            65535,
            &[],
            &payload,
        );
        stream
            .write_all(&Ipv6Packet::create(
                ip.destination,
                ip.source,
                ProtocolNumber::Tcp,
                64,
                &bytes,
            ))
            .await
            .unwrap();
        if payload == b"pong" {
            calls += 1;
            if calls == 1 {
                continue;
            }
            std::future::pending::<()>().await;
        }
    }
}

#[tokio::test]
async fn paired_service() {
    let daemon = crate::fake::FakeUsbmuxd::start(&[]);
    let mut options = daemon.options();
    let folder = tempfile::tempdir().unwrap();
    options.pairing_dir = Some(folder.path().join("records"));
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let (tx, rx) = tokio::sync::watch::channel(None);
    let server = async move {
        let mut phone = RpPairingFile::generate("test-phone");
        let (_, host) = incoming(&socket)
            .await
            .accept(&mut phone, [9; 16], |pin| async move {
                tx.send(Some(pin)).unwrap();
            })
            .await
            .unwrap();
        let mut channel = incoming(&socket).await;
        let key = verify(&mut channel, &phone, &host).await;
        listener(&mut channel, &key, address.port()).await;
        let (stream, _) = socket.accept().await.unwrap();
        network(
            crate::tunnels::tls::tests::accept(stream, &key).await,
            &phone.identifier,
        )
        .await;
    };
    let client = async {
        let code = || {
            let mut rx = rx.clone();
            async move {
                rx.wait_for(Option::is_some).await.unwrap();
                Ok(rx.borrow().clone().unwrap())
            }
        };
        let id = super::pair_remote(&options, Some(address), code)
            .await
            .unwrap();
        options.udid = Some(id);
        options.address = Some(Network::Wireless(Some(address)));
        let mut session = Session::open(&options).await.unwrap();
        let mut service = session.raw_tunnel_service("echo").await.unwrap();
        service.write_all(b"ping").await.unwrap();
        let mut answer = [0; 4];
        service.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"pong");
        let provider = session.provider().unwrap();
        assert!(!session.has_lockdown_provider());
        assert!(provider.get_pairing_file().await.is_err());
        let mut raw = provider.connect(4242).await.unwrap().get_socket().unwrap();
        raw.write_all(b"ping").await.unwrap();
        raw.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"pong");
    };
    tokio::select! {()=server=>unreachable!(),result=tokio::time::timeout(std::time::Duration::from_secs(20),client)=>result.unwrap()}
}
