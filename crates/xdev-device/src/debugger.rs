//! Physical-device debug sessions. Transport and packet tests use offline peers only.
mod rsp {
    //! Negotiate packet acknowledgements with debugserver. All reads are bounded by the caller's deadline.
    use crate::error::{DeviceError, ErrorCode, Result};
    use idevice::ReadWrite;
    use std::fmt::Write as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MAX_PACKET: usize = 1024 * 1024;
    const MAX_EVENTS: u32 = 100_000;

    fn invalid() -> DeviceError {
        DeviceError::protocol("invalid debug server packet")
    }
    fn lost(_: std::io::Error) -> DeviceError {
        DeviceError::new(ErrorCode::ConnectionLost, "the debug server disconnected")
    }
    fn hex(bytes: &[u8]) -> String {
        let mut text = String::new();
        for byte in bytes {
            let _written = write!(text, "{byte:02x}");
        }
        text
    }
    fn number(bytes: &[u8]) -> Result<u8> {
        let s = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        u8::from_str_radix(s, 16).map_err(|_| invalid())
    }
    fn decode(bytes: &[u8]) -> Result<Vec<u8>> {
        bytes.chunks(2).map(number).collect()
    }

    fn packet(body: &[u8]) -> Result<Vec<u8>> {
        let mut frame = vec![b'$'];
        let mut sum = 0_u8;
        for &b in body {
            if matches!(b, b'$' | b'#' | b'}' | b'*') {
                frame.push(b'}');
                sum = sum.wrapping_add(b'}');
                frame.push(b ^ 32);
                sum = sum.wrapping_add(b ^ 32);
            } else {
                frame.push(b);
                sum = sum.wrapping_add(b);
            }
            if frame.len() > MAX_PACKET {
                return Err(invalid());
            }
        }
        frame.extend(format!("#{sum:02x}").bytes());
        Ok(frame)
    }

    fn expand(bytes: &[u8]) -> Result<Vec<u8>> {
        let mut iter = bytes.iter().copied();
        let mut out = Vec::new();
        while let Some(b) = iter.next() {
            match b {
                b'}' => out.push(iter.next().ok_or_else(invalid)? ^ 32),
                b'*' => {
                    let last = out.last().copied().ok_or_else(invalid)?;
                    let count = iter
                        .next()
                        .filter(|n| (32..=126).contains(n))
                        .ok_or_else(invalid)?;
                    out.extend(std::iter::repeat_n(
                        last,
                        usize::from(count.saturating_sub(29)),
                    ));
                }
                _ => out.push(b),
            }
            if out.len() > MAX_PACKET {
                return Err(invalid());
            }
        }
        Ok(out)
    }

