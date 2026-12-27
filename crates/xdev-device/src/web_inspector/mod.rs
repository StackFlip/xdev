//! Safari and inspectable web views. Offline peers cover the wire protocol only.
//! Selectors follow ios-webkit-debug-proxy and Appium's remote-messages.ts.

mod bounds;
mod socket;
#[cfg(test)]
mod tests;
mod wire;

use crate::{
    error::{DeviceError, ErrorCode, Result},
    session::{Session, within},
    version::OsVersion,
};
use plist::{Dictionary, Value};
use serde_json::Value as Json;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use wire::Wire;

const APP: &str = "WIRApplicationIdentifierKey";
const PAGE: &str = "WIRPageIdentifierKey";
const SESSION: &str = "WIRSessionIdentifierKey";
const HELP: &str = "Unlock the device and enable Web Inspector in Settings > Apps > Safari > Advanced (older versions: Settings > Safari > Advanced). No developer image is needed.";
pub const NO_PAGE: &str = "Enable Web Inspector in Settings > Apps > Safari > Advanced (older versions: Settings > Safari > Advanced). Open a tab, keep Safari in the foreground and run web list --watch. For WKWebView on iOS 16.4 or later, set isInspectable to true in the app.";
const MAX_COUNT: usize = 1024;
fn service_error(error: DeviceError) -> DeviceError {
    match error.code() {
        ErrorCode::NotPaired => {
            error.with_hint("Unlock the device, run `xdev-device pair usb` and tap Trust.")
        }
        ErrorCode::DeviceLocked | ErrorCode::ConnectionLost => error,
        _ => error.with_hint(HELP),
    }
}

