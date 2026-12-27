//! Discover host tools without running a build or touching a checkout.
use super::super::{Xdev, get, manifest::Kind};
use crate::{Host, Result, process};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Serialize)]
pub(super) struct Probe {
    doctor: BTreeMap<&'static str, Value>,
    path_tools: BTreeMap<&'static str, Option<PathBuf>>,
    pub capabilities: BTreeMap<&'static str, Value>,
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

fn which(host: &Host, name: &str) -> Option<PathBuf> {
    std::env::split_paths(host.var("PATH").unwrap_or("/bin:/usr/bin"))
        .map(|p| p.join(name))
        .find(|p| executable(&host.directory.join(p)))
}

fn standalone(path: &Path) -> bool {
    let allowed = |p: PathBuf| {
        !matches!(
            p.file_name().and_then(|n| n.to_str()),
            Some("swift-package" | "swift" | "swift-driver")
        )
    };
    path.read_link().map_or(true, allowed) && path.canonicalize().map_or(true, allowed)
}

fn swbuild(host: &Host) -> Option<PathBuf> {
    if let Some(tool) = which(host, "swbuild") {
        return Some(tool);
    }
    let mut dirs: Vec<_> = std::env::split_paths(host.var("PATH").unwrap_or_default())
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    for (key, sub) in [
        ("XDG_DATA_HOME", "swiftbuild/current"),
        ("HOME", ".local/share/swiftbuild/current"),
    ] {
        if let Some(base) = host.var(key).filter(|s| !s.is_empty()) {
            dirs.push(Path::new(base).join(sub));
        }
    }
    for dir in dirs {
        for name in ["swbuild", "swift-build"] {
            let path = dir.join(name);
            let full = host.directory.join(&path);
            if executable(&full) && (name == "swbuild" || standalone(&full)) {
                return Some(path);
            }
        }
    }
    None
}

fn rust(host: &Host, tools: &BTreeMap<&str, Option<PathBuf>>) -> Result<(bool, Vec<String>)> {
    let tool = |name: &str| tools.get(name).and_then(Option::as_ref);
    let run = |bin: &Path, args: &[&str]| {
        process::capture(
            Command::new(bin)
                .current_dir(&host.directory)
                .env_clear()
                .envs(&host.env)
                .args(args),
            Duration::from_secs(15),
        )
    };
    if tool("cargo").is_some() {
        if let Some(rustup) = tool("rustup") {
            let output = run(rustup, &["target", "list", "--installed"])?;
            if output.status.success() {
                let targets: Vec<_> = output
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                return Ok((targets.iter().any(|t| t == "aarch64-apple-ios"), targets));
            }
        } else if let Some(rustc) = tool("rustc") {
            let output = run(
                rustc,
                &["--print", "target-libdir", "--target", "aarch64-apple-ios"],
            )?;
            let path = output.stdout.trim();
            return Ok((
                output.status.success() && !path.is_empty() && host.directory.join(path).is_dir(),
                vec![],
            ));
        }
    }
    Ok((false, vec![]))
}

pub(super) fn probe(xdev: &Xdev<'_>) -> Result<Probe> {
    let host = xdev.host;
    let (_, doc) = Xdev {
        timeout: xdev.timeout.min(30),
        ..xdev.clone()
    }
    .call(&["doctor", "--json"])?;
    let sdk = get(&doc, "darwin_sdk");
    let doctor = doctor_fields(&doc);
    let (path_tools, capabilities) = capabilities(host, &doc, sdk)?;
    Ok(Probe {
        doctor,
        path_tools,
        capabilities,
    })
}

fn doctor_fields(doc: &Value) -> BTreeMap<&'static str, Value> {
    let sdk = get(doc, "darwin_sdk");
    let mut doctor = BTreeMap::new();
    for key in [
        "host",
        "swift_bin",
        "swift_version",
        "swift_cpp_include",
        "xtool_bin",
        "xtool_version",
        "xtool_meets_floor",
        "node_bin",
        "bun_bin",
        "ruby_bin",
    ] {
        doctor.insert(key, get(doc, key).clone());
    }
    doctor.insert("darwin_sdk_version", get(sdk, "sdk_version").clone());
    doctor
}

type Paths = BTreeMap<&'static str, Option<PathBuf>>;
type Caps = BTreeMap<&'static str, Value>;