    async fn receive(io: &mut dyn ReadWrite, ack: bool) -> Result<Vec<u8>> {
        for _ in 0..3 {
            if io.read_u8().await.map_err(lost)? != b'$' {
                return Err(invalid());
            }
            let mut raw = Vec::new();
            let mut sum = 0u8;
            for _ in 0..=MAX_PACKET {
                let b = io.read_u8().await.map_err(lost)?;
                if b == b'#' {
                    break;
                }
                raw.push(b);
                sum = sum.wrapping_add(b);
            }
            if raw.len() > MAX_PACKET {
                return Err(invalid());
            }
            let mut check = [0; 2];
            io.read_exact(&mut check).await.map_err(lost)?;
            if !ack {
                let checksum = number(&check)?;
                if checksum != 0 && checksum != sum {
                    return Err(invalid());
                }
                return expand(&raw);
            }
            if number(&check)? == sum {
                io.write_all(b"+").await.map_err(lost)?;
                return expand(&raw);
            }
            io.write_all(b"-").await.map_err(lost)?;
        }
        Err(invalid())
    }
    async fn send(io: &mut dyn ReadWrite, ack: bool, command: &str) -> Result<()> {
        let frame = packet(command.as_bytes())?;
        for _ in 0..3 {
            io.write_all(&frame).await.map_err(lost)?;
            if !ack {
                return Ok(());
            }
            match io.read_u8().await.map_err(lost)? {
                b'+' => return Ok(()),
                b'-' => (),
                _ => return Err(invalid()),
            }
        }
        Err(invalid())
    }
    async fn request(io: &mut dyn ReadWrite, ack: bool, command: &str) -> Result<Vec<u8>> {
        send(io, ack, command).await?;
        receive(io, ack).await
    }
    async fn require_ok(io: &mut dyn ReadWrite, ack: bool, command: &str) -> Result<()> {
        if request(io, ack, command).await? != b"OK" {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "the debug server refused to launch the app",
            )
            .with_hint("check the development signature and get-task-allow entitlement"));
        }
        Ok(())
    }

    /// The terminal event for one development app.
    #[derive(Debug, serde::Serialize, Default)]
    pub struct Termination {
        pub exit_code: Option<u8>,
        pub signal: Option<u8>,
        pub registers: std::collections::BTreeMap<String, String>,
        pub frames: Vec<String>,
    }

    fn address(bytes: &[u8]) -> Option<u64> {
        let raw = decode(bytes).ok()?;
        Some(u64::from_le_bytes(raw.try_into().ok()?))
    }

    // Apple's arm64 register numbers for fp, lr, sp and pc.
    async fn trace(io: &mut dyn ReadWrite, ack: bool, result: &mut Termination, body: &[u8]) {
        // Select the stopped thread with Hg unless
        // debugserver accepts LLVM register packet suffixes.
        let fields = body.get(3..).unwrap_or_default().split(|b| *b == b';');
        let mut suffix = String::new();
        if let Some(tid) = fields.clone().find_map(|f| f.strip_prefix(b"thread:")) {
            let Some(tid) = std::str::from_utf8(tid)
                .ok()
                .and_then(|s| u64::from_str_radix(s, 16).ok())
            else {
                return;
            };
            if request(io, ack, "QThreadSuffixSupported")
                .await
                .is_ok_and(|v| v == b"OK")
            {
                suffix = format!(";thread:{tid:x};");
            } else if require_ok(io, ack, &format!("Hg{tid:x}")).await.is_err() {
                return;
            }
        }
        let mut fp = 0;
        for (id, key) in [(29, "fp"), (30, "lr"), (31, "sp"), (32, "pc")] {
            let prefix = format!("{id:02x}:");
            let inline = fields
                .clone()
                .find_map(|f| address(f.strip_prefix(prefix.as_bytes())?));
            let value = if inline.is_some() {
                inline
            } else {
                request(io, ack, &format!("p{id:x}{suffix}"))
                    .await
                    .ok()
                    .and_then(|r| address(&r))
            };
            if let Some(value) = value {
                result.registers.insert(key.into(), format!("0x{value:x}"));
                if key == "pc" {
                    result.frames.push(format!("0x{value:x}"));
                }
                if key == "fp" {
                    fp = value;
                }
            }
        }
        for _ in 0..15 {
            if fp == 0 || !fp.is_multiple_of(8) {
                break;
            }
            let Ok(reply) = request(io, ack, &format!("m{fp:x},10")).await else {
                break;
            };
            let Some((next, lr)) = reply.split_at_checked(16) else {
                break;
            };
            let (Some(next), Some(lr)) = (address(next), address(lr)) else {
                break;
            };
            if lr == 0 {
                break;
            }
            result.frames.push(format!("0x{lr:x}"));
            if next <= fp || next.saturating_sub(fp) > 16 * 1024 * 1024 {
                break;
            }
            fp = next;
        }
    }

    fn stop(body: &[u8]) -> Result<(u8, u8)> {
        let kind = body.first().copied().ok_or_else(invalid)?;
        let code = number(body.get(1..3).ok_or_else(invalid)?)?;
        if !matches!(kind, b'W' | b'X' | b'T' | b'S') {
            return Err(invalid());
        }
        Ok((kind, code))
    }

    async fn execute(
        io: &mut dyn ReadWrite,
        exe: &str,
        args: &[String],
        env: &[String],
        mut output: impl FnMut(&str) -> Result<()>,
    ) -> Result<Termination> {
        io.write_all(b"+").await.map_err(lost)?;
        // The OK response itself still needs a checksum and a final ACK.
        let ack = request(io, true, "QStartNoAckMode").await? != b"OK";
        // LLVM debugserver RNBRemote::HandlePacket_A parses both fields in base ten.
        let (dir, _) = exe.rsplit_once('/').ok_or_else(invalid)?;
        let cwd = if dir.is_empty() { "/" } else { dir };
        require_ok(io, ack, &format!("QSetWorkingDir:{}", hex(cwd.as_bytes()))).await?;
        for pair in env {
            if pair.split_once('=').is_none_or(|(k, _)| k.is_empty()) || pair.len() > MAX_PACKET / 2
            {
                return Err(DeviceError::invalid("use KEY=VALUE for launch variables"));
            }
            require_ok(
                io,
                ack,
                &format!("QEnvironmentHexEncoded:{}", hex(pair.as_bytes())),
            )
            .await?;
        }
        let mut launch = String::from("A");

        for (i, arg) in std::iter::once(exe)
            .chain(args.iter().map(String::as_str))
            .enumerate()
        {
            let encoded = hex(arg.as_bytes());
            if i > 0 {
                launch.push(',');
            }
            write!(launch, "{},{i},{encoded}", encoded.len()).map_err(|_| invalid())?;
            if launch.len() > MAX_PACKET {
                return Err(DeviceError::invalid("too many launch arguments"));
            }
        }
        require_ok(io, ack, &launch).await?;
        require_ok(io, ack, "qLaunchSuccess").await?;
        let initial = request(io, ack, "?").await?;
        let mut body = initial;
        for i in 0..MAX_EVENTS {
            if let Some(data) = body.strip_prefix(b"O") {
                output(&String::from_utf8_lossy(&decode(data)?))?;
            } else {
                let (kind, code) = stop(&body)?;
                match kind {
                    b'W' => {
                        return Ok(Termination {
                            exit_code: Some(code),
                            ..Termination::default()
                        });
                    }
                    b'T' | b'S' if i == 0 && matches!(code, 0 | 5 | 17 | 19) => {
                        send(io, ack, "c").await?;
                    }
                    _ => {
                        return Ok(crash(io, ack, kind, code, &body).await);
                    }
                }
            }
            body = receive(io, ack).await?;
        }
        Err(invalid())
    }

    async fn crash(
        io: &mut dyn ReadWrite,
        ack: bool,
        kind: u8,
        code: u8,
        body: &[u8],
    ) -> Termination {
        let mut result = Termination {
            signal: Some(code),
            ..Termination::default()
        };
        if kind != b'X' {
            let _cleanup = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                trace(io, ack, &mut result, body),
            )
            .await;
        }
        result
    }
    /// Launches a signed app and streams its output until exit or a stop signal.
    ///
    /// # Errors
    /// Reports malformed replies, refused launches, disconnection or a deadline.
    pub async fn run(
        io: &mut dyn ReadWrite,
        exe: &str,
        args: &[String],
        env: &[String],
        limit: std::time::Duration,
        output: impl FnMut(&str) -> Result<()>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Option<Termination>> {
        let result = tokio::select! {
            result=crate::session::within(limit,execute(io,exe,args,env,output))=>result.map(Some),
            ()=cancel=>Ok(None),
        };
        if !matches!(&result,Ok(Some(t)) if t.exit_code.is_some()) {
            let _cleanup = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                io.write_all(b"\x03$k#6b"),
            )
            .await;
        }
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Duration;
        use tokio::net::UnixStream;
        #[test]
        fn encoding_and_hostile_replies() {
            let frame = packet(b"$#}*").unwrap();
            assert_eq!(expand(&frame[1..frame.len() - 3]).unwrap(), b"$#}*");
            assert_eq!(expand(b"a* ").unwrap(), b"aaaa");
            for data in [b"}".as_slice(), b"*!", b"x*\0"] {
                assert!(expand(data).is_err());
            }
            assert!(expand(&b"a*~".repeat(11000)).is_err());
            assert_eq!(stop(b"X0b").unwrap(), (b'X', 11));
            assert_eq!(stop(b"S05").unwrap(), (b'S', 5));
            assert!(stop(b"T0").is_err());
            assert!(stop(b"Wff").is_ok());
            assert!(stop(b"W+0").is_err());
        }
        async fn exchange(server: &mut UnixStream, expected: &[u8], reply: &[u8]) {
            assert_eq!(receive(server, true).await.unwrap(), expected);
            server.write_all(&packet(reply).unwrap()).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), b'+');
        }
        #[tokio::test]
        async fn launch_output_exit_and_crash() {
            test_exit(true).await;
            test_exit(false).await;
        }
        async fn server_exit(mut server: UnixStream, crash: bool) {
            assert_eq!(server.read_u8().await.unwrap(), b'+');
            exchange(&mut server, b"QStartNoAckMode", b"").await;
            exchange(&mut server, b"QSetWorkingDir:2f", b"OK").await;
            exchange(&mut server, b"QEnvironmentHexEncoded:413d2324", b"OK").await;
            exchange(&mut server, b"A12,0,2f6170706c65", b"OK").await;
            exchange(&mut server, b"qLaunchSuccess", b"OK").await;
            exchange(&mut server, b"?", b"T05thread:1;").await;
            exchange(&mut server, b"c", b"O4869").await;
            let terminal = if crash {
                b"T0bthread:ab;20:0010000000000000;".as_slice()
            } else {
                b"W07"
            };
            server.write_all(&packet(terminal).unwrap()).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), b'+');
            if !crash {
                return;
            }
            exchange(&mut server, b"QThreadSuffixSupported", b"OK").await;
            for id in 29..=31 {
                exchange(
                    &mut server,
                    format!("p{id:x};thread:ab;").as_bytes(),
                    b"0010000000000000",
                )
                .await;
            }
            exchange(
                &mut server,
                b"m1000,10",
                b"00000000000000000020000000000000",
            )
            .await;
        }
        async fn test_exit(crash: bool) {
            let (mut client, server) = UnixStream::pair().unwrap();
            let stub = server_exit(server, crash);
            let mut output = String::new();
            let env = ["A=#$".into()];
            let work = run(
                &mut client,
                "/apple",
                &[],
                &env,
                Duration::from_secs(3),
                |s| {
                    output.push_str(s);
                    Ok(())
                },
                std::future::pending(),
            );
            let (result, ()) = tokio::join!(work, stub);
            assert_eq!(output, "Hi");
            let end = result.unwrap().unwrap();
            if crash {
                assert_eq!(end.signal, Some(11));
                assert_eq!(end.frames, ["0x1000", "0x2000"]);
            } else {
                assert_eq!(end.exit_code, Some(7));
            }
        }
        async fn no_ack_server(mut server: UnixStream) {
            assert_eq!(server.read_u8().await.unwrap(), b'+');
            exchange(&mut server, b"QStartNoAckMode", b"OK").await;
            for command in [
                "QSetWorkingDir:2f",
                "A12,0,2f6170706c65",
                "qLaunchSuccess",
                "?",
            ] {
                assert_eq!(
                    receive(&mut server, false).await.unwrap(),
                    command.as_bytes()
                );
                let reply = if command == "?" {
                    b"$W00#00".as_slice()
                } else {
                    b"$OK#00"
                };
                server.write_all(reply).await.unwrap();
            }
        }
        #[tokio::test]
        async fn debugserver_no_ack_transition() {
            let (mut client, server) = UnixStream::pair().unwrap();
            let stub = no_ack_server(server);
            let work = execute(&mut client, "/apple", &[], &[], |_| Ok(()));
            let (result, ()) = tokio::join!(work, stub);
            assert_eq!(result.unwrap().exit_code, Some(0));
        }
        #[tokio::test]
        async fn negative_ack_retry_and_disconnect() {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            server.write_all(b"-+$OK#00$OK#9a").await.unwrap();
            assert_eq!(request(&mut client, true, "?").await.unwrap(), b"OK");
            let mut bytes = [0; 12];
            server.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"$?#3f$?#3f-+");
            server.write_all(b"$OK#00$OK#00$OK#00").await.unwrap();
            assert!(receive(&mut client, true).await.is_err());
            drop(server);
            assert!(receive(&mut client, true).await.is_err());
        }
    }
}
pub use rsp::{Termination, run};

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use crate::version::OsVersion;
use idevice::ReadWrite;
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub(crate) type Socket = Box<dyn ReadWrite>;
pub(crate) fn disconnected(_: std::io::Error) -> DeviceError {
    DeviceError::new(ErrorCode::ConnectionLost, "the device connection closed")
}

