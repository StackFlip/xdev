use super::*;
use crate::fake::{read_plist, write_plist};
use crate::management::wire::{dict, encode};
use idevice::restore::{
    ComponentSource, DataPortConnector, RestoreContext, RestoredClient, run_restore,
};
use idevice::{Idevice, IdeviceError};
use std::pin::Pin;
use tokio::net::UnixStream;

fn build() -> Dictionary {
    let item = dict([("Info", dict([("Path", "Firmware/test".into())]).into())]);
    let manifest: Dictionary = ["iBSS", "iBEC", "OS", "RestoreRamDisk"]
        .into_iter()
        .map(|name| (name.to_owned(), Value::Dictionary(item.clone())))
        .collect();
    let identity = dict([
        ("Manifest", manifest.into()),
        (
            "Info",
            dict([
                ("DeviceClass", "testap".into()),
                ("RestoreBehavior", "Update".into()),
            ])
            .into(),
        ),
    ]);
    dict([
        ("ProductVersion", "19.0".into()),
        ("ProductBuildVersion", "23A1".into()),
        (
            "SupportedProductTypes",
            Value::Array(vec!["iPad1,1".into()]),
        ),
        ("BuildIdentities", Value::Array(vec![identity.into()])),
    ])
}
fn synthetic_ipsw(data: &[u8]) -> Vec<u8> {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let len = u32::try_from(data.len()).unwrap().to_le_bytes();
    let name = b"BuildManifest.plist";
    let mut local = vec![0; 30];
    local[..4].copy_from_slice(b"PK\x03\x04");
    local[14..18].copy_from_slice(&crc.sum().to_le_bytes());
    local[18..22].copy_from_slice(&len);
    local[22..26].copy_from_slice(&len);
    local[26] = u8::try_from(name.len()).unwrap();
    let mut central = vec![0; 46];
    central[..4].copy_from_slice(b"PK\x01\x02");
    central[16..30].copy_from_slice(&local[14..28]);
    central.extend(name);
    local.extend(name);
    local.extend(data);
    let mut end = vec![0; 22];
    end[..4].copy_from_slice(b"PK\x05\x06");
    end[8] = 1;
    end[10] = 1;
    end[12..16].copy_from_slice(&u32::try_from(central.len()).unwrap().to_le_bytes());
    end[16..20].copy_from_slice(&u32::try_from(local.len()).unwrap().to_le_bytes());
    local.extend(central);
    local.extend(end);
    local
}
#[test]
fn local_archive_rejects_erase_mismatch_downgrade_and_damage() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("local.ipsw");
    let mut bytes = synthetic_ipsw(&encode(&Value::Dictionary(build())).unwrap());
    std::fs::write(&path, &bytes).unwrap();
    let (manifest, _) = archive::read(&path).unwrap();
    let mut hw = Hardware {
        product: "iPad1,1".into(),
        model: "TestAP".into(),
        version: OsVersion::new(18, 0),
        build: "22A1".into(),
    };
    assert_eq!(validate(&manifest, &hw, false).unwrap(), ("19.0", "23A1"));
    assert!(validate(&manifest, &hw, true).is_err());
    hw.version = OsVersion::new(20, 0);
    assert!(validate(&manifest, &hw, false).is_err());
    bytes[60] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert!(archive::read(&path).is_err());
}
#[test]
fn sysfs_modes_and_no_network_without_consent() {
    let temp = tempfile::tempdir().unwrap();
    for id in ["1281", "1227", "1111"] {
        let dir = temp.path().join(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("idVendor"), "05ac\n").unwrap();
        std::fs::write(dir.join("idProduct"), id).unwrap();
    }
    assert_eq!(modes(temp.path()).unwrap().len(), 2);
    assert!(signed("iPad1,1", false).is_err());
}
struct Offline;
impl DataPortConnector for Offline {
    fn connect(
        &self,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>> {
        Box::pin(async { Err(IdeviceError::NoEstablishedConnection) })
    }
}
impl ComponentSource for Offline {
    fn read_component<'a>(
        &'a mut self,
        _path: &'a str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Vec<u8>, IdeviceError>> + Send + 'a>> {
        Box::pin(async { Err(IdeviceError::BadBuildManifest) })
    }
}
#[tokio::test]
async fn restored_state_machine_success_and_refusal() {
    for success in [true, false] {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut restored = RestoredClient {
            idevice: Idevice::new(Box::new(a), "test"),
            protocol_version: 15.into(),
            label: "test".into(),
            device_id: None,
        };
        let mut source = Offline;
        let context = RestoreContext {
            restored: &mut restored,
            build_identity: &Dictionary::new(),
            board_id: 1,
            chip_id: 2,
            ecid: 3,
            tss_ticket: &[],
            components: &mut source,
            filesystem: None,
            data_ports: &mut Offline,
            progress: None,
            cancel: None,
        };
        let (result, ()) = tokio::join!(
            within(
                Duration::from_secs(2),
                run_restore(context, Dictionary::new())
            ),
            async {
                assert_eq!(
                    read_plist(&mut b).await.unwrap()["Request"].as_string(),
                    Some("StartRestore")
                );
                write_plist(
                    &mut b,
                    &dict([
                        ("MsgType", "ProgressMsg".into()),
                        ("Progress", 20.into()),
                        ("Operation", 1.into()),
                    ])
                    .into(),
                )
                .await;
                let status = i32::from(!success);
                write_plist(
                    &mut b,
                    &dict([
                        ("MsgType", "StatusMsg".into()),
                        ("Status", status.into()),
                        ("AMRError", status.into()),
                    ])
                    .into(),
                )
                .await;
                if success {
                    assert_eq!(
                        read_plist(&mut b).await.unwrap()["MsgType"].as_string(),
                        Some("ReceivedFinalStatusMsg")
                    );
                }
                assert_eq!(
                    read_plist(&mut b).await.unwrap()["Request"].as_string(),
                    Some("Goodbye")
                );
                write_plist(&mut b, &Dictionary::new().into()).await;
            }
        );
        assert_eq!(result.is_ok(), success);
    }
}
use idevice::restore::{ControlSetup, recovery::RecoveryFuture};
use std::sync::{Arc, Mutex};
#[derive(Debug)]
struct Usb(Arc<Mutex<Vec<Vec<u8>>>>);
impl RecoveryTransport for Usb {
    fn control_out<'a>(
        &'a mut self,
        setup: ControlSetup,
        data: &'a [u8],
        _: u32,
    ) -> RecoveryFuture<'a, usize> {
        assert_eq!(setup.request_type, 0x40);
        self.0.lock().unwrap().push(data.to_vec());
        Box::pin(async move { Ok(data.len()) })
    }
    fn control_in(&mut self, _: ControlSetup, _: u16, _: u32) -> RecoveryFuture<'_, Vec<u8>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn bulk_out<'a>(&'a mut self, _: u8, _: &'a [u8], _: u32) -> RecoveryFuture<'a, usize> {
        panic!("Unexpected firmware transfer")
    }
    fn serial_number(&mut self) -> RecoveryFuture<'_, String> {
        Box::pin(async { Ok("CPID:8010 BDID:08 ECID:0001".into()) })
    }
    fn product_id(&self) -> u16 {
        0x1281
    }
    fn set_configuration(&mut self, configuration: u8) -> RecoveryFuture<'_, ()> {
        assert_eq!(configuration, 1);
        Box::pin(async { Ok(()) })
    }
    fn claim_interface(&mut self, iface: u8, alt: u8) -> RecoveryFuture<'_, ()> {
        assert_eq!((iface, alt), (0, 0));
        Box::pin(async { Ok(()) })
    }
    fn reset(&mut self) -> RecoveryFuture<'_, ()> {
        panic!("Unexpected USB reset")
    }
}
#[tokio::test]
async fn exit_sets_autoboot_and_restart_does_not() {
    for exit in [true, false] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        reboot(Box::new(Usb(Arc::clone(&calls))), exit)
            .await
            .unwrap();
        let mut expected = Vec::new();
        if exit {
            expected.extend([b"setenv auto-boot true\0".to_vec(), b"saveenv\0".to_vec()]);
        }
        expected.push(b"reboot\0".to_vec());
        assert_eq!(*calls.lock().unwrap(), expected);
    }
}
