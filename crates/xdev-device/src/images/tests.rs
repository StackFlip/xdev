use std::fs;
use std::os::unix::fs::symlink;

use plist::{Dictionary, plist, plist_dict};
use sha2::{Digest, Sha384};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};

use super::*;
use crate::fake::{read_plist, write_plist};

fn bundle(dir: &TempDir, major: u32) -> Bundle {
    Bundle::find(
        &Options {
            image: Some(dir.path().to_owned()),
            ..Options::default()
        },
        OsVersion::new(major, 0),
        std::sync::Weak::new(),
    )
    .unwrap()
}

fn peer() -> (Client, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    (Client(Box::new(a)), b)
}

async fn receive(stream: &mut UnixStream, kind: &str, signature: &[u8]) {
    let request = read_plist(stream).await.unwrap();
    assert_eq!(request["Command"].as_string(), Some("ReceiveBytes"));
    assert_eq!(request["ImageType"].as_string(), Some(kind));
    assert_eq!(request["ImageSize"].as_unsigned_integer(), Some(4));
    assert_eq!(request["ImageSignature"].as_data(), Some(signature));
    write_plist(stream, &plist!({"Status":"ReceiveBytesAck"})).await;
    let mut buf = [0; 4];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"disk");
    write_plist(stream, &plist!({"Status":"Complete"})).await;
    let request = read_plist(stream).await.unwrap();
    assert_eq!(request["Command"].as_string(), Some("MountImage"));
    assert_eq!(request["ImageSignature"].as_data(), Some(signature));
    if kind == "Personalized" {
        assert_eq!(request["ImageTrustCache"].as_data().unwrap(), b"trust");
    }
    write_plist(stream, &plist!({"Status":"Complete"})).await;
}

#[tokio::test]
async fn legacy_signature_and_unmount() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("16.0")).unwrap();
    let file = dir.path().join("16.0/DeveloperDiskImage.dmg");
    fs::write(&file, b"disk").unwrap();
    assert!(bundle(&dir, 16).legacy().is_err());
    fs::write(file.with_extension("dmg.signature"), b"signature").unwrap();
    let (image, signature) = bundle(&dir, 16).legacy().unwrap();
    let (mut client, mut stream) = peer();
    let script = async {
        receive(&mut stream, "Developer", b"signature").await;
        let req = read_plist(&mut stream).await.unwrap();
        assert_eq!(req["MountPath"].as_string(), Some("/Developer"));
        write_plist(&mut stream, &plist!({"Status":"Complete"})).await;
    };
    let work = async {
        client.upload(image, signature, None).await.unwrap();
        client.unmount("/Developer").await.unwrap();
    };
    tokio::join!(work, script);
}

fn component(name: &str, bytes: &[u8]) -> Value {
    let digest = Value::Data(Sha384::digest(bytes).to_vec());
    plist!({"Trusted":true,"Digest":digest,"Info":{"Path":name,"Size":bytes.len() as u64,"Personalize":true}})
}

fn fixture(dir: &TempDir, name: &str) -> Bundle {
    fs::write(dir.path().join("image"), b"disk").unwrap();
    fs::write(dir.path().join("cache"), b"trust").unwrap();
    let manifest = plist!({"BuildIdentities":[{"ApBoardID":"0x02","ApChipID":"0x03","Manifest":{
        "PersonalizedDMG":component(name,b"disk"),"LoadableTrustCache":component("cache",b"trust")
    }}]});
    manifest
        .to_file_xml(dir.path().join("BuildManifest.plist"))
        .unwrap();
    bundle(dir, 17)
}

#[test]
fn rejects_escape_missing_bad_size_and_digest() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("other"), b"disk").unwrap();
    symlink(outside.path().join("other"), dir.path().join("link")).unwrap();
    for name in ["../other", "/other", "link", "missing", "image"] {
        let bundle = fixture(&dir, name);
        let manifest = bundle.manifest().unwrap();
        let identity = idevice::tss::select_build_identity(&manifest, 2, 3, None).unwrap();
        if name == "image" {
            assert!(bundle.payload(identity, "PersonalizedDMG").is_ok());
            fs::write(dir.path().join("image"), b"bad!").unwrap();
            assert!(bundle.payload(identity, "PersonalizedDMG").is_err());
            fs::write(dir.path().join("image"), b"longer").unwrap();
        }
        assert!(bundle.payload(identity, "PersonalizedDMG").is_err());
    }
}

async fn server(ticket: Option<&'static str>) -> (String, tokio::task::JoinHandle<Dictionary>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/TSS/controller?action=2",
        listener.local_addr().unwrap()
    );
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut header = Vec::new();
        for _ in 0..8192 {
            header.push(socket.read_u8().await.unwrap());
            if header.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
        assert!(header.starts_with("post /tss/controller?action=2 "));
        let length: usize = header
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        assert!(length < 65536);
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        let mut reply = b"STATUS=94&MESSAGE=refused-secret".to_vec();
        if let Some(key) = ticket {
            reply = b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=".to_vec();
            let dict = Dictionary::from_iter([(key.to_owned(), Value::Data(b"ticket".to_vec()))]);
            plist::to_writer_xml(&mut reply, &dict).unwrap();
        }
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        socket.write_all(&reply).await.unwrap();
        plist::from_bytes(&body).unwrap()
    });
    (endpoint, task)
}

#[tokio::test]
async fn personalized_wire_and_refusal() {
    for accept in [true, false] {
        let (endpoint, request) = server(accept.then_some("ApImg4Ticket")).await;
        let dir = TempDir::new().unwrap();
        let bundle = fixture(&dir, "image");
        let manifest = bundle.manifest().unwrap();
        let (mut client, mut stream) = peer();
        let script = async {
            assert_eq!(
                read_plist(&mut stream).await.unwrap()["Command"].as_string(),
                Some("QueryPersonalizationIdentifiers")
            );
            write_plist(
                &mut stream,
                &plist!({"PersonalizationIdentifiers":{"BoardId":2,"ChipID":3}}),
            )
            .await;
            assert_eq!(
                read_plist(&mut stream).await.unwrap()["Command"].as_string(),
                Some("QueryNonce")
            );
            write_plist(
                &mut stream,
                &plist!({"PersonalizationNonce":Value::Data(vec![4;16])}),
            )
            .await;
            if accept {
                receive(&mut stream, "Personalized", b"ticket").await;
            }
        };
        let (result, ()) = tokio::join!(
            client.personalized(&bundle, &manifest, 5, &endpoint),
            script
        );
        let body = request.await.unwrap();
        assert_eq!(body["ApECID"].as_unsigned_integer(), Some(5));
        assert_eq!(body["ApNonce"].as_data().unwrap(), &[4; 16]);
        assert!(body.contains_key("LoadableTrustCache"));
        if accept {
            result.unwrap();
        } else {
            let err = result.unwrap_err();
            assert_eq!(err.code(), ErrorCode::Rejected);
            assert!(!err.to_string().contains("secret"));
        }
    }
}

