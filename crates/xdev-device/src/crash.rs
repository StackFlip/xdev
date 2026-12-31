//! Offline-tested crash mover and IPS summary. Collection timing requires a device.
use crate::{
    error::{DeviceError, ErrorCode, Result},
    files::{Entry, Files, Kind, TRANSFER_MAX, validate_path},
    session::{Session, within},
};
use idevice::Idevice;
pub use ips::{Frame, Image, Summary, parse};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::time::sleep;

const DIAGNOSTICS: &str = "/DiagnosticLogs/sysdiagnose";
const POLLS_MAX: u32 = 43_200;

async fn acknowledge(device: &mut Idevice) -> Result<()> {
    if device.read_raw(5).await? != b"ping\0" {
        return Err(DeviceError::protocol(
            "The crash mover did not acknowledge the flush",
        ));
    }
    Ok(())
}
/// # Errors
/// Fails if the mover refuses or does not finish.
pub async fn flush(session: &mut Session) -> Result<()> {
    let mut device = session.raw_service("com.apple.crashreportmover").await?;
    within(session.timeout(), acknowledge(&mut device)).await
}
/// # Errors
/// Returns an error on incomplete or oversized directory listings.
pub async fn list(files: &mut Files) -> Result<Vec<Entry>> {
    let mut entries = files.list("/", true).await?;
    entries.retain(|e| e.kind == Kind::File);
    Ok(entries)
}
/// # Errors
/// Rejects unknown names, duplicate basenames and unsafe paths.
pub fn select<'a>(entries: &'a [Entry], name: &str) -> Result<&'a Entry> {
    validate_path(name)?;
    if name == "latest" {
        return entries
            .iter()
            .filter(|e| {
                Path::new(&e.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ips"))
            })
            .max_by_key(|e| e.modified_ns)
            .ok_or_else(|| DeviceError::invalid("No IPS reports found"));
    }
    let mut matches = entries.iter().filter(|e| {
        e.path == name
            || e.path.strip_prefix('/') == Some(name)
            || (!name.contains('/') && e.path.rsplit('/').next() == Some(name))
    });
    let entry = matches
        .next()
        .ok_or_else(|| DeviceError::invalid("Report not found"))?;
    if matches.next().is_some() {
        return Err(DeviceError::invalid(
            "Several reports match. Use the full report path.",
        ));
    }
    Ok(entry)
}
/// # Errors
/// Rejects incomplete reports or files over 16 MiB.
pub async fn show(files: &mut Files, entry: &Entry) -> Result<Summary> {
    parse(&files.read(&entry.path, 16 * 1024 * 1024).await?)
}
/// Copies reports with their original folder structure. Deletion follows successful copies.
/// # Errors
/// Stops at the first transfer or deletion error.
pub async fn pull(
    files: &mut Files,
    entries: &[Entry],
    output: &Path,
    remove: bool,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<u64> {
    let mut total = 0_u64;
    for entry in entries {
        validate_path(&entry.path)?;
        if entry.kind != Kind::File || entry.path == "/" {
            return Err(DeviceError::invalid("Expected a report file"));
        }
        let relative = entry.path.strip_prefix('/').unwrap_or(&entry.path);
        validate_path(relative)?;
        if remove && (entry.modified_ns.is_none() || files.stat(&entry.path).await? != *entry) {
            return Err(DeviceError::protocol(
                "Cannot verify the report before deletion",
            ));
        }
        let count = files
            .pull_verified(
                &entry.path,
                &output.join(relative),
                TRANSFER_MAX.saturating_sub(total),
                |n| progress(total.saturating_add(n)),
            )
            .await?;
        total = total.saturating_add(count);
        if remove {
            let current = files.stat(&entry.path).await?;
            if current.size != count || current != *entry {
                return Err(DeviceError::protocol(
                    "The report changed during transfer. It was not deleted.",
                ));
            }
            files.unlink(entry).await?;
        }
    }
    Ok(total)
}
fn snapshot(entries: &[Entry]) -> BTreeMap<&str, (u64, Option<u64>)> {
    entries
        .iter()
        .map(|e| (e.path.as_str(), (e.size, e.modified_ns)))
        .collect()
}
/// Polls for new or replaced reports for up to a day.
/// # Errors
/// Stops if the service disconnects or the consumer refuses an event.
pub async fn watch(files: &mut Files, mut event: impl FnMut(&Entry) -> Result<()>) -> Result<()> {
    files
        .watch("/", |kind, entry| {
            if kind != "removed" && entry.kind == Kind::File {
                event(entry)?;
            }
            Ok(())
        })
        .await
}
async fn archives(files: &mut Files) -> Result<Vec<Entry>> {
    let mut entries = match files.list(DIAGNOSTICS, false).await {
        Ok(entries) => entries,
        Err(e) if crate::files::missing(&e) => Vec::new(),
        Err(e) => return Err(e),
    };
    entries.retain(|e| {
        e.kind == Kind::File
            && e.path
                .starts_with("/DiagnosticLogs/sysdiagnose/sysdiagnose_")
            && e.path.ends_with(".tar.gz")
            && !e.path.contains("IN_PROGRESS_")
    });
    Ok(entries)
}

fn archive_length(expected: u64, received: u64, chunk: u64) -> Result<u64> {
    received
        .checked_add(chunk)
        .filter(|n| chunk > 0 && *n <= expected && expected <= TRANSFER_MAX)
        .ok_or_else(|| DeviceError::protocol("Invalid diagnostic archive length"))
}

/// Receive the diagnostic archive directly from the developer service.
/// # Errors
/// Fails on refusal, timeout, an incomplete transfer or a local collision.
pub async fn capture(
    session: &mut Session,
    output: &Path,
    timeout: Duration,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<u64> {
    use idevice::core_device::DiagnostisServiceClient;
    use tokio::io::AsyncWriteExt;
    session.require_version(
        crate::version::OsVersion::new(17, 0),
        "Starting a sysdiagnose",
    )?;
    let mut client: DiagnostisServiceClient<Box<dyn idevice::ReadWrite>> =
        Box::pin(session.tunnel_service()).await.map_err(|e| {
            e.with_hint(
                "Run `xdev-device image ensure` or omit --start and trigger capture on the device.",
            )
        })?;
    let pending = crate::files::Pending::new(output)?;
    let mut writer = pending.writer()?;
    let mut response = within(timeout, async {
        Box::pin(client.capture_sysdiagnose(false))
            .await
            .map_err(|_| {
                DeviceError::new(
                    ErrorCode::Rejected,
                    "iOS did not confirm the diagnostic capture",
                )
            })
    })
    .await?;
    let size = response.expected_length as u64;
    archive_length(size, 0, size)?;
    let mut total = 0;
    for _ in 0..4_194_304 {
        let next = std::future::poll_fn(|cx| response.stream.as_mut().poll_next(cx));
        let data = tokio::time::timeout(session.timeout(), next)
            .await
            .map_err(|_| DeviceError::new(ErrorCode::Timeout, "Diagnostic transfer stalled"))?
            .ok_or_else(|| DeviceError::protocol("Incomplete diagnostic archive"))?
            .map_err(|_| DeviceError::protocol("Diagnostic transfer failed"))?;
        total = archive_length(size, total, data.len() as u64)?;
        writer
            .write_all(&data)
            .await
            .map_err(|_| DeviceError::new(ErrorCode::LocalIo, "Cannot save diagnostic archive"))?;
        progress(total)?;
        if total == size {
            pending.finish(writer).await?;
            return Ok(total);
        }
    }
    Err(DeviceError::protocol("Too many diagnostic archive chunks"))
}
const STOPPED: &str = "com.apple.sysdiagnose.sysdiagnoseStopped";
async fn completion(proxy: &mut Idevice) -> Result<()> {
    let event = crate::files::receive(proxy).await?;
    if event.get("Command").and_then(plist::Value::as_string) != Some("RelayNotification")
        || event.get("Name").and_then(plist::Value::as_string) != Some(STOPPED)
    {
        return Err(DeviceError::protocol(
            "The diagnostic completion notification was missing",
        ));
    }
    Ok(())
}
/// Waits for a manually triggered archive to appear with a stable size.
/// # Errors
/// Fails when the time limit expires or the transfer fails.
pub async fn sysdiagnose(
    session: &mut Session,
    output: &Path,
    timeout: Duration,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<u64> {
    let mut reports = Box::pin(Files::connect(session, crate::files::Root::Reports)).await?;
    let files = &mut reports;
    let mut proxy = session
        .raw_service("com.apple.mobile.notification_proxy")
        .await?;
    let path = within(timeout, async {
        crate::files::send(
            &mut proxy,
            plist::plist_dict! {"Command":"ObserveNotification","Name":STOPPED},
        )
        .await?;
        let initial = archives(files).await?;
        let prior = snapshot(&initial);
        progress(0)?;
        completion(&mut proxy).await?;
        let mut previous = Vec::new();
        for _ in 0..POLLS_MAX {
            sleep(Duration::from_secs(3)).await;
            let current = archives(files).await?;
            let stable = snapshot(&previous);
            for entry in &current {
                let state = Some(&(entry.size, entry.modified_ns));
                if entry.size > 0
                    && prior.get(entry.path.as_str()) != state
                    && stable.get(entry.path.as_str()) == state
                {
                    return Ok(entry.path.clone());
                }
            }
            previous = current;
        }
        Err(DeviceError::new(
            ErrorCode::Timeout,
            "No new sysdiagnose archive appeared",
        ))
    })
    .await?;
    files
        .pull_verified(&path, output, TRANSFER_MAX, progress)
        .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    #[test]
    fn capture_requires_exact_bounded_stream_lengths() {
        assert_eq!(archive_length(10, 6, 4).unwrap(), 10);
        for (size, got, n) in [(0, 0, 0), (11, 10, 2), (TRANSFER_MAX + 1, 0, 1), (10, 4, 0)] {
            assert!(archive_length(size, got, n).is_err());
        }
    }
    #[tokio::test]
    async fn only_sysdiagnose_stop_confirms_completion() {
        use crate::fake::write_plist;
        for (cmd, name, ok) in [
            (
                "RelayNotification",
                "com.apple.sysdiagnose.sysdiagnoseStopped",
                true,
            ),
            ("RelayNotification", "other", false),
            ("ProxyDeath", STOPPED, false),
        ] {
            let (host, mut peer) = UnixStream::pair().unwrap();
            write_plist(&mut peer, &plist::plist!({"Command":cmd,"Name":name})).await;
            let mut proxy = Idevice::new(Box::new(host), "test");
            assert_eq!(completion(&mut proxy).await.is_ok(), ok);
        }
    }
    #[tokio::test]
    async fn mover_checks_the_complete_acknowledgement() {
        for bytes in [b"ping\0".as_slice(), b"pong\0", b"pin"] {
            let (host, mut peer) = UnixStream::pair().unwrap();
            peer.write_all(bytes).await.unwrap();
            drop(peer);
            assert_eq!(
                acknowledge(&mut Idevice::new(Box::new(host), "test"))
                    .await
                    .is_ok(),
                bytes == b"ping\0"
            );
        }
    }
}

mod ips {
    //! Keep only the metadata needed to identify a crash and locate its frames.
    use crate::error::{DeviceError, Result};
    use serde::Serialize;
    use serde_json::Value;

    #[derive(Debug, Serialize)]
    pub struct Summary {
        pub process: String,
        pub os: Option<String>,
        pub exception: Option<String>,
        pub termination: Option<String>,
        pub crashed_thread: Option<usize>,
        pub frames: Vec<Frame>,
        pub images: Vec<Image>,
    }
    #[derive(Debug, Serialize)]
    pub struct Image {
        pub name: Option<String>,
        pub uuid: Option<String>,
        pub base: Option<u64>,
        pub size: Option<u64>,
        pub arch: Option<String>,
    }
    #[derive(Debug, Serialize)]
    pub struct Frame {
        pub image_index: Option<u64>,
        pub image_offset: Option<u64>,
        pub address: Option<u64>,
    }

    fn malformed() -> DeviceError {
        DeviceError::protocol("Expected an Apple IPS crash report in JSON format")
    }
    fn field(v: &Value, key: &str) -> Option<String> {
        let text = v.pointer(key)?.as_str()?;
        if text.len() > 512 || text.contains("://") || text.chars().any(char::is_control) {
            return None;
        }
        Some(text.into())
    }
    fn number(v: &Value, key: &str) -> Option<u64> {
        v.get(key)?.as_u64()
    }
    fn array<'a>(v: &'a Value, key: &str) -> Result<&'a [Value]> {
        let Some(value) = v.get(key) else {
            return Ok(&[]);
        };
        value
            .as_array()
            .filter(|arr| arr.len() <= 16_384)
            .map(Vec::as_slice)
            .ok_or_else(malformed)
    }
    fn reason(body: &Value, keys: &[&str]) -> Option<String> {
        let parts = keys
            .iter()
            .filter_map(|key| {
                field(body, key).or_else(|| body.pointer(key)?.as_i64().map(|v| v.to_string()))
            })
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// Accepts one JSON object or Apple's header followed by the report.
    /// # Errors
    /// Fails on malformed, oversized or unsupported reports.
    pub fn parse(data: &[u8]) -> Result<Summary> {
        if data.len() > 16 * 1024 * 1024 {
            return Err(malformed());
        }
        let mut docs = serde_json::Deserializer::from_slice(data).into_iter::<Value>();
        let header = docs
            .next()
            .ok_or_else(malformed)?
            .map_err(|_| malformed())?;
        let report = docs.next().transpose().map_err(|_| malformed())?;
        let body = report.as_ref().unwrap_or(&header);
        if docs.next().is_some() || !header.is_object() || !body.is_object() {
            return Err(malformed());
        }
        let process = field(body, "/procName")
            .or_else(|| field(&header, "/app_name"))
            .ok_or_else(malformed)?;
        let os = field(body, "/osVersion/train").or_else(|| field(&header, "/os_version"));
        let exception = reason(
            body,
            &["/exception/type", "/exception/signal", "/exception/subtype"],
        );
        let termination = reason(
            body,
            &[
                "/termination/namespace",
                "/termination/code",
                "/termination/indicator",
            ],
        );
        let threads = array(body, "threads")?;
        let crashed_thread = number(body, "faultingThread")
            .and_then(|n| usize::try_from(n).ok())
            .or_else(|| {
                threads
                    .iter()
                    .position(|t| t.get("triggered").and_then(Value::as_bool) == Some(true))
            });
        let frames = if let Some(index) = crashed_thread {
            array(threads.get(index).ok_or_else(malformed)?, "frames")?
                .iter()
                .map(|f| Frame {
                    image_index: number(f, "imageIndex"),
                    image_offset: number(f, "imageOffset"),
                    address: number(f, "address"),
                })
                .collect()
        } else {
            Vec::new()
        };
        let images = array(body, "usedImages")?
            .iter()
            .map(|i| Image {
                name: field(i, "/name"),
                uuid: field(i, "/uuid"),
                base: number(i, "base"),
                size: number(i, "size"),
                arch: field(i, "/arch"),
            })
            .collect();
        Ok(Summary {
            process,
            os,
            exception,
            termination,
            crashed_thread,
            frames,
            images,
        })
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn summary_preserves_indices_but_excludes_unrelated_fields() {
            let input=br#"{"app_name":"Demo","os_version":"iOS 18"}
 {"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":42}]}],"exception":{"type":"EXC_BAD_ACCESS","signal":"SIGSEGV"},"termination":{"namespace":"SIGNAL","code":11},"usedImages":[{"uuid":"abc","base":1234}],"url":"demo://secret"}"#;
            let result = parse(input).unwrap();
            assert_eq!(result.frames[0].image_offset, Some(42));
            assert_eq!(result.images[0].uuid.as_deref(), Some("abc"));
            assert_eq!(result.crashed_thread, Some(0));
            assert_eq!(result.termination.as_deref(), Some("SIGNAL 11"));
            assert!(!serde_json::to_string(&result).unwrap().contains("secret"));
            for bad in [
                b"{}".as_slice(),
                b"{",
                br#"{"procName":"x","faultingThread":99}"#,
                b"{} {} {}",
            ] {
                assert!(parse(bad).is_err());
            }
        }
    }
}
