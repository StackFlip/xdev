//! Restricted read-only loopback HTTP endpoint.
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

fn allowed(bytes: &[u8], port: u16) -> bool {
    let Ok(request) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = request.split("\r\n");
    if lines.next() != Some("GET / HTTP/1.1") {
        return false;
    }
    let mut host = None;
    let mut origin = None;
    for line in lines.take_while(|s| !s.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.chars().any(char::is_control)
        {
            return false;
        }
        if name.eq_ignore_ascii_case("host") {
            if host.replace(value.trim()).is_some() {
                return false;
            }
        } else if name.eq_ignore_ascii_case("origin") {
            if origin.replace(value.trim()).is_some() {
                return false;
            }
        } else if ["transfer-encoding", "content-length"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
        {
            return false;
        }
    }
    let Some(host) = host else { return false };
    let local = ["localhost", "127.0.0.1"]
        .iter()
        .any(|name| host == format!("{name}:{port}") || (port == 80 && host == *name));
    local && origin.is_none_or(|s| s == format!("http://{host}"))
}

pub(super) async fn serve(stream: &mut TcpStream, response: &[u8]) -> std::io::Result<()> {
    let mut buffer = [0; 4096];
    let mut used = 0;
    while let Some(rest) = buffer.get_mut(used..) {
        let n = stream.read(rest).await?;
        if n == 0 {
            break;
        }
        used = used.saturating_add(n);
        let Some(request) = buffer.get(..used) else {
            break;
        };
        if request.windows(4).any(|s| s == b"\r\n\r\n") {
            if allowed(request, stream.local_addr()?.port()) {
                stream.write_all(response).await?;
            } else {
                stream
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await?;
            }
            break;
        }
    }
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_cross_origin_and_duplicate_authorities() {
        for headers in [
            "Host: attacker.test:8080",
            "Host: localhost:80",
            "Host: localhost:8080\r\nORIGIN: null",
            "Host: localhost:8080\r\nHost: localhost:8080",
            "Host: 127.0.0.1:8080\r\nOrigin: http://evil.test",
            "",
        ] {
            assert!(!allowed(
                format!("GET / HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes(),
                8080
            ));
        }
        assert!(allowed(
            b"GET / HTTP/1.1\r\nHost: localhost:8080\r\nOrigin: http://localhost:8080\r\n\r\n",
            8080
        ));
    }
}