#[tokio::test]
async fn lookup_checks_refusals_limits_and_hangup() {
    for (reply, code) in [
        (
            plist!({"Error":"PasswordProtected"}),
            ErrorCode::DeviceLocked,
        ),
        (
            plist!({"Error":"DeveloperModeNotEnabled"}),
            ErrorCode::DeveloperModeOff,
        ),
        (plist!({"Unexpected":true}), ErrorCode::Protocol),
    ] {
        let (mut client, mut stream) = peer();
        write_plist(&mut stream, &reply).await;
        assert_eq!(client.lookup("Developer").await.unwrap_err().code(), code);
    }
    let (mut client, mut stream) = peer();
    stream.write_u32(u32::MAX).await.unwrap();
    assert_eq!(
        client.lookup("Developer").await.unwrap_err().code(),
        ErrorCode::Protocol
    );
    drop(stream);
    assert_eq!(
        client.lookup("Developer").await.unwrap_err().code(),
        ErrorCode::ConnectionLost
    );
}

#[test]
fn generation_needs_version_and_both_capabilities() {
    let capabilities = ["CryptexInstall".to_owned(), "ReadIdentifiers".to_owned()];
    assert_eq!(
        mechanism(OsVersion::new(16, 7), Some(&capabilities)),
        Mechanism::Legacy
    );
    assert_eq!(
        mechanism(OsVersion::new(26, 3), Some(&capabilities)),
        Mechanism::Personalized
    );
    assert_eq!(
        mechanism(OsVersion::new(27, 2), Some(&capabilities[..1])),
        Mechanism::Personalized
    );
    assert_eq!(
        mechanism(OsVersion::new(27, 2), Some(&capabilities)),
        Mechanism::Cryptex1
    );
}

use idevice::cryptexd::CryptexdClient;
use idevice::xpc::{XPCMessage, XPCObject};

async fn frame(stream: &mut impl idevice::ReadWrite) -> (u8, u32, Vec<u8>) {
    let length = stream.read_u32().await.unwrap();
    let flags = stream.read_u8().await.unwrap();
    let id = stream.read_u32().await.unwrap();
    let mut data = vec![0; usize::try_from(length >> 8).unwrap()];
    stream.read_exact(&mut data).await.unwrap();
    (flags, id, data)
}

async fn routine(stream: &mut impl idevice::ReadWrite, name: &str) -> idevice::xpc::Dictionary {
    let mut preface = [0; 24];
    stream.read_exact(&mut preface).await.unwrap();
    assert!(preface.starts_with(b"PRI * HTTP/2.0"));
    for _ in 0..7 {
        frame(stream).await;
    }
    let (_, id, data) = frame(stream).await;
    assert_eq!(id, 1);
    let msg = XPCMessage::decode(&data)
        .unwrap()
        .message
        .unwrap()
        .to_dictionary()
        .unwrap();
    assert_eq!(msg["routine"].as_string().unwrap(), name);
    msg["argv"].as_dictionary().unwrap().clone()
}

async fn respond(stream: &mut impl idevice::ReadWrite, reply: Value) {
    respond_on(stream, 3, reply).await;
}

async fn respond_on(stream: &mut impl idevice::ReadWrite, channel: u32, reply: Value) {
    let message = XPCMessage::new(None, Some(XPCObject::from(reply)), Some(1))
        .encode(1)
        .unwrap();
    stream
        .write_u32(u32::try_from(message.len()).unwrap() << 8)
        .await
        .unwrap();
    stream.write_u8(0).await.unwrap();
    stream.write_u32(channel).await.unwrap();
    stream.write_all(&message).await.unwrap();
}

#[tokio::test]
async fn cryptex_installation_is_independent_of_lookup() {
    let (mut client, mut mounter) = peer();
    write_plist(&mut mounter, &plist!({"ImagePresent":false})).await;
    assert_eq!(client.lookup("Personalized").await.unwrap(), State::No);
    let (socket, mut stream) = UnixStream::pair().unwrap();
    let client = Box::pin(CryptexdClient::new(
        Box::new(socket) as Box<dyn idevice::ReadWrite>
    ))
    .await
    .unwrap();
    let script = async {
        routine(&mut stream, "copy-installed").await;
        respond(
            &mut stream,
            plist!({"argv":{"remote-cryptex-array":[
                {"remote-cryptex-identifier":"com.apple.other"},
                {"remote-cryptex-identifier":"com.apple.dt.developer-cryptex"}
            ]}}),
        )
        .await;
    };
    let (result, ()) = tokio::join!(Box::pin(cryptex::installed(client)), script);
    assert_eq!(result.unwrap(), Some("com.apple.dt.developer-cryptex"));
}

