//! Only loopback `DevTools` and non-browser clients can reach the page sockets.
use super::{Context, DeviceError, Duration, Inspector, Result, Value, cdp, json};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_tungstenite::tungstenite::{
    Error, Message, WebSocket,
    handshake::{
        machine::TryParse,
        server::{Request, create_response, write_response},
    },
    protocol::{Role, WebSocketConfig},
};
use xdev_device::{session::Session, web_inspector::Page};

const LIMIT: usize = 8 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(5);
fn failed() -> DeviceError {
    DeviceError::protocol("Local debugger connection failed.")
}
pub(super) enum Source {
    Device(Box<Session>),
    #[cfg(test)]
    Adapter(tokio::sync::mpsc::Receiver<Inspector>),
}
impl Source {
    pub(super) fn require_automation(&self) -> Result<()> {
        match self {
            Self::Device(session) => session.require_version(
                xdev_device::version::OsVersion::new(13, 0),
                "Remote Automation",
            ),
            #[cfg(test)]
            Self::Adapter(_) => Ok(()),
        }
    }
    async fn connect(&mut self) -> Result<Inspector> {
        match self {
            Self::Device(session) => Inspector::connect(session).await,
            #[cfg(test)]
            Self::Adapter(rx) => rx.recv().await.ok_or_else(failed),
        }
    }
}
pub(super) async fn serve(
    ctx: &Context<'_>,
    session: Source,
    mut inspector: Inspector,
    port: u16,
    full_urls: bool,
    selected: Option<String>,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(|_| {
        DeviceError::invalid("Cannot bind the debugger port. Choose another --port.")
    })?;
    let address = listener.local_addr().map_err(|_| failed())?.to_string();
    let session = Arc::new(Mutex::new(session));
    let mut tasks = JoinSet::new();
    let (stop, stopping) = watch::channel(());
    let (tx, rx) = watch::channel(visible(&inspector, full_urls, selected.as_deref())?);
    if let Some(id) = &selected {
        let url = frontend(&address, id);
        ctx.emit(&json!({"devtoolsFrontendUrl":url,"id":id}), || {
            format!("Open in Chrome: {url}\nPress Ctrl-C to stop inspection.")
        })?;
    } else {
        let url = format!("http://{address}/json/list");
        ctx.emit(&json!({"discovery":url}), || {
            format!("Open {url} and copy a devtoolsFrontendUrl into Chrome.")
        })?;
    }

    for _ in 0..u32::MAX {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            result = inspector.ready() => {
                result?;
                inspector.next().await?;
                tx.send_replace(visible(&inspector, full_urls, selected.as_deref())?);
            }
            Some(done) = tasks.join_next() => {
                if let Ok(Err(error)) = done {
                    ctx.note(&format!("Debugger disconnected. {error}"))?;
                }
            }
            accepted = listener.accept(), if tasks.len() < 8 => {
                let (tcp, _) = accepted.map_err(|_| failed())?;
                tasks.spawn(connection(tcp, address.clone(), rx.clone(), Arc::clone(&session), stopping.clone()));
            }
        }
    }
    drop(stop);
    if timeout(WAIT, async { while tasks.join_next().await.is_some() {} })
        .await
        .is_err()
    {
        tasks.shutdown().await;
    }
    Ok(())
}
fn visible(inspector: &Inspector, full_urls: bool, selected: Option<&str>) -> Result<Vec<Page>> {
    let mut pages = inspector.list(full_urls);
    if let Some(id) = selected {
        pages.retain(|p| p.id == id);
        if pages.is_empty() {
            return Err(DeviceError::new(
                xdev_device::error::ErrorCode::ConnectionLost,
                "The inspected page closed. Open a tab and run web inspect again.",
            ));
        }
    }
    Ok(pages)
}

fn frontend(host: &str, id: &str) -> String {
    format!("devtools://devtools/bundled/inspector.html?ws={host}/devtools/page/{id}")
}

