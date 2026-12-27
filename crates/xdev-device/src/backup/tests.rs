use super::*;
use idevice::Idevice;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::UnixStream;

fn pair() -> (Wire, Wire) {
    let (a, b) = UnixStream::pair().unwrap();
    let make = |s| Wire {
        device: Idevice::new(Box::new(s), "test"),
        timeout: Duration::from_secs(3),
    };
    (make(a), make(b))
}
fn store() -> (TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    let root = Store::open(&temp.path().join("private"), "id", true).unwrap();
    root.mkdir("id").unwrap();
    (temp, root)
}
async fn frame(w: &mut Wire, items: Vec<Value>) {
    w.send(&Value::Array(items)).await.unwrap();
}
async fn handshake(w: &mut Wire) {
    frame(
        w,
        vec!["DLMessageVersionExchange".into(), 400.into(), 0.into()],
    )
    .await;
    assert_eq!(
        w.read().await.unwrap().as_array().unwrap()[1].as_string(),
        Some("DLVersionsOk")
    );
    frame(w, vec!["DLMessageDeviceReady".into()]).await;
    let hello = w.read().await.unwrap();
    assert_eq!(
        hello.as_array().unwrap()[1].as_dictionary().unwrap()["MessageName"].as_string(),
        Some("Hello")
    );
    frame(
        w,
        vec![
            "DLMessageProcessMessage".into(),
            dict([("ErrorCode", 0.into()), ("ProtocolVersion", 2.1.into())]).into(),
        ],
    )
    .await;
    let cmd = w.read().await.unwrap();
    assert_eq!(
        cmd.as_array().unwrap()[1].as_dictionary().unwrap()["MessageName"].as_string(),
        Some("Backup")
    );
}
async fn status(w: &mut Wire, expected: i64) -> Value {
    let frame = w.read().await.unwrap().into_array().unwrap();
    assert_eq!(frame[0].as_string(), Some("DLMessageStatusResponse"));
    assert_eq!(
        frame[1].as_unsigned_integer(),
        Some(expected.cast_unsigned())
    );
    if expected == -13 {
        assert_eq!(frame[2].as_string(), Some("Multi status"));
    }
    frame[3].clone()
}
async fn upload(w: &mut Wire, name: &str) {
    frame(
        w,
        vec!["DLMessageUploadFiles".into(), 0.into(), 45.0.into()],
    )
    .await;
    for path in ["device", name] {
        w.write(&u32::try_from(path.len()).unwrap().to_be_bytes())
            .await
            .unwrap();
        w.write(path.as_bytes()).await.unwrap();
    }
}
#[tokio::test]
async fn negotiated_backup() {
    let (temp, root) = store();
    let (mut w, mut peer) = pair();
    let mut progress = Vec::new();
    let (result, ()) = tokio::join!(
        async {
            link::connect(&mut w).await?;
            link::run(
                &mut w,
                Some(&root),
                request("id", Action::Create { full: true }, None),
                |p| {
                    progress.push(p);
                    Ok(())
                },
            )
            .await
        },
        async {
            handshake(&mut peer).await;
            frame(&mut peer, vec!["DLMessageGetFreeDiskSpace".into()]).await;
            assert!(status(&mut peer, 0).await.as_unsigned_integer().unwrap() > 0);
            upload(&mut peer, "id/file").await;
            peer.write(&[0, 0, 0, 4, 12, 1, 2, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            status(&mut peer, 0).await;
            let path = temp.path().join("private/id/file");
            assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            frame(
                &mut peer,
                vec![
                    "DLMessageMoveItems".into(),
                    dict([("id/file", "id/next".into())]).into(),
                    0.into(),
                    57.into(),
                ],
            )
            .await;
            status(&mut peer, 0).await;
            assert!(!path.exists());
            check_download(&mut peer).await;
            frame(
                &mut peer,
                vec![
                    "DLMessageRemoveItems".into(),
                    Value::Array(vec!["id/next".into()]),
                ],
            )
            .await;
            status(&mut peer, 0).await;
            assert!(!temp.path().join("private/id/next").exists());
            frame(
                &mut peer,
                vec![
                    "DLMessageProcessMessage".into(),
                    dict([("ErrorCode", 0.into())]).into(),
                ],
            )
            .await;
            assert_eq!(
                peer.read().await.unwrap().as_array().unwrap()[0].as_string(),
                Some("DLMessageDisconnect")
            );
        }
    );
    result.unwrap();
    assert_eq!(progress, vec![45.0, 57.0]);
}
#[tokio::test]
async fn disconnect_and_hostile_paths() {
    let (temp, root) = store();
    root.put("id/file", b"old").unwrap();
    symlink(temp.path(), temp.path().join("private/id/link")).unwrap();
    for name in [
        "id/file",
        "../escape",
        "id/../escape",
        "id/link/escape",
        "/abs",
        "id//escape",
        "id/./escape",
        "id/\\escape",
    ] {
        let (mut w, mut peer) = pair();
        let (result, ()) = tokio::join!(
            link::run(&mut w, Some(&root), Dictionary::new(), |_| Ok(())),
            async move {
                peer.read().await.unwrap();
                upload(&mut peer, name).await;
                if name == "id/file" {
                    peer.write(&[0, 0, 0, 9, 12, 1]).await.unwrap();
                } else {
                    let response = peer.read().await.unwrap();
                    assert_ne!(
                        response.as_array().unwrap()[1].as_unsigned_integer(),
                        Some(0)
                    );
                }
            }
        );
        assert!(result.is_err());
    }
    assert_eq!(
        std::fs::read(temp.path().join("private/id/file")).unwrap(),
        b"old"
    );
    assert!(!temp.path().join("escape").exists());
    assert!(!temp.path().join("private/id/.xdev-upload-part").exists());
    assert!(root.rename("id/file", "id/link/file").is_err());
    assert!(root.remove("id/link").is_err());
}
#[tokio::test]
async fn missing_file_returns_device_link_codes() {
    let (_temp, root) = store();
    let (mut w, mut peer) = pair();
    let (result, ()) = tokio::join!(
        link::run(&mut w, Some(&root), Dictionary::new(), |_| Ok(())),
        async {
            peer.read().await.unwrap();
            frame(
                &mut peer,
                vec![
                    "DLMessageDownloadFiles".into(),
                    Value::Array(vec!["id/x".into()]),
                ],
            )
            .await;
            assert_eq!(
                peer.raw(8).await.unwrap().get(4..),
                Some(b"id/x".as_slice())
            );
            let size = peer.number().await.unwrap();
            assert_eq!(peer.raw(size as usize).await.unwrap()[0], 6);
            assert_eq!(peer.number().await.unwrap(), 0);
            let errors = status(&mut peer, -13).await;
            assert_eq!(
                errors.as_dictionary().unwrap()["id/x"]
                    .as_dictionary()
                    .unwrap()["DLFileErrorCode"]
                    .as_unsigned_integer(),
                Some((-6i64).cast_unsigned())
            );
            frame(
                &mut peer,
                vec![
                    "DLMessageProcessMessage".into(),
                    dict([("ErrorCode", 205.into())]).into(),
                ],
            )
            .await;
        }
    );
    assert_eq!(result.unwrap_err().code(), ErrorCode::InvalidArgument);
}
async fn check_download(peer: &mut Wire) {
    frame(
        peer,
        vec![
            "DLMessageDownloadFiles".into(),
            Value::Array(vec!["id/next".into()]),
        ],
    )
    .await;
    assert_eq!(peer.number().await.unwrap(), 7);
    assert_eq!(peer.raw(7).await.unwrap(), b"id/next");
    assert_eq!(
        peer.raw(17).await.unwrap(),
        [0, 0, 0, 4, 12, 1, 2, 3, 0, 0, 0, 1, 0, 0, 0, 0, 0]
    );
    status(peer, 0).await;
}
#[tokio::test]
async fn info_cannot_mutate_files() {
    let (_dir, root) = store();
    root.put("id/file", b"original").unwrap();
    let (mut client, mut peer) = pair();
    let (result, ()) = tokio::join!(
        link::run(
            &mut client,
            Some(&root),
            request("id", Action::Info, None),
            |_| Ok(())
        ),
        async {
            peer.read().await.unwrap();
            frame(
                &mut peer,
                vec![
                    "DLMessageRemoveItems".into(),
                    Value::Array(vec!["id/file".into()]),
                ],
            )
            .await;
            status(&mut peer, -1).await;
        }
    );
    assert!(result.is_err());
    assert_eq!(root.read("id/file").unwrap().metadata().unwrap().len(), 8);
}
#[test]
fn refuse_hard_links_and_concurrent_writers() {
    let (temp, root) = store();
    let folder = temp.path().join("private");
    assert!(Store::open(&folder, "id", false).is_err());
    let out = temp.path().join("other");
    std::fs::write(&out, b"other").unwrap();
    std::fs::hard_link(&out, folder.join("id/file")).unwrap();
    assert!(root.read("id/file").is_err());
    assert!(root.put("id/file", b"new").is_err());
    assert_eq!(std::fs::read(&out).unwrap(), b"other");
}
#[test]
fn restore_password_goes_only_in_options() {
    let restore = request(
        "id",
        Action::Restore(Dictionary::new()),
        Some("sample".into()),
    );
    assert!(!restore.contains_key("Password"));
    assert_eq!(
        restore["Options"].as_dictionary().unwrap()["Password"].as_string(),
        Some("sample")
    );
    let action = Action::Change {
        old: Some("sample".into()),
        new: None,
    };
    assert!(!format!("{action:?}").contains("sample"));
    let change = request("id", action, None);
    assert_eq!(change["OldPassword"].as_string(), Some("sample"));
    assert!(!change.contains_key("NewPassword"));
}
#[test]
fn bounded_directory_copy_and_full_destination_checks() {
    let (_dir, root) = store();
    root.put("id/a/b/file", b"file").unwrap();
    root.copy("id/a", "id/c").unwrap();
    assert_eq!(
        root.read("id/c/b/file").unwrap().metadata().unwrap().len(),
        4
    );
    assert!(root.copy("id/a", "id/a/sub").is_err());
    assert!(initialize(&root, "id", true, "17.0").is_err());
    root.remove("id/c").unwrap();
    assert!(root.read("id/c/b/file").is_err());
}
#[tokio::test]
async fn impossible_file_length_and_wrong_version_are_rejected() {
    let (_dir, root) = store();
    let (mut client, mut peer) = pair();
    frame(
        &mut peer,
        vec!["DLMessageVersionExchange".into(), 401.into(), 0.into()],
    )
    .await;
    assert!(link::connect(&mut client).await.is_err());
    let (result, ()) = tokio::join!(
        link::run(&mut client, Some(&root), Dictionary::new(), |_| Ok(())),
        async {
            peer.read().await.unwrap();
            frame(&mut peer, vec!["DLMessageUploadFiles".into()]).await;
            peer.write(&u32::MAX.to_be_bytes()).await.unwrap();
        }
    );
    assert_eq!(result.unwrap_err().code(), ErrorCode::Protocol);
}

#[tokio::test]
async fn purge_refusal_does_not_abort_the_session() {
    let (_dir, root) = store();
    let (mut client, mut peer) = pair();
    let (result, ()) = tokio::join!(
        link::run(&mut client, Some(&root), Dictionary::new(), |_| Ok(())),
        async {
            peer.read().await.unwrap();
            frame(
                &mut peer,
                vec!["DLMessagePurgeDiskSpace".into(), Dictionary::new().into()],
            )
            .await;
            let reply = peer.read().await.unwrap().into_array().unwrap();
            assert_eq!(reply[1].as_unsigned_integer(), Some(u64::MAX));
            assert_eq!(
                reply[2].as_string(),
                Some("DLPurgeDiskSpace failed to purge")
            );
            assert_eq!(reply[3].as_unsigned_integer(), Some(0));
            frame(
                &mut peer,
                vec![
                    "DLMessageProcessMessage".into(),
                    dict([("ErrorCode", 105.into())]).into(),
                ],
            )
            .await;
        }
    );
    assert_eq!(result.unwrap_err().code(), ErrorCode::LocalIo);
}
#[test]
fn reject_unfinished_snapshot() {
    let (_dir, root) = store();
    for file in [
        "Info.plist",
        "Manifest.db",
        "Manifest.plist",
        "Status.plist",
    ] {
        root.put(
            &format!("id/{file}"),
            &encode(&dict([("SnapshotState", "pending".into())]).into()).unwrap(),
        )
        .unwrap();
    }
    assert!(existing(&root, "id").is_err());
}
#[test]
fn restore_requires_password_only_for_encrypted_backup() {
    let (_dir, root) = store();
    for encrypted in [true, false] {
        root.put(
            "id/Manifest.plist",
            &encode(&dict([("IsEncrypted", encrypted.into())]).into()).unwrap(),
        )
        .unwrap();
        assert_eq!(check_restore(&root, "id", None).is_ok(), !encrypted);
        assert_eq!(
            check_restore(&root, "id", Some("secret")).is_ok(),
            encrypted
        );
    }
}
#[tokio::test]
async fn extraction_is_isolated_from_the_source() {
    for (action, name) in [
        (Action::Unback, "_unback_/HomeDomain/a"),
        (
            Action::Extract {
                domain: "HomeDomain".into(),
                path: "a".into(),
            },
            "id/a",
        ),
    ] {
        let (temp, root) = store();
        root.put("id/a", b"original").unwrap();
        let (mut client, mut peer) = pair();
        let (result, ()) = tokio::join!(
            link::run(
                &mut client,
                Some(&root),
                request("id", action, None),
                |_| Ok(())
            ),
            async {
                peer.read().await.unwrap();
                upload(&mut peer, name).await;
                peer.write(&[0, 0, 0, 2, 12, 42, 0, 0, 0, 1, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                status(&mut peer, 0).await;
                frame(
                    &mut peer,
                    vec![
                        "DLMessageProcessMessage".into(),
                        dict([("ErrorCode", 0.into())]).into(),
                    ],
                )
                .await;
            }
        );
        result.unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("private/unpacked").join(name)).unwrap(),
            [42]
        );
        assert_eq!(
            std::fs::read(temp.path().join("private/id/a")).unwrap(),
            b"original"
        );
    }
}
#[test]
fn extraction_refuses_existing_output_and_links() {
    let (dir, root) = store();
    let out = root.unpacked().unwrap();
    assert!(root.unpacked().is_err());
    symlink(dir.path(), dir.path().join("private/unpacked/link")).unwrap();
    for path in [
        "../escape",
        "/abs",
        "link/escape",
        "a/../escape",
        "node_modules/escape",
    ] {
        assert!(out.put(path, b"x").is_err());
    }
    assert!(!dir.path().join("escape").exists());
}
#[tokio::test]
async fn missing_hash_bucket_is_empty_and_copy_lists_metadata() {
    let (_tmp, root) = store();
    root.put("id/aa/file", b"data").unwrap();
    let (mut client, mut peer) = pair();
    let (result, ()) = tokio::join!(
        link::run(&mut client, Some(&root), Dictionary::new(), |_| Ok(())),
        async {
            peer.read().await.unwrap();
            frame(
                &mut peer,
                vec!["DLContentsOfDirectory".into(), "id/bb".into()],
            )
            .await;
            assert!(
                status(&mut peer, 0)
                    .await
                    .as_dictionary()
                    .unwrap()
                    .is_empty()
            );
            frame(
                &mut peer,
                vec!["DLMessageCreateDirectory".into(), "id/bb".into()],
            )
            .await;
            status(&mut peer, 0).await;
            frame(
                &mut peer,
                vec![
                    "DLMessageCopyItem".into(),
                    "id/aa/file".into(),
                    "id/bb/other".into(),
                ],
            )
            .await;
            status(&mut peer, 0).await;
            frame(
                &mut peer,
                vec!["DLContentsOfDirectory".into(), "id/bb".into()],
            )
            .await;
            let listing = status(&mut peer, 0).await;
            let item = listing.as_dictionary().unwrap()["other"]
                .as_dictionary()
                .unwrap();
            assert_eq!(item["DLFileType"].as_string(), Some("DLFileTypeRegular"));
            assert_eq!(item["DLFileSize"].as_unsigned_integer(), Some(4));
            assert!(item["DLFileModificationDate"].as_date().is_some());
            frame(
                &mut peer,
                vec![
                    "DLMessageProcessMessage".into(),
                    dict([("ErrorCode", 0.into())]).into(),
                ],
            )
            .await;
        }
    );
    result.unwrap();
}
#[test]
fn full_backup_option_is_explicit() {
    let msg = request("id", Action::Create { full: true }, None);
    assert_eq!(
        msg["Options"].as_dictionary().unwrap()["ForceFullBackup"].as_boolean(),
        Some(true)
    );
    assert!(!request("id", Action::Incremental, None).contains_key("Options"));
}
#[tokio::test]
async fn end_marker_after_data_is_distinct_from_upload_error() {
    for marker in [&[0, 0, 0, 1, 11][..], &[0, 0, 0, 2, 11, 42][..]] {
        let (dir, root) = store();
        root.put("id/file", b"old").unwrap();
        let (mut client, mut peer) = pair();
        let (result, ()) = tokio::join!(
            link::run(&mut client, Some(&root), Dictionary::new(), |_| Ok(())),
            async {
                peer.read().await.unwrap();
                upload(&mut peer, "id/file").await;
                peer.write(&[0, 0, 0, 2, 12, 1]).await.unwrap();
                peer.write(marker).await.unwrap();
                if marker.len() == 5 {
                    peer.write(&[0; 4]).await.unwrap();
                    status(&mut peer, 0).await;
                    frame(
                        &mut peer,
                        vec![
                            "DLMessageProcessMessage".into(),
                            dict([("ErrorCode", 0.into())]).into(),
                        ],
                    )
                    .await;
                }
            }
        );
        assert_eq!(result.is_ok(), marker.len() == 5);
        let contents = std::fs::read(dir.path().join("private/id/file")).unwrap();
        assert_eq!(contents, if result.is_ok() { &[1][..] } else { b"old" });
    }
}

#[test]
fn interrupted_update_prevents_reusing_stale_finished_status() {
    let (dir, root) = store();
    drop(root);
    let folder = dir.path().join("private");
    std::fs::write(folder.join(".xdev-id.incomplete"), []).unwrap();
    assert!(Store::open(&folder, "id", false).is_err());
    assert!(Store::open(&folder, "other", false).is_ok());
}
#[test]
fn completed_update_removes_private_marker() {
    let (dir, root) = store();
    root.mark_incomplete().unwrap();
    let path = dir.path().join("private/.xdev-id.incomplete");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert!(root.remove(".xdev-id.incomplete").is_err());
    root.mark_complete().unwrap();
    assert!(!path.exists());
}
