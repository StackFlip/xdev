use super::{DeviceError, Dictionary, Duration, ErrorCode, Inspector, OsVersion, Value, field};
use crate::fake::read_plist;
use idevice::Idevice;
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::UnixStream};

fn pair() -> (Idevice, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    (Idevice::new(Box::new(a), "test"), b)
}
fn binary(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    value.to_writer_binary(&mut bytes).unwrap();
    bytes
}
async fn write(peer: &mut UnixStream, v: &Value) {
    let bytes = binary(v);
    peer.write_u32(u32::try_from(bytes.len()).unwrap())
        .await
        .unwrap();
    peer.write_all(&bytes).await.unwrap();
}
async fn read(peer: &mut UnixStream, selector: &str) -> Dictionary {
    let mut frame = read_plist(peer).await.unwrap();
    assert_eq!(field(&frame, "__selector"), selector);
    frame
        .remove("__argument")
        .unwrap()
        .into_dictionary()
        .unwrap()
}
fn frame(selector: &str, args: impl serde::Serialize) -> Value {
    plist::to_value(&json!({"__selector":selector,"__argument":args})).unwrap()
}
async fn discover(peer: &mut UnixStream) {
    let report = read(peer, "_rpc_reportIdentifier:").await;
    let conn = field(&report, "WIRConnectionIdentifierKey");
    assert_eq!(conn.len(), 36);
    let request = read(peer, "_rpc_getConnectedApplications:").await;
    assert_eq!(request, report);

    let apps = frame(
        "_rpc_reportConnectedApplicationList:",
        json!({"WIRApplicationDictionaryKey":{
            "PID:2":{"WIRApplicationIdentifierKey":"PID:2","WIRHostApplicationIdentifierKey":"PID:1","WIRIsApplicationProxyKey":true},
            "PID:1":{"WIRApplicationIdentifierKey":"PID:1","WIRApplicationNameKey":"Safari","WIRApplicationBundleIdentifierKey":"com.apple.mobilesafari"}
        }}),
    );
    let bytes = binary(&apps);
    let (a, b) = bytes.split_at(19);
    for (key, data) in [("WIRPartialMessageKey", a), ("WIRFinalMessageKey", b)] {
        let mut d = Dictionary::new();
        d.insert(key.into(), Value::Data(data.into()));
        write(peer, &d.into()).await;
    }
    for _ in 0..2 {
        let request = read(peer, "_rpc_forwardGetListing:").await;
        assert_eq!(field(&request, "WIRConnectionIdentifierKey"), conn);
        let id = field(&request, "WIRApplicationIdentifierKey");
        let listing = if id == "PID:1" {
            json!({})
        } else {
            json!({"bad":false,"missing":{},"8":{"WIRPageIdentifierKey":8,"WIRTitleKey":"Test","WIRTypeKey":"WIRTypeWebPage","WIRURLKey":"https://me:secret@example.org/path?token=secret"}})
        };
        write(
            peer,
            &frame(
                "_rpc_applicationSentListing:",
                json!({"WIRApplicationIdentifierKey":id,"WIRListingKey":listing}),
            ),
        )
        .await;
    }
}
async fn message(peer: &mut UnixStream, sender: &str, msg: serde_json::Value) {
    let mut rpc = frame(
        "_rpc_applicationSentData:",
        json!({"WIRApplicationIdentifierKey":"PID:2","WIRDestinationKey":sender}),
    );
    rpc.as_dictionary_mut()
        .unwrap()
        .get_mut("__argument")
        .unwrap()
        .as_dictionary_mut()
        .unwrap()
        .insert(
            "WIRMessageDataKey".into(),
            Value::Data(msg.to_string().into_bytes()),
        );
    write(peer, &rpc).await;
}
async fn scripted(mut peer: UnixStream) {
    discover(&mut peer).await;
    let setup = read(&mut peer, "_rpc_forwardSocketSetup:").await;
    let sender = field(&setup, "WIRSenderKey");
    assert_eq!(field(&setup, "WIRApplicationIdentifierKey"), "PID:2");
    assert_eq!(
        setup
            .get("WIRPageIdentifierKey")
            .unwrap()
            .as_unsigned_integer(),
        Some(8)
    );
    for (target, provisional) in [("a", false), ("b", true)] {
        message(&mut peer,sender,json!({"method":"Target.targetCreated","params":{"targetInfo":{"targetId":target,"type":"page","isProvisional":provisional}}})).await;
    }
    for (target, method) in [
        ("a", "Runtime.evaluate"),
        ("a", "Page.navigate"),
        ("b", "Runtime.evaluate"),
    ] {
        let req = read(&mut peer, "_rpc_forwardSocketData:").await;
        assert_eq!(field(&req, "WIRSenderKey"), sender);
        let wire: serde_json::Value =
            serde_json::from_slice(req["WIRSocketDataKey"].as_data().unwrap()).unwrap();
        assert_eq!(wire["method"], "Target.sendMessageToTarget");
        assert_eq!(wire["params"]["targetId"], target);
        let inner: serde_json::Value =
            serde_json::from_str(wire["params"]["message"].as_str().unwrap()).unwrap();
        assert_eq!(inner["method"], method);
        if target == "b" {
            break;
        }
        message(&mut peer, sender, json!({"id":wire["id"],"result":{}})).await;
        let event = json!({"method":"Console.messageAdded","params":{"message":{"text":"Hi"}}});
        for msg in [event, json!({"id":inner["id"],"result":{"value":42}})] {
            message(&mut peer,sender,json!({"method":"Target.dispatchMessageFromTarget","params":{"targetId":"a","message":msg.to_string()}})).await;
        }
        if method == "Page.navigate" {
            message(&mut peer,sender,json!({"method":"Target.didCommitProvisionalTarget","params":{"oldTargetId":"a","newTargetId":"b"}})).await;
        }
    }

    write(
        &mut peer,
        &frame(
            "_rpc_applicationSentListing:",
            json!({"WIRApplicationIdentifierKey":"PID:2","WIRListingKey":{}}),
        ),
    )
    .await;
}
#[tokio::test]
async fn routed_page() {
    let (device, peer) = pair();
    let task = tokio::spawn(scripted(peer));
    let mut client = Inspector::open(device, OsVersion::new(17, 4), Duration::from_secs(2))
        .await
        .unwrap();
    let page = &client.pages()[0];
    assert_eq!(page.id, "PID:2.8");
    assert_eq!(page.app, "Safari");
    assert_eq!(page.url, "https://example.org/path");
    assert!(!serde_json::to_string(page).unwrap().contains("secret"));
    client.attach(&page.id).await.unwrap();
    let answer = client
        .call("Runtime.evaluate", json!({"expression":"6*7"}))
        .await
        .unwrap();
    assert_eq!(answer["value"], 42);
    assert_eq!(
        client.event().await.unwrap()["method"],
        "Console.messageAdded"
    );
    client.call("Page.navigate", json!({})).await.unwrap();
    assert_eq!(
        client.event().await.unwrap()["method"],
        "Console.messageAdded"
    );
    assert_eq!(
        client.next().await.unwrap().unwrap()["method"],
        "Runtime.executionContextsCleared"
    );
    let error = client
        .call("Runtime.evaluate", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ConnectionLost);
    task.await.unwrap();
}
async fn reject(size: u32, body: &[u8]) -> DeviceError {
    let (device, mut peer) = pair();
    peer.write_u32(size).await.unwrap();
    peer.write_all(body).await.unwrap();
    peer.shutdown().await.unwrap();
    Inspector::open(device, OsVersion::new(15, 0), Duration::from_secs(1))
        .await
        .unwrap_err()
}
#[tokio::test]
async fn invalid_frames() {
    assert_eq!(reject(u32::MAX, &[]).await.code(), ErrorCode::Protocol);
    assert_eq!(reject(3, b"bad").await.code(), ErrorCode::Protocol);
    assert_eq!(reject(10, b"short").await.code(), ErrorCode::ConnectionLost);
}
#[tokio::test]
async fn legacy_and_timeout() {
    let (device, mut peer) = pair();
    let result = Inspector::open(device, OsVersion::new(10, 0), Duration::from_millis(50)).await;
    assert_eq!(result.unwrap_err().code(), ErrorCode::Timeout);
    let outer = read_plist(&mut peer).await.unwrap();
    let inner: Dictionary =
        plist::from_bytes(outer["WIRFinalMessageKey"].as_data().unwrap()).unwrap();
    assert_eq!(field(&inner, "__selector"), "_rpc_reportIdentifier:");
}