#[tokio::test]
async fn cryptex_ticket_persistence_and_transfers() {
    let identity = plist_dict!({
        "Cryptex1,ChipID":"0x01","Cryptex1,ProductClass":2,"Cryptex1,Type":3,
        "Cryptex1,SubType":4,"Cryptex1,UseProductClass":true,"Cryptex1,NonceDomain":5,
        "Cryptex1,Version":6,"Cryptex1,PreauthorizationVersion":7,
        "Manifest":{"Cryptex1,GenericDmg":component("image",b"disk")}
    });
    let ids = plist_dict!({"img4_chip_chip":3,"img4_chip_ecid":42,"img4_chip_clas":2,"img4_chip_cpro":true});
    let request = signing::cryptex(&identity, &ids, &[9; 16]).unwrap();
    let (endpoint, body) = server(Some("Cryptex1,Ticket")).await;
    let ticket = signing::ticket(&endpoint, request, "Cryptex1,Ticket")
        .await
        .unwrap();
    assert_eq!(
        body.await.unwrap()["Cryptex1,Nonce"].as_data().unwrap(),
        &[9; 16]
    );
    let (socket, mut stream) = UnixStream::pair().unwrap();
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("DeveloperDiskImage.dmg"), [1]).unwrap();
    fs::write(dir.path().join("DeveloperDiskImage.dmg.signature"), [1]).unwrap();
    let (image, _) = bundle(&dir, 16).legacy().unwrap();
    let request = transfer::install(
        Box::new(socket),
        image,
        [vec![2], ticket, vec![4], vec![5]],
        idevice::xpc::Dictionary::new(),
    );
    let script = async {
        let args = routine(&mut stream, "install").await;
        assert_eq!(args["persistence"].as_unsigned_integer(), Some(2));
        assert_eq!(args["nonce-persistence"].as_unsigned_integer(), Some(1));
        assert_eq!(args["image-type-index"].as_signed_integer(), Some(10));
        for (id, expected) in [
            (5, &[1][..]),
            (7, &[2]),
            (9, b"ticket"),
            (11, &[4]),
            (13, &[5]),
        ] {
            assert_eq!(frame(&mut stream).await.1, id);
            assert_eq!(frame(&mut stream).await.1, id);
            let (_, channel, data) = frame(&mut stream).await;
            assert_eq!(channel, id);
            assert_eq!(data, expected);
            assert_eq!(frame(&mut stream).await.0, 1);
        }
        respond(&mut stream, plist!({"error":0})).await;
    };
    let (result, ()) = tokio::join!(Box::pin(request), script);
    result.unwrap();
}

#[tokio::test]
async fn existing_mount_only_needs_a_fresh_directory() {
    let (mut client, mut stream) = peer();
    write_plist(
        &mut stream,
        &plist!({"EntryList":[{"DiskImageType":"Personalized","IsMounted":true}]}),
    )
    .await;
    let (developer_mounted, personalized_mounted) = client.mounted().await.unwrap();
    assert_eq!(
        read_plist(&mut stream).await.unwrap()["Command"].as_string(),
        Some("CopyDevices")
    );
    let version = OsVersion::new(27, 2);
    let mut status = Status {
        version: version.to_string(),
        developer_mode: State::Yes,
        locked: State::No,
        mechanism: Mechanism::Personalized,
        developer_mounted,
        personalized_mounted,
        cryptex_installed: State::Unknown,
        services: Some(directory(false).await),
        identifier: None,
    };
    status.cryptex_installed = State::No;
    status.services = Some(vec![cryptex::SERVICE, "com.apple.instruments.dtservicehub"]);
    assert!(status.to_string().contains("no developer image installed"));
    assert!(status.to_string().contains("USB links"));
    assert!(status.mounted());
    assert!(!status.ready(version));
    status.locked = State::Yes;
    assert_eq!(status.check().unwrap_err().code(), ErrorCode::DeviceLocked);
    status.services = Some(vec![APP_SERVICE]);
    let mut locked = Some(status);
    let error = verify(version, Some(Mechanism::Cryptex1), true, async || {
        Ok(locked.take().unwrap())
    })
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::DeviceLocked);
    let mut status = Status {
        version: version.to_string(),
        developer_mode: State::Yes,
        locked: State::No,
        mechanism: Mechanism::Personalized,
        developer_mounted,
        personalized_mounted,
        cryptex_installed: State::No,
        services: None,
        identifier: None,
    };
    status.developer_mode = State::No;
    assert_eq!(
        status.check().unwrap_err().code(),
        ErrorCode::DeveloperModeOff
    );
    status.developer_mode = State::Yes;
    let mut previous = Some(status);
    let report = verify(version, None, true, async || {
        let mut refreshed = previous.take().unwrap();
        refreshed.services = Some(directory(true).await);
        Ok(refreshed)
    })
    .await
    .unwrap();
    assert!(report.status.ready(version));
    assert!(!report.contacted_apple);
    assert!(report.mounted.is_none());
    assert!(report.reconnected);
}

#[tokio::test]
async fn amfi_only_requests_a_restart_and_checks_success() {
    for success in [true, false] {
        let (mut client, mut stream) = peer();
        write_plist(&mut stream, &plist!({"success":success})).await;
        assert_eq!(request_restart(&mut client).await.is_ok(), success);
        assert_eq!(
            read_plist(&mut stream).await.unwrap()["action"].as_unsigned_integer(),
            Some(1)
        );
        drop(client);
        assert!(read_plist(&mut stream).await.is_none());
    }
}

#[test]
fn consent_is_separate_from_local_file_selection() {
    let options = Options {
        image: Some("Restore".into()),
        ..Options::default()
    };
    let error = check_consent(options.personalize).unwrap_err();
    assert_eq!(error.code(), ErrorCode::ConfirmationRequired);
    assert!(error.message().contains("ECID"));
    assert!(error.hint().unwrap().contains("--personalize"));
    assert!(check_consent(true).is_ok());
}

#[test]
fn limits_nested_property_lists_before_materializing_them() {
    let mut data = Value::from(1);
    for _ in 0..40 {
        data = Value::Array(vec![data]);
    }
    let mut bytes = Vec::new();
    plist::to_writer_binary(&mut bytes, &plist!({"nested":data})).unwrap();
    assert!(decode::dictionary(&bytes).is_err());
}

#[test]
fn cryptex_bundle_needs_all_four_files_and_preserves_the_domain_handle() {
    let dir = TempDir::new().unwrap();
    let restore = dir.path().join("iOS_DDI/Restore");
    fs::create_dir_all(&restore).unwrap();
    let identity = plist!({
        "Info":{"Variant":"Developer Disk Image Cryptex"},
        "Cryptex1,UseProductClass":true,"Cryptex1,SubType":2,
        "Cryptex1,NonceDomain":42,"Cryptex1,Version":1,"Cryptex1,PreauthorizationVersion":2,
        "Manifest":{
            "Cryptex1,GenericDmg":component("disk",b"disk"),
            "Cryptex1,GenericTrustCache":component("trust",b"trust"),
            "Cryptex1,CryptexInfoPlist":component("info",b"info"),
            "Cryptex1,GenericVolume":component("volume",b"volume")
        }
    });
    plist!({"BuildIdentities":[identity]})
        .to_file_binary(restore.join("BuildManifest.plist"))
        .unwrap();
    let bundle = Bundle::find(
        &Options {
            cache: Some(dir.path().to_owned()),
            ..Options::default()
        },
        OsVersion::new(27, 2),
        std::sync::Weak::new(),
    )
    .unwrap();
    let manifest = bundle.manifest().unwrap();
    let selected = idevice::tss::select_cryptex_build_identity(&manifest).unwrap();
    for name in ["disk", "trust", "info", "volume"] {
        assert!(cryptex::load(&bundle, selected).is_err());
        fs::write(restore.join(name), name).unwrap();
    }
    let (_, assets) = cryptex::load(&bundle, selected).unwrap();
    assert_eq!(assets.nonce_domain().unwrap(), 42);
    assert_eq!(
        assets.cryptex1_properties().unwrap()["Cryptex1,NonceDomain"].as_unsigned_integer(),
        Some(42)
    );
}

