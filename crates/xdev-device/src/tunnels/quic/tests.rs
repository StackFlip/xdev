use super::{identity::ListenerKey, *};
use quinn::{
    crypto::rustls::QuicServerConfig,
    rustls::{
        self, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerifier},
        pki_types::{CertificateDer, UnixTime},
        server::danger::{ClientCertVerified, ClientCertVerifier},
        sign::SingleCertAndKey,
    },
};

impl ClientCertVerifier for ListenerKey {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, Error> {
        let spki = rustls::server::ParsedCertificate::try_from(cert)?.subject_public_key_info();
        assert_eq!(spki.as_ref(), self.0);
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 is disabled".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls13_signature(self, msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ServerCertVerifier::supported_verify_schemes(self)
    }
}

pub(crate) fn server(identity: &Identity, client: Vec<u8>, alpn: &[u8]) -> Endpoint {
    limited_server(identity, client, alpn, BUFFER)
}

fn limited_server(identity: &Identity, client: Vec<u8>, alpn: &[u8], budget: usize) -> Endpoint {
    let builder = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13]);
    let verifier = ListenerKey(
        client,
        builder.crypto_provider().signature_verification_algorithms,
    );
    let mut tls = builder
        .with_client_cert_verifier(Arc::new(verifier))
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(
            identity.credentials.clone(),
        )));
    tls.alpn_protocols = vec![alpn.to_vec()];
    let crypto = QuicServerConfig::try_from(tls).unwrap();
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut limits = TransportConfig::default();
    limits
        .initial_mtu(1400)
        .datagram_receive_buffer_size(Some(budget))
        .max_concurrent_bidi_streams(1_u32.into());
    config.transport_config(Arc::new(limits));
    Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap()
}

#[tokio::test]
async fn refuses_wrong_alpn_and_substituted_server_key() {
    let (device, host) = identities();
    let mismatched = Identity {
        public: device.public.clone(),
        credentials: rustls::sign::CertifiedKey::new(
            device.credentials.cert.clone(),
            Arc::clone(&host.credentials.key),
        ),
    };
    for (peer, alpn, pin) in [
        (device, b"wrong".as_slice(), device.public.clone()),
        (device, ALPN, host.public.clone()),
        (&mismatched, ALPN, device.public.clone()),
    ] {
        let endpoint = server(peer, host.public.clone(), alpn);
        let client = Identity {
            public: host.public.clone(),
            credentials: host.credentials.clone(),
        };
        let attempt = connect(endpoint.local_addr().unwrap(), client, pin);
        let accept = async {
            let _result = endpoint.accept().await.unwrap().await;
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = accept => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(3), attempt) => assert!(result.unwrap().is_err()),
        }
    }
}

pub(crate) fn identities() -> (&'static Identity, &'static Identity) {
    static PAIR: std::sync::OnceLock<(Identity, Identity)> = std::sync::OnceLock::new();
    let pair = PAIR.get_or_init(|| (Identity::generate().unwrap(), Identity::generate().unwrap()));
    (&pair.0, &pair.1)
}

async fn connections() -> (Connection, Connection) {
    let (device, host) = identities();
    let endpoint = server(device, host.public.clone(), ALPN);
    let client = Identity {
        public: host.public.clone(),
        credentials: host.credentials.clone(),
    };
    let (local, remote) = tokio::join!(
        connect(
            endpoint.local_addr().unwrap(),
            client,
            device.public.clone()
        ),
        async { endpoint.accept().await.unwrap().await.unwrap() },
    );
    (local.unwrap(), remote)
}