async fn automation_peer(mut peer: UnixStream) {
    discover(&mut peer).await;
    let req = read(&mut peer, "_rpc_forwardAutomationSessionRequest:").await;
    let id = field(&req, "WIRSessionIdentifierKey");
    assert_eq!(field(&req, "WIRApplicationIdentifierKey"), "PID:1");
    for connected in [false, true] {
        let mut page = json!({"WIRPageIdentifierKey":17,"WIRSessionIdentifierKey":id,"WIRTypeKey":"WIRTypeAutomation"});
        if connected {
            page["WIRConnectionIdentifierKey"] = json!("attached");
        }
        write(
            &mut peer,
            &frame(
                "_rpc_applicationSentListing:",
                json!({"WIRApplicationIdentifierKey":"PID:1","WIRListingKey":{"17":page}}),
            ),
        )
        .await;
        if !connected {
            let args = read(&mut peer, "_rpc_forwardSocketSetup:").await;
            assert_eq!(field(&args, "WIRSenderKey"), id);
            read(&mut peer, "_rpc_forwardGetListing:").await;
        }
    }
    for method in [
        "Automation.createBrowsingContext",
        "Automation.navigateBrowsingContext",
    ] {
        let args = read(&mut peer, "_rpc_forwardSocketData:").await;
        let request: serde_json::Value =
            serde_json::from_slice(args["WIRSocketDataKey"].as_data().unwrap()).unwrap();
        assert_eq!(field(&args, "WIRSessionIdentifierKey"), id);
        assert_eq!(request["method"], method);
        if method == "Automation.navigateBrowsingContext" {
            assert_eq!(request["params"]["handle"], "tab");
            assert_eq!(request["params"]["url"], "about:blank");
        }
        let mut rpc = frame(
            "_rpc_applicationSentData:",
            json!({"WIRApplicationIdentifierKey":"PID:1","WIRDestinationKey":id}),
        );
        let data = json!({"id":request["id"],"result":{"handle":"tab"}});
        rpc.as_dictionary_mut()
            .unwrap()
            .get_mut("__argument")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert(
                "WIRMessageDataKey".into(),
                Value::Data(data.to_string().into_bytes()),
            );
        write(&mut peer, &rpc).await;
    }
    read(&mut peer, "_rpc_forwardDidClose:").await;
}
#[tokio::test]
async fn automation() {
    let (device, peer) = pair();
    let task = tokio::spawn(automation_peer(peer));
    let mut client = Inspector::open(device, OsVersion::new(17, 4), Duration::from_secs(2))
        .await
        .unwrap();
    client.launch("about:blank").await.unwrap();
    client.close().await.unwrap();
    task.await.unwrap();
}
#[tokio::test]
async fn refusal_and_highlight() {
    let (device, mut peer) = pair();
    let task = tokio::spawn(async move {
        discover(&mut peer).await;
        let args = read(&mut peer, "_rpc_forwardIndicateWebView:").await;
        assert!(!args.contains_key("WIRSenderKey"));
        assert_eq!(args["WIRPageIdentifierKey"].as_unsigned_integer(), Some(8));
        assert_eq!(args["WIRIndicateEnabledKey"].as_boolean(), Some(true));
        let setup = read(&mut peer, "_rpc_forwardSocketSetup:").await;
        let sender = field(&setup, "WIRSenderKey");
        read(&mut peer, "_rpc_forwardSocketData:").await;
        message(
            &mut peer,
            sender,
            json!({"id":1,"error":{"code":-32601,"message":"private https://host/hidden?token=secret"}}),
        )
        .await;
    });
    let mut client = Inspector::open(device, OsVersion::new(11, 0), Duration::from_secs(2))
        .await
        .unwrap();
    client.highlight("PID:2.8", true).await.unwrap();
    client.attach("PID:2.8").await.unwrap();
    let e = client.call("Page.reload", json!({})).await.unwrap_err();
    assert_eq!(e.code(), ErrorCode::Rejected);
    assert!(e.to_string().contains("private"));
    assert!(!format!("{e:?}").contains("secret"));
    task.await.unwrap();
}