#[test]
fn oversized_image_is_rejected_before_transfer() {
    let dir = TempDir::new().unwrap();
    let image = fs::File::create(dir.path().join("DeveloperDiskImage.dmg")).unwrap();
    image.set_len(513 * 1024 * 1024).unwrap();
    fs::write(
        dir.path().join("DeveloperDiskImage.dmg.signature"),
        b"signature",
    )
    .unwrap();
    assert!(bundle(&dir, 16).legacy().is_err());
}

#[tokio::test]
async fn manifest_probe_never_reports_the_ticket_or_identifiers() {
    let (mut client, mut stream) = peer();
    let script = async {
        for reply in [
            plist!({"PersonalizationIdentifiers":{"ChipID":12345}}),
            plist!({"PersonalizationNonce":Value::Data(vec![4;16])}),
            plist!({"ImageSignature":Value::Data(b"private".to_vec())}),
        ] {
            let request = read_plist(&mut stream).await.unwrap();
            if request["Command"].as_string() == Some("QueryPersonalizationManifest") {
                assert_eq!(request["ImageSignature"].as_data().unwrap(), &[5; 48]);
                assert_eq!(request["ImageType"].as_string(), Some("DeveloperDiskImage"));
            }
            write_plist(&mut stream, &reply).await;
        }
    };
    let (result, ()) = tokio::join!(
        diagnostics::probe_client(&mut client, Some(vec![5; 48])),
        script
    );
    let probe = result.unwrap();
    assert_eq!(
        serde_json::to_value(probe).unwrap(),
        serde_json::json!({"identifier_count":1,"nonce_bytes":16,"manifest_cached":true})
    );
}

#[tokio::test]
async fn storage_bridge_uses_remote_requests_and_reports_only_counts() {
    let (socket, mut stream) = UnixStream::pair().unwrap();
    let script = async {
        let mut preface = [0; 24];
        stream.read_exact(&mut preface).await.unwrap();
        for _ in 0..7 {
            frame(&mut stream).await;
        }
        for (name, reply) in [
            (
                "CopyDevices",
                plist!({"EntryList":[{"DiskImageType":"Personalized"}]}),
            ),
            (
                "LookupImage",
                plist!({"ImageSignature":[Value::Data(vec![1])]}),
            ),
            (
                "QueryDeveloperModeStatus",
                plist!({"DeveloperModeStatus":true}),
            ),
            (
                "QueryPersonalizationIdentifiers",
                plist!({"PersonalizationIdentifiers":{"ChipID":12345}}),
            ),
            (
                "QueryNonce",
                plist!({"PersonalizationNonce":Value::Data(vec![2;16])}),
            ),
        ] {
            check_bridge_request(&mut stream, name).await;
            respond(&mut stream, reply).await;
        }
    };
    let (result, ()) = tokio::join!(
        Box::pin(diagnostics::bridge_client(Box::new(socket))),
        script
    );
    let report = result.unwrap();
    assert_eq!(report.mounted_count, 1);
    assert_eq!(report.personalized_signatures, 1);
    assert!(report.developer_mode);
    assert_eq!(report.signing.nonce_bytes, 16);
}

async fn directory(ready: bool) -> Vec<&'static str> {
    let (socket, mut stream) = UnixStream::pair().unwrap();
    let script = async {
        let mut preface = [0; 24];
        stream.read_exact(&mut preface).await.unwrap();
        for _ in 0..7 {
            frame(&mut stream).await;
        }
        let (_, id, handshake) = frame(&mut stream).await;
        assert_eq!(id, 1);
        let request = XPCMessage::decode(&handshake)
            .unwrap()
            .message
            .unwrap()
            .to_dictionary()
            .unwrap();
        assert_eq!(request["MessageType"].as_string(), Some("Handshake"));
        let metadata =
            plist!({"Entitlement":"test","Port":"1234","Properties":{"UsesRemoteXPC":true}});
        let mut services = Dictionary::new();
        services.insert(
            "com.apple.instruments.dtservicehub".into(),
            metadata.clone(),
        );
        if ready {
            services.insert(APP_SERVICE.into(), metadata);
        }
        respond_on(&mut stream,1,plist!({"Services":Value::Dictionary(services),"MessagingProtocolVersion":7,"UUID":"test","Properties":{}})).await;
    };
    let (reply, ()) = tokio::join!(Box::pin(idevice::rsd::RsdHandshake::new(socket)), script);
    developer_services(&reply.unwrap())
}

async fn check_bridge_request(stream: &mut UnixStream, name: &str) {
    let mut found = false;
    for _ in 0..3 {
        let (_, channel, data) = frame(stream).await;
        if channel != 1 {
            continue;
        }
        let request = XPCMessage::decode(&data)
            .unwrap()
            .message
            .unwrap()
            .to_plist();
        let args = request.as_dictionary().unwrap()["XPCRequestDictionary"]
            .as_dictionary()
            .unwrap();
        assert_eq!(args["Command"].as_string(), Some(name));
        found = true;
        break;
    }
    assert!(found);
}

fn check_tags(mut request: Dictionary, expected: &Dictionary) {
    let uuid = request.remove("@UUID").unwrap().into_string().unwrap();
    assert_eq!(uuid.len(), 36);
    assert_eq!(
        request.remove("@HostPlatformInfo").unwrap().as_string(),
        Some("mac")
    );
    assert_eq!(
        request.remove("@VersionInfo").unwrap().as_string(),
        Some("libauthinstall-1033.0.2")
    );
    assert_eq!(&request, expected);
}

