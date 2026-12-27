//! Local IPSW preflight and USB mode discovery. Only synthetic archives and peers are tested.
//! No firmware transfer is allowed without raw USB and live Apple authorization.

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use crate::version::OsVersion;
use idevice::restore::{Mode, RecoveryDevice, RecoveryTransport};
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

fn invalid() -> DeviceError {
    DeviceError::invalid(
        "Check the IPSW build manifest, product, hardware model and restore behavior. Downgrades are refused.",
    )
}

fn descriptor(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(4097)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 4096).then(|| text.trim().to_owned())
}
/// Reads Linux USB descriptors without claiming a device.
///
/// # Errors
/// Fails if the sysfs directory cannot be enumerated.
pub fn modes(root: &Path) -> Result<Vec<Json>> {
    let mut devices = Vec::new();
    let entries = std::fs::read_dir(root).map_err(|e| DeviceError::local_io(root, &e))?;
    for entry in entries.take(4096) {
        let path = entry.map_err(|e| DeviceError::local_io(root, &e))?.path();
        if descriptor(&path.join("idVendor")).as_deref() != Some("05ac") {
            continue;
        }
        let Some(mode) = descriptor(&path.join("idProduct"))
            .and_then(|s| u16::from_str_radix(&s, 16).ok())
            .and_then(Mode::from_product_id)
        else {
            continue;
        };
        let kind = if mode.is_recovery() {
            "recovery"
        } else if mode == Mode::Dfu {
            "dfu"
        } else {
            "wtf"
        };
        devices.push(json!({"mode":kind,"product_id":mode.product_id()}));
    }
    Ok(devices)
}
/// Reboots an already selected raw USB device. Exit also enables automatic boot.
///
/// # Errors
/// Rejects iBoot commands on DFU devices and reports transport failures.
pub async fn reboot(mut transport: Box<dyn RecoveryTransport>, exit: bool) -> Result<()> {
    if Mode::from_product_id(transport.product_id()) == Some(Mode::Dfu) && !exit {
        return within(Duration::from_secs(11), transport.reset()).await;
    }
    let mut dev = within(Duration::from_secs(40), RecoveryDevice::new(transport)).await?;
    if !dev.mode().is_recovery() {
        return Err(DeviceError::invalid(
            "iBoot reboot commands require recovery mode.",
        ));
    }
    if exit {
        within(Duration::from_secs(21), dev.set_autoboot(true)).await?;
    }
    within(Duration::from_secs(11), dev.reboot()).await
}
/// Enters recovery via the paired lockdown service.
///
/// # Errors
/// Fails if the device cannot acknowledge the transition.
pub async fn enter(session: &mut Session) -> Result<()> {
    let mut client = session.lockdown().await?;
    within(session.timeout(), client.enter_recovery()).await
}
/// A public firmware catalogue entry. Its status is advisory only.
#[derive(Debug, Deserialize, Serialize)]
pub struct Firmware {
    version: String,
    buildid: String,
    signed: bool,
    #[serde(default)]
    sha256sum: Option<String>,
}
#[derive(Deserialize)]
struct Catalog {
    identifier: String,
    firmwares: Vec<Firmware>,
}
fn valid_product(product: &str) -> bool {
    (product.starts_with("iPhone") || product.starts_with("iPad"))
        && product.len() <= 32
        && product
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b',')
}
/// Looks up the public IPSW.me catalogue after explicit permission.
///
/// # Errors
/// Rejects missing consent, invalid products and malformed replies.
pub fn signed(product: &str, consent: bool) -> Result<Vec<Firmware>> {
    if !consent || !valid_product(product) {
        return Err(DeviceError::invalid(
            "Supply an iPhone or iPad product type and --contact-ipsw-me.",
        ));
    }
    let fail = || {
        DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "Could not verify the public firmware catalogue.",
        )
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut response = agent
        .get(format!("https://api.ipsw.me/v4/device/{product}?type=ipsw"))
        .call()
        .map_err(|_| fail())?;
    if !response.status().is_success() {
        return Err(fail());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_vec()
        .map_err(|_| fail())?;
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| fail())?;
    if catalog.identifier != product || catalog.firmwares.len() > 4096 {
        return Err(fail());
    }
    Ok(catalog.firmwares.into_iter().filter(|f| f.signed).collect())
}
struct Hardware {
    product: String,
    model: String,
    version: OsVersion,
    build: String,
}
async fn hardware(session: &mut Session) -> Result<Hardware> {
    let mut ld = session.lockdown().await?;
    let mut values = Vec::new();
    for key in ["ProductType", "HardwareModel", "BuildVersion"] {
        let value = within(session.timeout(), ld.get_value(Some(key), None)).await?;
        let s = value
            .as_string()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b',')
            })
            .ok_or_else(invalid)?;
        values.push(s.to_owned());
    }
    let [product, model, build]: [String; 3] = values.try_into().map_err(|_| invalid())?;
    Ok(Hardware {
        product,
        model,
        version: session.version(),
        build,
    })
}
fn field<'a>(d: &'a Dictionary, key: &str) -> Result<&'a str> {
    d.get(key).and_then(Value::as_string).ok_or_else(invalid)
}
fn validate<'a>(
    manifest: &'a Dictionary,
    hw: &Hardware,
    erase: bool,
) -> Result<(&'a str, &'a str)> {
    let version = field(manifest, "ProductVersion")?;
    let build = field(manifest, "ProductBuildVersion")?;
    let os = OsVersion::parse(version).ok_or_else(invalid)?;
    if os < hw.version
        || os == hw.version && build != hw.build
        || build.is_empty()
        || build.len() > 32
        || !build.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(invalid());
    }
    let supported = manifest
        .get("SupportedProductTypes")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if !supported.iter().any(|v| v.as_string() == Some(&hw.product)) {
        return Err(invalid());
    }
    let ids = manifest
        .get("BuildIdentities")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 4096)
        .ok_or_else(invalid)?;
    let behavior = if erase { "Erase" } else { "Update" };
    for entry in ids {
        let identity = entry.as_dictionary().ok_or_else(invalid)?;
        let info = identity
            .get("Info")
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        if !field(info, "DeviceClass")?.eq_ignore_ascii_case(&hw.model)
            || field(info, "RestoreBehavior")? != behavior
        {
            continue;
        }
        let components = identity
            .get("Manifest")
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        for name in ["iBSS", "iBEC", "RestoreRamDisk", "OS"] {
            let item = components
                .get(name)
                .and_then(Value::as_dictionary)
                .ok_or_else(invalid)?;
            let path = field(
                item.get("Info")
                    .and_then(Value::as_dictionary)
                    .ok_or_else(invalid)?,
                "Path",
            )?;
            if path.contains(['\\', '\0']) || path.split('/').any(|s| matches!(s, "" | ".." | "."))
            {
                return Err(invalid());
            }
        }
        return Ok((version, build));
    }
    Err(invalid())
}
/// Checks the connected product and optional local firmware. Does not boot or sign.
///
/// # Errors
/// Refuses mismatched, unlisted or older builds, and checksum failures.
pub async fn preflight(
    session: &mut Session,
    ipsw: Option<&Path>,
    erase: bool,
    catalog: bool,
) -> Result<Json> {
    let hw = hardware(session).await?;
    let mut report = json!({"product":hw.product,"model":hw.model,"installed":hw.version.to_string(),"build":hw.build,"apple_authorized":false});
    if let Some(path) = ipsw {
        let (manifest, file) = archive::read(path)?;
        let (version, build) = validate(&manifest, &hw, erase)?;
        report.as_object_mut().ok_or_else(invalid)?.insert(
            "firmware".into(),
            json!({"version":version,"build":build,"erase":erase}),
        );
        if catalog {
            let items = signed(&hw.product, true)?;
            let hash = items
                .iter()
                .find(|f| f.version == version && f.buildid == build)
                .and_then(|f| f.sha256sum.as_deref())
                .ok_or_else(|| {
                    DeviceError::invalid(
                        "No signed catalogue entry with a SHA-256 checksum matches this build.",
                    )
                })?;
            archive::verify(file, hash)?;
            report
                .as_object_mut()
                .ok_or_else(invalid)?
                .insert("catalogue_verified".into(), true.into());
        }
    }
    Ok(report)
}
mod archive {
    //! Read only the bounded build manifest. No firmware is extracted to the host.
    use crate::error::{DeviceError, Result};
    use crate::management::wire::parse;
    use flate2::read::DeflateDecoder;
    use plist::Dictionary;
    use sha2::{Digest, Sha256};
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::path::Path;

