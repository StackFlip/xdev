//! Discovery of iOS App Extensions (`PlugIns/*.appex`) embedded in a built `.app` bundle.
//!
//! The Link Verification Gate, ad-hoc codesigning, framework deduplication, and the build cache all
//! need the same list, so the bundle layout is read in one place.

use std::fs;
use std::io::{Cursor, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use crate::error::{ErrorCode, XdevError};
use crate::plist_util::INFO_PLIST_BYTES_MAX;

/// Maximum App Extensions read from one app bundle.
pub const APP_EXTENSIONS_MAX: usize = 256;

/// One `<App>.app/PlugIns/<Name>.appex` bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppExtensionBundle {
    /// Bundle directory name without `.appex`.
    pub name: String,
    /// Path of the `.appex` directory.
    pub path: PathBuf,
    /// Executable filename: `CFBundleExecutable`, or [`Self::name`] when the plist has none.
    pub executable: String,
    /// `CFBundleIdentifier` from the extension's `Info.plist`.
    pub bundle_id: Option<String>,
}

impl AppExtensionBundle {
    /// Path of the extension's executable.
    #[must_use]
    pub fn executable_path(&self) -> PathBuf {
        self.path.join(&self.executable)
    }

    /// Path of the extension relative to the app bundle, for diagnostics.
    #[must_use]
    pub fn label(&self) -> String {
        format!("PlugIns/{}.appex", self.name)
    }
}

/// Lists the App Extensions embedded in `app_bundle_dir`, sorted by name.
///
/// # Errors
///
/// Returns [`XdevError`] when `PlugIns` or an `.appex` is a symlink, an extension's `Info.plist` is
/// malformed or names an unsafe executable, or the bundle holds more than [`APP_EXTENSIONS_MAX`].
pub fn app_extension_bundles(app_bundle_dir: &Path) -> Result<Vec<AppExtensionBundle>, XdevError> {
    let plugins_dir = app_bundle_dir.join("PlugIns");
    match fs::symlink_metadata(&plugins_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(unsafe_path(&plugins_dir)),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(XdevError::io(&plugins_dir, &err)),
    }
    let mut found = Vec::new();
    let entries = fs::read_dir(&plugins_dir).map_err(|err| XdevError::io(&plugins_dir, &err))?;
    for entry in entries {
        let entry = entry.map_err(|err| XdevError::io(&plugins_dir, &err))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file_name.strip_suffix(".appex").filter(|n| !n.is_empty()) else {
            continue;
        };
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| XdevError::io(&path, &err))?;
        if !kind.is_dir() {
            return Err(unsafe_path(&path));
        }
        if found.len() >= APP_EXTENSIONS_MAX {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("app bundle holds more than {APP_EXTENSIONS_MAX} App Extensions"),
            ));
        }
        found.push(read_extension_bundle(name, path)?);
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn unsafe_path(path: &Path) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("unsafe App Extension path: {}", path.display()),
    )
}

fn read_extension_bundle(name: &str, path: PathBuf) -> Result<AppExtensionBundle, XdevError> {
    let plist_path = path.join("Info.plist");
    let plist = read_plist(&plist_path)?;
    let text = |key: &str| {
        plist
            .as_ref()
            .and_then(plist::Value::as_dictionary)
            .and_then(|dict| dict.get(key))
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.contains('\0'))
            .map(str::to_owned)
    };
    let executable = text("CFBundleExecutable").unwrap_or_else(|| name.to_owned());
    if Path::new(&executable).file_name() != Some(executable.as_ref()) {
        return Err(unsafe_path(&path.join(&executable)));
    }
    let bundle_id = text("CFBundleIdentifier");
    Ok(AppExtensionBundle {
        name: name.to_owned(),
        path,
        executable,
        bundle_id,
    })
}

fn read_plist(path: &Path) -> Result<Option<plist::Value>, XdevError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(unsafe_path(path)),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(XdevError::io(path, &err)),
    }
    let limit = u64::try_from(INFO_PLIST_BYTES_MAX).unwrap_or(u64::MAX);
    let mut raw = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit.saturating_add(1)).read_to_end(&mut raw))
        .map_err(|err| XdevError::io(path, &err))?;
    if raw.len() > INFO_PLIST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Info.plist exceeds {INFO_PLIST_BYTES_MAX} bytes"),
        ));
    }
    plist::Value::from_reader(Cursor::new(raw))
        .map(Some)
        .map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed parsing {}: {err}", path.display()),
            )
        })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn write_plist(dir: &Path, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("Info.plist"),
            format!("<plist version=\"1.0\"><dict>{body}</dict></plist>"),
        )
        .unwrap();
    }

    #[test]
    fn lists_extensions_by_name_with_their_executable_and_identifier() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        assert_eq!(app_extension_bundles(&app).unwrap(), Vec::new());

        let plugins = app.join("PlugIns");
        write_plist(
            &plugins.join("Widgets.appex"),
            "<key>CFBundleExecutable</key><string>WidgetsBin</string>\
             <key>CFBundleIdentifier</key><string>dev.demo.app.widgets</string>",
        );
        fs::create_dir_all(plugins.join("Bare.appex")).unwrap();
        fs::create_dir_all(plugins.join("NotAnExtension")).unwrap();

        let found = app_extension_bundles(&app).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0].executable_path(),
            plugins.join("Bare.appex").join("Bare")
        );
        assert_eq!(found[0].bundle_id, None);
        assert_eq!(found[1].executable, "WidgetsBin");
        assert_eq!(found[1].bundle_id.as_deref(), Some("dev.demo.app.widgets"));
        assert_eq!(found[1].label(), "PlugIns/Widgets.appex");
    }

    #[test]
    fn rejects_executables_and_links_that_leave_the_extension() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let ext = app.join("PlugIns/Evil.appex");
        write_plist(
            &ext,
            "<key>CFBundleExecutable</key><string>../../Demo</string>",
        );
        assert!(app_extension_bundles(&app).is_err());

        fs::remove_dir_all(&ext).unwrap();
        let outside = dir.path().join("Outside.appex");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &ext).unwrap();
        assert!(app_extension_bundles(&app).is_err());
    }
}
