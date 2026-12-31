//! Optional live protocol check. Only the transport and iOS discovery are simulated.
use super::{Command, Context, Duration, Format, Inspector, Value, bridge, execute, json};
use clap::Parser;
use idevice::Idevice;
use plist::{Dictionary, Value as Plist};
use std::{
    io::{BufRead, BufReader, Cursor, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command as Process, Stdio},
    thread,
    time::Instant,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error, Message, WebSocket, client};
use xdev_device::{session::ConnectOptions, version::OsVersion};

const PAGE: &str = "PID:1.7";
const WAIT: Duration = Duration::from_secs(10);
type Socket = WebSocket<TcpStream>;
#[derive(Parser)]
struct Args {
    #[command(flatten)]
    command: Command,
}

struct Browser {
    process: Child,
    display: Child,
}
impl Drop for Browser {
    fn drop(&mut self) {
        let _killed = self.process.kill();
        let _done = self.process.wait();
        drop(self.display.stdin.take());
        let _exit = self.display.wait();
    }
}
#[expect(
    clippy::disallowed_methods,
    reason = "The opt-in test reads the executable path only at the MiniBrowser process boundary."
)]
fn start(home: &Path, port: u16, url: &str) -> Browser {
    let path = std::env::var_os("XDEV_TEST_MINIBROWSER").unwrap();
    let mut display = Process::new("xvfb-run")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .args([
            "-a",
            "sh",
            "-c",
            "echo \"$DISPLAY\"; echo \"$XAUTHORITY\"; read -r stop",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(display.stdout.take().unwrap()).lines();
    let screen = lines.next().unwrap().unwrap();
    let auth = lines.next().unwrap().unwrap();
    assert!(screen.starts_with(':') && !auth.is_empty());
    let process = Process::new(path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("DISPLAY", screen)
        .env("XAUTHORITY", auth)
        .env("GSETTINGS_BACKEND", "memory")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "x11")
        .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
        .env("WEBKIT_INSPECTOR_HTTP_SERVER", format!("127.0.0.1:{port}"))
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Browser { process, display }
}
fn local() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}
fn port() -> u16 {
    local().local_addr().unwrap().port()
}
fn site() -> (u16, mpsc::Sender<()>) {
    let listener = local();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (tx, rx) = mpsc::channel::<()>(1);
    thread::spawn(move || {
        while !rx.is_closed() {
            let Ok((mut tcp, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            tcp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut buf = [0; 4096];
            let Ok(n) = tcp.read(&mut buf) else { continue };
            let raw = String::from_utf8_lossy(&buf[..n]);
            let (ty, body) = if raw.starts_with("GET /body ") {
                ("text/plain", "sample-body")
            } else {
                (
                    "text/html",
                    r#"<!doctype html><title>GTK fixture</title>
<style>h1{color:rgb(11,22,33)}</style><h1 id="title">WebKit fixture</h1>
<script>
function fixture(a) {
    const b = a + 2;
    return b * 3;
}
</script>"#,
                )
            };
            let _sent = write!(
                tcp,
                "HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, tx)
}
fn get(port: u16, path: &str) -> Option<String> {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).ok()?;
    tcp.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(
        tcp,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut reply = String::new();
    tcp.take(65536).read_to_string(&mut reply).ok()?;
    Some(reply.split_once("\r\n\r\n")?.1.into())
}
fn discovery(port: u16) -> (String, String) {
    let now = Instant::now();
    while now.elapsed() < Duration::from_secs(30) {
        if let Some(html) = get(port, "/")
            && html.contains("GTK fixture")
        {
            let path = html
                .split_once("/socket/")
                .unwrap()
                .1
                .split_once('\'')
                .unwrap()
                .0;
            let url = html
                .split_once("class=\"targeturl\">")
                .unwrap()
                .1
                .split_once('<')
                .unwrap()
                .0;
            return (format!("/socket/{path}"), url.into());
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("MiniBrowser did not publish the fixture");
}
fn socket(port: u16, path: &str) -> Socket {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    client(format!("ws://127.0.0.1:{port}{path}"), stream)
        .unwrap()
        .0
}
fn read(stream: &mut UnixStream) -> Option<(String, Dictionary)> {
    let mut size = [0; 4];
    if let Err(e) = stream.read_exact(&mut size) {
        return matches!(
            e.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        )
        .then(|| (String::new(), Dictionary::new()));
    }
    let len = usize::try_from(u32::from_be_bytes(size)).unwrap();
    assert!(len <= 8 * 1024 * 1024);
    let mut bytes = vec![0; len];
    let poll = stream.read_timeout().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.read_exact(&mut bytes).unwrap();
    stream.set_read_timeout(poll).unwrap();
    let mut frame = Plist::from_reader(Cursor::new(bytes))
        .unwrap()
        .into_dictionary()
        .unwrap();
    Some((
        frame["__selector"].as_string().unwrap().into(),
        frame
            .remove("__argument")
            .unwrap()
            .into_dictionary()
            .unwrap(),
    ))
}
fn write(
    stream: &mut UnixStream,
    selector: &str,
    args: impl serde::Serialize,
    data: Option<&str>,
) -> bool {
    let mut frame = plist::to_value(&json!({"__selector":selector,"__argument":args})).unwrap();
    if let Some(text) = data {
        frame
            .as_dictionary_mut()
            .unwrap()
            .get_mut("__argument")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert(
                "WIRMessageDataKey".into(),
                Plist::Data(text.as_bytes().to_vec()),
            );
    }
    let mut bytes = vec![];
    frame.to_writer_binary(&mut bytes).unwrap();
    stream
        .write_all(&u32::try_from(bytes.len()).unwrap().to_be_bytes())
        .and_then(|()| stream.write_all(&bytes))
        .is_ok()
}
fn report_page(stream: &mut UnixStream, url: &str) {
    assert_eq!(read(stream).unwrap().0, "_rpc_reportIdentifier:");
    assert_eq!(read(stream).unwrap().0, "_rpc_getConnectedApplications:");
    write(
        stream,
        "_rpc_reportConnectedApplicationList:",
        json!({"WIRApplicationDictionaryKey":{"PID:1":{"WIRApplicationIdentifierKey":"PID:1","WIRApplicationNameKey":"MiniBrowser"}}}),
        None,
    );
    assert_eq!(read(stream).unwrap().0, "_rpc_forwardGetListing:");
    write(
        stream,
        "_rpc_applicationSentListing:",
        json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":{"7":{"WIRPageIdentifierKey":7,"WIRTitleKey":"GTK fixture","WIRURLKey":url,"WIRTypeKey":"WIRTypeWebPage"}}}),
        None,
    );
}
fn adapter(mut stream: UnixStream, port: u16) {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    let (path, url) = discovery(port);
    report_page(&mut stream, &url);
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .unwrap();
    let Some((selector, args)) = read(&mut stream) else {
        return;
    };
    assert_eq!(selector, "_rpc_forwardSocketSetup:");
    let args = json!({"WIRApplicationIdentifierKey":"PID:1","WIRDestinationKey":args["WIRSenderKey"].as_string().unwrap()});
    let mut ws = socket(port, &path);
    let poll = Some(Duration::from_millis(6));
    ws.get_ref().set_read_timeout(poll).unwrap();
    stream.set_read_timeout(poll).unwrap();
    let now = Instant::now();
    while now.elapsed() < Duration::from_secs(80) {
        let Some((selector, params)) = read(&mut stream) else {
            break;
        };
        if !selector.is_empty() {
            if selector == "_rpc_forwardDidClose:" {
                break;
            }
            assert_eq!(selector, "_rpc_forwardSocketData:");
            let data = std::str::from_utf8(params["WIRSocketDataKey"].as_data().unwrap()).unwrap();

            ws.send(Message::text(data.to_owned())).unwrap();
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                if !write(
                    &mut stream,
                    "_rpc_applicationSentData:",
                    args.clone(),
                    Some(&t),
                ) {
                    break;
                }
            }
            Err(Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => break,
        }
    }
    let _close = ws.close(None);
    ws.get_ref()
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let _ack = ws.read();
}
async fn open(port: u16) -> Inspector {
    connection(port).await.0
}
async fn connection(port: u16) -> (Inspector, tokio::sync::oneshot::Receiver<()>) {
    let (a, b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    thread::spawn(move || {
        adapter(b, port);
        let _done = tx.send(());
    });
    let stream = tokio::net::UnixStream::from_std(a).unwrap();
    let client = Inspector::open(
        Idevice::new(Box::new(stream), "test"),
        OsVersion::new(17, 4),
        WAIT,
    )
    .await
    .unwrap();
    (client, rx)
}
fn context<'a>(out: &'a mut Vec<u8>, err: &'a mut Vec<u8>) -> Context<'a> {
    Context::new(
        ConnectOptions::usb("/nonexistent/test-only".into(), "test-only", "test", WAIT),
        Format::Json,
        false,
        out,
        err,
    )
}
fn args(input: &[&str]) -> Command {
    Args::parse_from(std::iter::once("web").chain(input.iter().copied())).command
}
async fn cli(port: u16, input: &[&str]) -> super::Result<Value> {
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = context(&mut out, &mut err);
    let (_tx, rx) = mpsc::channel(1);
    let (client, closed) = connection(port).await;
    let result = execute(&ctx, args(input), client, bridge::Source::Adapter(rx)).await;
    tokio::time::timeout(WAIT, closed).await.unwrap().unwrap();
    result?;
    Ok(serde_json::from_slice(&out).unwrap())
}
#[tokio::test]
#[ignore = "needs WebKitGTK's MiniBrowser"]
async fn live_webkit() {
    let home = tempfile::tempdir().unwrap();
    let (site, _server) = site();
    let port = port();
    let url = format!("http://127.0.0.1:{site}/");
    let _browser = start(home.path(), port, &url);
    tokio::task::spawn_blocking(move || discovery(port))
        .await
        .unwrap();
    assert_eq!(cli(port, &["list"]).await.unwrap()[0]["url"], url);
    assert_eq!(
        cli(port, &["eval", PAGE, "6*7"]).await.unwrap()["value"],
        42
    );
    assert_eq!(
        cli(
            port,
            &["eval", PAGE, "--await", "Promise.resolve({a:[1,2]})"]
        )
        .await
        .unwrap()["value"],
        json!({"a":[1,2]})
    );
    let err = cli(port, &["eval", PAGE, "throw new Error('fixture')"])
        .await
        .unwrap_err();
    assert!(
        err.message().contains("fixture") && err.message().contains("stack"),
        "{err}"
    );
    assert!(
        cli(port, &["dom", PAGE]).await.unwrap()["value"]
            .as_str()
            .unwrap()
            .contains("WebKit fixture")
    );
    let file = home.path().join("page.png");
    cli(
        port,
        &["screenshot", PAGE, "--output", file.to_str().unwrap()],
    )
    .await
    .unwrap();
    assert!(file.metadata().unwrap().len() > 128);
    live_console(port).await;
    cli(port, &["reload", PAGE]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let next = format!("http://localhost:{site}/next");
    cli(port, &["navigate", PAGE, &next]).await.unwrap();
    let expected = next.clone();
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        while discovery(port).1 != expected {
            assert!(start.elapsed() < WAIT);
            thread::sleep(Duration::from_millis(80));
        }
    })
    .await
    .unwrap();
    assert_eq!(
        cli(port, &["eval", PAGE, "location.href"]).await.unwrap()["value"],
        next
    );
    live_serve(port, site).await;
}

async fn live_console(port: u16) {
    cli(port,&["eval",PAGE,"setTimeout(()=>{console.warn('fixture', 7, {foo:3});fetch('/body?private=1');throw new Error('uncaught-fixture')},600)"]).await.unwrap();
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = context(&mut out, &mut err);
    let (_tx, rx) = mpsc::channel(1);
    let (inspector, closed) = connection(port).await;
    let run = execute(
        &ctx,
        args(&["console", PAGE, "--network"]),
        inspector,
        bridge::Source::Adapter(rx),
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .is_err()
    );
    tokio::time::timeout(WAIT, closed).await.unwrap().unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("parameters") && text.contains("foo") && text.contains("uncaught-fixture"),
        "{text}"
    );
    let events: Vec<Value> = text
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert!(
        events.iter().any(|v| v["status"] == 200
            && v["url"].as_str().unwrap().ends_with("/body")
            && v["method"] == "GET"),
        "{text}"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
}
async fn live_serve(webkit: u16, site: u16) {
    let server = port();
    let (tx, rx) = mpsc::channel(1);
    tx.send(open(webkit).await).await.unwrap();
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = context(&mut out, &mut err);
    let handler = execute(
        &ctx,
        args(&["serve", "--port", &server.to_string()]),
        open(webkit).await,
        bridge::Source::Adapter(rx),
    );
    let client = tokio::task::spawn_blocking(move || {
        let now = Instant::now();
        while get(server, "/json/list").is_none() {
            assert!(now.elapsed() < WAIT);
            thread::sleep(Duration::from_millis(30));
        }
        let mut cdp = Cdp {
            ws: socket(server, "/devtools/page/PID:1.7"),
            id: 0,
            events: vec![],
        };
        cdp.setup();
        cdp.panels();
        cdp.debugger(site);
        cdp.network();
        cdp.navigation(site);
        cdp.ws.close(None).unwrap();
    });
    tokio::select! {
        result=handler=>panic!("Server stopped unexpectedly {result:?}"),
        done=client=>done.unwrap(),
    }
}
struct Cdp {
    ws: Socket,
    id: u32,
    events: Vec<Value>,
}
fn required(v: &Value, names: &str) {
    for key in names.split_whitespace() {
        assert!(v.get(key).is_some(), "missing {key} from {v}");
    }
}
impl Cdp {
    fn read(&mut self) -> Value {
        serde_json::from_str(self.ws.read().unwrap().to_text().unwrap()).unwrap()
    }
    fn call(&mut self, method: &str, params: impl serde::Serialize) -> Value {
        self.id += 1;
        self.ws
            .send(Message::text(
                json!({"method":method,"params":params,"id":self.id}).to_string(),
            ))
            .unwrap();
        for _ in 0..1024 {
            let msg = self.read();
            if msg["id"] == self.id {
                assert!(msg.get("error").is_none(), "{method} {msg}");
                return msg["result"].clone();
            }
            self.events.push(msg);
        }
        panic!("No response to {method}");
    }
    fn event(&mut self, method: &str) -> Value {
        for _ in 0..1024 {
            if let Some(index) = self.events.iter().position(|msg| msg["method"] == method) {
                return self.events.remove(index)["params"].clone();
            }
            let msg = self.read();
            self.events.push(msg);
        }
        panic!("Missing {method}");
    }
    fn setup(&mut self) {
        self.call(
            "Target.setAutoAttach",
            json!({"autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true}),
        );
        let info = self.call("Target.getTargetInfo", json!({}));
        required(
            &info["targetInfo"],
            "targetId type title url attached canAccessOpener",
        );
        self.call("Page.setLifecycleEventsEnabled", json!({"enabled":true}));
        self.call("Overlay.enable", json!({}));
        self.call("Overlay.setShowFPSCounter", json!({"show":false}));
        self.call("Overlay.setShowPaintRects", json!({"result":false}));
        self.call("DOM.enable", json!({}));
        self.call("Emulation.clearDeviceMetricsOverride", json!({}));
        self.call("Log.enable", json!({}));
        let history = self.call("Page.getNavigationHistory", json!({}));
        required(
            &history["entries"][0],
            "id url userTypedURL title transitionType",
        );
        let script = self.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source":"window.testBootstrap = 42;"}),
        );
        required(&script, "identifier");
    }
    fn panels(&mut self) {
        self.call("Page.enable", json!({}));
        self.call("Runtime.enable", json!({}));
        let ctx = self.event("Runtime.executionContextCreated");
        required(&ctx["context"], "id origin name uniqueId");
        let resources = self.call("Page.getResourceTree", json!({}));
        required(&resources["frameTree"], "frame resources");
        let tree = self.call("Page.getFrameTree", json!({}));
        required(
            &tree["frameTree"]["frame"],
            "id loaderId url securityOrigin mimeType domainAndRegistry secureContextType crossOriginIsolatedContextType gatedAPIFeatures",
        );
        let promise = self.call(
            "Runtime.evaluate",
            json!({"expression":"Promise.resolve([6,7])","awaitPromise":true,"returnByValue":true}),
        );
        assert_eq!(promise["result"]["value"], json!([6, 7]));
        self.call(
            "Runtime.evaluate",
            json!({"expression":"console.log('fixture')"}),
        );
        let log = self.event("Log.entryAdded");
        required(&log["entry"], "level source text timestamp");
        let object = self.call("Runtime.evaluate", json!({"expression":"({a:7})"}));
        let call=self.call("Runtime.callFunctionOn",json!({"objectId":object["result"]["objectId"],"functionDeclaration":"function(){return Promise.resolve(this.a)}","returnByValue":true,"awaitPromise":true}));
        assert_eq!(call["result"]["value"], 7, "{call}");
        let doc = self.call("DOM.getDocument", json!({}));
        required(
            &doc["root"],
            "nodeId backendNodeId nodeType nodeName localName nodeValue",
        );
        let node = self.call(
            "DOM.querySelector",
            json!({"nodeId":doc["root"]["nodeId"],"selector":"#title"}),
        );
        self.call("CSS.enable", json!({}));
        let css = self.call("CSS.getComputedStyleForNode", node.clone());
        assert!(
            css["computedStyle"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == "color" && item["value"] == "rgb(11, 22, 33)")
        );
        let styles = self.call("CSS.getMatchedStylesForNode", node);
        let rule = &styles["matchedCSSRules"][0]["rule"];
        required(rule, "selectorList origin style");
        required(&rule["style"], "cssProperties shorthandEntries");
    }
    fn debugger(&mut self, site: u16) {
        let reply = self.call("Debugger.enable", json!({"maxScriptsCacheSize":10_000_000}));
        required(&reply, "debuggerId");
        self.call("Debugger.setPauseOnExceptions", json!({"state":"none"}));
        self.call("Debugger.setAsyncCallStackDepth", json!({"maxDepth":32}));
        self.call("Debugger.setBreakpointsActive", json!({"active":true}));
        let script = self.event("Debugger.scriptParsed");
        required(
            &script,
            "scriptId url startLine startColumn endLine endColumn executionContextId hash buildId",
        );
        let bp = self.call(
            "Debugger.setBreakpointByUrl",
            json!({"url":format!("http://localhost:{site}/next"),"lineNumber":4}),
        );
        assert!(!bp["locations"].as_array().unwrap().is_empty(), "{bp}");
        self.call(
            "Runtime.evaluate",
            json!({"expression":"setTimeout(()=>fixture(5),50)"}),
        );
        let paused = self.event("Debugger.paused");
        let frame = &paused["callFrames"][0];
        required(
            frame,
            "callFrameId functionName location url scopeChain this",
        );
        let scope = &frame["scopeChain"][0];
        required(scope, "type object");
        let props = self.call(
            "Runtime.getProperties",
            json!({"objectId":scope["object"]["objectId"],"ownProperties":true}),
        );
        assert!(
            props["result"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "b"),
            "{props}"
        );
        let evaluated = self.call(
            "Debugger.evaluateOnCallFrame",
            json!({"callFrameId":frame["callFrameId"],"expression":"a","returnByValue":true}),
        );
        assert_eq!(evaluated["result"]["value"], 5, "{evaluated}");
        let source = self.call(
            "Debugger.getScriptSource",
            json!({"scriptId":frame["location"]["scriptId"]}),
        );
        assert!(source["scriptSource"].as_str().unwrap().contains("fixture"));
        self.call("Debugger.stepOver", json!({}));
        let step = self.event("Debugger.paused");
        assert_ne!(step["callFrames"][0]["location"], frame["location"]);
        self.call("Debugger.resume", json!({}));
        self.event("Debugger.resumed");
    }
    fn network(&mut self) {
        self.call("Network.enable", json!({"maxPostDataSize":65536}));
        self.call("Network.setCacheDisabled", json!({"cacheDisabled":false}));
        self.call("Runtime.evaluate",json!({"expression":"fetch('/body').then(r=>r.text())","awaitPromise":true,"returnByValue":true}));
        let req = self.event("Network.requestWillBeSent");
        required(
            &req,
            "requestId loaderId documentURL request timestamp wallTime initiator",
        );
        required(
            &req["request"],
            "url method headers initialPriority referrerPolicy",
        );
        let response = self.event("Network.responseReceived");
        required(
            &response,
            "requestId loaderId timestamp type response hasExtraInfo",
        );
        required(
            &response["response"],
            "url status statusText headers mimeType charset connectionReused connectionId encodedDataLength securityState",
        );
        let finished = self.event("Network.loadingFinished");
        let body = self.call(
            "Network.getResponseBody",
            json!({"requestId":finished["requestId"]}),
        );
        assert_eq!(body["body"], "sample-body");
    }
    fn navigation(&mut self, site: u16) {
        let url = format!("http://127.0.0.1:{site}/swapped");
        self.call(
            "Debugger.setBreakpointByUrl",
            json!({"url":url,"lineNumber":4}),
        );
        self.events.clear();
        self.call("Page.navigate", json!({"url":url}));
        let frame = self.event("Page.frameNavigated");
        required(&frame, "frame type");
        assert_eq!(frame["frame"]["url"], url);
        self.event("Runtime.executionContextsCleared");
        self.event("Page.loadEventFired");
        self.event("Page.lifecycleEvent");
        let boot = self.call(
            "Runtime.evaluate",
            json!({"expression":"window.testBootstrap"}),
        );
        assert_eq!(boot["result"]["value"], 42, "{boot}");
        let title = self.call("Runtime.evaluate", json!({"expression":"document.title"}));
        assert_eq!(title["result"]["value"], "GTK fixture");
        self.call(
            "Runtime.evaluate",
            json!({"expression":"setTimeout(()=>fixture(9),50)"}),
        );
        self.event("Debugger.paused");
        self.call("Debugger.resume", json!({}));
    }
}