pub(crate) async fn service(
    session: &mut Session,
    legacy: &str,
    secure: &str,
    remote: &str,
) -> Result<Socket> {
    session.require_version(OsVersion::new(11, 0), "developer services")?;
    let version = session.version().major();
    let socket = match version {
        17.. => session.raw_tunnel_service(remote).await,
        _ => session
            .raw_service(if version >= 14 { secure } else { legacy })
            .await
            .and_then(|device| {
                device
                    .get_socket()
                    .ok_or_else(|| DeviceError::protocol("missing service socket"))
            }),
    };
    socket.map_err(|e| {
        if e.code() == ErrorCode::ServiceUnavailable {
            e.with_hint("enable Developer Mode and run `xdev-device image ensure`")
        } else {
            e
        }
    })
}

/// Opens the device's debug server for one client.
///
/// # Errors
/// The service requires pairing and a mounted developer image.
pub async fn connect(session: &mut Session) -> Result<Box<dyn ReadWrite>> {
    session.require_version(OsVersion::new(11, 0), "device debugging")?;
    service(
        session,
        "com.apple.debugserver",
        "com.apple.debugserver.DVTSecureSocketProxy",
        "com.apple.internal.dt.remote.debugproxy",
    )
    .await
}

/// Relays one LLDB connection until either endpoint closes.
///
/// # Errors
/// Fails on a public listener or an I/O error.
pub async fn forward(listener: &TcpListener, device: &mut dyn ReadWrite) -> Result<()> {
    if !listener
        .local_addr()
        .map_err(disconnected)?
        .ip()
        .is_loopback()
    {
        return Err(DeviceError::invalid("LLDB must connect through loopback"));
    }
    let (mut client, _) = listener.accept().await.map_err(disconnected)?;
    let (mut cr, mut cw) = client.split();
    let (mut dr, mut dw) = tokio::io::split(device);
    tokio::select! {
        r=tokio::io::copy(&mut cr,&mut dw)=>r,
        r=tokio::io::copy(&mut dr,&mut cw)=>r,
    }
    .map_err(disconnected)?;
    Ok(())
}

