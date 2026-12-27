use super::*;
use crate::debugger::dict;
use crate::error::ErrorCode;
use crate::fake::{read_plist, write_plist};
use idevice::dvt::message::{Message, MessageHeader, PayloadHeader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

fn config(version: u32) -> Config {
    let runner = App {
        bundle: "runner".into(),
        path: "/Test.app".into(),
        executable: "Tests-Runner".into(),
        container: "/Data".into(),
    };
    let p = Plan {
        runner: "runner".into(),
        only: vec!["A/test".into()],
        skip: vec!["B/test".into()],
        ..Plan::default()
    };
    plan::build(&p, &[runner], version).unwrap()
}

#[test]
fn both_formats_choose_the_requested_configuration() {
    let target = dict([
        ("TestHostBundleIdentifier", "runner".into()),
        ("TestBundlePath", "__TESTHOST__/PlugIns/Foo.xctest".into()),
        ("IsAppHostedTestBundle", true.into()),
        ("EnvironmentVariables", dict([("A", "value".into())])),
        ("OnlyTestIdentifiers", Value::Array(vec!["Foo/test".into()])),
    ]);
    let config = dict([
        ("Name", "Debug".into()),
        ("TestTargets", Value::Array(vec![target.clone()])),
    ]);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("example.xctestrun");
    for (file, name) in [
        (dict([("Foo", target)]), None),
        (
            dict([("TestConfigurations", Value::Array(vec![config]))]),
            Some("Debug"),
        ),
    ] {
        file.to_file_binary(&path).unwrap();
        let plan = Plan::read(&path, "runner", name, None).unwrap();
        assert_eq!(plan.kind, Kind::Hosted);
        assert_eq!(plan.module.as_deref(), Some("Foo"));
        assert_eq!(plan.only, ["Foo/test"]);
        assert_eq!(plan.env["A"].as_string(), Some("value"));
        assert!(Plan::read(&path, "missing", name, None).is_err());
        assert!(Plan::read(&path, "runner", Some("Release"), None).is_err());
    }
}

async fn afc(mut server: UnixStream) {
    let request = read_plist(&mut server).await.unwrap();
    assert_eq!(request["Command"].as_string(), Some("VendContainer"));
    assert_eq!(request["Identifier"].as_string(), Some("runner"));
    write_plist(&mut server, &dict([("Status", "Complete".into())])).await;
    let mut path = Vec::new();
    for (seq, op) in [13, 16, 20, 8].into_iter().enumerate() {
        let mut header = [0; 5];
        for v in &mut header {
            *v = server.read_u64_le().await.unwrap();
        }
        let [magic, len, _, number, operation] = header;
        assert_eq!(magic, idevice::afc::MAGIC);
        assert_eq!(number, seq as u64);
        assert_eq!(operation, op);
        let mut body = vec![0; usize::try_from(len - 40).unwrap()];
        server.read_exact(&mut body).await.unwrap();
        match op {
            13 => {
                path = body[8..].to_vec();
                assert!(path.starts_with(b"/tmp/"));
                assert!(path.ends_with(b".xctestconfiguration\0"));
            }
            16 => {
                let cfg = dtx::archive(&body[8..], &mut 1_000_000).unwrap();
                assert_eq!(
                    field(&cfg, "testsToRun").unwrap().as_array().unwrap()[0].as_string(),
                    Some("A/test")
                );
            }
            20 => assert_eq!(body, 17u64.to_le_bytes()),
            _ => assert_eq!(body, path),
        }
        for n in [
            magic,
            48,
            48,
            number,
            if op == 13 { 14 } else { 1 },
            if op == 13 { 17 } else { 0 },
        ] {
            server.write_u64_le(n).await.unwrap();
        }
    }
}

fn pair() -> (Peer, Peer) {
    let (a, b) = UnixStream::pair().unwrap();
    (Peer::new(Box::new(a)), Peer::new(Box::new(b)))
}

async fn call(peer: &mut Peer, method: &str, value: Option<Value>) -> Vec<Value> {
    let frame = peer.read().await.unwrap();
    assert_eq!(frame.selector(), method);
    assert!(frame.wants);
    let reply = Message::new(
        MessageHeader::new(0, 1, frame.id, 1, frame.channel, false),
        PayloadHeader::new(),
        None,
        value,
    )
    .serialize();
    peer.io.write_all(&reply).await.unwrap();
    frame.args
}

async fn channel(peer: &mut Peer, name: &str) {
    assert_eq!(
        peer.read().await.unwrap().selector(),
        "_notifyOfPublishedCapabilities:"
    );
    let args = call(peer, "_requestChannelWithCode:identifier:", None).await;
    assert_eq!(args[0].as_unsigned_integer(), Some(1));
    assert_eq!(args[1].as_string(), Some(name));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail,
    Skip,
    Crash,
    Hang,
    Empty,
    Refuse,
    Disconnect,
    Cancel,
}

async fn handshake(
    ctrl: &mut Peer,
    main: &mut Peer,
    process: &mut Peer,
    version: u32,
    outcome: Outcome,
) {
    channel(main, wire::XCTEST_PROXY_IDE_TO_DAEMON).await;
    channel(ctrl, wire::XCTEST_PROXY_IDE_TO_DAEMON).await;
    channel(process, PROCESS).await;
    let control = "_IDE_initiateControlSessionWithCapabilities:";
    if (14..17).contains(&version) {
        call(ctrl, control, None).await;
    }
    let session = if version >= 14 {
        "_IDE_initiateSessionWithIdentifier:capabilities:"
    } else {
        "_IDE_initiateSessionWithIdentifier:forClient:atPath:protocolVersion:"
    };
    let auth = call(main, session, None).await;
    assert_eq!(
        field(&auth[0], "NS.uuidbytes")
            .unwrap()
            .as_data()
            .unwrap()
            .len(),
        16
    );
    let launch = call(process, LAUNCH, Some(42u32.into())).await;
    assert_eq!(launch[1].as_string(), Some("runner"));
    let path = field(&launch[2], "XCTestConfigurationFilePath")
        .unwrap()
        .as_string()
        .unwrap();
    assert_eq!(path.is_empty(), version >= 14);
    assert_eq!(
        field(&launch[2], "DYLD_INSERT_LIBRARIES").and_then(Value::as_string),
        Some("/Developer/usr/lib/libMainThreadChecker.dylib")
    );
    assert_eq!(
        process.read().await.unwrap().selector(),
        "startObservingPid:"
    );
    if version >= 17 {
        call(ctrl, control, None).await;
    }
    let method = if version >= 14 {
        "_IDE_authorizeTestSessionWithProcessID:"
    } else {
        "_IDE_initiateControlSessionForTestProcessID:protocolVersion:"
    };
    call(ctrl, method, Some((outcome != Outcome::Refuse).into())).await;
    if matches!(outcome, Outcome::Refuse | Outcome::Crash) {
        return;
    }
    reverse_channel(main, version).await;
}
async fn reverse_channel(main: &mut Peer, version: u32) {
    main.send(
        0,
        CHANNEL,
        vec![
            AuxValue::U32(7),
            arg("dtxproxy:XCTestDriverInterface:XCTestManager_IDEInterface"),
        ],
        true,
    )
    .await
    .unwrap();
    assert!(main.read().await.unwrap().reply);
    if version >= 14 {
        main.send(-1, "_XCT_testRunnerReadyWithCapabilities:", vec![], true)
            .await
            .unwrap();
        let reply = main.read().await.unwrap();
        assert!(reply.reply);
        assert_eq!(reply.channel, -1);
        let ready = reply.data.unwrap();
        assert_eq!(
            field(&ready, "productModuleName").unwrap().as_string(),
            Some("Tests")
        );
        if version >= 17 {
            let ids = field(
                field(&ready, "testIdentifiersToRun").unwrap(),
                "identifiers",
            )
            .unwrap()
            .as_array()
            .unwrap();
            assert_eq!(field(&ids[0], "o").unwrap().as_unsigned_integer(), Some(2));
            assert_eq!(
                field(&ids[0], "c").unwrap().as_array().unwrap()[1].as_string(),
                Some("test")
            );
        }
    }
    let start = main.read().await.unwrap();
    assert_eq!(start.channel, -7);
    assert_eq!(
        start.selector(),
        "_IDE_startExecutingTestPlanWithProtocolVersion:"
    );
    assert_eq!(
        start.args[0].as_unsigned_integer(),
        Some(if version < 14 { 25 } else { 36 })
    );
}

async fn activity(main: &mut Peer) {
    let activity = dict([(
        "attachments",
        Value::Array(vec![dict([(
            "payload",
            Value::Data(b"\x89PNG\r\n\x1a\n".to_vec()),
        )])]),
    )]);
    main.send(
        7,
        wire::XCT_CASE_DID_FINISH_ACTIVITY_ID,
        vec![arg(activity)],
        false,
    )
    .await
    .unwrap();
}
async fn events(main: &mut Peer, outcome: Outcome, version: u32) {
    main.send(7, "_XCT_didBeginExecutingTestPlan", vec![], false)
        .await
        .unwrap();
    if outcome != Outcome::Empty {
        let name = "A<&'\"";
        let status = match outcome {
            Outcome::Pass => "passed",
            Outcome::Skip => "skipped",
            _ => "failed",
        };
        let mut args = if version < 14 {
            vec![arg(name), arg("test")]
        } else {
            vec![arg(dict([(
                "c",
                Value::Array(vec![name.into(), "test".into()]),
            )]))]
        };
        main.send(
            7,
            if version < 14 {
                wire::XCT_CASE_DID_START
            } else {
                wire::XCT_CASE_DID_START_ID
            },
            args.clone(),
            false,
        )
        .await
        .unwrap();
        if outcome == Outcome::Fail {
            let mut issue = args.clone();
            issue.push(if version < 14 {
                arg("bad <message>")
            } else {
                arg(dict([("compact-description", "bad <message>".into())]))
            });
            main.send(
                7,
                if version < 14 {
                    wire::XCT_CASE_DID_FAIL
                } else {
                    wire::XCT_CASE_DID_RECORD_ISSUE
                },
                issue,
                false,
            )
            .await
            .unwrap();
        }
        activity(main).await;
        args.extend([arg(status), arg(0.25f64)]);
        main.send(
            7,
            if version < 14 {
                wire::XCT_CASE_DID_FINISH
            } else {
                wire::XCT_CASE_DID_FINISH_ID
            },
            args,
            false,
        )
        .await
        .unwrap();
    }
    main.send(7, wire::XCT_DID_FINISH_TEST_PLAN, vec![], false)
        .await
        .unwrap();
}

async fn scenario(version: u32, outcome: Outcome) {
    let cfg = config(version);
    let (ctrl, mut control) = pair();
    let (main, mut driver) = pair();
    let (process, mut proc) = pair();
    let (client, server) = UnixStream::pair().unwrap();
    let stub = (version < 14).then(|| tokio::spawn(afc(server)));
    let container = if version < 14 {
        Some(Container::vend(Box::new(client), "runner").await.unwrap())
    } else {
        None
    };
    let mut conn = Connections {
        ctrl,
        main,
        process,
        container,
        version,
        pid: None,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut cancel = Some(tx);
    let server = async {
        handshake(&mut control, &mut driver, &mut proc, version, outcome).await;
        match outcome {
            Outcome::Crash => {
                proc.send(
                    1,
                    "processWithPID:terminatedWithExitCode:orCrashingSignal:",
                    vec![arg(42u32)],
                    false,
                )
                .await
                .unwrap();
            }
            Outcome::Disconnect => driver.io.shutdown().await.unwrap(),
            Outcome::Hang | Outcome::Refuse => (),
            Outcome::Cancel => cancel.take().unwrap().send(()).unwrap(),
            _ => events(&mut driver, outcome, version).await,
        }
        if outcome == Outcome::Crash {
            return;
        }
        let kill = call(&mut proc, "sendSignal:toPid:", Some(true.into())).await;
        assert_eq!(kill[0].as_unsigned_integer(), Some(9));
        assert_eq!(kill[1].as_unsigned_integer(), Some(42));
    };
    let mut attachment = false;
    let mut sink = |event: Event<'_>| {
        if let Event::Attachment { extension, .. } = event {
            assert_eq!(extension, "png");
            attachment = true;
        }
        Ok(())
    };
    let limit = if outcome == Outcome::Hang {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(4)
    };
    let stop = async {
        rx.await.unwrap();
        Ok(())
    };
    let (result, ()) = tokio::join!(conn.execute(&cfg, &mut sink, limit, stop), server);
    if let Some(stub) = stub {
        stub.await.unwrap();
    }
    verify(outcome, result, attachment);
}
fn verify(outcome: Outcome, result: Result<Option<Report>>, attachment: bool) {
    match outcome {
        Outcome::Crash | Outcome::Refuse => {
            assert_eq!(result.unwrap_err().code(), ErrorCode::Rejected);
        }
        Outcome::Hang => assert_eq!(result.unwrap_err().code(), ErrorCode::Timeout),
        Outcome::Disconnect => {
            assert_eq!(result.unwrap_err().code(), ErrorCode::ConnectionLost);
        }
        Outcome::Cancel => assert!(result.unwrap().is_none()),
        _ => {
            let report = result.unwrap().unwrap();
            assert_eq!(report.passed(), outcome == Outcome::Pass);
            assert_eq!(report.retryable(), outcome == Outcome::Fail);
            if outcome != Outcome::Empty {
                assert!(attachment);
                assert!(report.junit().contains("A&lt;&amp;&apos;&quot;/test"));
                if outcome == Outcome::Fail {
                    assert!(report.junit().contains("bad &lt;message&gt;"));
                }
            }
        }
    }
}

#[tokio::test]
async fn installed_runner_matrix() {
    for version in [11, 13, 14, 16, 17] {
        for outcome in [
            Outcome::Pass,
            Outcome::Fail,
            Outcome::Skip,
            Outcome::Crash,
            Outcome::Hang,
            Outcome::Empty,
            Outcome::Refuse,
            Outcome::Disconnect,
            Outcome::Cancel,
        ] {
            tokio::time::timeout(Duration::from_secs(6), Box::pin(scenario(version, outcome)))
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn invalid_frames() {
    for size in [0, u32::MAX] {
        let (mut client, mut server) = pair();
        let mut header = MessageHeader::new(0, 1, 1, 0, 0, false).serialize();
        header[12..16].copy_from_slice(&size.to_le_bytes());
        server.io.write_all(&header).await.unwrap();
        assert!(client.read().await.is_err());
    }
}

// Raw Appium DTXMessage header offsets and go-ios fragment layout.
// Deliberately independent of idevice's serializer and our reply builder.
#[tokio::test]
async fn interleaved_reverse_calls_preserve_wire_identity() {
    let (mut peer, mut stub) = pair();
    for (id, fragment, length, body) in [
        (80, 0x30000, 16, 0),
        (81, 0x10000, 16, 16),
        (80, 0x30001, 5, 5),
        (80, 0x30002, 11, 11),
    ] {
        for word in [0x1f3d_5b79, 32, fragment, length, id, 0, 0xffff_fffe, 1] {
            stub.io.write_u32_le(word).await.unwrap();
        }
        stub.io.write_all(&vec![0; body]).await.unwrap();
    }
    for id in [81, 80] {
        let f = peer.read().await.unwrap();
        assert_eq!((f.channel, f.id), (-2, id));
        peer.answer(&f, &[]).await.unwrap();
        for word in [
            0x1f3d_5b79,
            32,
            0x10000,
            16,
            id,
            1,
            0xffff_fffe,
            0,
            0,
            0,
            0,
            0,
        ] {
            assert_eq!(stub.io.read_u32_le().await.unwrap(), word);
        }
    }
    assert_eq!(peer.send(1, "test", vec![], false).await.unwrap(), 82);
}

#[test]
fn missing_callbacks_cannot_turn_a_partial_run_green() {
    let mut report = Report::default();
    let mut record = |method: &str, args: Vec<Value>| {
        report
            .record(
                &dtx::Frame {
                    id: 1,
                    channel: 1,
                    reply: false,
                    wants: false,
                    data: Some(method.into()),
                    args,
                },
                &mut |_| Ok(()),
            )
            .unwrap();
    };
    record("_XCT_didBeginExecutingTestPlan", vec![]);
    record("_XCT_testSuite:didStartAt:", vec!["Suite".into()]);
    record(
        "_XCT_testCaseDidStartForTestClass:method:",
        vec!["A".into(), "test".into()],
    );
    record(
        "_XCT_testCaseDidFinishForTestClass:method:withStatus:duration:",
        vec!["A".into(), "test".into(), "passed".into(), 0.1.into()],
    );
    record(
        "_XCT_testSuite:didFinishAt:runCount:withFailures:unexpected:testDuration:totalDuration:",
        vec![
            "Suite".into(),
            "date".into(),
            2u32.into(),
            0u32.into(),
            0u32.into(),
        ],
    );
    record("_XCT_didFinishExecutingTestPlan", vec![]);
    assert!(!report.passed());
    assert!(report.junit().contains("<error "));
    report.cases[0].name = "\0\u{b}\u{fffe}ok".into();
    assert!(report.junit().contains("name=\"ok\""));
}

#[test]
fn handshake_omits_test_selection() {
    let cfg = config(17);
    for data in [&cfg.uuid, &cfg.caps, &cfg.control] {
        assert!(!data.windows(6).any(|v| v == b"A/test"));
    }
}