#[tokio::test]
async fn only_whole_packets_for_this_tunnel_reach_the_stack() {
    identities();
    let route = wireless::Response {
        client_parameters: wireless::Client {
            address: "fd00::2".parse().unwrap(),
            mtu: MTU,
        },
        server_address: "fd00::1".parse().unwrap(),
        port: 58783,
    };
    let packet = |len: u16, payload: usize| {
        let mut bytes = vec![0x60, 0, 0, 0];
        bytes.extend(len.to_be_bytes());
        bytes.extend([6, 64]);
        bytes.extend(route.server_address.octets());
        bytes.extend(route.client_parameters.address.octets());
        bytes.resize(HEADER + payload, 0);
        bytes
    };
    let mut multicast = packet(20, 20);
    multicast[24..40].copy_from_slice(&"ff02::1".parse::<std::net::Ipv6Addr>().unwrap().octets());
    let mut expired = packet(20, 20);
    expired[7] = 0;
    let (client, peer) = connections().await;
    let (stream, mut stack) = tokio::io::duplex(BUFFER);
    let tunnel = tokio::spawn(forward(client, stream, route));
    for invalid in [
        vec![0; 60],
        vec![0x60; 10],
        packet(19, 20),
        packet(21, 20),
        packet(1241, 1241),
        multicast,
        expired,
    ] {
        peer.send_datagram(invalid.into()).unwrap();
    }
    let valid = packet(20, 20);
    peer.send_datagram(valid.clone().into()).unwrap();
    let mut received = vec![0; valid.len()];
    tokio::time::timeout(Duration::from_secs(3), stack.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, valid);
    peer.close(0_u32.into(), b"");
    let end = tokio::time::timeout(Duration::from_secs(3), tunnel).await;
    assert!(end.unwrap().unwrap().is_err());
    assert_eq!(stack.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn cancelling_a_silent_control_stream_drops_the_runtime() {
    let (device, host) = identities();
    let endpoint = server(device, host.public.clone(), ALPN);
    let address = endpoint.local_addr().unwrap();
    let (guard, done) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(driver::drive(move |lease| async move {
        let client = Identity {
            public: host.public.clone(),
            credentials: host.credentials.clone(),
        };
        let connection = connect(address, client, device.public.clone()).await?;
        tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(guard);
        });
        let (mut send, mut recv) = connection.open_bi().await.map_err(|_| invalid())?;
        wireless::request(&mut send, MTU).await?;
        wireless::response(&mut recv, MTU).await?;
        Ok(lease)
    }));
    tokio::time::timeout(Duration::from_secs(3), async {
        let peer = endpoint.accept().await.unwrap().await.unwrap();
        let _control = peer.accept_bi().await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(done.await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_control_parameters() {
    for (mtu, port, server) in [
        (1279, 1, "fd00::1"),
        (1281, 1, "fd00::1"),
        (1280, 0, "fd00::1"),
        (1280, 1, "fd00::2"),
        (1280, 1, "ff02::1"),
        (1280, 1, "::"),
    ] {
        let body = serde_json::to_vec(&serde_json::json!({
            "clientParameters":{"address":"fd00::2","mtu":mtu},
            "serverAddress":server,"serverRSDPort":port
        }))
        .unwrap();
        let mut bytes = b"CDTunnel".to_vec();
        bytes.extend(u16::try_from(body.len()).unwrap().to_be_bytes());
        bytes.extend(body);
        assert!(
            wireless::response(&mut bytes.as_slice(), MTU)
                .await
                .is_err()
        );
    }
    assert!(
        wireless::response(&mut b"CDTunnel\xff\xff".as_slice(), MTU)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn refuses_insufficient_datagram_capacity() {
    let (device, host) = identities();
    let endpoint = limited_server(device, host.public.clone(), ALPN, 1100);
    let client = Identity {
        public: host.public.clone(),
        credentials: host.credentials.clone(),
    };
    let attempt = connect(
        endpoint.local_addr().unwrap(),
        client,
        device.public.clone(),
    );
    let accept = async {
        let _connection = endpoint.accept().await.unwrap().await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = accept => unreachable!(),
        result = tokio::time::timeout(Duration::from_secs(3), attempt) => assert!(result.unwrap().is_err()),
    }
}