pub(crate) async fn exchange(io: &mut dyn ReadWrite, request: &Value) -> Result<Dictionary> {
    let mut data = Vec::new();
    request
        .to_writer_binary(&mut data)
        .map_err(|_| DeviceError::invalid("invalid service request"))?;
    io.write_u32(u32::try_from(data.len()).map_err(|_| DeviceError::invalid("request too large"))?)
        .await
        .map_err(disconnected)?;
    io.write_all(&data).await.map_err(disconnected)?;
    let size = io.read_u32().await.map_err(disconnected)?;
    if size > 16 * 1024 * 1024 {
        return Err(DeviceError::protocol("service reply too large"));
    }
    let mut bytes = vec![0; size as usize];
    io.read_exact(&mut bytes).await.map_err(disconnected)?;
    let dict = Value::from_reader(std::io::Cursor::new(bytes))
        .ok()
        .and_then(Value::into_dictionary)
        .ok_or_else(|| DeviceError::protocol("invalid service reply"))?;
    if dict.contains_key("Error") {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "the device refused the request",
        ));
    }
    Ok(dict)
}

/// Installed application metadata needed to launch a development build.
#[derive(Debug, Clone, serde::Serialize)]
pub struct App {
    pub bundle: String,
    pub path: String,
    pub executable: String,
    #[serde(skip)]
    pub(crate) container: String,
}
impl App {
    #[must_use]
    pub fn binary(&self) -> String {
        format!("{}/{}", self.path, self.executable)
    }
}