    const MAX: u64 = 16 * 1024 * 1024;
    const NAME: &[u8] = b"BuildManifest.plist";
    fn bad() -> io::Error {
        io::ErrorKind::InvalidData.into()
    }
    fn bytes<const N: usize>(b: &[u8], i: usize) -> io::Result<[u8; N]> {
        b.get(i..i.saturating_add(N))
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())
    }
    fn short(b: &[u8], i: usize) -> io::Result<u16> {
        Ok(u16::from_le_bytes(bytes(b, i)?))
    }
    fn long(b: &[u8], i: usize) -> io::Result<u32> {
        Ok(u32::from_le_bytes(bytes(b, i)?))
    }
    fn wide(b: &[u8], i: usize) -> io::Result<u64> {
        Ok(u64::from_le_bytes(bytes(b, i)?))
    }
    fn read_at(file: &mut File, offset: u64, size: u64) -> io::Result<Vec<u8>> {
        if size > MAX {
            return Err(bad());
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0; usize::try_from(size).map_err(|_| bad())?];
        file.read_exact(&mut buf)?;
        Ok(buf)
    }
    fn directory(file: &mut File, len: u64) -> io::Result<(Vec<u8>, u64)> {
        let size = len.min(65577);
        let start = len.checked_sub(size).ok_or_else(bad)?;
        let tail = read_at(file, start, size)?;
        let i = tail
            .windows(4)
            .rposition(|s| s == b"PK\x05\x06")
            .ok_or_else(bad)?;
        let end = tail.get(i..).ok_or_else(bad)?;
        if end.len() != 22usize.saturating_add(usize::from(short(end, 20)?)) || long(end, 4)? != 0 {
            return Err(bad());
        }
        let locator = tail.get(i.saturating_sub(20)..i).ok_or_else(bad)?;
        let (count, size, offset) = if locator.starts_with(b"PK\x06\x07") {
            let record = read_at(file, wide(locator, 8)?, 56)?;
            if !record.starts_with(b"PK\x06\x06") || wide(&record, 16)? != 0 {
                return Err(bad());
            }
            (wide(&record, 32)?, wide(&record, 40)?, wide(&record, 48)?)
        } else {
            (
                u64::from(short(end, 10)?),
                u64::from(long(end, 12)?),
                u64::from(long(end, 16)?),
            )
        };
        if count == 0 || count > 65536 || offset.saturating_add(size) > len {
            return Err(bad());
        }
        Ok((read_at(file, offset, size)?, count))
    }
    fn offset(entry: &[u8], mut extra: &[u8]) -> io::Result<u64> {
        let pos = long(entry, 42)?;
        if pos != u32::MAX {
            return Ok(u64::from(pos));
        }
        for _ in 0..256 {
            let size = usize::from(short(extra, 2)?);
            if short(extra, 0)? == 1 && size >= 8 {
                return wide(extra, 4);
            }
            extra = extra.get(size.saturating_add(4)..).ok_or_else(bad)?;
        }
        Err(bad())
    }
    fn extract(file: &mut File, entry: &[u8], extra: &[u8]) -> io::Result<Vec<u8>> {
        let pos = offset(entry, extra)?;
        let local = read_at(file, pos, 30)?;
        if !local.starts_with(b"PK\x03\x04")
            || short(&local, 6)? & 1 != 0
            || short(&local, 8)? != short(entry, 10)?
        {
            return Err(bad());
        }
        let name_size = u64::from(short(&local, 26)?);
        if read_at(file, pos.saturating_add(30), name_size)? != NAME {
            return Err(bad());
        }
        let start = pos
            .saturating_add(30)
            .saturating_add(name_size)
            .saturating_add(u64::from(short(&local, 28)?));
        let packed = read_at(file, start, u64::from(long(entry, 20)?))?;
        let data = match short(entry, 10)? {
            0 => packed,
            8 => {
                let mut buf = Vec::new();
                DeflateDecoder::new(packed.as_slice())
                    .take(MAX + 1)
                    .read_to_end(&mut buf)?;
                buf
            }
            _ => return Err(bad()),
        };
        let mut crc = flate2::Crc::new();
        crc.update(&data);
        if crc.sum() != long(entry, 16)?
            || data.len() as u64 != u64::from(long(entry, 24)?)
            || data.len() as u64 > MAX
        {
            return Err(bad());
        }
        Ok(data)
    }
    fn manifest(file: &mut File, len: u64) -> io::Result<Vec<u8>> {
        let (cd, count) = directory(file, len)?;
        let mut entry = cd.as_slice();
        let mut found = None;
        for _ in 0..count {
            if !entry.starts_with(b"PK\x01\x02") {
                return Err(bad());
            }
            let end = 46usize.saturating_add(usize::from(short(entry, 28)?));
            let extra = end.saturating_add(usize::from(short(entry, 30)?));
            let next = extra.saturating_add(usize::from(short(entry, 32)?));
            if entry.get(46..end) == Some(NAME) {
                if found.is_some() {
                    return Err(bad());
                }
                found = Some(extract(
                    file,
                    entry,
                    entry.get(end..extra).ok_or_else(bad)?,
                )?);
            }
            entry = entry.get(next..).ok_or_else(bad)?;
        }
        if !entry.is_empty() {
            return Err(bad());
        }
        found.ok_or_else(bad)
    }
    pub(super) fn read(path: &Path) -> Result<(Dictionary, File)> {
        let mut file = File::open(path).map_err(|e| DeviceError::local_io(path, &e))?;
        let meta = file
            .metadata()
            .map_err(|e| DeviceError::local_io(path, &e))?;
        if !meta.is_file() || meta.len() > 64 * 1024 * 1024 * 1024 {
            return Err(DeviceError::invalid("Use a local IPSW file up to 64 GiB."));
        }
        let bytes = manifest(&mut file, meta.len()).map_err(|_| {
            DeviceError::invalid("The IPSW has no valid, unique BuildManifest.plist.")
        })?;
        let plist = parse(&bytes)?
            .into_dictionary()
            .ok_or_else(super::invalid)?;
        Ok((plist, file))
    }
    pub(super) fn verify(mut file: File, expected: &str) -> Result<()> {
        let fail =
            || DeviceError::invalid("The firmware does not match the published SHA-256 checksum.");
        if expected.len() != 64 {
            return Err(fail());
        }
        file.rewind().map_err(|_| fail())?;
        let mut hash = Sha256::new();
        io::copy(&mut file.take(64 * 1024 * 1024 * 1024 + 1), &mut hash).map_err(|_| fail())?;
        if !expected.eq_ignore_ascii_case(&format!("{:x}", hash.finalize())) {
            return Err(fail());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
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
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>>
        {
            Box::pin(async { Err(IdeviceError::NoEstablishedConnection) })
        }
    }
    impl ComponentSource for Offline {
        fn read_component<'a>(
            &'a mut self,
            _path: &'a str,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Vec<u8>, IdeviceError>> + Send + 'a>>
        {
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
}