#[tokio::test]
async fn replay_drops_old_events_but_delivers_the_reply() {
    let (device, mut peer) = pair();
    let task = tokio::spawn(async move {
        discover(&mut peer).await;
        let setup = read(&mut peer, "_rpc_forwardSocketSetup:").await;
        let sender = field(&setup, "WIRSenderKey");
        read(&mut peer, "_rpc_forwardSocketData:").await;
        let text = "x".repeat(70000);
        for index in 0..160 {
            message(
                &mut peer,
                sender,
                json!({"method":"Console.messageAdded","params":{"index":index,"text":text}}),
            )
            .await;
        }
        message(&mut peer, sender, json!({"id":1,"result":{"ok":true}})).await;
    });
    let mut client = Inspector::open(device, OsVersion::new(11, 0), Duration::from_secs(15))
        .await
        .unwrap();
    client.attach("PID:2.8").await.unwrap();
    let result = client.call("Console.enable", json!({})).await.unwrap();
    assert_eq!(result["ok"], true);
    assert!(client.event_bytes <= 4 * 1024 * 1024);
    let report = client.event().await.unwrap();
    assert_eq!(report["method"], "Inspector.eventsDropped");
    assert_eq!(
        client.event().await.unwrap()["params"]["index"],
        report["params"]["count"]
    );
    task.await.unwrap();
}
#[tokio::test]
async fn busy_page_and_private_urls() {
    let (device, mut peer) = pair();
    let task = tokio::spawn(async move {
        discover(&mut peer).await;
        write(&mut peer,&frame("_rpc_applicationSentListing:",json!({"WIRApplicationIdentifierKey":"PID:2","WIRListingKey":{"8":{"WIRPageIdentifierKey":8,"WIRConnectionIdentifierKey":"other","WIRTitleKey":"https://title"},"9":{"WIRPageIdentifierKey":9}}}))).await;
    });
    let mut client = Inspector::open(device, OsVersion::new(17, 0), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(client.pages().len(), 1);
    assert_eq!(
        client.list(true)[0].url,
        "https://me:secret@example.org/path?token=secret"
    );
    assert!(!format!("{client:?}").contains("secret"));
    client.next().await.unwrap();
    assert_eq!(client.pages().len(), 2);
    assert!(client.pages().iter().any(|p| p.title == "https://title"));
    let e = client.attach("PID:2.8").await.unwrap_err();
    assert!(e.message().contains("in use"));
    task.await.unwrap();
}
#[tokio::test]
async fn unpaired_device_explains_trust_before_safari_settings() {
    let mux = crate::fake::FakeUsbmuxd::start(&[crate::fake::FakeDevice::new("ABCD", "27.2.1")]);
    let mut session = crate::session::Session::open(&mux.options()).await.unwrap();
    let error = Inspector::connect(&mut session).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotPaired);
    let hint = error.hint().unwrap();
    assert!(
        hint.contains("Trust") && hint.contains("pair usb"),
        "{hint}"
    );
}

#[test]
fn empty_listing_covers_the_setting_and_foreground() {
    assert!(super::NO_PAGE.contains("Settings > Apps > Safari > Advanced"));
    assert!(super::NO_PAGE.contains("foreground"));
}

#[test]
fn device_lock_and_disconnect_keep_their_own_instructions() {
    for (kind, message) in [
        (ErrorCode::DeviceLocked, "Unlock this device."),
        (ErrorCode::ConnectionLost, "Reconnect the cable."),
    ] {
        let error = DeviceError::new(kind, "Unavailable").with_hint(message);
        assert_eq!(super::service_error(error).hint(), Some(message));
    }
}
