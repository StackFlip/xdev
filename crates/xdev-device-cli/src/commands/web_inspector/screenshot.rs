use super::{Context, DeviceError, Inspector, Result, Value, json};
use std::{io::Cursor, path::Path};
use tokio::io::AsyncWriteExt;

fn invalid() -> DeviceError {
    DeviceError::protocol("WebKit did not return a viewport PNG.")
}
fn png(url: &str) -> Result<Vec<u8>> {
    let data = url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(invalid)?;
    if !data
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
    {
        return Err(invalid());
    }
    // Reuse the plist reader's base64 decoder, with no XML metacharacters allowed.
    let xml = format!("<plist version=\"1.0\"><data>{data}</data></plist>");
    let bytes = plist::Value::from_reader_xml(Cursor::new(xml))
        .map_err(|_| invalid())?
        .into_data()
        .ok_or_else(invalid)?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(invalid());
    }
    Ok(bytes)
}
pub(super) async fn save(ctx: &Context<'_>, client: &mut Inspector, path: &Path) -> Result<()> {
    let size = client
        .call(
            "Runtime.evaluate",
            json!({"expression":"({width:innerWidth,height:innerHeight})","returnByValue":true}),
        )
        .await?;
    let dimension = |key: &str| {
        size.pointer(key)
            .and_then(Value::as_u64)
            .filter(|v| (1..=16384).contains(v))
            .ok_or_else(invalid)
    };
    let image=client.call("Page.snapshotRect",json!({"x":0,"y":0,"width":dimension("/result/value/width")?,"height":dimension("/result/value/height")?,"coordinateSystem":"Viewport"})).await?;
    let bytes = png(image
        .get("dataURL")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?)?;
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .await
        .map_err(|e| DeviceError::local_io(path, &e))?;
    if let Err(e) = async {
        file.write_all(&bytes).await?;
        file.flush().await
    }
    .await
    {
        let _cleanup = tokio::fs::remove_file(path).await;
        return Err(DeviceError::local_io(path, &e));
    }
    ctx.emit(&json!({"bytes":bytes.len()}), || {
        format!("Saved {} bytes.", bytes.len())
    })
}
#[test]
fn validates_png() {
    assert!(png("data:image/png;base64,iVBORw0KGgo=").is_ok());
    assert!(png("data:image/png;base64,</data>").is_err());
}