fn safe(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4096
        && !s.contains("://")
        && !s.contains(['`', '"', '\\'])
        && !s.chars().any(char::is_control)
        && !s.split('/').any(|p| p == "..")
}

fn app(bundle: String, v: &Value) -> Option<App> {
    let d = v.as_dictionary()?;
    let path = d.get("Path")?.as_string()?;
    let executable = d.get("CFBundleExecutable")?.as_string()?;
    if !path.starts_with('/')
        || !safe(path)
        || !safe(executable)
        || executable.contains('/')
        || !safe(&bundle)
    {
        return None;
    }
    Some(App {
        bundle,
        path: path.into(),
        executable: executable.into(),
        container: d
            .get("Container")
            .and_then(Value::as_string)
            .unwrap_or_default()
            .into(),
    })
}

/// Looks up user apps through the installation proxy.
///
/// # Errors
/// Fails if the device refuses lookup or sends malformed metadata.
pub async fn apps(session: &mut Session) -> Result<Vec<App>> {
    let mut socket = session
        .raw_service("com.apple.mobile.installation_proxy")
        .await?
        .get_socket()
        .ok_or_else(|| DeviceError::protocol("missing installation proxy socket"))?;
    let attrs = [
        "Path",
        "Container",
        "CFBundleExecutable",
        "CFBundleIdentifier",
    ]
    .map(Value::from);
    let request = dict([
        ("Command", "Lookup".into()),
        (
            "ClientOptions",
            dict([
                ("ApplicationType", "User".into()),
                ("ReturnAttributes", Value::Array(attrs.into())),
            ]),
        ),
    ]);
    let mut reply = within(session.timeout(), exchange(&mut *socket, &request)).await?;
    let records = reply
        .remove("LookupResult")
        .and_then(Value::into_dictionary)
        .filter(|d| d.len() <= 16384)
        .ok_or_else(|| DeviceError::protocol("invalid application list"))?;
    Ok(records
        .into_iter()
        .filter_map(|(k, v)| app(k, &v))
        .collect())
}

