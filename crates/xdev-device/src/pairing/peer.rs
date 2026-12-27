//! Offline accessory, TLS endpoint, IPv6 peer and minimal `RemoteXPC` directory.
use super::{
    framing::Checked,
    identity::Peer,
    wire::{Fields, Wire, field, tlv},
};
use crate::session::{Network, Session};
use ed25519_dalek::Signer as _;
use idevice::{
    remote_pairing::{RpPairingFile, RpPairingSocket, RpPairingSocketProvider as _},
    tcp::packets::{Ipv6Packet, ProtocolNumber, TcpFlags, TcpPacket},
    xpc::XPCMessage,
};
use ring::{aead, agreement, hkdf, rand, signature};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream},
    net::{TcpListener, TcpStream},
};

// Use a different implementation from the client for verification and listener traffic.
fn derive(secret: &[u8], salt: &[u8], info: &[u8]) -> aead::LessSafeKey {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA512, salt).extract(secret);
    let context = [info];
    let okm = prk.expand(&context, &aead::CHACHA20_POLY1305).unwrap();
    aead::LessSafeKey::new(okm.into())
}

fn seal(key: &aead::LessSafeKey, nonce: [u8; 12], mut data: Vec<u8>) -> Vec<u8> {
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut data,
    )
    .unwrap();
    data
}