fn discovery(host: &str, pages: &[Page]) -> Value {
    Value::Array(pages.iter().map(|p|{
        let path=format!("{host}/devtools/page/{}",p.id);
        json!({"id":p.id,"type":"page","title":p.title,"url":p.url,"description":p.bundle_id,
            "webSocketDebuggerUrl":format!("ws://{path}"),
            "webKitDebuggerUrl":format!("ws://{host}/webkit/{}",p.id),
            "devtoolsFrontendUrl":frontend(host, &p.id)})
    }).collect())
}
fn trusted(req: &Request, host: &str) -> bool {
    let headers = req.headers();
    headers.get_all("host").iter().count() == 1
        && headers.get("host").is_some_and(|v| {
            v == host
                || host
                    .strip_prefix("127.0.0.1:")
                    .is_some_and(|port| v == format!("localhost:{port}").as_str())
        })
        && headers.get_all("origin").iter().count() <= 1
        && headers
            .get("origin")
            .is_none_or(|v| v == "devtools://devtools" || v == "chrome-devtools://devtools")
        && req.uri().authority().is_none()
}
async fn respond(tcp: &mut TcpStream, status: &str, body: Value) -> Result<()> {
    let text = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    tcp.write_all(response.as_bytes())
        .await
        .map_err(|_| failed())
}
pub(super) async fn handshake(
    mut tcp: TcpStream,
    host: &str,
    pages: &watch::Receiver<Vec<Page>>,
) -> Result<Option<(Socket, String, bool)>> {
    let mut bytes = Vec::new();
    let mut buf = [0; 2048];
    for _ in 0..16384 {
        let n = tcp.read(&mut buf).await.map_err(|_| failed())?;
        if n == 0 || bytes.len().saturating_add(n) > 16384 {
            return Err(failed());
        }
        bytes.extend_from_slice(buf.get(..n).ok_or_else(failed)?);
        if bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let (used, req) = Request::try_parse(&bytes)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    if used != bytes.len() || !trusted(&req, host) {
        respond(&mut tcp, "403 Forbidden", json!({})).await?;
        return Ok(None);
    }
    let path = req.uri().path().trim_end_matches('/');
    let body = match path {
        "/json" | "/json/list" => Some(discovery(host, &pages.borrow())),
        "/json/version" => Some(json!({"Browser":"WebKit/1.0","Protocol-Version":"1.3"})),
        _ => None,
    };
    if let Some(value) = body {
        respond(&mut tcp, "200 OK", value).await?;
        return Ok(None);
    }
    let raw = path.starts_with("/webkit/");
    let id = path
        .strip_prefix(if raw { "/webkit/" } else { "/devtools/page/" })
        .unwrap_or_default();
    if !pages.borrow().iter().any(|p| p.id == id) {
        respond(&mut tcp, "404 Not Found", json!({})).await?;
        return Ok(None);
    }
    let response = create_response(&req).map_err(|_| failed())?;
    let mut header = Vec::new();
    write_response(&mut header, &response).map_err(|_| failed())?;
    tcp.write_all(&header).await.map_err(|_| failed())?;
    let config = WebSocketConfig::default()
        .max_frame_size(Some(LIMIT))
        .max_message_size(Some(LIMIT))
        .max_write_buffer_size(LIMIT * 2);
    Ok(Some((
        WebSocket::from_raw_socket(Nonblocking(tcp), Role::Server, Some(config)),
        id.into(),
        raw,
    )))
}

// Preserve tungstenite's frame state across select! cancellations.
pub(super) struct Nonblocking(TcpStream);
impl Read for Nonblocking {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(b)
    }
}
impl Write for Nonblocking {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.try_write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
type Socket = WebSocket<Nonblocking>;
async fn receive(ws: &mut Socket) -> Result<Option<Value>> {
    for _ in 0..u32::MAX {
        match ws.read() {
            Ok(Message::Text(t)) => {
                return serde_json::from_str(&t).map(Some).map_err(|_| failed());
            }
            Ok(Message::Close(_)) => return Ok(None),
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                ws.get_ref().0.readable().await.map_err(|_| failed())?;
            }
            _ => return Err(failed()),
        }
    }
    Err(failed())
}
async fn send(ws: &mut Socket, value: &Value) -> Result<()> {
    let text = value.to_string();
    if text.len() > LIMIT {
        return Err(failed());
    }
    let mut result = ws.send(Message::text(text));
    while let Err(Error::Io(ref e)) = result {
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(failed());
        }
        ws.get_ref().0.writable().await.map_err(|_| failed())?;
        result = ws.flush();
    }
    result.map_err(|_| failed())
}
pub(super) async fn relay(
    ws: &mut Socket,
    client: &mut Inspector,
    page: &str,
    raw: bool,
) -> Result<()> {
    if let Err(error) = client.attach(page).await {
        let message = json!({"method":"Inspector.detached","params":{"reason":error.to_string()}});
        let _sent = timeout(WAIT, send(ws, &message)).await;
        return Err(error);
    }

    let mut state = cdp::Router::new(raw);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    for _ in 0..u32::MAX {
        let messages = tokio::select! {
            request = receive(ws) => {
                let Some(request) = request? else { break };
                state.submit(client, &request).await?
            }
            update = client.ready() => {
                if update.is_err() {
                    state.closed()
                } else {
                    match client.next().await {
                        Ok(Some(msg)) => state.route(client, msg).await?,
                        Ok(None) => continue,
                        Err(_) => state.closed(),
                    }
                }
            }
            _ = tick.tick() => state.expire(),
        };
        for value in messages {
            timeout(WAIT, send(ws, &value))
                .await
                .map_err(|_| failed())??;
        }
        if state.disconnected {
            break;
        }
    }
    Ok(())
}

async fn connection(
    tcp: TcpStream,
    host: String,
    pages: watch::Receiver<Vec<Page>>,
    session: Arc<Mutex<Source>>,
    mut stopping: watch::Receiver<()>,
) -> Result<()> {
    let Some((mut ws, id, raw)) = timeout(WAIT, handshake(tcp, &host, &pages))
        .await
        .map_err(|_| failed())??
    else {
        return Ok(());
    };
    let mut inspector = tokio::select! {
        _ = stopping.changed() => return Ok(()),
        result = Box::pin(async { session.lock().await.connect().await }) => result?,
    };
    let result = tokio::select! {
        _ = stopping.changed() => Ok(()),
        result = Box::pin(relay(&mut ws, &mut inspector, &id, raw)) => result,
    };
    let close = inspector.close().await;
    let _closing = ws.close(None);
    result.and(close)
}
