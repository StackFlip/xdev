//! `WebDriverAgent` on the user's own installed runner. No session identifiers are returned.
use super::dtx::{invalid, rejected};
use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use idevice::{
    Idevice, IdeviceError,
    pairing_file::PairingFile,
    provider::IdeviceProvider,
    wda::{WdaClient, WdaPorts},
};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub enum Action<'a> {
    Status,
    Screenshot,
    Source,
    Tap(&'a str),
    Press(&'a str),
    ListItems,
    Unlock,
    Find { strategy: &'a str, query: &'a str },
    Type(&'a str),
    Swipe([i64; 4]),
    WindowSize,
}
impl std::fmt::Debug for Action<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebDriverAgent request")
    }
}
pub enum Response {
    Json(Value),
    File(Vec<u8>),
}
impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebDriverAgent response")
    }
}

struct Limited(Arc<dyn IdeviceProvider>);
impl std::fmt::Debug for Limited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebDriverAgent connection")
    }
}
impl IdeviceProvider for Limited {
    fn label(&self) -> &'static str {
        "xdev-device"
    }
    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>> {
        Box::pin(async { Err(IdeviceError::InvalidHostID) })
    }
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>> {
        let provider = Arc::clone(&self.0);
        Box::pin(async move {
            let device = provider
                .connect(port)
                .await?
                .get_socket()
                .ok_or(IdeviceError::NoEstablishedConnection)?;
            let (client, relay) = tokio::io::duplex(65536);
            tokio::spawn(async move {
                drop(
                    tokio::time::timeout(Duration::from_secs(30), bounded_response(device, relay))
                        .await,
                );
            });
            Ok(Idevice::new(Box::new(client), "xdev-device"))
        })
    }
}

// WdaClient buffers responses without a size limit and adds Content-Length unchecked.
async fn bounded_response(
    device: crate::debugger::Socket,
    relay: tokio::io::DuplexStream,
) -> std::io::Result<()> {
    const MAX: u64 = 32 * 1024 * 1024;
    let (mut dr, mut dw) = tokio::io::split(device);
    let (mut cr, mut cw) = tokio::io::split(relay);
    let response = async {
        let mut headers = Vec::new();
        for _ in 0..16384 {
            headers.push(dr.read_u8().await?);
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        if !headers.ends_with(b"\r\n\r\n") {
            return Ok(());
        }
        for line in String::from_utf8_lossy(&headers).lines() {
            if let Some((key, v)) = line.split_once(':')
                && key.trim().eq_ignore_ascii_case("content-length")
                && v.trim().parse::<u64>().ok().is_none_or(|n| n > MAX)
            {
                return Ok(());
            }
        }
        cw.write_all(&headers).await?;
        tokio::io::copy(&mut dr.take(MAX), &mut cw).await?;
        Ok(())
    };
    tokio::select! {result=response=>result,result=tokio::io::copy(&mut cr,&mut dw)=>result.map(|_|())}
}

fn provider(session: &Session) -> Result<Arc<dyn IdeviceProvider>> {
    session.provider().cloned().ok_or_else(|| {
        DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "WebDriverAgent needs a usbmuxd connection",
        )
    })
}
fn checked(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 256
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(invalid());
    }
    Ok(())
}
async fn interact(client: &WdaClient<'_>, action: Action<'_>) -> Result<Value> {
    let ok = json!({"ok":true});
    match action {
        Action::Tap(name) => {
            let element = client
                .find_element("accessibility id", name, None)
                .await
                .map_err(|_| rejected())?;
            checked(&element)?;
            client.click(&element, None).await.map_err(|_| rejected())?;
        }
        Action::Press(name) => client
            .press_button(name, None)
            .await
            .map_err(|_| rejected())?,
        Action::Type(text) => client.send_keys(text, None).await.map_err(|_| rejected())?,
        Action::Swipe([x, y, end_x, end_y]) => client
            .swipe(x, y, end_x, end_y, 0.4, None)
            .await
            .map_err(|_| rejected())?,
        Action::WindowSize => {
            let size = client.window_size(None).await.map_err(|_| rejected())?;
            return Ok(
                json!({"width":size.get("width").and_then(Value::as_f64).ok_or_else(invalid)?,"height":size.get("height").and_then(Value::as_f64).ok_or_else(invalid)?}),
            );
        }
        Action::ListItems | Action::Find { .. } => {
            let (using, query) = match action {
                Action::Find { strategy, query } => (strategy, query),
                _ => ("predicate string", "visible == 1"),
            };
            let ids = client
                .find_elements(using, query, None)
                .await
                .map_err(|_| rejected())?;
            let mut labels = Vec::new();
            for id in ids.iter().take(100) {
                checked(id)?;
                let label = client
                    .element_attribute(id, "name", None)
                    .await
                    .map_err(|_| rejected())?;
                if let Some(text) = label.as_str() {
                    labels.push(crate::debugger::diagnostic(text));
                }
            }
            return Ok(json!({"items":labels,"matched":ids.len()}));
        }
        _ => return Err(invalid()),
    }
    Ok(ok)
}

