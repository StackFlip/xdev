use super::*;
use std::fmt::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::DuplexStream;

#[test]
fn rfc4231_case_one() {
    let tag = mac(&[0x0b; 20], &[b"Hi There"]).unwrap();
    let mut hex = String::new();
    for byte in tag {
        write!(hex, "{byte:02x}").unwrap();
    }
    assert_eq!(
        hex,
        "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6"
    );
}

#[tokio::test]
async fn rejects_bad_flights() {
    for bytes in [
        vec![22, 3, 3, 0x41, 0],
        vec![22, 3, 3, 0, 4, 2],
        vec![22, 3, 2, 0, 1, 0],
        vec![21, 3, 3, 0, 2, 2, 40],
        vec![22, 3, 3, 0, 4, 14, 0, 0, 0],
        vec![23, 3, 3, 0, 1, 0],
    ] {
        let (mut client, mut peer) = tokio::io::duplex(1024);
        peer.write_all(&bytes).await.unwrap();
        peer.shutdown().await.unwrap();
        assert!(handshake(&mut client, &[7; 32]).await.is_err());
    }
}

struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

#[tokio::test]
#[ignore = "Requires a local OpenSSL executable with PSK support."]
async fn openssl() {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let _server = Server(
        Command::new("openssl")
            .args([
                "s_server",
                "-accept",
                &addr.to_string(),
                "-tls1_2",
                "-nocert",
                "-psk",
                &"07".repeat(32),
                "-cipher",
                "PSK-AES256-CBC-SHA384",
                "-rev",
                "-quiet",
            ])
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        let stream = loop {
            if let Ok(s) = tokio::net::TcpStream::connect(addr).await {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let mut client = connect(stream, &[7; 32]).await.unwrap();
        client.write_all(b"hello\n").await.unwrap();
        let mut reply = [0; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"olleh\n");
        client.shutdown().await.unwrap();
    })
    .await
    .unwrap();
}

async fn server<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    secret: &[u8; 32],
    wrong: bool,
) -> Result<(Direction, Direction)> {
    let (kind, offer) = record::read(stream, 1024).await?;
    assert_eq!(kind, 22);
    let client = offer[6..38].try_into().unwrap();
    let server = [42; 32];
    let mut body = vec![3, 3];
    body.extend(server);
    body.extend([0, 0, 0xaf, 0]);
    let mut flight = message(2, &body)?;
    flight.extend(message(12, &[0, 0])?);
    flight.extend(message(14, &[])?);
    record::write(stream, 22, &flight[..9]).await?;
    record::write(stream, 22, &flight[9..]).await?;
    let (kind, exchange) = record::read(stream, 256).await?;
    assert_eq!(kind, 22);
    assert_eq!(exchange, [16, 0, 0, 2, 0, 0]);
    let mut hash = Sha384::new();
    hash.update(offer);
    hash.update(flight);
    hash.update(exchange);
    let mut premaster = vec![0; 36];
    premaster[1] = 32;
    premaster[35] = 32;
    premaster.extend(secret);
    let master = prf::<48>(&premaster, b"master secret", &[client, server].concat())?;
    let (mut rx, mut tx) = keys(&*master, client, server)?;
    assert_eq!(record::read(stream, 1).await?, (20, vec![1]));
    let (kind, finished) = rx.receive(stream).await?;
    assert_eq!(kind, 22);
    assert_eq!(
        finished,
        message(
            20,
            &*prf::<12>(&*master, b"client finished", &hash.clone().finalize())?
        )?
    );
    hash.update(finished);
    record::write(stream, 20, &[1]).await?;
    let mut verify = prf::<12>(&*master, b"server finished", &hash.finalize())?;
    if wrong {
        verify[0] ^= 1;
    }
    tx.send(stream, 22, &message(20, &*verify)?).await?;
    Ok((rx, tx))
}

#[tokio::test]
async fn rejects_wrong_finished_renegotiation_and_alerts() {
    for (wrong, kind, data) in [
        (true, 23, vec![1]),
        (false, 22, vec![0, 0, 0, 0]),
        (false, 21, vec![2, 40]),
        (false, 21, vec![1, 0]),
    ] {
        let (a, mut b) = tokio::io::duplex(4096);
        let expected = if kind == 21 && data == [1, 0] {
            Ok(0)
        } else {
            Err(ErrorKind::InvalidData)
        };
        let peer = async move {
            let (_, mut tx) = server(&mut b, &[3; 32], wrong).await.unwrap();
            tx.send(&mut b, kind, &data).await.unwrap();
            tx.send(&mut b, 23, b"forbidden").await.unwrap();
        };
        let client = async move {
            let stream = connect(a, &[3; 32]).await;
            if wrong {
                assert!(stream.is_err());
            } else {
                let mut data = Vec::new();
                let result = stream.unwrap().read_to_end(&mut data).await;
                assert_eq!(result.map_err(|error| error.kind()), expected);
                assert_eq!(data, Vec::<u8>::new());
            }
        };
        tokio::join!(peer, client);
    }
}

pub(crate) async fn accept(mut stream: tokio::net::TcpStream, secret: &[u8; 32]) -> DuplexStream {
    let (rx, mut tx) = server(&mut stream, secret, false).await.unwrap();
    let (a, b) = tokio::io::duplex(65536);
    let (input, mut output) = stream.into_split();
    let (mut reader, writer) = tokio::io::split(b);
    tokio::spawn(read_data(rx, input, writer));
    tokio::spawn(async move {
        let mut bytes = [0; 2048];
        while let Ok(n @ 1..) = reader.read(&mut bytes).await {
            tx.send(&mut output, 23, &bytes[..n]).await?;
        }
        Ok::<_, Error>(())
    });
    a
}

#[tokio::test]
async fn reads_while_a_large_write_is_pending() {
    let (a, mut b) = tokio::io::duplex(512);
    let (client, peer) = tokio::join!(connect(a, &[3; 32]), server(&mut b, &[3; 32], false));
    let mut client = client.unwrap();
    let (mut rx, mut tx) = peer.unwrap();
    let payload = vec![42; 4096];
    client.write_all(&payload).await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        // Once the header arrives the client is writing a record larger than the pipe.
        let mut header = [0; 5];
        b.read_exact(&mut header).await.unwrap();
        tx.send(&mut b, 23, b"ready").await.unwrap();
        let mut reply = [0; 5];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ready");
        let mut input = header.as_slice().chain(&mut b);
        assert_eq!(rx.receive(&mut input).await.unwrap(), (23, payload));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reports_transport_eof_after_delivering_complete_records() {
    let (a, mut b) = tokio::io::duplex(4096);
    let (client, peer) = tokio::join!(connect(a, &[3; 32]), server(&mut b, &[3; 32], false));
    let (_, mut tx) = peer.unwrap();
    tx.send(&mut b, 23, b"complete").await.unwrap();
    b.shutdown().await.unwrap();
    let mut data = Vec::new();
    let result = client.unwrap().read_to_end(&mut data).await;
    assert_eq!(data, b"complete");
    assert_eq!(result.unwrap_err().kind(), ErrorKind::UnexpectedEof);
}
