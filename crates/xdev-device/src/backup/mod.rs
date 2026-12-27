//! `MobileBackup2`. Only scripted peers have been exercised, including interrupted uploads.

use crate::error::{DeviceError, ErrorCode, Result};
use crate::management::wire::{Wire, dict, encode};
use crate::session::Session;
use plist::{Dictionary, Value};
use std::io::{self, Read};
use std::path::Path;
use std::time::SystemTime;
use storage::Store;

/// Passwords and backup contents are deliberately absent from debug output.
pub enum Action {
    Create {
        full: bool,
    },
    Incremental,
    Info,
    List,
    Unback,
    Extract {
        domain: String,
        path: String,
    },
    Restore(Dictionary),
    Change {
        old: Option<String>,
        new: Option<String>,
    },
    Cloud(bool),
    Erase,
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Action(..)")
    }
}
fn storage_error(e: &io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        format!(
            "Cannot access the backup folder ({e}). Use a private directory (0700) without links."
        ),
    )
}
fn metadata(root: &Store, id: &str, name: &str) -> Result<Dictionary> {
    let mut bytes = Vec::new();
    root.read(&format!("{id}/{name}.plist"))
        .and_then(|file| file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes))
        .map_err(|e| storage_error(&e))?;
    crate::management::wire::parse(&bytes)?
        .into_dictionary()
        .ok_or_else(|| DeviceError::invalid("Invalid backup metadata."))
}
fn existing(root: &Store, id: &str) -> Result<()> {
    if metadata(root, id, "Status")?
        .get("SnapshotState")
        .and_then(Value::as_string)
        != Some("finished")
    {
        return Err(DeviceError::invalid(
            "The backup did not finish. Use a verified copy.",
        ));
    }
    for name in ["Manifest.plist", "Manifest.db"] {
        let file = root
            .read(&format!("{id}/{name}"))
            .map_err(|e| storage_error(&e))?;
        if file.metadata().map_err(|e| storage_error(&e))?.len() == 0 {
            return Err(DeviceError::invalid("The backup is incomplete."));
        }
    }
    Ok(())
}
fn check_restore(root: &Store, id: &str, password: Option<&str>) -> Result<()> {
    let manifest = metadata(root, id, "Manifest")?;
    match manifest.get("IsEncrypted").and_then(Value::as_boolean) {
        Some(true) if password.is_none_or(str::is_empty) => Err(DeviceError::invalid(
            "Provide --password-fd for this encrypted backup.",
        )),
        Some(false) if password.is_some() => Err(DeviceError::invalid(
            "Omit --password-fd for this unencrypted backup.",
        )),
        Some(_) => Ok(()),
        None => Err(DeviceError::invalid("The backup has no encryption status.")),
    }
}
fn initialize(root: &Store, id: &str, full: bool, version: &str) -> Result<()> {
    root.mkdir(id).map_err(|e| storage_error(&e))?;
    let manifest = format!("{id}/Manifest.plist");
    match root.read(&manifest) {
        Ok(_) if full => {
            return Err(DeviceError::invalid(
                "Use an empty destination for a new full backup.",
            ));
        }
        Ok(_) => return existing(root, id),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage_error(&e)),
    }
    if !root.is_empty(id).map_err(|e| storage_error(&e))? {
        return Err(DeviceError::invalid(
            "Use an empty destination for a new backup.",
        ));
    }
    let date = Value::Date(SystemTime::now().into());
    let info = dict([
        ("Target Identifier", id.into()),
        ("Unique Identifier", id.to_ascii_uppercase().into()),
        ("Product Version", version.into()),
        ("Last Backup Date", date.clone()),
    ]);
    let status = dict([
        ("BackupState", "new".into()),
        ("Date", date),
        ("IsFullBackup", true.into()),
        ("Version", "3.3".into()),
        ("SnapshotState", "finished".into()),
        ("UUID", crate::management::uuid()?.into()),
    ]);
    for (file, value) in [("Info", info), ("Status", status)] {
        root.put(&format!("{id}/{file}.plist"), &encode(&value.into())?)
            .map_err(|e| storage_error(&e))?;
    }
    root.put(&manifest, &[]).map_err(|e| storage_error(&e))
}
fn request(id: &str, action: Action, password: Option<String>) -> Dictionary {
    let mut fields = dict([("TargetIdentifier", id.into())]);
    if matches!(
        action,
        Action::Restore(_) | Action::Info | Action::List | Action::Extract { .. } | Action::Unback
    ) {
        fields.insert("SourceIdentifier".into(), id.into());
    }
    let name = match action {
        Action::Create { full: true } => {
            fields.insert(
                "Options".into(),
                dict([("ForceFullBackup", true.into())]).into(),
            );
            "Backup"
        }
        Action::Create { full: false } | Action::Incremental => "Backup",
        Action::Info => "Info",
        Action::List => "List",
        Action::Erase => "EraseDevice",
        Action::Restore(mut options) => {
            if let Some(secret) = password {
                options.insert("Password".into(), secret.into());
            }
            fields.insert("Options".into(), options.into());
            "Restore"
        }
        Action::Change { old, new } => {
            if let Some(secret) = old {
                fields.insert("OldPassword".into(), secret.into());
            }
            if let Some(secret) = new {
                fields.insert("NewPassword".into(), secret.into());
            }
            "ChangePassword"
        }
        Action::Cloud(state) => {
            fields.insert("CloudBackupState".into(), state.into());
            "EnableCloudBackup"
        }
        Action::Extract { .. } | Action::Unback => {
            if let Some(secret) = password {
                fields.insert("Password".into(), secret.into());
            }
            if let Action::Extract { domain, path } = action {
                fields.insert("DomainName".into(), domain.into());
                fields.insert("RelativePath".into(), path.into());
                "Extract"
            } else {
                "Unback"
            }
        }
    };
    fields.insert("MessageName".into(), name.into());
    fields
}
/// Runs the negotiated operation. A successful final device status is required.
///
/// # Errors
/// Returns errors for storage, sync, protocol or device failures.
pub async fn execute(
    session: &mut Session,
    folder: Option<&Path>,
    action: Action,
    password: Option<String>,
    progress: impl FnMut(f64) -> Result<()>,
) -> Result<Option<Value>> {
    let create = matches!(action, Action::Create { .. } | Action::Incremental);
    let id = session.udid().to_owned();
    let store = folder
        .map(|path| Store::open(path, &id, matches!(action, Action::Create { .. })))
        .transpose()
        .map_err(|e| storage_error(&e))?;
    if let Some(root) = &store {
        if create && root.space().map_err(|e| storage_error(&e))? < 64 * 1024 * 1024 {
            return Err(DeviceError::invalid(
                "Free at least 64 MiB before starting a backup.",
            ));
        }
        if let Action::Create { full } = action {
            initialize(root, &id, full, &session.version().to_string())?;
        } else if matches!(action, Action::Unback | Action::Extract { .. }) {
            metadata(root, &id, "Manifest")?;
        } else {
            existing(root, &id)?;
            if matches!(action, Action::Restore(_)) {
                check_restore(root, &id, password.as_deref())?;
            }
        }
    }
    let mut wire = Wire {
        device: session.raw_service("com.apple.mobilebackup2").await?,
        timeout: session.timeout(),
    };
    link::connect(&mut wire).await?;
    // Device-side manifest comparison and passcode prompts can be silent for minutes.
    wire.timeout = wire.timeout.max(std::time::Duration::from_mins(15));
    let lock = if create || matches!(action, Action::Restore(_)) {
        Some(Box::pin(sync::Sync::acquire(session)).await?)
    } else {
        None
    };
    let request = request(&id, action, password);
    let result = async {
        if create {
            store
                .as_ref()
                .ok_or_else(crate::management::wire::invalid)?
                .mark_incomplete()
                .map_err(|e| storage_error(&e))?;
        }
        Box::pin(link::run(&mut wire, store.as_ref(), request, progress)).await
    }
    .await;
    if let Some(sync) = lock {
        sync.finish().await?;
    }
    let content = result?;
    if create {
        let root = store
            .as_ref()
            .ok_or_else(crate::management::wire::invalid)?;
        existing(root, &id)?;
        root.mark_complete().map_err(|e| storage_error(&e))?;
    }
    Ok(content)
}
mod keys;
mod link;
mod manifest;
mod offline;
mod storage;
mod sync;
#[cfg(test)]
mod tests;
pub use offline::extract_offline;
