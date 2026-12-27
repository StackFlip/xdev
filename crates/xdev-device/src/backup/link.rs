//! `DeviceLink` negotiation and framed file transfers, tested against local sockets.
use super::storage::Store;
use super::storage_error;
use crate::error::{DeviceError, ErrorCode, Result};
use crate::management::wire::{Wire, dict, invalid};
use plist::{Dictionary, Value};
use std::io::{self, Read, Write};

const EMPTY: &str = "___EmptyParameterString___";
const MAX_FILES: usize = 2_000_000;
const CHUNK: usize = 64 * 1024;

fn array(items: Vec<Value>) -> Value {
    Value::Array(items)
}
fn field(frame: &[Value], i: usize) -> Result<&Value> {
    frame.get(i).ok_or_else(invalid)
}
fn text(frame: &[Value], i: usize) -> Result<&str> {
    field(frame, i)?.as_string().ok_or_else(invalid)
}
async fn receive(w: &mut Wire) -> Result<Vec<Value>> {
    w.read()
        .await?
        .into_array()
        .filter(|a| !a.is_empty() && a.len() <= 12)
        .ok_or_else(invalid)
}
fn result(frame: &[Value]) -> Result<&Dictionary> {
    if text(frame, 0)? != "DLMessageProcessMessage" {
        return Err(invalid());
    }
    let reply = field(frame, 1)?.as_dictionary().ok_or_else(invalid)?;
    match reply.get("ErrorCode").and_then(Value::as_signed_integer) {
        Some(0) => Ok(reply),
        Some(105) => Err(DeviceError::new(
            ErrorCode::LocalIo,
            "Free more space for the backup.",
        )),
        Some(205) => Err(DeviceError::invalid(
            "The device cannot read this backup. Check its manifest.",
        )),
        Some(_) => Err(DeviceError::new(
            ErrorCode::Rejected,
            "The device rejected the backup request. Check the password and device prompts.",
        )),
        None => Err(invalid()),
    }
}
pub(super) async fn connect(w: &mut Wire) -> Result<()> {
    let frame = receive(w).await?;
    if text(&frame, 0)? != "DLMessageVersionExchange" {
        return Err(invalid());
    }
    let major = field(&frame, 1)?
        .as_unsigned_integer()
        .filter(|v| *v <= 400)
        .ok_or_else(invalid)?;
    w.send(&array(vec![
        "DLMessageVersionExchange".into(),
        "DLVersionsOk".into(),
        major.into(),
    ]))
    .await?;
    if text(&receive(w).await?, 0)? != "DLMessageDeviceReady" {
        return Err(invalid());
    }
    let hello = dict([
        ("MessageName", "Hello".into()),
        (
            "SupportedProtocolVersions",
            array(vec![2.0.into(), 2.1.into()]),
        ),
    ]);
    process(w, hello).await?;
    let response = receive(w).await?;
    let version = result(&response)?
        .get("ProtocolVersion")
        .and_then(Value::as_real);
    if !matches!(version, Some(2.0 | 2.1)) {
        return Err(invalid());
    }
    Ok(())
}
async fn process(w: &mut Wire, request: Dictionary) -> Result<()> {
    w.send(&array(vec![
        "DLMessageProcessMessage".into(),
        request.into(),
    ]))
    .await
}
fn code(e: &io::Error) -> i64 {
    match e.kind() {
        io::ErrorKind::NotFound => -6,
        io::ErrorKind::AlreadyExists => -7,
        io::ErrorKind::NotADirectory => -8,
        io::ErrorKind::IsADirectory => -9,
        io::ErrorKind::StorageFull => -15,
        _ if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => -10,
        _ if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => -11,
        _ => -1,
    }
}
async fn status(w: &mut Wire, n: i64, body: Value) -> Result<()> {
    let desc = match n {
        0 => EMPTY,
        -13 => "Multi status",
        -1 if body.as_unsigned_integer() == Some(0) => "DLPurgeDiskSpace failed to purge",
        _ => "Host operation failed",
    };
    w.send(&array(vec![
        "DLMessageStatusResponse".into(),
        n.cast_unsigned().into(),
        desc.into(),
        body,
    ]))
    .await
}
fn operation(root: &Store, name: &str, frame: &[Value]) -> io::Result<Value> {
    let bad = || io::Error::from(io::ErrorKind::InvalidInput);
    let item = frame.get(1).ok_or_else(bad)?;
    let path = || item.as_string().ok_or_else(bad);
    match name {
        "DLContentsOfDirectory" => {
            return match root.list(path()?) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Dictionary::new().into()),
                other => other,
            };
        }
        "DLMessageCreateDirectory" => root.mkdir(path()?)?,
        "DLMessageMoveFiles" | "DLMessageMoveItems" => {
            for (from, to) in item.as_dictionary().ok_or_else(bad)? {
                root.rename(from, to.as_string().ok_or_else(bad)?)?;
            }
        }
        "DLMessageCopyItem" => root.copy(
            path()?,
            frame.get(2).and_then(Value::as_string).ok_or_else(bad)?,
        )?,
        "DLMessageRemoveItems" | "DLMessageRemoveFiles" => {
            for entry in item.as_array().ok_or_else(bad)? {
                if let Err(e) = root.remove(entry.as_string().ok_or_else(bad)?)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(e);
                }
            }
        }
        _ => return Err(bad()),
    }
    Ok(Dictionary::new().into())
}
async fn filename(w: &mut Wire) -> Result<String> {
    let len = usize::try_from(w.number().await?).map_err(|_| invalid())?;
    if len > 4096 {
        return Err(invalid());
    }
    String::from_utf8(w.raw(len).await?).map_err(|_| invalid())
}
async fn upload(w: &mut Wire, root: &Store) -> Result<()> {
    for _ in 0..MAX_FILES {
        if filename(w).await?.is_empty() {
            return status(w, 0, Dictionary::new().into()).await;
        }
        let name = filename(w).await?;
        let mut out = match root.pending(&name) {
            Ok(out) => out,
            Err(e) => {
                status(w, code(&e), Dictionary::new().into()).await?;
                return Err(storage_error(&e));
            }
        };
        let mut done = false;
        let mut received_data = false;
        for _ in 0..16_777_216 {
            let size = usize::try_from(w.number().await?)
                .map_err(|_| invalid())?
                .checked_sub(1)
                .ok_or_else(invalid)?;
            let kind = w.raw(1).await?;
            match kind.as_slice() {
                [0] if size == 0 => {
                    done = true;
                    break;
                }
                [12] if size > 0 && size <= 16 * 1024 * 1024 => {
                    receive_chunk(w, &mut out.file, size).await?;
                    received_data = true;
                }
                // libimobiledevice also observes an empty remote marker after file data.
                [11] if received_data && size == 0 => {
                    done = true;
                    break;
                }
                [11] => {
                    return Err(DeviceError::new(
                        ErrorCode::Rejected,
                        "The device could not upload a complete file.",
                    ));
                }
                _ => return Err(invalid()),
            }
        }
        if !done {
            return Err(invalid());
        }
        out.commit().map_err(|e| storage_error(&e))?;
    }
    Err(invalid())
}
async fn block(w: &mut Wire, kind: u8, data: &[u8]) -> Result<()> {
    let size = u32::try_from(data.len().saturating_add(1)).map_err(|_| invalid())?;
    w.write(&size.to_be_bytes()).await?;
    w.write(&[kind]).await?;
    if !data.is_empty() {
        w.write(data).await?;
    }
    Ok(())
}
async fn send_file(w: &mut Wire, file: &mut std::fs::File, buf: &mut [u8]) -> Result<()> {
    for _ in 0..=16_777_216 {
        let n = file.read(buf).map_err(|e| storage_error(&e))?;
        if n == 0 {
            return block(w, 0, &[]).await;
        }
        block(w, 12, buf.get(..n).ok_or_else(invalid)?).await?;
    }
    Err(invalid())
}
async fn download(w: &mut Wire, root: &Store, files: &[Value]) -> Result<()> {
    let mut errors = Dictionary::new();
    let mut buf = vec![0; CHUNK];
    for path in files {
        let name = path
            .as_string()
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or_else(invalid)?;
        w.write(
            &u32::try_from(name.len())
                .map_err(|_| invalid())?
                .to_be_bytes(),
        )
        .await?;
        w.write(name.as_bytes()).await?;
        match root.read(name) {
            Ok(mut file) => {
                send_file(w, &mut file, &mut buf).await?;
            }
            Err(e) => {
                block(w, 6, b"Cannot open file").await?;
                errors.insert(
                    name.into(),
                    dict([
                        ("DLFileErrorCode", code(&e).cast_unsigned().into()),
                        ("DLFileErrorString", "Cannot open file".into()),
                    ])
                    .into(),
                );
            }
        }
    }
    w.write(&0u32.to_be_bytes()).await?;
    status(w, if errors.is_empty() { 0 } else { -13 }, errors.into()).await
}
fn percentage(name: &str, frame: &[Value]) -> Option<f64> {
    let index = match name {
        "DLMessageUploadFiles" => 2,
        "DLMessageDownloadFiles"
        | "DLMessageMoveFiles"
        | "DLMessageMoveItems"
        | "DLMessageRemoveFiles"
        | "DLMessageRemoveItems" => 3,
        _ => return None,
    };
    let field = frame.get(index)?;
    field
        .as_real()
        .or_else(|| {
            field
                .as_unsigned_integer()
                .and_then(|n| u8::try_from(n).ok())
                .map(f64::from)
        })
        .filter(|value| (0.0..=100.0).contains(value))
}
fn extraction_output(request: &Dictionary, root: Option<&Store>) -> Result<Option<Store>> {
    if matches!(
        request.get("MessageName").and_then(Value::as_string),
        Some("Unback" | "Extract")
    ) {
        return root
            .ok_or_else(invalid)?
            .unpacked()
            .map(Some)
            .map_err(|e| storage_error(&e));
    }
    Ok(None)
}
pub(super) async fn run(
    w: &mut Wire,
    root: Option<&Store>,
    request: Dictionary,
    mut progress: impl FnMut(f64) -> Result<()>,
) -> Result<Option<Value>> {
    let read_only = matches!(
        request.get("MessageName").and_then(Value::as_string),
        Some("Info" | "List")
    );
    let output = extraction_output(&request, root)?;
    process(w, request).await?;
    for _ in 0..MAX_FILES {
        let frame = receive(w).await?;
        let name = text(&frame, 0)?;
        if name == "DLMessageProcessMessage" {
            let content = result(&frame)?.get("Content").cloned();
            w.send(&array(vec!["DLMessageDisconnect".into(), EMPTY.into()]))
                .await?;
            return Ok(content);
        }
        let source = root.ok_or_else(invalid)?;
        let store = output.as_ref().unwrap_or(source);
        if read_only
            && !matches!(
                name,
                "DLMessageDownloadFiles" | "DLContentsOfDirectory" | "DLMessageGetFreeDiskSpace"
            )
        {
            status(w, -1, Dictionary::new().into()).await?;
            return Err(invalid());
        }
        if let Some(value) = percentage(name, &frame) {
            progress(value)?;
        }
        match name {
            "DLContentsOfDirectory" if output.is_some() => {
                let path = text(&frame, 1)?;
                let listing = source
                    .list(path)
                    .or_else(|_| store.list(path))
                    .map_err(|e| storage_error(&e))?;
                status(w, 0, listing).await?;
            }
            "DLMessageUploadFiles" => Box::pin(upload(w, store)).await?,
            "DLMessageDownloadFiles" => {
                Box::pin(download(
                    w,
                    source,
                    field(&frame, 1)?.as_array().ok_or_else(invalid)?,
                ))
                .await?;
            }
            "DLMessagePurgeDiskSpace" => status(w, -1, 0.into()).await?,
            "DLMessageGetFreeDiskSpace" => {
                status(w, 0, store.space().map_err(|e| storage_error(&e))?.into()).await?;
            }
            _ => match operation(store, name, &frame) {
                Ok(value) => status(w, 0, value).await?,
                Err(e) => {
                    status(w, code(&e), Dictionary::new().into()).await?;
                    return Err(storage_error(&e));
                }
            },
        }
    }
    Err(invalid())
}
async fn receive_chunk(w: &mut Wire, out: &mut std::fs::File, mut size: usize) -> Result<()> {
    while size > 0 {
        let n = size.min(CHUNK);
        let data = w.raw(n).await?;
        if let Err(e) = out.write_all(&data) {
            status(w, code(&e), Dictionary::new().into()).await?;
            return Err(storage_error(&e));
        }
        size = size.saturating_sub(n);
    }
    Ok(())
}