async fn request(
    client: &mut WdaClient<'_>,
    action: Action<'_>,
    bundle: Option<&str>,
    limit: Duration,
) -> Result<Response> {
    match action {
        Action::Unlock => {
            client
                .unlock(None)
                .await
                .map_err(|_| rejected().with_hint("finish any passcode prompt on the device"))?;
            Ok(Response::Json(json!({"ok":true})))
        }
        Action::Status => {
            let status = client.status().await.map_err(|_| rejected())?;
            let value = status
                .get("value")
                .filter(|v| v.is_object())
                .ok_or_else(invalid)?;
            Ok(Response::Json(
                json!({"ready":value.get("ready").and_then(Value::as_bool).ok_or_else(invalid)?}),
            ))
        }
        Action::Screenshot => client
            .screenshot(None)
            .await
            .map(Response::File)
            .map_err(|_| rejected()),
        Action::Source => client
            .source(None)
            .await
            .map(|s| Response::File(s.into_bytes()))
            .map_err(|_| rejected()),
        _ => {
            let id = within(limit, client.start_session(bundle))
                .await
                .map_err(|_| rejected())?;
            checked(&id)?;
            let result = within(limit, interact(client, action)).await;
            within(Duration::from_secs(5), client.delete_session(&id))
                .await
                .map_err(|_| rejected())?;
            result.map(Response::Json)
        }
    }
}

/// Performs a check on the running agent's device port.
///
/// # Errors
/// Reports failure to connect or an invalid agent response.
pub async fn check(
    session: &Session,
    http: u16,
    action: Action<'_>,
    bundle: Option<&str>,
) -> Result<Response> {
    let provider = Limited(provider(session)?);
    let mut client = WdaClient::new(&provider)
        .with_ports(WdaPorts {
            http,
            ..WdaPorts::default()
        })
        .with_timeout(session.timeout());
    let simple = matches!(
        action,
        Action::Status | Action::Unlock | Action::Source | Action::Screenshot
    );
    if simple && bundle.is_some() {
        return Err(DeviceError::invalid(
            "--bundle needs a session action such as find or tap",
        ));
    }
    let work = request(&mut client, action, bundle, session.timeout());
    if simple {
        within(session.timeout(), work).await
    } else {
        Box::pin(work).await
    }
}

async fn bridge(
    listener: TcpListener,
    provider: Arc<dyn IdeviceProvider>,
    port: u16,
) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..1_000_000 {
        tokio::select! {
            result=listener.accept(),if tasks.len()<32=>{
                let (mut local,_)=result.map_err(crate::debugger::disconnected)?;
                let p=Arc::clone(&provider);
                tasks.spawn(async move{
                    if let Ok(Ok(device))=tokio::time::timeout(Duration::from_secs(10),p.connect(port)).await && let Some(mut remote)=device.get_socket(){
                        drop(tokio::time::timeout(Duration::from_secs(3600),tokio::io::copy_bidirectional(&mut local,&mut remote)).await);
                    }
                });
            }
            _=tasks.join_next(),if !tasks.is_empty()=>()
        }
    }
    Err(invalid())
}