fn bad() -> DeviceError {
    DeviceError::protocol("Invalid or oversized Web Inspector message.")
}
fn identifier() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let n = now
        ^ (u128::from(std::process::id()) << 96)
        ^ (u128::from(SEQ.fetch_add(1, Ordering::Relaxed)) << 64);
    format!(
        "{:08X}-{:04X}-4{:03X}-8{:03X}-{:012X}",
        n >> 96,
        (n >> 80) & 65535,
        (n >> 64) & 4095,
        (n >> 48) & 4095,
        n & 0xffff_ffff_ffff
    )
}
fn field<'a>(dict: &'a Dictionary, key: &str) -> &'a str {
    dict.get(key).and_then(Value::as_string).unwrap_or_default()
}
fn name(dict: &Dictionary, key: &str) -> String {
    field(dict, key).chars().take(1024).collect()
}
/// Retains a URL's scheme, host, port and path for discovery and network summaries.
#[must_use]
pub fn display_url(url: &str) -> String {
    let trimmed = url.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return if trimmed.starts_with("about:") {
            trimmed.to_owned()
        } else {
            String::new()
        };
    };
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let host = authority.rsplit('@').next().unwrap_or_default();
    let slash = if rest.contains('/') { "/" } else { "" };
    format!("{scheme}://{host}{slash}{path}")
}
/// Message text safe for terminal diagnostics. Never include a page URL.
#[must_use]
pub fn diagnostic(text: &str) -> String {
    text.split_whitespace()
        .take(512)
        .map(|word| {
            if word.contains("://") || word.contains("data:") || word.contains("about:") {
                "[URL omitted]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(4096)
        .collect()
}

/// A page ID stays stable while its reporting process and page survive.
#[derive(Clone, serde::Serialize, PartialEq, Eq)]
pub struct Page {
    pub id: String,
    pub app: String,
    pub bundle_id: String,
    pub title: String,
    pub url: String,
    pub kind: String,
    #[serde(skip)]
    application: String,
    #[serde(skip)]
    number: u64,
    #[serde(skip)]
    automation: String,
    #[serde(skip)]
    connected: bool,
    #[serde(skip)]
    full_url: String,
}
impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
struct Application {
    name: String,
    bundle: String,
    host: String,
    pages: Vec<Page>,
}

/// One discovery connection and at most one attached page.
pub struct Inspector {
    wire: Wire,
    timeout: Duration,
    connection: String,
    sender: String,
    modern: bool,
    apps: BTreeMap<String, Application>,
    pending: BTreeSet<String>,
    reported: bool,
    selected: Option<Page>,
    target: Option<String>,
    prepare: bool,
    bootstrap: Option<String>,
    sequence: u64,
    events: VecDeque<Vec<u8>>,
    event_bytes: usize,
    dropped: u64,
}
impl fmt::Debug for Inspector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inspector")
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}
impl Inspector {
    /// Opens lockdown or the corresponding checked-in tunnel shim.
    /// # Errors
    /// Returns a service or discovery error.
    pub async fn connect(session: &mut Session) -> Result<Self> {
        session.require_version(OsVersion::new(6, 0), "Web Inspector")?;
        let device = session
            .raw_service("com.apple.webinspector")
            .await
            .map_err(service_error)?;
        Self::open(device, session.version(), session.timeout()).await
    }
    /// Starts discovery on an already opened service.
    /// # Errors
    /// Returns an error for missing, malformed or late listings.
    pub async fn open(
        device: idevice::Idevice,
        version: OsVersion,
        timeout: Duration,
    ) -> Result<Self> {
        let mut this = Self {
            wire: Wire::new(device.get_socket().ok_or_else(bad)?, version.major() < 11),
            timeout,
            connection: identifier(),
            sender: identifier(),
            modern: version >= OsVersion::new(12, 2),
            apps: BTreeMap::new(),
            pending: BTreeSet::new(),
            reported: false,
            selected: None,
            target: None,
            prepare: false,
            bootstrap: None,
            sequence: 0,
            events: VecDeque::new(),
            event_bytes: 0,
            dropped: 0,
        };
        this.send("_rpc_reportIdentifier:", this.args(None)).await?;
        // go-ios and ios-webkit-debug-proxy explicitly request the initial application list.
        this.send("_rpc_getConnectedApplications:", this.args(None))
            .await?;
        within(timeout, this.discover())
            .await
            .map_err(|e| e.with_hint(HELP))?;
        Ok(this)
    }
    async fn discover(&mut self) -> Result<()> {
        while !self.reported {
            self.next().await?;
        }
        // A suspended application may never answer. Continue listening in watch mode.
        let limit = tokio::time::Instant::now() + Duration::from_millis(800).min(self.timeout / 2);
        while !self.pending.is_empty() {
            let Ok(frame) = tokio::time::timeout_at(limit, self.wire.receive()).await else {
                break;
            };
            self.process(frame?).await?;
        }
        Ok(())
    }
    fn args(&self, app: Option<&str>) -> Dictionary {
        let mut args = Dictionary::new();
        args.insert(
            "WIRConnectionIdentifierKey".into(),
            self.connection.clone().into(),
        );
        if let Some(id) = app {
            args.insert(APP.into(), id.into());
        }
        args
    }
    async fn send(&mut self, selector: &str, args: Dictionary) -> Result<()> {
        self.wire.send(selector, args, self.timeout).await
    }
    /// The page selected by this connection.
    #[must_use]
    pub fn selected(&self) -> Option<&Page> {
        self.selected.as_ref()
    }
    /// Current public targets, with host metadata and sanitized URLs.
    #[must_use]
    pub fn pages(&self) -> Vec<Page> {
        self.list(false)
    }
    /// Include complete URLs only on explicit request.
    #[must_use]
    pub fn list(&self, full_urls: bool) -> Vec<Page> {
        let mut result = Vec::new();
        for app in self.apps.values() {
            let owner = self.apps.get(&app.host).unwrap_or(app);
            for page in &app.pages {
                if page.kind == "WIRTypeAutomation" {
                    continue;
                }
                let mut page = page.clone();
                if full_urls {
                    page.url.clone_from(&page.full_url);
                }
                page.app.clone_from(&owner.name);
                page.bundle_id.clone_from(&owner.bundle);
                result.push(page);
            }
        }
        result
    }
    async fn application(&mut self, d: &Dictionary) -> Result<()> {
        let id = field(d, APP);
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":.-_".contains(&b))
        {
            return Err(bad());
        }
        let app = self.apps.entry(id.into()).or_insert_with(|| Application {
            name: String::new(),
            bundle: String::new(),
            host: String::new(),
            pages: vec![],
        });
        for (key, out) in [
            ("WIRApplicationNameKey", &mut app.name),
            ("WIRApplicationBundleIdentifierKey", &mut app.bundle),
            ("WIRHostApplicationIdentifierKey", &mut app.host),
        ] {
            if d.contains_key(key) {
                *out = name(d, key);
            }
        }
        if self.apps.len() > MAX_COUNT {
            return Err(bad());
        }
        self.pending.insert(id.into());
        self.send("_rpc_forwardGetListing:", self.args(Some(id)))
            .await
    }
    fn listing(&mut self, args: &Dictionary) -> Result<()> {
        let id = field(args, APP);
        self.pending.remove(id);
        let total: usize = self
            .apps
            .iter()
            .filter(|(key, _)| key.as_str() != id)
            .map(|(_, app)| app.pages.len())
            .sum();
        let Some(app) = self.apps.get_mut(id) else {
            return Ok(());
        };
        let listing = args
            .get("WIRListingKey")
            .and_then(Value::as_dictionary)
            .ok_or_else(bad)?;
        if total.saturating_add(listing.len()) > MAX_COUNT {
            return Err(bad());
        }
        app.pages.clear();
        for value in listing.values() {
            let Some(d) = value.as_dictionary() else {
                continue;
            };
            let Some(number) = d
                .get(PAGE)
                .and_then(Value::as_unsigned_integer)
                .or_else(|| field(d, PAGE).parse().ok())
            else {
                continue;
            };
            let full_url: String = field(d, "WIRURLKey").chars().take(8192).collect();
            app.pages.push(Page {
                id: format!("{id}.{number}"),
                app: String::new(),
                bundle_id: String::new(),
                title: name(d, "WIRTitleKey"),
                url: display_url(&full_url),
                kind: name(d, "WIRTypeKey"),
                application: id.into(),
                number,
                automation: name(d, SESSION),
                connected: !field(d, "WIRConnectionIdentifierKey").is_empty()
                    && (field(d, "WIRConnectionIdentifierKey") != self.connection
                        || field(d, "WIRTypeKey") == "WIRTypeAutomation"),
                full_url,
            });
        }
        Ok(())
    }
    /// Waits for a complete frame without starting any writes. Safe to cancel.
    /// # Errors
    /// Reports malformed input or a closed service.
    pub async fn ready(&mut self) -> Result<()> {
        self.wire.ready().await
    }
    /// Processes one device update and returns an Inspector message for the attached page.
    /// # Errors
    /// Returns an error if the page closes or transport fails.
    pub async fn next(&mut self) -> Result<Option<Json>> {
        let frame = self.wire.receive().await?;
        self.process(frame).await
    }
    async fn process(&mut self, mut frame: Dictionary) -> Result<Option<Json>> {
        let args = frame
            .remove("__argument")
            .and_then(Value::into_dictionary)
            .ok_or_else(bad)?;
        let id = field(&args, APP);
        match field(&frame, "__selector") {
            "_rpc_reportConnectedApplicationList:" => {
                let apps = args
                    .get("WIRApplicationDictionaryKey")
                    .and_then(Value::as_dictionary)
                    .ok_or_else(bad)?;
                if apps.len() > MAX_COUNT {
                    return Err(bad());
                }
                self.reported = true;
                self.apps.retain(|key, _| apps.contains_key(key));
                self.pending.retain(|key| apps.contains_key(key));
                for app in apps.values() {
                    self.application(app.as_dictionary().ok_or_else(bad)?)
                        .await?;
                }
            }
            "_rpc_applicationConnected:" | "_rpc_applicationUpdated:" => {
                self.application(&args).await?;
            }
            "_rpc_applicationDisconnected:" => {
                self.apps.remove(id);
                self.pending.remove(id);
            }
            "_rpc_applicationSentListing:" => self.listing(&args)?,
            "_rpc_applicationSentData:" => return self.data(&args).await,
            "" => return Err(bad()),
            _ => {}
        }
        if let Some(page) = &self.selected
            && !self
                .apps
                .get(&page.application)
                .is_some_and(|app| app.pages.iter().any(|p| p.number == page.number))
        {
            return Err(
                DeviceError::new(ErrorCode::ConnectionLost, "The inspected page closed.")
                    .with_hint(NO_PAGE),
            );
        }
        Ok(None)
    }
}