#[test]
fn only_trust_cache_rules_apply_to_the_entire_personalized_request() {
    let ids = plist_dict!({"BoardId":7,"ChipID":9,"Ap,Sample":true,"Other":8});
    let digest = Value::Data(vec![1; 48]);
    let rule = plist!({"Conditions":{"ApRawSecurityMode":true,"ApRequiresImage4":true},
        "Actions":{"EPRO":true,"ESEC":true,"Ignored":255}});
    for apply in [false, true] {
        let mut cache = component("cache", b"cache");
        if apply {
            cache
                .as_dictionary_mut()
                .unwrap()
                .get_mut("Info")
                .unwrap()
                .as_dictionary_mut()
                .unwrap()
                .insert(
                    "RestoreRequestRules".into(),
                    Value::Array(vec![rule.clone()]),
                );
        }
        let image = plist!({"Trusted":true,"Digest":digest.clone(),"Info":{"RestoreRequestRules":[rule.clone()]}});
        let identity = plist_dict!({"Manifest":{"PersonalizedDMG":image,"LoadableTrustCache":cache,
            "Untrusted":{"Info":{},"Trusted":false},"Extra":{"Info":{},"Trusted":true}}});
        let mut expected = plist_dict!({
            "@ApImg4Ticket":true,"@BBTicket":true,"Ap,Sample":true,
            "ApBoardID":7,"ApChipID":9,"ApECID":11,"ApNonce":Value::Data(vec![3;32]),
            "ApProductionMode":true,"ApSecurityDomain":1,"ApSecurityMode":true,
            "UID_MODE":false,"SepNonce":Value::Data(vec![0;20])
        });
        for (key, hash) in [
            ("PersonalizedDMG", digest.clone()),
            (
                "LoadableTrustCache",
                Value::Data(Sha384::digest(b"cache").to_vec()),
            ),
            ("Extra", Value::Data(Vec::new())),
        ] {
            let mut item = plist_dict!({"Trusted":true,"Digest":hash});
            if apply {
                item.insert("EPRO".into(), true.into());
                item.insert("ESEC".into(), true.into());
            }
            expected.insert(key.into(), Value::Dictionary(item));
        }
        check_tags(
            signing::personalized(&identity, &ids, 11, vec![3; 32]).unwrap(),
            &expected,
        );
    }
}

#[test]
fn cryptex_ticket_signs_only_personalized_digests_and_uses_binary_udid() {
    let identity = plist_dict!({
        "Cryptex1,ChipID":"0x10","Cryptex1,ProductClass":"0x21","Cryptex1,Type":3,
        "Cryptex1,SubType":2,"Cryptex1,UseProductClass":true,"Cryptex1,NonceDomain":7,
        "Cryptex1,Version":"1.2","Cryptex1,PreauthorizationVersion":"1.0",
        "Manifest":{"Cryptex1,GenericDmg":{"Info":{"Personalize":false}},
            "Cryptex1,GenericTrustCache":component("t",b"t"),
            "Cryptex1,GenericVolume":component("v",b"v"),
            "Cryptex1,CryptexInfoPlist":component("i",b"i")}
    });
    let ids = plist_dict!({"img4_chip_chip":258,"img4_chip_ecid":772,"img4_chip_clas":33,"img4_chip_cpro":1});
    let expected = plist_dict!({
        "@Cryptex1,Ticket":true,"Cryptex1,ChipID":16,"Cryptex1,ProductClass":33,
        "Cryptex1,Type":3,"Cryptex1,SubType":2,"Cryptex1,UseProductClass":true,
        "Cryptex1,NonceDomain":7,"Cryptex1,Version":"1.2","Cryptex1,PreauthorizationVersion":"1.0",
        "Cryptex1,ProductionMode":true,"Cryptex1,Nonce":Value::Data(vec![8;48]),
        "Cryptex1,UDID":Value::Data(vec![0,0,0,0,0,0,1,2,0,0,0,0,0,0,3,4]),
        "Cryptex1,UniqueTagList":Value::Data(Vec::new()),
        "Cryptex1,GenericTrustCache":{"Digest":Value::Data(Sha384::digest(b"t").to_vec())},
        "Cryptex1,GenericVolume":{"Digest":Value::Data(Sha384::digest(b"v").to_vec())},
        "Cryptex1,CryptexInfoPlist":{"Digest":Value::Data(Sha384::digest(b"i").to_vec())}
    });
    check_tags(
        signing::cryptex(&identity, &ids, &[8; 48]).unwrap(),
        &expected,
    );
}

#[tokio::test]
async fn interrupted_or_changed_upload_never_mounts() {
    for scenario in ["locked", "changed", "disconnect", "cancel"] {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("DeveloperDiskImage.dmg");
        fs::write(&file, b"disk").unwrap();
        fs::write(file.with_extension("dmg.signature"), b"sig").unwrap();
        let (image, sig) = bundle(&dir, 16).legacy().unwrap();
        let (mut client, mut stream) = peer();
        let peer = async move {
            let request = read_plist(&mut stream).await.unwrap();
            assert_eq!(request["Command"].as_string(), Some("ReceiveBytes"));
            if scenario == "disconnect" {
                return;
            }
            if scenario == "cancel" {
                assert_eq!(
                    stream.read_u8().await.unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof
                );
                return;
            }
            if scenario == "changed" {
                fs::write(file, b"changed").unwrap();
            }
            write_plist(&mut stream, &plist!({"Status":"ReceiveBytesAck"})).await;
            if scenario == "locked" {
                let mut buf = [0; 4];
                stream.read_exact(&mut buf).await.unwrap();
                write_plist(&mut stream, &plist!({"Error":"DeviceLocked"})).await;
            }
            assert!(read_plist(&mut stream).await.is_none());
        };
        let upload = async move {
            let result =
                tokio::time::timeout(Duration::from_millis(250), client.upload(image, sig, None))
                    .await;
            match scenario {
                "cancel" => assert!(result.is_err()),
                "locked" => {
                    assert_eq!(result.unwrap().unwrap_err().code(), ErrorCode::DeviceLocked);
                }
                _ => assert!(result.unwrap().is_err()),
            }
        };
        let script = peer;
        tokio::join!(upload, script);
    }
}