/// Resolves a running app by process ID, executable name or bundle identifier.
///
/// # Errors
/// Fails on missing or ambiguous matches.
pub async fn resolve(session: &mut Session, apps: &[App], wanted: &str) -> Result<(App, u32)> {
    let (name, pid) = crate::xctest::process(session, apps, wanted).await?;
    let mut matches = apps.iter().filter(|a| {
        a.executable == name && (a.bundle == wanted || name == wanted || pid.to_string() == wanted)
    });
    let found = matches
        .next()
        .ok_or_else(|| DeviceError::invalid("no matching user app is running"))?;
    if matches.next().is_some() {
        return Err(DeviceError::invalid("multiple apps match this process"));
    }
    Ok((found.clone(), pid))
}

/// Creates LLDB commands without embedding a script interpreter.
///
/// # Errors
/// Refuses paths containing LLDB command substitutions or line breaks.
pub fn commands(app: &App, local: &str, port: u16, pid: Option<u32>) -> Result<Vec<String>> {
    let remote = app.binary();
    if !safe(local) || !safe(&remote) || local.starts_with('-') || port == 0 {
        return Err(DeviceError::invalid("invalid LLDB target or port"));
    }
    // LLVM CommandObjectTarget::DoExecute can transfer a file when both
    // positional and --remote-file arguments are present. Map images locally.
    let create = if pid.is_some() {
        format!("target create \"{local}\"")
    } else {
        format!("target create --remote-file \"{remote}\"")
    };
    Ok(vec![
        "platform select remote-ios".into(),
        create,
        format!("target modules search-paths add \"{remote}\" \"{local}\""),
        "settings set target.inherit-env false".into(),
        format!("process connect connect://127.0.0.1:{port}"),
        pid.map_or_else(
            || "process launch".into(),
            |p| format!("process attach --pid {p}"),
        ),
    ])
}

