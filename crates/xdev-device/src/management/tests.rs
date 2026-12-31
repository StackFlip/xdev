use super::*;
use crate::fake::{read_plist, write_plist};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, net::UnixStream};

fn pair() -> (Wire, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    (
        Wire {
            device: idevice::Idevice::new(Box::new(a), "test"),
            timeout: Duration::from_secs(2),
        },
        b,
    )
}
#[tokio::test]
async fn list_and_dump_only_private_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("profiles");
    let (mut w, mut peer) = pair();
    let (result, ()) = tokio::join!(misagent(&mut w, Provision::Dump(&out)), async {
        assert_eq!(
            read_plist(&mut peer).await.unwrap()["MessageType"].as_string(),
            Some("CopyAll")
        );
        let data = wire::encode(
            &dict([
                ("UUID", "AB12".into()),
                ("Name", "Demo".into()),
                ("Secret", "hidden".into()),
            ])
            .into(),
        )
        .unwrap();
        write_plist(
            &mut peer,
            &dict([
                ("Status", 0.into()),
                ("Payload", Value::Array(vec![Value::Data(data)])),
            ])
            .into(),
        )
        .await;
    });
    let row = result.unwrap();
    assert_eq!(row[0]["name"], "Demo");
    assert!(!row.to_string().contains("hidden"));
    assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        out.join("AB12.mobileprovision")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
#[tokio::test]
async fn oversized_nesting_is_rejected() {
    let (mut wire, mut peer) = pair();
    let nested = (0..49).fold(true.into(), |v, _| Value::Array(vec![v]));
    let (result, ()) = tokio::join!(wire.read(), write_plist(&mut peer, &nested));
    assert!(result.is_err());
}
#[tokio::test]
async fn rejected_malformed_oversized_and_disconnect() {
    for case in 0..4 {
        let (mut w, mut peer) = pair();
        let (result, ()) = tokio::join!(misagent(&mut w, Provision::Remove("AB12")), async move {
            assert_eq!(
                read_plist(&mut peer).await.unwrap()["ProfileID"].as_string(),
                Some("AB12")
            );
            match case {
                0 => write_plist(&mut peer, &dict([("Status", 1.into())]).into()).await,
                1 => write_plist(&mut peer, &true.into()).await,
                2 => peer.write_u32(u32::MAX).await.unwrap(),
                _ => {}
            }
        });
        assert!(result.is_err());
    }
}
