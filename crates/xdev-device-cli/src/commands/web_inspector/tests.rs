use super::{Command, Duration, Inspector, Value, bridge, json};
use clap::Parser;
use idevice::Idevice;
use plist::Dictionary;
use std::{io::Cursor, net::SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixStream},
    sync::watch,
};
use tokio_tungstenite::tungstenite::{Message, client};
use xdev_device::version::OsVersion;

#[derive(Parser)]
struct TestArgs {
    #[command(flatten)]
    web: Command,
}
#[test]
fn actions() {
    for args in [
        "list --watch",
        "list --watch --full-urls",
        "serve --full-urls",
        "eval --await PID:1.7 Promise.resolve(7)",
        "eval PID:1.7 21+21",
        "dom PID:1.7",
        "console PID:1.7 --network",
        "navigate PID:1.7 about:blank",
        "reload PID:1.7",
        "shell PID:1.7",
        "screenshot PID:1.7 --output page.png",
        "highlight PID:1.7",
        "launch about:blank",
        "serve --port 0",
        "inspect",
        "inspect PID:1.7 --port 9222",
    ] {
        assert!(
            TestArgs::try_parse_from(std::iter::once("web").chain(args.split_whitespace())).is_ok(),
            "{args}"
        );
    }
    assert!(TestArgs::try_parse_from(["web", "targets"]).is_err());
    assert!(TestArgs::try_parse_from(["web", "screenshot", "PID:1.7", "page.png"]).is_err());
    assert!(TestArgs::try_parse_from(["web", "screenshot", "PID:1.7"]).is_err());
}
async fn http(address: SocketAddr, path: &str, headers: &str) -> String {
    let mut tcp = TcpStream::connect(address).await.unwrap();
    tcp.write_all(format!("GET {path} HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    tcp.read_to_string(&mut reply).await.unwrap();
    reply
}
#[tokio::test]
async fn discovery_and_rebinding() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_, pages) = watch::channel(vec![]);
    let server = tokio::spawn(async move {
        for _ in 0..7 {
            let (tcp, _) = listener.accept().await.unwrap();
            assert!(
                bridge::handshake(tcp, &address.to_string(), &pages)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    });
    for path in ["/json", "/json/list", "/json/version"] {
        let result = http(address, path, &format!("Host: {address}")).await;
        assert!(result.starts_with("HTTP/1.1 200"));
    }
    assert!(
        http(
            address,
            "/json",
            &format!("Host: localhost:{}", address.port())
        )
        .await
        .starts_with("HTTP/1.1 200")
    );
    for headers in [
        "Host: evil.example".into(),
        format!("Host: {address}\r\nOrigin: https://evil.example\r\nUpgrade: websocket"),
        format!("Host: {address}\r\nHost: evil.example"),
    ] {
        assert!(
            http(address, "/webkit/PID:1.1", &headers)
                .await
                .starts_with("HTTP/1.1 403")
        );
    }
    server.await.unwrap();
}
async fn read(peer: &mut UnixStream, selector: &str) -> Dictionary {
    let mut body = vec![0; usize::try_from(peer.read_u32().await.unwrap()).unwrap()];
    peer.read_exact(&mut body).await.unwrap();
    let mut frame = plist::Value::from_reader(Cursor::new(body))
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert_eq!(frame["__selector"].as_string(), Some(selector));
    frame
        .remove("__argument")
        .unwrap()
        .into_dictionary()
        .unwrap()
}
async fn write(peer: &mut UnixStream, selector: &str, args: Value, data: Option<Value>) {
    let mut rpc = plist::to_value(&json!({"__selector":selector,"__argument":args})).unwrap();
    if let Some(data) = data {
        rpc.as_dictionary_mut()
            .unwrap()
            .get_mut("__argument")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert(
                "WIRMessageDataKey".into(),
                plist::Value::Data(data.to_string().into_bytes()),
            );
    }
    let mut body = vec![];
    rpc.to_writer_binary(&mut body).unwrap();
    peer.write_u32(u32::try_from(body.len()).unwrap())
        .await
        .unwrap();
    peer.write_all(&body).await.unwrap();
}
async fn peer(mut stream: UnixStream) {
    read(&mut stream, "_rpc_reportIdentifier:").await;
    read(&mut stream, "_rpc_getConnectedApplications:").await;
    write(
        &mut stream,
        "_rpc_reportConnectedApplicationList:",
        json!({"WIRApplicationDictionaryKey":{"PID:1":{"WIRApplicationIdentifierKey":"PID:1"}}}),
        None,
    )
    .await;
    read(&mut stream, "_rpc_forwardGetListing:").await;
    write(&mut stream,"_rpc_applicationSentListing:",json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":{"7":{"WIRPageIdentifierKey":7,"WIRTypeKey":"WIRTypeWebPage"}}}),None).await;
    let setup = read(&mut stream, "_rpc_forwardSocketSetup:").await;
    let args = json!({"WIRApplicationIdentifierKey":"PID:1","WIRDestinationKey":setup["WIRSenderKey"].as_string().unwrap()});
    let data = "_rpc_applicationSentData:";
    write(&mut stream,data,args.clone(),Some(json!({"method":"Target.targetCreated","params":{"targetInfo":{"targetId":"old","type":"page"}}}))).await;
    for (target, method) in [
        ("old", "Runtime.evaluate"),
        ("old", "Page.navigate"),
        ("new", "DOM.getDocument"),
    ] {
        let req = read(&mut stream, "_rpc_forwardSocketData:").await;
        let msg: Value =
            serde_json::from_slice(req["WIRSocketDataKey"].as_data().unwrap()).unwrap();
        assert_eq!(msg["params"]["targetId"], target);
        let inner: Value =
            serde_json::from_str(msg["params"]["message"].as_str().unwrap()).unwrap();
        if method == "Page.navigate" {
            assert_eq!(inner["method"], "Runtime.evaluate");
            assert_eq!(
                inner["params"]["expression"],
                "window.location.assign(\"about:blank\")"
            );
        } else {
            assert_eq!(inner["method"], method);
        }
        if target == "new" {
            break;
        }
        let reply = json!({"id":inner["id"],"result":{"result":{"type":"number","value":42}}});
        let wrapped = |v: Value| {
            Some(
                json!({"method":"Target.dispatchMessageFromTarget","params":{"targetId":target,"message":v.to_string()}}),
            )
        };
        write(&mut stream, data, args.clone(), wrapped(reply)).await;
        if method == "Runtime.evaluate" {
            write(&mut stream,data,args.clone(),wrapped(json!({"method":"Console.messageAdded","params":{"message":{"text":"ok","level":"log"}}}))).await;
        } else {
            write(&mut stream,data,args.clone(),Some(json!({"method":"Target.didCommitProvisionalTarget","params":{"oldTargetId":"old","newTargetId":"new"}}))).await;
        }
    }
    write(
        &mut stream,
        "_rpc_applicationSentListing:",
        json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":{}}),
        None,
    )
    .await;
}
fn debugger(address: SocketAddr, raw: bool) {
    let stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let path = if raw { "webkit" } else { "devtools/page" };
    let (mut ws, _) = client(format!("ws://{address}/{path}/PID:1.7"), stream).unwrap();
    let read = |ws: &mut tokio_tungstenite::tungstenite::WebSocket<std::net::TcpStream>| -> Value {
        serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
    };
    for (id, method) in [
        (18, "Overlay.setShowFPSCounter"),
        (19, "Overlay.setShowPaintRects"),
        (20, "Unknown.enable"),
        (21, "Runtime.evaluate"),
        (22, "Page.navigate"),
        (23, "DOM.getDocument"),
    ] {
        if raw && id <= 20 {
            continue;
        }
        let method = if raw && id == 22 {
            "Runtime.evaluate"
        } else {
            method
        };
        let params = if id == 18 {
            json!({"show":false})
        } else if id == 19 {
            json!({"result":false})
        } else if raw && id == 22 {
            super::navigation("about:blank")
        } else {
            json!({"expression":"6*7","url":"about:blank"})
        };
        ws.send(Message::text(
            json!({"id":id,"method":method,"params":params}).to_string(),
        ))
        .unwrap();
        let reply = read(&mut ws);
        assert_eq!(reply["id"], id);
        match id {
            18 | 19 => assert_eq!(reply["result"], json!({})),
            20 => assert_eq!(reply["error"]["code"], -32601),
            21 => {
                assert_eq!(reply["result"]["result"]["value"], 42);
                assert_eq!(read(&mut ws)["method"], "Console.messageAdded");
                if !raw {
                    assert_eq!(read(&mut ws)["method"], "Runtime.consoleAPICalled");
                }
            }
            22 => {
                assert_eq!(read(&mut ws)["method"], "Runtime.executionContextsCleared");
                if !raw {
                    assert_eq!(read(&mut ws)["method"], "DOM.documentUpdated");
                }
            }
            _ => assert_eq!(reply["error"]["code"], -32000),
        }
    }
}
#[tokio::test]
async fn websocket_to_webkit() {
    exercise(false).await;
    exercise(true).await;
}
async fn exercise(use_raw: bool) {
    let (a, b) = UnixStream::pair().unwrap();
    let task = tokio::spawn(peer(b));
    let mut inspector = Inspector::open(
        Idevice::new(Box::new(a), "test"),
        OsVersion::new(17, 4),
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let browser = tokio::task::spawn_blocking(move || debugger(address, use_raw));
    let (tcp, _) = listener.accept().await.unwrap();
    let (_, pages) = watch::channel(inspector.pages());
    assert_eq!(inspector.pages()[0].id, "PID:1.7");
    let (mut ws, id, raw) = bridge::handshake(tcp, &address.to_string(), &pages)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(raw, use_raw);
    tokio::time::timeout(
        Duration::from_secs(6),
        bridge::relay(&mut ws, &mut inspector, &id, raw),
    )
    .await
    .unwrap()
    .unwrap();
    browser.await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn rejects_web_origin_during_upgrade() {
    use tokio_tungstenite::tungstenite::{
        Error, client::IntoClientRequest, handshake::HandshakeError,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let browser = tokio::task::spawn_blocking(move || {
        let stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut req = format!("ws://{address}/devtools/page/PID:1.7")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("Origin", "https://evil.example".parse().unwrap());
        let response = client(req, stream);
        assert!(matches!(response,Err(HandshakeError::Failure(Error::Http(r))) if r.status()==403));
    });
    let (tcp, _) = listener.accept().await.unwrap();
    let (_, pages) = watch::channel(vec![]);
    assert!(
        bridge::handshake(tcp, &address.to_string(), &pages)
            .await
            .unwrap()
            .is_none()
    );
    browser.await.unwrap();
}
#[test]
fn terminal_controls() {
    assert_eq!(super::terminal("a\x1b[31m\tX\n\r"), "a�[31m\tX\n�");
}
#[tokio::test]
async fn debugger_explains_a_competing_inspector() {
    let (a, mut peer) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        read(&mut peer, "_rpc_reportIdentifier:").await;
        read(&mut peer, "_rpc_getConnectedApplications:").await;
        write(&mut peer, "_rpc_reportConnectedApplicationList:", json!({"WIRApplicationDictionaryKey":{"PID:1":{"WIRApplicationIdentifierKey":"PID:1"}}}), None).await;
        read(&mut peer, "_rpc_forwardGetListing:").await;
        write(&mut peer, "_rpc_applicationSentListing:", json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":{"7":{"WIRPageIdentifierKey":7,"WIRConnectionIdentifierKey":"other"}}}), None).await;
    });
    let mut inspector = Inspector::open(
        Idevice::new(Box::new(a), "test"),
        OsVersion::new(27, 2),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    task.await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let browser = tokio::task::spawn_blocking(move || {
        let stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (mut ws, _) = client(format!("ws://{address}/devtools/page/PID:1.7"), stream).unwrap();
        let msg: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(msg["method"], "Inspector.detached");
        assert!(
            msg["params"]["reason"]
                .as_str()
                .unwrap()
                .contains("another inspector")
        );
    });
    let (tcp, _) = listener.accept().await.unwrap();
    let (_, pages) = watch::channel(inspector.pages());
    let (mut ws, id, raw) = bridge::handshake(tcp, &address.to_string(), &pages)
        .await
        .unwrap()
        .unwrap();
    assert!(
        bridge::relay(&mut ws, &mut inspector, &id, raw)
            .await
            .is_err()
    );
    drop(ws);
    browser.await.unwrap();
}
#[test]
fn console_does_not_emit_private_urls_in_json() {
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = super::Context::new(
        xdev_device::session::ConnectOptions::usb(
            "/unused".into(),
            "test",
            "test",
            Duration::from_secs(2),
        ),
        super::Format::Json,
        false,
        &mut out,
        &mut err,
    );
    let url = "https://user:private@site/page?token=private#private";
    let event = json!({"method":"Console.messageAdded","params":{"message":{"url":url,"text":format!("opened {url}"),"parameters":[{"value":url}]}}});
    super::output::report(&ctx, &mut super::output::Network::default(), &event).unwrap();
    let message: Value = serde_json::from_slice(&out).unwrap();
    assert!(!message.to_string().contains("private"));
    assert_eq!(message["params"]["message"]["url"], "https://site/page");
}
#[tokio::test]
async fn inspect_selects_only_one_page_and_stops_when_it_closes() {
    let (a, mut peer) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        read(&mut peer, "_rpc_reportIdentifier:").await;
        read(&mut peer, "_rpc_getConnectedApplications:").await;
        write(&mut peer, "_rpc_reportConnectedApplicationList:", json!({"WIRApplicationDictionaryKey":{"PID:1":{"WIRApplicationIdentifierKey":"PID:1"}}}), None).await;
        read(&mut peer, "_rpc_forwardGetListing:").await;
        for pages in [json!({"7":{"WIRPageIdentifierKey":7}}), json!({})] {
            write(
                &mut peer,
                "_rpc_applicationSentListing:",
                json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":pages}),
                None,
            )
            .await;
        }
    });
    let inspector = Inspector::open(
        Idevice::new(Box::new(a), "test"),
        OsVersion::new(27, 2),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = super::Context::new(
        xdev_device::session::ConnectOptions::usb(
            "/unused".into(),
            "test",
            "test",
            Duration::from_secs(2),
        ),
        super::Format::Json,
        false,
        &mut out,
        &mut err,
    );
    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let cmd = TestArgs::try_parse_from(["web", "inspect"]).unwrap();
    let failure = super::execute(&ctx, cmd.web, inspector, bridge::Source::Adapter(rx))
        .await
        .unwrap_err();
    assert!(failure.message().contains("closed"), "{failure}");
    let payload: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(payload["id"], "PID:1.7");
    let url = payload["devtoolsFrontendUrl"].as_str().unwrap();
    assert!(url.starts_with("devtools://devtools/bundled/inspector.html?ws=127.0.0.1:"));
    assert!(url.ends_with("/devtools/page/PID:1.7"));
    task.await.unwrap();
}

#[tokio::test]
async fn inspect_requires_a_choice_when_multiple_pages_are_open() {
    let (a, mut peer) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        read(&mut peer, "_rpc_reportIdentifier:").await;
        read(&mut peer, "_rpc_getConnectedApplications:").await;
        write(&mut peer, "_rpc_reportConnectedApplicationList:", json!({"WIRApplicationDictionaryKey":{"PID:1":{"WIRApplicationIdentifierKey":"PID:1"}}}), None).await;
        read(&mut peer, "_rpc_forwardGetListing:").await;
        let pages = json!({"7":{"WIRPageIdentifierKey":7},"8":{"WIRPageIdentifierKey":8,"WIRConnectionIdentifierKey":"other"}});
        write(
            &mut peer,
            "_rpc_applicationSentListing:",
            json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":pages}),
            None,
        )
        .await;
    });
    let inspector = Inspector::open(
        Idevice::new(Box::new(a), "test"),
        OsVersion::new(27, 2),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    task.await.unwrap();
    let (mut out, mut err) = (vec![], vec![]);
    let ctx = super::Context::new(
        xdev_device::session::ConnectOptions::usb(
            "/unused".into(),
            "test",
            "test",
            Duration::from_secs(2),
        ),
        super::Format::Text,
        false,
        &mut out,
        &mut err,
    );
    assert!(super::choose(&ctx, &inspector, None).is_err());
    assert_eq!(
        super::choose(&ctx, &inspector, Some("PID:1.7")).unwrap(),
        "PID:1.7"
    );
    assert!(
        super::choose(&ctx, &inspector, Some("PID:1.8"))
            .unwrap_err()
            .message()
            .contains("another inspector")
    );
    assert!(super::choose(&ctx, &inspector, Some("PID:1.9")).is_err());
    let choices = String::from_utf8(err).unwrap();
    assert!(choices.contains("PID:1.7") && choices.contains("PID:1.8"));
    assert_eq!(out, [] as [u8; 0]);
}