fn open(key: &aead::LessSafeKey, nonce: [u8; 12], mut data: Vec<u8>) -> Vec<u8> {
    key.open_in_place(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut data,
    )
    .unwrap()
    .to_vec()
}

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
    let private =
        agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rand::SystemRandom::new())
            .unwrap();
    let public = private.compute_public_key().unwrap();
    let public = public.as_ref();
    let remote = agreement::UnparsedPublicKey::new(&agreement::X25519, client);
    let secret: [u8; 32] =
        agreement::agree_ephemeral(private, &remote, |raw| raw.try_into().unwrap()).unwrap();
    let key = derive(
        &secret,
        b"Pair-Verify-Encrypt-Salt",
        b"Pair-Verify-Encrypt-Info",
    );
    let id = phone.identifier.as_bytes();
    let sig = phone.e_private_key.sign(&[public, id, client].concat());
    let data = tlv(&[(1, id), (10, &sig.to_bytes())]).unwrap();
    let payload = seal(&key, *b"\0\0\0\0PV-Msg02", data);
    wire.send_data(true, 2, &[(3, public), (5, &payload)])
        .await
        .unwrap();
    let response = wire.data(3).await.unwrap();
    let plain = open(
        &key,
        *b"\0\0\0\0PV-Msg03",
        response.get(5).unwrap().to_vec(),
    );
    let identity = Fields::parse(&plain).unwrap();
    identity.check(1, &host.id).unwrap();
    signature::UnparsedPublicKey::new(&signature::ED25519, host.key.as_bytes())
        .verify(
            &[client, &host.id, public].concat(),
            identity.get(10).unwrap(),
        )
        .unwrap();
    wire.send_data(true, 4, &[]).await.unwrap();
    secret
}
async fn request(wire: &mut Wire<Socket>, secret: &[u8], protocol: &str) -> Vec<u8> {
    let msg = wire.recv().await.unwrap();
    let data = field(&msg, &["message", "streamEncrypted", "_0"]).unwrap();
    let key = derive(secret, b"", b"ClientEncrypt-main");
    let bytes = open(
        &key,
        [0; 12],
        Socket::deserialize_bytes(data.clone()).unwrap(),
    );
    let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        request["request"]["_0"]["createListener"]["transportProtocolType"],
        protocol
    );
    let encoded = request["request"]["_0"]["createListener"]["key"]
        .as_str()
        .unwrap();
    Socket::deserialize_bytes(encoded.into()).unwrap()
}
async fn listener(wire: &mut Wire<Socket>, secret: &[u8], port: u16, pin: Option<&[u8]>) {
    let mut response = serde_json::json!({"response":{"_1":{"createListener":{"port":port}}}});
    if let Some(pin) = pin {
        response["response"]["_1"]["createListener"]["devicePublicKey"] =
            serde_json::json!(Socket::serialize_bytes(pin));
    }
    let key = derive(secret, b"", b"ServerEncrypt-main");
    let encrypted = seal(&key, [0; 12], response.to_string().into_bytes());
    wire.io.send_encrypted(encrypted, 3).await.unwrap();
}
fn directory(id: &str) -> Vec<u8> {
    let plist = plist::plist!({"MessagingProtocolVersion":7,"UUID":"fake","Properties":{"UniqueDeviceID":id,"OSVersion":"18.1"},"Services":{"echo":{"Entitlement":"test","Port":"4242"}}});
    let message = XPCMessage::new(None, Some(plist.into()), None)
        .encode(1)
        .unwrap();
    let mut frame = vec![0];
    frame.extend(u16::try_from(message.len()).unwrap().to_be_bytes());
    frame.extend([0, 0, 0, 0, 0, 1]);
    frame.extend(message);
    frame
}
async fn negotiate(stream: &mut (impl tokio::io::AsyncRead + Unpin), mtu: u16) -> Vec<u8> {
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
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["mtu"],
        mtu
    );
    let reply = serde_json::to_vec(&serde_json::json!({"clientParameters":{"address":"fd00::2","mtu":1280},"serverAddress":"fd00::1","serverRSDPort":58783})).unwrap();
    let mut response = magic.to_vec();
    response.extend(u16::try_from(reply.len()).unwrap().to_be_bytes());
    response.extend(reply);
    response
}
enum Link {
    Tcp(DuplexStream),
    Quic(quinn::Connection),
}
async fn network(mut stream: Link, id: &str) {
    let mut sent = false;
    let mut calls = 0;
    for _ in 0..100 {
        let ip = match &mut stream {
            Link::Tcp(socket) => Ipv6Packet::from_reader(socket, &None).await.unwrap(),
            Link::Quic(conn) => {
                let data = conn.read_datagram().await.unwrap();
                let mut packet = data.as_ref();
                let ip = Ipv6Packet::from_reader(&mut packet, &None).await.unwrap();
                assert_eq!(packet.len(), 0);
                ip
            }
        };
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
        let packet = Ipv6Packet::create(ip.destination, ip.source, ProtocolNumber::Tcp, 64, &bytes);
        match &mut stream {
            Link::Tcp(socket) => socket.write_all(&packet).await.unwrap(),
            Link::Quic(conn) => conn.send_datagram(packet.into()).unwrap(),
        }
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
    paired(false).await;
}

#[tokio::test]
async fn paired_quic_service() {
    paired(true).await;
}

async fn paired(quic: bool) {
    if quic {
        crate::tunnels::quic::tests::identities();
    }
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
        serve(&mut channel, &key, &socket, &phone.identifier, quic).await;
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
        if quic {
            options.tunnel_transport =
                crate::session::TunnelTransport::Quic(Some(crate::version::OsVersion::new(18, 1)));
            options.timeout = std::time::Duration::from_secs(120);
        }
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
    tokio::select! {()=server=>unreachable!(),result=tokio::time::timeout(std::time::Duration::from_secs(120),client)=>result.unwrap()}
}

async fn serve(
    channel: &mut Wire<Socket>,
    key: &[u8; 32],
    socket: &TcpListener,
    id: &str,
    use_quic: bool,
) {
    use crate::tunnels::quic;
    if use_quic {
        let client = request(channel, key, "quic").await;
        let (device, _) = quic::tests::identities();
        let endpoint = quic::tests::server(device, client, b"RemotePairingTunnelProtocol");
        listener(
            channel,
            key,
            endpoint.local_addr().unwrap().port(),
            Some(&device.public),
        )
        .await;
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        assert_eq!(connection.read_datagram().await.unwrap().len(), 1024);
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let reply = negotiate(&mut recv, 1280).await;
        send.write_all(&reply).await.unwrap();
        send.finish().unwrap();
        network(Link::Quic(connection), id).await;
    } else {
        assert_eq!(request(channel, key, "tcp").await, key);
        listener(channel, key, socket.local_addr().unwrap().port(), None).await;
        let (stream, _) = socket.accept().await.unwrap();
        let mut stream = crate::tunnels::tls::tests::accept(stream, key).await;
        let reply = negotiate(&mut stream, 16000).await;
        stream.write_all(&reply).await.unwrap();
        network(Link::Tcp(stream), id).await;
    }
}