/// Runs alongside the test session. Announces loopback ports after a successful status request.
///
/// # Errors
/// Returns a startup timeout, listener error, or failure to report the ports.
pub async fn serve(
    provider: Arc<dyn IdeviceProvider>,
    ports: WdaPorts,
    ready: impl FnOnce(u16, u16) -> Result<()>,
) -> Result<()> {
    let bounded = Limited(Arc::clone(&provider));
    let mut client = WdaClient::new(&bounded)
        .with_ports(ports)
        .with_timeout(Duration::from_secs(2));
    within(Duration::from_secs(90), async {
        for _ in 0..180 {
            if let Ok(Response::Json(v)) =
                request(&mut client, Action::Status, None, Duration::from_secs(2)).await
                && v.get("ready").and_then(Value::as_bool) == Some(true)
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(DeviceError::new(
            ErrorCode::Timeout,
            "WebDriverAgent did not become ready",
        ))
    })
    .await?;
    let http = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(crate::debugger::disconnected)?;
    let mjpeg = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(crate::debugger::disconnected)?;
    ready(
        http.local_addr()
            .map_err(crate::debugger::disconnected)?
            .port(),
        mjpeg
            .local_addr()
            .map_err(crate::debugger::disconnected)?
            .port(),
    )?;
    tokio::select! {r=bridge(http,Arc::clone(&provider),ports.http)=>r,r=bridge(mjpeg,provider,ports.mjpeg)=>r}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug)]
    struct Fake;
    impl IdeviceProvider for Fake {
        fn label(&self) -> &'static str {
            "fake"
        }
        fn get_pairing_file(
            &self,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>>
        {
            Box::pin(async { Err(IdeviceError::InvalidHostID) })
        }
        fn connect(
            &self,
            port: u16,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>>
        {
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(4096);
                tokio::spawn(status(server, port));
                Ok(Idevice::new(Box::new(client), "test"))
            })
        }
    }
    async fn status(mut server: tokio::io::DuplexStream, port: u16) {
        let mut headers = Vec::new();
        for _ in 0..1024 {
            headers.push(server.read_u8().await.unwrap());
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        if port == 8102 {
            return interaction(&headers, &mut server).await;
        }
        assert!(headers.starts_with(b"GET /status HTTP/1.1"));
        let body = if port == 9100 {
            "jpeg"
        } else {
            r#"{"value":{"ready":true,"sessionId":"private"}}"#
        };
        let len = if port == 8101 { usize::MAX } else { body.len() };
        server
            .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n{body}").as_bytes())
            .await
            .unwrap();
    }
    async fn interaction(headers: &[u8], server: &mut tokio::io::DuplexStream) {
        let text = std::str::from_utf8(headers).unwrap();
        let size = text
            .lines()
            .find_map(|s| s.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; size];
        server.read_exact(&mut body).await.unwrap();
        let reply = match text.split(" HTTP").next().unwrap() {
            "POST /session" => {
                let v: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["capabilities"]["alwaysMatch"]["bundleId"], "org.example");
                json!({"value":{"sessionId":"private"}})
            }
            "POST /session/private/elements" => {
                let v = serde_json::from_slice::<Value>(&body).unwrap();
                assert!(
                    v == json!({"using":"accessibility id","value":"login"})
                        || v == json!({"using":"predicate string","value":"visible == 1"})
                );

                json!({"value":[{"element-6066-11e4-a52e-4f735466cecf":"e1"}]})
            }
            "GET /session/private/element/e1/attribute/name" => json!({"value":"Sign in"}),
            "GET /source" => json!({"value":"<App/>"}),
            "GET /screenshot" => json!({"value":"iVBORw0KGgo="}),
            "GET /session/private/window/size" => json!({"value":{"width":375,"height":812}}),
            "POST /session/private/element" => json!({"value":{"ELEMENT":"e1"}}),
            "POST /session/private/element/e1/click"
            | "POST /session/private/wda/pressButton"
            | "POST /session/private/wda/keys"
            | "POST /session/private/wda/dragfromtoforduration"
            | "DELETE /session/private"
            | "POST /wda/unlock" => json!({"value":null}),
            _ => panic!(),
        }
        .to_string();
        server
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn query_and_standard_unlock() {
        let provider = Limited(Arc::new(Fake));
        let mut client = WdaClient::new(&provider).with_ports(WdaPorts {
            http: 8102,
            mjpeg: 9100,
        });
        let limit = Duration::from_secs(2);
        request(&mut client, Action::Unlock, None, limit)
            .await
            .unwrap();
        let action = Action::Find {
            strategy: "accessibility id",
            query: "login",
        };
        let Response::Json(result) = request(&mut client, action, Some("org.example"), limit)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(result, json!({"items":["Sign in"],"matched":1}));
    }
    #[tokio::test]
    async fn agent_http_routes() {
        let provider = Limited(Arc::new(Fake));
        for action in [
            Action::ListItems,
            Action::Tap("login"),
            Action::Press("home"),
            Action::Type("ok"),
            Action::Swipe([1, 2, 3, 4]),
            Action::WindowSize,
            Action::Source,
            Action::Screenshot,
        ] {
            let mut client = WdaClient::new(&provider).with_ports(WdaPorts {
                http: 8102,
                mjpeg: 9100,
            });
            let result = request(
                &mut client,
                action,
                Some("org.example"),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
            match result {
                Response::File(data) => assert!(data == b"<App/>" || data == b"\x89PNG\r\n\x1a\n"),
                Response::Json(v) => {
                    assert!(
                        v["ok"] == true || v["matched"] == 1 || v["height"].as_f64() == Some(812.0)
                    );
                }
            }
        }
    }
    async fn verify_port(port: u16, suffix: &str) {
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        conn.write_all(b"GET /status HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut body = String::new();
        conn.read_to_string(&mut body).await.unwrap();
        assert!(body.ends_with(suffix));
    }
    #[tokio::test]
    async fn both_ports_forward_and_close() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ready = move |http, mjpeg| tx.send((http, mjpeg)).map_err(|_| invalid());
        let work = serve(Arc::new(Fake), WdaPorts::default(), ready);
        let client = async {
            let (http, mjpeg) = rx.await.unwrap();
            verify_port(http, "}}").await;
            verify_port(mjpeg, "jpeg").await;
        };
        tokio::select! {r=work=>panic!("{r:?}"),()=client=>(),()=tokio::time::sleep(Duration::from_secs(3))=>panic!("forward timed out")}
    }
    #[tokio::test]
    async fn bounded_and_redacted_status() {
        let provider = Limited(Arc::new(Fake));
        let mut client = WdaClient::new(&provider);
        let Response::Json(status) =
            request(&mut client, Action::Status, None, Duration::from_secs(2))
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(status, json!({"ready":true}));
        let mut hostile = client.with_ports(WdaPorts {
            http: 8101,
            mjpeg: 9100,
        });
        assert!(
            request(&mut hostile, Action::Status, None, Duration::from_secs(2))
                .await
                .is_err()
        );
    }
}