#[tokio::test]
async fn cryptex_disk_crosses_both_flow_control_windows() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("DeveloperDiskImage.dmg");
    fs::write(&path, vec![42; 150_000]).unwrap();
    fs::write(path.with_extension("dmg.signature"), [2]).unwrap();
    let (image, _) = bundle(&dir, 16).legacy().unwrap();
    let (socket, mut stream) = UnixStream::pair().unwrap();
    let send = transfer::install(
        Box::new(socket),
        image,
        [vec![2], vec![3], vec![4], vec![5]],
        idevice::xpc::Dictionary::new(),
    );
    let script = async {
        let args = routine(&mut stream, "install").await;
        assert!(args.contains_key("image"));
        for channel in [5, 7, 9, 11, 13] {
            read_transfer(&mut stream, channel).await;
        }
        respond(&mut stream, plist!({"error":1})).await;
    };
    let (result, ()) = tokio::join!(Box::pin(send), script);
    assert_eq!(result.unwrap_err().code(), ErrorCode::Rejected);
}

async fn read_transfer(stream: &mut UnixStream, channel: u32) {
    assert_eq!(frame(stream).await.1, channel);
    let (_, id, preamble) = frame(stream).await;
    assert_eq!(id, channel);
    assert_eq!(
        XPCMessage::decode(&preamble).unwrap().message_id,
        Some(u64::from((channel - 3) / 2))
    );
    if channel == 5 {
        for id in [0, 5] {
            stream.write_u32(0x408).await.unwrap();
            stream.write_u8(0).await.unwrap();
            stream.write_u32(id).await.unwrap();
            stream.write_u32(150_000).await.unwrap();
        }
    }
    let mut total = 0;
    for _ in 0..32 {
        let (flags, id, data) = frame(stream).await;
        assert_eq!(id, channel);
        assert!(data.len() <= 16384);
        if channel == 5 {
            assert!(data.iter().all(|b| *b == 42));
        }
        total += data.len();
        if flags == 1 {
            break;
        }
    }
    assert_eq!(total, if channel == 5 { 150_000 } else { 1 });
}

async fn cryptex_pair() -> (CryptexdClient<Box<dyn idevice::ReadWrite>>, UnixStream) {
    let (socket, stream) = UnixStream::pair().unwrap();
    (
        Box::pin(CryptexdClient::new(
            Box::new(socket) as Box<dyn idevice::ReadWrite>
        ))
        .await
        .unwrap(),
        stream,
    )
}

#[tokio::test]
async fn empty_cryptex_results_are_distinct_from_malformed_replies() {
    for (reply, valid) in [
        (plist!({"error":0}), true),
        (plist!({"error":0,"argv":{}}), true),
        (plist!({"argv":{"remote-cryptex-array":[]}}), true),
        (plist!({"argv":{"remote-cryptex-array":false}}), false),
        (plist!({"error":2}), false),
    ] {
        let (client, mut stream) = cryptex_pair().await;
        let script = async {
            assert!(routine(&mut stream, "copy-installed").await.is_empty());
            respond(&mut stream, reply).await;
        };
        let (result, ()) = tokio::join!(Box::pin(cryptex::installed(client)), script);
        assert_eq!(result.is_ok(), valid);
        if valid {
            assert_eq!(result.unwrap(), None);
        }
    }
}

#[tokio::test]
async fn cryptex_nonce_cannot_overlap_its_length_field() {
    for count in [3_u32, 4, 0, u32::MAX] {
        let (client, mut stream) = cryptex_pair().await;
        let script = async {
            let args = routine(&mut stream, "get-nonce").await;
            assert_eq!(args["nonce-domain-handle"].as_unsigned_integer(), Some(42));
            let mut blob = vec![0, 0, 1, 2, 3];
            blob.extend(count.to_le_bytes());
            respond(&mut stream, plist!({"argv":{"nonce":Value::Data(blob)}})).await;
        };
        let (result, ()) = tokio::join!(Box::pin(cryptex::nonce(client, 42)), script);
        assert_eq!(result.ok(), (count == 3).then_some(vec![1, 2, 3]));
    }
}

async fn checkin(listener: &TcpListener) -> tokio::net::TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    assert_eq!(
        read_tcp(&mut stream).await["Request"].as_string(),
        Some("RSDCheckin")
    );
    for request in ["RSDCheckin", "StartService"] {
        write_tcp(&mut stream, plist!({"Request":request})).await;
    }
    stream
}

async fn read_tcp(stream: &mut tokio::net::TcpStream) -> Dictionary {
    let size = stream.read_u32().await.unwrap();
    assert!(size < 64 * 1024);
    let mut bytes = vec![0; usize::try_from(size).unwrap()];
    stream.read_exact(&mut bytes).await.unwrap();
    plist::from_bytes(&bytes).unwrap()
}

async fn write_tcp(stream: &mut tokio::net::TcpStream, value: Value) {
    let mut bytes = Vec::new();
    value.to_writer_xml(&mut bytes).unwrap();
    stream
        .write_u32(u32::try_from(bytes.len()).unwrap())
        .await
        .unwrap();
    stream.write_all(&bytes).await.unwrap();
}

fn tunnel_session(listener: &TcpListener, version: &str) -> Session {
    use crate::session::{Connections, Tunnel};
    use idevice::rsd::{RsdHandshake, RsdService};
    let address = listener.local_addr().unwrap();
    let mut names = vec![
        "com.apple.mobile.lockdown.remote.trusted",
        "com.apple.mobile.mobile_image_mounter.shim.remote",
        "com.apple.instruments.dtservicehub",
    ];
    if version == "27.2.1" {
        names.push(cryptex::SERVICE);
    }
    let directory = RsdHandshake {
        services: names
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    RsdService {
                        entitlement: "test".into(),
                        port: address.port(),
                        uses_remote_xpc: name == cryptex::SERVICE,
                        features: Some(vec!["ReadIdentifiers".into(), "CryptexInstall".into()]),
                        service_version: None,
                    },
                )
            })
            .collect(),
        protocol_version: 7,
        properties: [
            ("UniqueDeviceID".into(), "test".into()),
            ("OSVersion".into(), version.into()),
        ]
        .into(),
        uuid: "test".into(),
    };
    Session::from_tunnel(
        Tunnel {
            connections: Connections::Routed(address),
            directory,
        },
        Duration::from_secs(2),
    )
    .unwrap()
}

