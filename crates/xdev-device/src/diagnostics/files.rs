//! Legacy file relay. Save the gzip stream privately, without expanding the CPIO paths.
use super::{
    DeviceError, ErrorCode, Idevice, Result, Session, Value, exchange, field, json, output_path,
    within,
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt as _;

struct Partial(Option<PathBuf>);
impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            drop(std::fs::remove_file(p));
        }
    }
}
/// Save diagnostic sources from devices that still advertise file relay.
/// # Errors
/// Fails on a refusal, timeout, invalid gzip header, or output larger than 4 GiB.
pub async fn bundle(session: &mut Session, sources: &[String], output: &Path) -> Result<u64> {
    let mut device = session.raw_service("com.apple.mobile.file_relay").await?;
    save(&mut device, sources, output, session.timeout()).await
}
async fn save(
    device: &mut Idevice,
    sources: &[String],
    output: &Path,
    timeout: Duration,
) -> Result<u64> {
    if sources.is_empty()
        || sources.len() > 8
        || sources.iter().any(|s| {
            !matches!(
                s.as_str(),
                "CrashReporter"
                    | "MobileAsset"
                    | "MobileInstallation"
                    | "Network"
                    | "NANDDebugInfo"
            )
        })
    {
        return Err(DeviceError::invalid(
            "choose a diagnostic file relay source",
        ));
    }
    let path = output_path(output)?;
    let reply = within(timeout, exchange(device, &json!({"Sources":sources}))).await?;
    if field(&reply, "Status").and_then(Value::as_string) != Some("Acknowledged") {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "file relay refused these sources",
        ));
    }
    let local = |e| DeviceError::local_io(&path, &e);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .await
        .map_err(local)?;
    let mut partial = Partial(Some(path.clone()));
    let mut size = 0_u64;
    let mut header = Vec::new();
    for _ in 0..1_000_000 {
        let bytes = within(Duration::from_secs(120), device.read_any(65536)).await?;
        if bytes.is_empty() {
            if size < 20 || !header.starts_with(&[31, 139, 8]) {
                return Err(DeviceError::protocol("invalid file relay archive"));
            }
            file.flush().await.map_err(local)?;
            partial.0 = None;
            return Ok(size);
        }
        if header.len() < 3 {
            header.extend(bytes.iter().take(3).copied());
        }
        size = size.saturating_add(bytes.len() as u64);
        if size > 4_u64 << 30 {
            break;
        }
        file.write_all(&bytes).await.map_err(local)?;
    }
    Err(DeviceError::protocol(
        "file relay archive exceeded its limit",
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::net::UnixStream;
    #[tokio::test]
    async fn private_relay_file_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.cpio.gz");
        for ok in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let mut client = Idevice::new(Box::new(stream), "test");
            let script = async {
                let request = read_plist(&mut peer).await.unwrap();
                assert_eq!(request["Sources"], plist::plist!(["CrashReporter"]));
                write_plist(&mut peer, &plist::plist!({"Status":"Acknowledged"})).await;
                let bytes = [
                    31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ];
                peer.write_all(&bytes[..usize::from(ok) * 20])
                    .await
                    .unwrap();
                peer.shutdown().await.unwrap();
            };
            let names = ["CrashReporter".into()];
            let ((), out) = tokio::join!(
                script,
                save(&mut client, &names, &path, Duration::from_secs(1))
            );
            assert_eq!(out.is_ok(), ok);
            assert_eq!(path.exists(), ok);
        }
    }
}