pub(crate) fn dict<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Dictionary(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// Suppresses diagnostic lines that look like credentials or URLs.
#[must_use]
pub fn diagnostic(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if line.split_whitespace().any(|s| {
        s.len() > 80
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    }) {
        return "[redacted]".into();
    }
    if [
        "://",
        "password",
        "token",
        "secret",
        "authorization",
        "cookie",
        "private key",
        "sessionid",
        "session_id",
        "session id",
        "sessionidentifier",
        "xctestsession",
        "api_key",
        "api-key",
        "passcode",
        "credential",
        "provision",
        "bearer ",
        "apple id",
        "2fa",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        return "[redacted]".into();
    }
    line.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(16384)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn fake_lldb() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (mut device, mut server) = tokio::net::UnixStream::pair().unwrap();
        let test = async {
            let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            client.write_all(b"$?#3f").await.unwrap();
            let mut request = [0; 5];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"$?#3f");
            server.write_all(b"+$OK#9a").await.unwrap();
            let mut response = [0; 7];
            client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"+$OK#9a");
        };
        let (result, ()) = tokio::join!(forward(&listener, &mut device), test);
        result.unwrap();
    }
    #[test]
    fn lldb_command_injection() {
        let app = App {
            bundle: "app".into(),
            path: "/Test.app".into(),
            executable: "Test".into(),
            container: String::new(),
        };
        for local in ["\nquit", "`substitution`", "-o", "a\"b"] {
            assert!(commands(&app, local, 42, None).is_err());
        }
        let lines = commands(&app, "/tmp/local executable", 42, Some(123)).unwrap();
        assert_eq!(lines[5], "process attach --pid 123");
        assert_eq!(lines[1], r#"target create "/tmp/local executable""#);
        assert_eq!(
            lines[2],
            r#"target modules search-paths add "/Test.app/Test" "/tmp/local executable""#
        );
        let launch = commands(&app, "/tmp/Test", 42, None).unwrap();
        assert_eq!(launch[1], r#"target create --remote-file "/Test.app/Test""#);
        assert_eq!(launch[3], "settings set target.inherit-env false");
        assert_eq!(launch[4], "process connect connect://127.0.0.1:42");
        assert_eq!(launch[5], "process launch");

        assert_eq!(diagnostic("token hidden"), "[redacted]");
    }
}

/// Legacy developer-image services. Tested against offline peers only.
pub mod legacy {
    use super::{DeviceError, Result, Session, Socket, Value, disconnected, safe};
    use crate::session::within;
    use idevice::ReadWrite;
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

    const LIMIT: usize = 4 * 1024 * 1024;
    const SYMBOLS: &str = "com.apple.dt.fetchsymbols";
    fn malformed() -> DeviceError {
        DeviceError::protocol("invalid developer image response")
    }
    async fn open(session: &mut Session, name: &str) -> Result<Socket> {
        session
            .raw_service(name)
            .await
            .map_err(|e| {
                e.with_hint("check that the service is available and run xdev-device image ensure")
            })?
            .get_socket()
            .ok_or_else(malformed)
    }
    fn names(v: Value, apps: bool) -> Result<Vec<String>> {
        let d = v.into_dictionary().ok_or_else(malformed)?;
        let list: Vec<String> = if apps {
            d.into_iter().map(|(k, _)| k).collect()
        } else {
            d.get("files")
                .and_then(Value::as_array)
                .ok_or_else(malformed)?
                .iter()
                .map(|v| v.as_string().map(str::to_owned).ok_or_else(malformed))
                .collect::<Result<_>>()?
        };
        if list.len() > 32768
            || list.iter().any(|s| {
                !safe(s)
                    || s.contains("://")
                    || (apps
                        && !s
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
            })
        {
            return Err(malformed());
        }
        Ok(list)
    }
    async fn applist(io: &mut dyn ReadWrite) -> Result<Vec<String>> {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        for _ in 0..LIMIT {
            let n = io.read(&mut buf).await.map_err(disconnected)?;
            if n == 0 || bytes.len().saturating_add(n) > LIMIT {
                return Err(malformed());
            }
            let start = bytes.len().saturating_sub(7);
            bytes.extend_from_slice(buf.get(..n).ok_or_else(malformed)?);
            if bytes
                .get(start..)
                .ok_or_else(malformed)?
                .windows(8)
                .any(|b| b == b"</plist>")
            {
                return names(
                    Value::from_reader_xml(bytes.as_slice()).map_err(|_| malformed())?,
                    true,
                );
            }
        }
        Err(malformed())
    }
    /// Lists bundle IDs reported by debugserver.
    ///
    /// # Errors
    /// Returns an error if the service is absent or its XML is invalid.
    pub async fn bundles(session: &mut Session) -> Result<Vec<String>> {
        let mut io = open(
            session,
            "com.apple.debugserver.DVTSecureSocketProxy.applist",
        )
        .await?;
        within(session.timeout(), applist(&mut *io)).await
    }

    async fn command(io: &mut dyn ReadWrite, op: u32) -> Result<()> {
        io.write_u32(op).await.map_err(disconnected)?;
        if io.read_u32().await.map_err(disconnected)? != op {
            return Err(malformed());
        }
        Ok(())
    }
    async fn list(io: &mut dyn ReadWrite) -> Result<Vec<String>> {
        command(io, 0x3030_3030).await?;
        let len = io.read_u32().await.map_err(disconnected)? as usize;
        if len > LIMIT {
            return Err(malformed());
        }
        let mut data = vec![0; len];
        io.read_exact(&mut data).await.map_err(disconnected)?;
        names(
            Value::from_reader(std::io::Cursor::new(data)).map_err(|_| malformed())?,
            false,
        )
    }
    /// Lists symbol paths in device index order.
    ///
    /// # Errors
    /// Returns an error on refusal, timeout or an invalid list.
    pub async fn symbols(session: &mut Session) -> Result<Vec<String>> {
        let mut io = open(session, SYMBOLS).await?;
        within(session.timeout(), list(&mut *io)).await
    }
    async fn fetch(
        io: &mut dyn ReadWrite,
        index: u32,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<u64> {
        command(io, 1).await?;
        io.write_u32(index).await.map_err(disconnected)?;
        let size = io.read_u64().await.map_err(disconnected)?;
        if !(1..=16 * 1024 * 1024 * 1024u64).contains(&size) {
            return Err(malformed());
        }
        let copied = tokio::io::copy(&mut io.take(size), out)
            .await
            .map_err(|_| DeviceError::protocol("symbol transfer failed"))?;
        if copied != size {
            return Err(malformed());
        }
        out.flush().await.map_err(|_| {
            DeviceError::new(
                crate::error::ErrorCode::LocalIo,
                "could not write symbol file",
            )
        })?;
        Ok(size)
    }
    /// Streams a selected symbol file. The caller owns the output destination.
    ///
    /// # Errors
    /// Rejects a partial transfer or a file larger than 16 GiB.
    pub async fn download(
        session: &mut Session,
        index: u32,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<u64> {
        let mut io = open(session, SYMBOLS).await?;
        within(
            std::time::Duration::from_mins(30),
            fetch(&mut *io, index, out),
        )
        .await
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::net::UnixStream;
        #[tokio::test]
        async fn developer_image_services() {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            peer.write_all(
                br#"<plist version="1.0"><dict><key>org.example</key><dict/></dict></plist>"#,
            )
            .await
            .unwrap();
            assert_eq!(applist(&mut client).await.unwrap(), ["org.example"]);
            let bytes=br#"<plist version="1.0"><dict><key>files</key><array><string>/cache</string></array></dict></plist>"#;
            peer.write_all(b"0000").await.unwrap();
            peer.write_u32(u32::try_from(bytes.len()).unwrap())
                .await
                .unwrap();
            peer.write_all(bytes).await.unwrap();
            assert_eq!(list(&mut client).await.unwrap(), ["/cache"]);
            assert_eq!(peer.read_u32().await.unwrap(), 0x3030_3030);
            peer.write_u32(1).await.unwrap();
            peer.write_u64(4).await.unwrap();
            peer.write_all(b"test").await.unwrap();
            let mut output = Vec::new();
            assert_eq!(fetch(&mut client, 5, &mut output).await.unwrap(), 4);
            assert_eq!(output, b"test");
            assert_eq!(peer.read_u64().await.unwrap(), 0x1_0000_0005);
            peer.write_u32(0).await.unwrap();
            assert!(list(&mut client).await.is_err());
            peer.write_u32(1).await.unwrap();
            peer.write_u64(u64::MAX).await.unwrap();
            assert!(fetch(&mut client, 0, &mut output).await.is_err());
            peer.write_u32(1).await.unwrap();
            peer.write_u64(100).await.unwrap();
            peer.shutdown().await.unwrap();
            assert!(fetch(&mut client, 0, &mut output).await.is_err());
        }
    }
}