async fn read_only_script(listener: &TcpListener, mounted: bool) {
    let mut lock = checkin(listener).await;
    for (key, value) in [("DeviceLocked", false), ("DeveloperModeStatus", true)] {
        let req = read_tcp(&mut lock).await;
        assert_eq!(req["Request"].as_string(), Some("GetValue"));
        assert_eq!(req["Key"].as_string(), Some(key));
        write_tcp(&mut lock, plist!({"Value":value})).await;
    }
    let (mut cryptex, _) = listener.accept().await.unwrap();
    assert!(routine(&mut cryptex, "copy-installed").await.is_empty());
    respond(&mut cryptex, plist!({"error":0,"argv":{}})).await;
    let mut service = checkin(listener).await;
    assert_eq!(read_tcp(&mut service).await, command("CopyDevices"));
    write_tcp(
        &mut service,
        plist!({"EntryList":[{"DiskImageType":"Personalized","IsMounted":mounted}]}),
    )
    .await;
    for socket in [&mut lock, &mut service] {
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    }
    finish_xpc(cryptex).await;
}

// Leave the socket open until idevice has acknowledged the final DATA frame.
async fn finish_xpc(stream: tokio::net::TcpStream) {
    let mut remaining = Vec::new();
    stream.take(64).read_to_end(&mut remaining).await.unwrap();
    assert!(remaining.len() <= 26);
    for frame in remaining.chunks(13) {
        assert_eq!(frame.get(..4), Some(&[0, 0, 4, 8][..]));
    }
}

#[tokio::test]
async fn ipad_status_and_ensure_without_consent_only_read_state() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut session = tunnel_session(&listener, "27.2.1");
    let script = async {
        read_only_script(&listener, false).await;
        read_only_script(&listener, false).await;
    };
    let work = async {
        let state = status(&mut session).await.unwrap();
        assert_eq!(state.version, "27.2.1");
        assert_eq!(state.mechanism, Mechanism::Cryptex1);
        assert_eq!(state.cryptex_installed, State::No);
        assert!(!state.mounted());
        assert!(state.to_string().contains("Instruments"));
        let err = ensure(&mut session, &Options::default()).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::ConfirmationRequired);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(script, work);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn negative_lookup_overrides_a_stale_signature() {
    let (mut client, mut stream) = peer();
    write_plist(
        &mut stream,
        &plist!({"ImagePresent":false,"ImageSignature":Value::Data(vec![4])}),
    )
    .await;
    assert_eq!(client.lookup("Developer").await.unwrap(), State::No);
}

async fn legacy_status(listener: &TcpListener, mounted: bool) {
    let mut lock = checkin(listener).await;
    for (key, value) in [("DeviceLocked", false), ("DeveloperModeStatus", true)] {
        assert_eq!(read_tcp(&mut lock).await["Key"].as_string(), Some(key));
        write_tcp(&mut lock, plist!({"Value":value})).await;
    }
    let mut client = checkin(listener).await;
    assert_eq!(read_tcp(&mut client).await, command("CopyDevices"));
    write_tcp(
        &mut client,
        plist!({"EntryList":[{"DiskImageType":"Developer","IsMounted":mounted}]}),
    )
    .await;
}