fn capabilities(host: &Host, doc: &Value, sdk: &Value) -> Result<(Paths, Caps)> {
    let mut path_tools = BTreeMap::new();
    for name in [
        "swift", "flutter", "dotnet", "gradle", "cargo", "rustc", "rustup", "java", "pod",
        "xcodegen", "tuist", "cmake",
    ] {
        path_tools.insert(name, which(host, name));
    }
    path_tools.insert("swbuild", swbuild(host));
    let (ios, targets) = rust(host, &path_tools)?;
    let swift = path_tools
        .get("swift")
        .and_then(Option::as_ref)
        .map_or_else(|| get(doc, "swift_bin").clone(), |p| json!(p));
    let has = |key: &str| get(doc, key).as_str().is_some_and(|s| !s.is_empty());
    let mut capabilities = BTreeMap::from([
        (
            "has_swift",
            json!(swift.as_str().is_some_and(|s| !s.is_empty())),
        ),
        ("swift_bin", swift),
        ("has_darwin_sdk", json!(sdk.is_object())),
        (
            "has_xtool",
            json!(has("xtool_bin") && get(doc, "xtool_meets_floor") == true),
        ),
        (
            "has_node",
            json!(has("node_bin") || which(host, "node").is_some()),
        ),
        (
            "has_bun",
            json!(has("bun_bin") || which(host, "bun").is_some()),
        ),
        ("has_rust_ios_target", json!(ios)),
        ("rust_installed_targets", json!(targets)),
    ]);
    for (tool, key) in [
        ("flutter", "has_flutter"),
        ("dotnet", "has_dotnet"),
        ("gradle", "has_gradle"),
        ("java", "has_java"),
        ("cargo", "has_cargo"),
        ("swbuild", "has_swbuild"),
        ("pod", "has_pod"),
        ("xcodegen", "has_xcodegen"),
        ("tuist", "has_tuist"),
        ("cmake", "has_cmake"),
    ] {
        capabilities.insert(
            key,
            json!(path_tools.get(tool).is_some_and(Option::is_some)),
        );
    }
    Ok((path_tools, capabilities))
}

impl Probe {
    pub(super) fn has(&self, key: &str) -> bool {
        self.capabilities.get(key).is_some_and(|v| v == true)
    }
    pub(super) fn swift(&self) -> Option<&str> {
        self.capabilities
            .get("swift_bin")?
            .as_str()
            .filter(|s| !s.is_empty())
    }
    pub(super) fn skip(&self, kind: Kind) -> Option<String> {
        let sdk = self.has("has_darwin_sdk");
        let reason = match kind {
            Kind::Flutter if !self.has("has_flutter") => "host lacks `flutter` on PATH",
            Kind::Flutter if !sdk => "host lacks Darwin SDK for Flutter iOS build",
            Kind::DotnetIos if !self.has("has_dotnet") => "host lacks `dotnet` on PATH",
            Kind::DotnetIos if !sdk => "host lacks Darwin SDK for .NET iOS NativeAOT build",
            Kind::KotlinMultiplatform if !self.has("has_gradle") => "host lacks `gradle` on PATH",
            Kind::KotlinMultiplatform if !self.has("has_java") => {
                "host lacks `java` runtime for Gradle KMP build"
            }
            Kind::KotlinMultiplatform if !sdk => "host lacks Darwin SDK for KMP iOS build",
            Kind::RustIos if !self.has("has_cargo") => "host lacks `cargo` on PATH",
            Kind::RustIos if !self.has("has_rust_ios_target") => {
                "host `cargo` lacks `aarch64-apple-ios` rustup target"
            }
            Kind::RustIos if !sdk => "host lacks Darwin SDK for Rust iOS link",
            Kind::SwiftPackage | Kind::XcodeProject if !sdk || !self.has("has_swift") => {
                "host lacks Swift or Darwin SDK (`xdev doctor --json`)"
            }
            Kind::Expo | Kind::BareReactNative | Kind::NitroUi => {
                let js = if kind == Kind::NitroUi {
                    ("has_bun", "bun")
                } else {
                    ("has_node", "node")
                };
                let missing: Vec<_> = [
                    ("has_swift", "swift"),
                    ("has_darwin_sdk", "darwin_sdk"),
                    ("has_xtool", "xtool>=1.24.0"),
                    js,
                ]
                .into_iter()
                .filter_map(|(k, label)| (!self.has(k)).then_some(label))
                .collect();
                return (!missing.is_empty())
                    .then(|| format!("missing host prerequisites: {}", missing.join(", ")));
            }
            _ => return None,
        };
        Some(reason.into())
    }
}