#[tokio::test]
async fn legacy_ensure_mounts_without_signing_or_an_app_service() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport/16.7 (20H19)");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("DeveloperDiskImage.dmg"), b"disk").unwrap();
    fs::write(path.join("DeveloperDiskImage.dmg.signature"), b"sig").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut session = tunnel_session(&listener, "16.7.1");
    let options = Options {
        image: Some(dir.path().to_owned()),
        ..Options::default()
    };
    let script = async {
        legacy_status(&listener, false).await;
        let mut client = checkin(&listener).await;
        let upload = read_tcp(&mut client).await;
        assert_eq!(upload["Command"].as_string(), Some("ReceiveBytes"));
        assert_eq!(upload["ImageType"].as_string(), Some("Developer"));
        write_tcp(&mut client, plist!({"Status":"ReceiveBytesAck"})).await;
        let mut data = [0; 4];
        client.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"disk");
        write_tcp(&mut client, plist!({"Status":"Complete"})).await;
        assert_eq!(
            read_tcp(&mut client).await["Command"].as_string(),
            Some("MountImage")
        );
        write_tcp(&mut client, plist!({"Status":"Complete"})).await;
        legacy_status(&listener, true).await;
    };
    let work = async {
        let report = ensure(&mut session, &options).await.unwrap();
        assert_eq!(report.mounted, Some(Mechanism::Legacy));
        assert!(!report.contacted_apple);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(script, work);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn maintenance_requests_are_sent_once_on_separate_connections() {
    use diagnostics::Nonce;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut session = tunnel_session(&listener, "27.2.1");
    let script = async {
        for command_name in ["RollPersonalizationNonce", "RollCryptexNonce"] {
            let mut stream = checkin(&listener).await;
            assert_eq!(read_tcp(&mut stream).await, command(command_name));
            write_tcp(&mut stream, plist!({"Status":"Complete"})).await;
        }
        let (mut stream, _) = listener.accept().await.unwrap();
        let args = routine(&mut stream, "roll-nonce").await;
        assert_eq!(args["nonce-domain-handle"].as_unsigned_integer(), Some(7));
        respond(&mut stream, plist!({"error":0})).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let args = routine(&mut stream, "uninstall").await;
        assert_eq!(
            args["remote-cryptex-identifier"].as_string(),
            Some("com.apple.MobileAsset.DDI")
        );
        respond(&mut stream, plist!({"error":0})).await;
        finish_xpc(stream).await;
    };
    let work = async {
        for nonce in [Nonce::Personalization, Nonce::Cryptex, Nonce::Domain(7)] {
            diagnostics::roll_nonce(&mut session, nonce).await.unwrap();
        }
        cryptex::remove(&mut session, "com.apple.MobileAsset.DDI")
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(script, work);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn personalized_unmount_uses_the_developer_mount_point_only() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut session = tunnel_session(&listener, "27.2.1");
    let script = async {
        read_only_script(&listener, true).await;
        let mut stream = checkin(&listener).await;
        let req = read_tcp(&mut stream).await;
        assert_eq!(
            req,
            plist_dict!({"Command":"UnmountImage","MountPath":"/System/Developer"})
        );
        write_tcp(&mut stream, plist!({"Status":"Complete"})).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(Box::pin(unmount(&mut session)), script);
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cryptex_probe_reports_only_identifier_count_and_nonce_size() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut session = tunnel_session(&listener, "27.2.1");
    let script = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert!(
            routine(&mut stream, "read-personalization-id")
                .await
                .is_empty()
        );
        respond(
            &mut stream,
            plist!({"argv":{"img4_chip_ecid":12345,"img4_chip_chip":23}}),
        )
        .await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let args = routine(&mut stream, "get-nonce").await;
        assert_eq!(args["nonce-domain-handle"].as_unsigned_integer(), Some(7));
        respond(
            &mut stream,
            plist!({"argv":{"nonce":Value::Data(vec![0,0,42,1,0,0,0])}}),
        )
        .await;
        finish_xpc(stream).await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(
            Box::pin(diagnostics::probe_cryptex(&mut session, 7)),
            script
        );
        assert_eq!(
            serde_json::to_value(result.unwrap()).unwrap(),
            serde_json::json!({"identifier_count":2,"nonce_bytes":1,"manifest_cached":null})
        );
    })
    .await
    .unwrap();
}

#[test]
fn malformed_restore_rules_cannot_change_trust_or_replace_the_device_nonce() {
    let ids = plist_dict!({"BoardId":2,"ChipID":3});
    for action in [
        plist!({"Digest":false}),
        plist!({"Trusted":false}),
        plist!({"EPRO":[true]}),
    ] {
        let identity = plist_dict!({"Manifest":{
            "LoadableTrustCache":{"Trusted":true,"Info":{"RestoreRequestRules":[{"Conditions":{},"Actions":action}]}},
            "PersonalizedDMG":component("disk",b"data")
        }});
        assert!(signing::personalized(&identity, &ids, 1, vec![2]).is_err());
    }
    let identity = plist_dict!({"Manifest":{
        "LoadableTrustCache":component("cache",b"t"),"PersonalizedDMG":component("disk",b"data"),
        "ApNonce":component("extra",b"other")
    }});
    assert!(signing::personalized(&identity, &ids, 1, vec![2]).is_err());
}

#[test]
#[ignore = "Set XDEV_TEST_XIP to a local Xcode archive with board and Cryptex identities"]
#[expect(
    clippy::disallowed_methods,
    reason = "opt-in test process boundary for the archive path"
)]
fn local_xcode_archive() {
    let input = std::env::var_os("XDEV_TEST_XIP").unwrap();
    let dir = TempDir::new().unwrap();
    let options = Options {
        staging: Some(dir.path().into()),
        image: Some(input.into()),
        ..Options::default()
    };
    let active = std::sync::Arc::new(());
    let bundle = Bundle::find(
        &options,
        OsVersion::new(27, 2),
        std::sync::Arc::downgrade(&active),
    )
    .unwrap();
    let manifest = bundle.manifest().unwrap();
    let ids = manifest["BuildIdentities"].as_array().unwrap();
    let boards: Vec<_> = ids
        .iter()
        .filter_map(Value::as_dictionary)
        .filter(|id| id.get("ApBoardID").is_some() && id.get("ApChipID").is_some())
        .collect();
    eprintln!("{} identities, {} boards", ids.len(), boards.len());
    let board = boards.first().unwrap();
    let ids = plist_dict!({"BoardId":7,"ChipID":9});
    signing::personalized(board, &ids, 11, vec![3; 32]).unwrap();
    for key in ["PersonalizedDMG", "LoadableTrustCache"] {
        let payload = bundle.payload(board, key).unwrap();
        eprintln!("Verified {key} ({} bytes)", payload.size);
    }
    let identity = cryptex::identity(&manifest).unwrap();
    let ids = plist_dict!({"img4_chip_chip":258,"img4_chip_ecid":772,"img4_chip_cpro":1});
    signing::cryptex(identity, &ids, &[8; 48]).unwrap();
    let (_, assets) = cryptex::load(&bundle, identity).unwrap();
    assets.nonce_domain().unwrap();
    assets.cryptex1_properties().unwrap();
    for key in ["Cryptex1,Version", "Cryptex1,PreauthorizationVersion"] {
        eprintln!("{key} {:?}", identity.get(key));
    }
    drop(bundle);
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn recognizes_both_cryptex_variants_and_only_the_known_demotion_condition() {
    for variant in [
        "Cryptex Developer Disk Image",
        "Developer Disk Image Cryptex",
    ] {
        let manifest = plist_dict!({"BuildIdentities":[{"Info":{"Variant":variant}}]});
        assert!(cryptex::identity(&manifest).is_some());
    }
    let ids = plist_dict!({"BoardId":7,"ChipID":9});
    for policy in ["Demote", "Other"] {
        let mut cache = component("cache", b"cache");
        let rules =
            plist!([{"Conditions":{"ApDemotionPolicyOverride":policy},"Actions":{"EPRO":true}}]);
        cache
            .as_dictionary_mut()
            .unwrap()
            .get_mut("Info")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert("RestoreRequestRules".into(), rules);
        let board = plist_dict!({"Manifest":{"PersonalizedDMG":component("disk",b"disk"),"LoadableTrustCache":cache}});
        let request = signing::personalized(&board, &ids, 11, vec![3; 32]);
        assert_eq!(request.is_ok(), policy == "Demote");
    }
}

#[test]
fn legacy_fallback_finds_sdk_device_support_but_never_overrides_explicit_input() {
    let dir = TempDir::new().unwrap();
    let app = dir.path().join("Xcode.app");
    let support = app.join("Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport/16.99");
    fs::create_dir_all(&support).unwrap();
    fs::write(support.join("DeveloperDiskImage.dmg"), b"disk").unwrap();
    fs::write(support.join("DeveloperDiskImage.dmg.signature"), b"sig").unwrap();
    let mut options = Options {
        fallback: vec![app],
        ..Options::default()
    };
    // No Xcode has this version, so one installed on this computer can't answer instead.
    let version = OsVersion::new(16, 99);
    let bundle = Bundle::find(&options, version, std::sync::Weak::new()).unwrap();
    assert_eq!(bundle.legacy().unwrap().1, b"sig");
    options.image = Some(dir.path().join("absent"));
    assert!(Bundle::find(&options, version, std::sync::Weak::new()).is_err());
}
