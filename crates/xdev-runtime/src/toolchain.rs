//! Explicit environment snapshot and Linux/macOS toolchain discovery (`xdev doctor`).
//!
//! Never calls `std::env::var` directly; callers pass an [`EnvSnapshot`] captured once at the
//! binary process boundary.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use semver::Version;
use xdev_core::ecosystem::EcosystemIosTarget;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{BuildConfiguration, HostPlatform, ProjectKind, ProjectSummary};

use crate::ecosystem::probe_ecosystem_tools;
use crate::xtool_advisory::find_xtool_advisory;

/// Routes subprocess stdout onto parent `stderr` (like `cargo` does) so `xdev`'s `stdout` stays
/// strictly reserved for final structured output (and valid JSON under `--json`).
#[must_use]
pub(crate) fn child_stderr_stdio() -> Stdio {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
            return Stdio::from(fd);
        }
    }
    Stdio::null()
}

/// Minimum recommended `xtool` version (fixes Apple GSA 503 sign-in regressions).
pub const MIN_XTOOL_VERSION: (u64, u64, u64) = (1, 24, 0);

/// Exclusive upper major version bound (`xtool` 2.x changes CLI subcommands).
pub const MAX_EXCLUSIVE_XTOOL_MAJOR: u64 = 2;

/// Default Linux `usbmuxd` UNIX domain socket path.
pub const DEFAULT_USBMUXD_SOCKET: &str = "/var/run/usbmuxd";
/// Alternate Linux `usbmuxd` runtime socket path (tmpfiles/systemd setups).
pub const ALT_USBMUXD_SOCKET: &str = "/run/usbmuxd";

/// Immutable snapshot of relevant process environment variables passed explicitly to runtime code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    /// `PATH` variable value.
    pub path: String,
    /// `HOME` directory path.
    pub home: Option<PathBuf>,
    /// JDK root used by Gradle when set.
    pub java_home: Option<PathBuf>,
    /// Optional `XTOOLBOX_HOME` override.
    pub xtoolbox_home: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_DATA_DIR` root injected by `xtoolbox xdev`.
    pub xtoolbox_data_dir: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_XTOOL` executable path injected by `xtoolbox xdev`.
    pub xtoolbox_xtool: Option<PathBuf>,
    /// Whether the user pinned an Anisette server. Only xtool needs the actual URL.
    pub xtl_omnisette_url_set: bool,
    /// Optional explicit `XTOOLBOX_SWIFT` executable path injected by `xtoolbox xdev`.
    pub xtoolbox_swift: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_DARWIN_SDK` bundle path injected by `xtoolbox xdev`.
    pub xtoolbox_darwin_sdk: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_CACHE_DIR` root injected by `xtoolbox xdev`.
    pub xtoolbox_cache_dir: Option<PathBuf>,
    /// Optional explicit `XTOOLBOX_SIMCTL` binary path injected by `xtoolbox xdev`.
    pub xtoolbox_simctl: Option<PathBuf>,
    /// Optional `XSIM_ALLOW_HOST_PORTS` list of host ports that simulators may reach.
    pub xsim_allow_host_ports: Option<String>,
    /// Optional `XDG_DATA_HOME` override.
    pub xdg_data_home: Option<PathBuf>,
    /// Optional `XDG_CACHE_HOME` override.
    pub xdg_cache_home: Option<PathBuf>,
    /// Optional `USBMUXD_SOCKET_ADDRESS` override.
    pub usbmuxd_socket_address: Option<String>,
    /// Optional `XDEV_MAVEN_BASE_URL` mirror override.
    pub xdev_maven_base_url: Option<String>,
    /// Optional `XDEV_OFFLINE` offline-only artifact cache flag.
    pub xdev_offline: bool,
    /// Optional `REACT_NATIVE_PACKAGER_HOSTNAME` override.
    pub packager_hostname: Option<String>,
    /// Optional `XDEV_EXCLUDE_EXPO` comma-separated exclusion override.
    pub exclude_expo: Option<String>,
    /// Optional `XDEV_BUILD_DIR` override (defaults to `$XDG_CACHE_HOME/xdev/projects/<key>/build`,
    /// falling back to `<project_dir>/.xdev/build`).
    pub xdev_build_dir: Option<PathBuf>,
    /// Optional `XDEV_CACHE_DIR` override for shared Maven / framework downloads.
    pub xdev_cache_dir: Option<PathBuf>,
    /// Path to the running `xdev` binary (used to materialize Linux Darwin tool shims).
    pub xdev_exe: Option<PathBuf>,
}

/// Target execution environment selected for native builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildTarget {
    /// Physical iOS/iPadOS device (`arm64-apple-ios`).
    IosDevice,
    /// iOS Simulator (`simctl` / macOS or future Stage 4 Linux xsim).
    IosSimulator,
}

/// JavaScript runtime family required by a mobile framework project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JsRuntimeKind {
    /// Node.js (required for Expo and Bare React Native).
    Node,
    /// Bun (required for NitroUI).
    Bun,
}

/// Resolved project-specific JavaScript runtime binary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JsRuntime {
    /// Runtime family (`Node` or `Bun`).
    pub kind: JsRuntimeKind,
    /// Executable path on disk.
    pub binary: PathBuf,
}

/// Discovered Darwin SDK metadata parsed from `darwin.artifactbundle/swift-sdk.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DarwinSdkInfo {
    /// Root path of `darwin.artifactbundle`.
    pub bundle_root: PathBuf,
    /// Path to `toolset-swb.json`.
    pub toolset_swb_json: PathBuf,
    /// Path to `toolset/bin/ld64.lld`.
    pub ld64_lld: PathBuf,
    /// Path to iOS SDK sysroot (`iPhoneOS.sdk`).
    pub sdk_root: PathBuf,
    /// Path to Swift runtime resources inside the SDK bundle.
    pub swift_resources: PathBuf,
    /// iOS SDK version string read from `SDKSettings.json`.
    pub sdk_version: String,
    /// Path to `libclang_rt.ios.a`.
    pub clang_rt_ios: PathBuf,
    /// Additional library search paths from `swift-sdk.json`.
    pub library_search_paths: Vec<PathBuf>,
    /// Optional iOS Simulator SDK sysroot (`iPhoneSimulator.sdk`).
    pub sim_sdk_root: Option<PathBuf>,
    /// Optional path to `libclang_rt.iossim.a`.
    pub sim_clang_rt: Option<PathBuf>,
    /// Additional simulator library search paths from `swift-sdk.json`.
    pub sim_library_search_paths: Vec<PathBuf>,
}

/// Discovered host toolchain state reported by `xdev doctor` and consumed by Stage 1 builds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolchainProbe {
    /// Host operating system.
    pub host: HostPlatform,
    /// Resolved `swift` binary path.
    pub swift_bin: Option<PathBuf>,
    /// First line of `swift --version`.
    pub swift_version: Option<String>,
    /// Swift C++ include directory containing `swift/bridging` (from `swiftc -print-target-info`).
    pub swift_cpp_include: Option<PathBuf>,
    /// Resolved `xtool` binary path.
    pub xtool_bin: Option<PathBuf>,
    /// Parsed `xtool` version string.
    pub xtool_version: Option<String>,
    /// Whether `xtool` satisfies `>= 1.24.0`.
    pub xtool_meets_floor: bool,
    /// Optional `simctl` binary resolved from `XTOOLBOX_SIMCTL`, `xtoolbox which simctl`, or PATH.
    pub simctl_bin: Option<PathBuf>,
    /// Discovered Darwin SDK bundle details.
    pub darwin_sdk: Option<DarwinSdkInfo>,
    /// Optional system `ruby` binary path (Tier-4 fallback only for uncached dynamic `.podspec`s).
    pub ruby_bin: Option<PathBuf>,
    /// Node.js binary path (required for Expo & Bare React Native).
    pub node_bin: Option<PathBuf>,
    /// Bun binary path (required for NitroUI).
    pub bun_bin: Option<PathBuf>,
    /// Resolved `usbmuxd` socket path.
    pub usbmuxd_socket: PathBuf,
    /// Whether the resolved `usbmuxd` socket exists for USB device access.
    pub usbmuxd_available: bool,
    /// Actionable diagnostic warnings or blockers.
    pub issues: Vec<String>,
}

impl ToolchainProbe {
    /// Returns `true` when all core Linux iOS build prerequisites (`swift`, `swift/bridging`,
    /// `xtool`, and Darwin SDK) are present. Ruby and JS runtimes are checked per project.
    #[must_use]
    pub fn ready_for_linux_build(&self) -> bool {
        self.swift_bin.is_some()
            && self.swift_cpp_include.is_some()
            && self.xtool_bin.is_some()
            && self.darwin_sdk.is_some()
    }

    /// Returns `true` when prerequisites for building `kind` on [`Self::host`] are satisfied.
    ///
    /// On `macOS`, passthrough delegates to upstream Xcode/SwiftPM/framework CLIs, so Linux-only
    /// `xtool` and `darwin.artifactbundle` checks are skipped while project JS runtimes (`node`
    /// for Expo/Bare RN, `bun` for NitroUI) are still enforced. On Linux, delegates to
    /// [`Self::ready_for_project_linux_build`].
    #[must_use]
    pub fn ready_for_project(&self, kind: ProjectKind, needs_ruby: bool) -> bool {
        match self.host {
            HostPlatform::MacOs => self.js_runtime_ready(kind),
            HostPlatform::Linux | HostPlatform::Unsupported => {
                self.ready_for_project_linux_build(kind, needs_ruby)
            }
        }
    }

    /// Returns `true` when prerequisites for building `kind` on Linux are satisfied, including
    /// project-specific JS runtime (`node` vs `bun`) and `ruby` only when uncached dynamic
    /// podspecs require it.
    #[must_use]
    pub fn ready_for_project_linux_build(&self, kind: ProjectKind, needs_ruby: bool) -> bool {
        if !self.ready_for_linux_build() {
            return false;
        }
        let ruby_ok = !needs_ruby || self.ruby_bin.is_some();
        self.js_runtime_ready(kind) && ruby_ok
    }

    fn js_runtime_ready(&self, kind: ProjectKind) -> bool {
        match kind {
            ProjectKind::SwiftPackage
            | ProjectKind::XcodeProject
            | ProjectKind::Flutter
            | ProjectKind::KotlinMultiplatform
            | ProjectKind::RustIos
            | ProjectKind::DotnetIos => true,
            ProjectKind::Expo | ProjectKind::BareReactNative | ProjectKind::NitroUi => {
                resolve_js_runtime(kind, self).is_ok()
            }
        }
    }
}

/// Shell commands shared by doctor and build diagnostics. Keep user data out of commands.
pub mod remedy {
    use std::fs::File;
    use std::io::Read as _;

    /// Linux distribution package-manager family detected from `/etc/os-release`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LinuxDistroFamily {
        /// Arch Linux and derivatives (`pacman`).
        Arch,
        /// Fedora / RHEL / Rocky / `AlmaLinux` (`dnf`).
        Fedora,
        /// Debian / Ubuntu / Pop!_OS / Linux Mint (`apt-get`).
        DebianUbuntu,
        /// openSUSE / SLES (`zypper`).
        OpenSuse,
        /// Unrecognized or non-standard Linux distribution.
        Unknown,
    }

    /// Install the user's release binary via the official installer script.
    pub const XTOOLBOX: &str = "curl -fsSL https://xtoolbox.dev/install.sh | sh";
    /// Swift toolchain including C++ interoperability headers.
    pub const SWIFT: &str = "xtoolbox install swift";
    /// Signing and device deployment tool.
    pub const XTOOL: &str = "xtoolbox install xtool";
    /// Darwin SDK from the user's Apple Artifact Store.
    pub const SDK: &str = "xtoolbox apple install-sdk";
    /// Linux Simulator Interface.
    pub const SIMCTL: &str = "xtoolbox install xsim";
    /// USB device service on Debian and Ubuntu.
    pub const USBMUXD: &str = "sudo apt-get install usbmuxd && sudo systemctl start usbmuxd";
    /// Expo and bare React Native runtime.
    pub const NODE: &str = "mise use --global node@22";
    /// NitroUI runtime.
    pub const BUN: &str = "mise use --global bun@latest";
    /// Standalone Swift Build distribution, preserving its adjacent libraries.
    pub const SWBUILD: &str = r#"printf 'Standalone Swift Build bin directory: ' && IFS= read -r dir && test -x "$dir/swbuild" && export PATH="$dir:$PATH""#;
    /// Flutter SDK.
    pub const FLUTTER: &str = "mise use --global flutter@stable";
    /// JDK for Gradle or the local wrapper.
    pub const JDK: &str =
        r#"mise use --global java@temurin-17 && export JAVA_HOME="$(mise where java)""#;
    /// Gradle for projects without a wrapper.
    pub const GRADLE: &str = "mise use --global gradle@8";
    /// Rust compiler, Cargo and rustup.
    pub const RUST: &str = r#"curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && . "$HOME/.cargo/env""#;
    /// .NET SDK and iOS workload.
    pub const DOTNET: &str = "mise use --global dotnet@latest && dotnet workload install ios";

    fn classify_distro_token(token: &str) -> Option<LinuxDistroFamily> {
        match token.trim().to_ascii_lowercase().as_str() {
            "arch" | "archarm" | "manjaro" | "endeavouros" | "cachyos" | "garuda" | "artix" => {
                Some(LinuxDistroFamily::Arch)
            }
            "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "nobara" => {
                Some(LinuxDistroFamily::Fedora)
            }
            "debian" | "ubuntu" | "pop" | "linuxmint" | "elementary" | "kali" | "neon"
            | "zorin" => Some(LinuxDistroFamily::DebianUbuntu),
            "opensuse" | "opensuse-tumbleweed" | "opensuse-leap" | "sles" | "suse" => {
                Some(LinuxDistroFamily::OpenSuse)
            }
            _ => None,
        }
    }

    /// Parses `/etc/os-release` `ID` and `ID_LIKE` fields into a [`LinuxDistroFamily`].
    #[must_use]
    pub fn parse_os_release_distro(contents: &str) -> LinuxDistroFamily {
        let mut id_val: Option<String> = None;
        let mut id_like_val: Option<String> = None;
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let cleaned = val
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned();
            if key.trim() == "ID" {
                id_val = Some(cleaned);
            } else if key.trim() == "ID_LIKE" {
                id_like_val = Some(cleaned);
            }
        }
        if let Some(id) = id_val.as_deref()
            && let Some(family) = classify_distro_token(id)
        {
            return family;
        }
        if let Some(id_like) = id_like_val.as_deref() {
            for token in id_like.split_whitespace() {
                if let Some(family) = classify_distro_token(token) {
                    return family;
                }
            }
        }
        LinuxDistroFamily::Unknown
    }

    /// Detects the host Linux distribution family from `/etc/os-release`.
    #[must_use]
    pub fn detect_host_distro() -> LinuxDistroFamily {
        const OS_RELEASE_BYTES_MAX: u64 = 65_536;
        let Ok(file) = File::open("/etc/os-release") else {
            return LinuxDistroFamily::Unknown;
        };
        let mut contents = String::new();
        if file
            .take(OS_RELEASE_BYTES_MAX)
            .read_to_string(&mut contents)
            .is_err()
        {
            return LinuxDistroFamily::Unknown;
        }
        parse_os_release_distro(&contents)
    }

    /// Returns the distro-appropriate `usbmuxd` install + systemd start command.
    #[must_use]
    pub const fn usbmuxd_for_distro(distro: LinuxDistroFamily) -> &'static str {
        match distro {
            LinuxDistroFamily::Arch => {
                "sudo pacman -S --needed usbmuxd && sudo systemctl start usbmuxd"
            }
            LinuxDistroFamily::Fedora => "sudo dnf install usbmuxd && sudo systemctl start usbmuxd",
            LinuxDistroFamily::DebianUbuntu => {
                "sudo apt-get install usbmuxd && sudo systemctl start usbmuxd"
            }
            LinuxDistroFamily::OpenSuse => {
                "sudo zypper install usbmuxd && sudo systemctl start usbmuxd"
            }
            LinuxDistroFamily::Unknown => {
                "install usbmuxd via your package manager && sudo systemctl start usbmuxd"
            }
        }
    }

    /// Returns the distro-appropriate `ruby` installation command.
    #[must_use]
    pub const fn ruby_for_distro(distro: LinuxDistroFamily) -> &'static str {
        match distro {
            LinuxDistroFamily::Arch => "sudo pacman -S --needed ruby",
            LinuxDistroFamily::Fedora => "sudo dnf install ruby",
            LinuxDistroFamily::DebianUbuntu => "sudo apt-get install ruby",
            LinuxDistroFamily::OpenSuse => "sudo zypper install ruby",
            LinuxDistroFamily::Unknown => "install ruby via your package manager",
        }
    }

    /// Detects the host Linux distribution and returns the matching `usbmuxd` command.
    #[must_use]
    pub fn host_usbmuxd_remedy() -> &'static str {
        usbmuxd_for_distro(detect_host_distro())
    }

    /// Detects the host Linux distribution and returns the matching `ruby` command.
    #[must_use]
    pub fn host_ruby_remedy() -> &'static str {
        ruby_for_distro(detect_host_distro())
    }
}

/// One missing prerequisite. Optional entries cover additional deployment modes.
#[derive(Debug, serde::Serialize)]
pub struct Remediation {
    /// Stable identifier for the failed check.
    pub tool: &'static str,
    /// Copyable shell command, run from the project root unless indicated.
    pub command: String,
    /// Whether this check blocks the default build.
    pub required: bool,
}

/// Additive CLI report. Keep the original probe fields at the JSON root.
#[derive(Debug, serde::Serialize)]
pub struct DoctorReport {
    /// Original toolchain fields and detailed probe issues.
    #[serde(flatten)]
    pub probe: ToolchainProbe,
    /// Detected application kind, or none for a global check.
    pub project_kind: Option<ProjectKind>,
    /// Availability of each applicable prerequisite.
    pub checks: BTreeMap<&'static str, bool>,
    /// Missing tools and actions in setup order.
    pub remediations: Vec<Remediation>,
    /// Whether the default build prerequisites are satisfied.
    pub ready: bool,
}

impl DoctorReport {
    /// Checks a detected project without building it or contacting devices.
    ///
    /// # Errors
    ///
    /// Returns a manifest error if the selected .NET project cannot be inspected.
    pub fn inspect(
        probe: ToolchainProbe,
        env: &EnvSnapshot,
        project: Option<&ProjectSummary>,
        needs_ruby: bool,
    ) -> Result<Self, XdevError> {
        let mut report = Self {
            probe,
            project_kind: project.map(|p| p.kind),
            checks: BTreeMap::new(),
            remediations: Vec::new(),
            ready: true,
        };
        if report.probe.host != HostPlatform::MacOs {
            report.check_linux(env);
        }
        match report.project_kind {
            Some(ProjectKind::Expo | ProjectKind::BareReactNative) => {
                report.check("node", report.probe.node_bin.is_some(), true, remedy::NODE);
            }
            Some(ProjectKind::NitroUi) => {
                report.check("bun", report.probe.bun_bin.is_some(), true, remedy::BUN);
            }
            None => {
                report.check("node", report.probe.node_bin.is_some(), false, remedy::NODE);
                report.check("bun", report.probe.bun_bin.is_some(), false, remedy::BUN);
            }
            _ => {}
        }
        if needs_ruby && report.probe.host == HostPlatform::Linux {
            report.check(
                "ruby",
                report.probe.ruby_bin.is_some(),
                true,
                remedy::host_ruby_remedy(),
            );
        }
        if let Some(project) = project {
            report.check_ecosystem(env, project)?;
        }
        Ok(report)
    }

    fn check(&mut self, tool: &'static str, available: bool, required: bool, command: &str) {
        self.checks.insert(tool, available);
        if !available {
            self.ready &= !required;
            self.remediations.push(Remediation {
                tool,
                command: command.to_owned(),
                required,
            });
        }
    }

    fn check_linux(&mut self, env: &EnvSnapshot) {
        let toolbox = find_in_dirs(&build_search_dirs(env), "xtoolbox");
        self.check("xtoolbox", toolbox.is_some(), false, remedy::XTOOLBOX);
        self.check(
            "swift",
            self.probe.swift_bin.is_some() && self.probe.swift_cpp_include.is_some(),
            true,
            remedy::SWIFT,
        );
        self.check("xtool", self.probe.xtool_bin.is_some(), true, remedy::XTOOL);
        if self.probe.xtool_bin.is_some() {
            self.check(
                "xtool_version",
                self.probe.xtool_meets_floor,
                false,
                remedy::XTOOL,
            );
        }
        self.check(
            "darwin_sdk",
            self.probe.darwin_sdk.is_some(),
            true,
            remedy::SDK,
        );
        if let Some(sdk) = &self.probe.darwin_sdk {
            let simulator =
                sdk.sim_sdk_root.as_ref().is_some_and(|p| p.is_dir()) && sdk.sim_clang_rt.is_some();
            self.check("simulator_sdk", simulator, false, remedy::SDK);
        }
        if env
            .xtoolbox_simctl
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty() && !executable(p))
        {
            self.check(
                "simctl",
                false,
                false,
                "unset XTOOLBOX_SIMCTL && xtoolbox install xsim",
            );
        } else {
            self.check(
                "simctl",
                self.probe.simctl_bin.is_some(),
                false,
                remedy::SIMCTL,
            );
        }
        self.check(
            "usbmuxd",
            self.probe.usbmuxd_available,
            false,
            remedy::host_usbmuxd_remedy(),
        );
    }

    fn check_ecosystem(
        &mut self,
        env: &EnvSnapshot,
        project: &ProjectSummary,
    ) -> Result<(), XdevError> {
        let tools = probe_ecosystem_tools(env);
        let dir = &project.project_dir;
        let linux = self.probe.host == HostPlatform::Linux;
        match project.kind {
            ProjectKind::XcodeProject if linux => {
                self.check("swbuild", tools.swbuild.is_some(), true, remedy::SWBUILD);
            }
            ProjectKind::Flutter => {
                self.check("flutter", tools.flutter.is_some(), true, remedy::FLUTTER);
            }
            ProjectKind::KotlinMultiplatform => {
                let wrapper = dir.join("gradlew");
                self.check("jdk", tools.has_jdk(), true, remedy::JDK);
                if wrapper.is_file() {
                    self.check("gradlew", executable(&wrapper), true, "chmod +x ./gradlew");
                } else {
                    self.check("gradle", tools.gradle.is_some(), true, remedy::GRADLE);
                }
            }
            ProjectKind::RustIos => {
                self.check("cargo", tools.cargo.is_some(), true, remedy::RUST);
                self.check("rustc", tools.rustc.is_some(), true, remedy::RUST);
                self.check_rust_targets(tools.rustup.as_deref(), dir);
            }
            ProjectKind::DotnetIos => {
                self.check("dotnet", tools.dotnet.is_some(), true, remedy::DOTNET);
                if linux {
                    let build_root = crate::build_common::resolve_build_root(dir, env);
                    let plan = xdev_core::ecosystem::inspect_dotnet_ios_plan(
                        dir,
                        BuildConfiguration::Release,
                        false,
                        &build_root.join("shims/dotnet/Xcode.app"),
                    )?;
                    self.check(
                        "native_aot",
                        plan.publish_aot,
                        true,
                        xdev_core::ecosystem::ENABLE_NATIVE_AOT,
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check_rust_targets(&mut self, rustup: Option<&Path>, dir: &Path) {
        let installed = rustup.and_then(|bin| installed_rust_targets(bin, dir));
        self.check("rustup", installed.is_some(), true, remedy::RUST);
        for target in [
            EcosystemIosTarget::DeviceArm64,
            EcosystemIosTarget::SimulatorX86_64,
            EcosystemIosTarget::SimulatorArm64,
        ] {
            let triple = target.rust_triple();
            let available = installed
                .as_ref()
                .is_some_and(|s| s.lines().any(|line| line.trim() == triple));
            self.check(
                triple,
                available,
                true,
                &format!("rustup target add {triple}"),
            );
        }
    }
}

pub(crate) fn installed_rust_targets(bin: &Path, dir: &Path) -> Option<String> {
    let mut cmd = Command::new(bin.canonicalize().ok()?);
    cmd.current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["target", "list", "--installed"]);
    String::from_utf8(probe_output(&mut cmd)?).ok()
}

pub(crate) fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

/// Resolves the required JavaScript runtime binary for a given mobile `kind`.
///
/// Expo and Bare React Native require Node.js; NitroUI requires Bun.
///
/// # Errors
///
/// Returns [`XdevError`] when the required runtime is missing or `kind` does not use JS.
pub fn resolve_js_runtime(
    kind: ProjectKind,
    probe: &ToolchainProbe,
) -> Result<JsRuntime, XdevError> {
    match kind {
        ProjectKind::Expo | ProjectKind::BareReactNative => probe
            .node_bin
            .clone()
            .map(|binary| JsRuntime {
                kind: JsRuntimeKind::Node,
                binary,
            })
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    "node not found on PATH (required for Expo and Bare React Native)",
                )
                .with_hint(remedy::NODE)
            }),
        ProjectKind::NitroUi => probe
            .bun_bin
            .clone()
            .map(|binary| JsRuntime {
                kind: JsRuntimeKind::Bun,
                binary,
            })
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::ProjectNotFound,
                    "bun not found on PATH (required for NitroUI projects)",
                )
                .with_hint(remedy::BUN)
            }),
        ProjectKind::SwiftPackage
        | ProjectKind::XcodeProject
        | ProjectKind::Flutter
        | ProjectKind::KotlinMultiplatform
        | ProjectKind::RustIos
        | ProjectKind::DotnetIos => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{kind:?} project does not use a JavaScript runtime"),
        )),
    }
}

/// Resolves the `usbmuxd` UNIX socket path from `USBMUXD_SOCKET_ADDRESS`, `/var/run/usbmuxd`,
/// or `/run/usbmuxd`.
#[must_use]
pub fn resolve_usbmuxd_socket(env: &EnvSnapshot) -> PathBuf {
    if let Some(raw) = env
        .usbmuxd_socket_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let cleaned = raw
            .strip_prefix("UNIX:")
            .or_else(|| raw.strip_prefix("unix:"))
            .unwrap_or(raw);
        return PathBuf::from(cleaned);
    }
    let default_sock = Path::new(DEFAULT_USBMUXD_SOCKET);
    if default_sock.exists() {
        return default_sock.to_path_buf();
    }
    let alt_sock = Path::new(ALT_USBMUXD_SOCKET);
    if alt_sock.exists() {
        return alt_sock.to_path_buf();
    }
    default_sock.to_path_buf()
}

/// Probes the local toolchain using only the supplied [`EnvSnapshot`] (no ambient env reads).
#[must_use]
pub fn probe_toolchain(host: HostPlatform, env: &EnvSnapshot) -> ToolchainProbe {
    let search_dirs = build_search_dirs(env);
    let xtoolbox_bin = find_in_dirs(&search_dirs, "xtoolbox");
    let xtoolbox = xtoolbox_bin.as_deref();

    // These probes start external tools and do not depend on each other. Each one returns its own
    // issues, so the report order does not depend on which tool answers first.
    let (swift, xtool, simctl_bin) = std::thread::scope(|scope| {
        let swift = scope.spawn(|| probe_swift(host, env, xtoolbox, &search_dirs));
        let xtool = scope.spawn(|| probe_xtool(host, env, xtoolbox, &search_dirs));
        let simctl_bin = resolve_simctl(host, env, xtoolbox, &search_dirs);
        (join_probe(swift), join_probe(xtool), simctl_bin)
    });

    let mut issues = swift.issues;
    issues.extend(xtool.issues);
    let darwin_sdk = locate_darwin_sdk(env, &mut issues, host);
    let ruby_bin = find_in_dirs(&search_dirs, "ruby");
    let node_bin = find_in_dirs(&search_dirs, "node");
    let bun_bin = find_in_dirs(&search_dirs, "bun");
    let usbmuxd_socket = resolve_usbmuxd_socket(env);
    let usbmuxd_available = usbmuxd_socket.exists();

    ToolchainProbe {
        host,
        swift_bin: swift.bin,
        swift_version: swift.version,
        swift_cpp_include: swift.cpp_include,
        xtool_bin: xtool.bin,
        xtool_version: xtool.version,
        xtool_meets_floor: xtool.meets_floor,
        simctl_bin,
        darwin_sdk,
        ruby_bin,
        node_bin,
        bun_bin,
        usbmuxd_socket,
        usbmuxd_available,
        issues,
    }
}

#[derive(Default)]
struct SwiftProbe {
    bin: Option<PathBuf>,
    version: Option<String>,
    cpp_include: Option<PathBuf>,
    issues: Vec<String>,
}

#[derive(Default)]
struct XtoolProbe {
    bin: Option<PathBuf>,
    version: Option<String>,
    meets_floor: bool,
    issues: Vec<String>,
}

fn join_probe<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

fn probe_swift(
    host: HostPlatform,
    env: &EnvSnapshot,
    xtoolbox_bin: Option<&Path>,
    search_dirs: &[PathBuf],
) -> SwiftProbe {
    let mut probe = SwiftProbe::default();
    let Some(found) =
        resolve_managed_binary(env.xtoolbox_swift.as_deref(), xtoolbox_bin, "swift", env)
            .or_else(|| find_swift_binary(search_dirs, env.home.as_deref()))
    else {
        if host == HostPlatform::Linux {
            probe.issues.push(
                "swift toolchain not found via XTOOLBOX_SWIFT, xtoolbox, PATH, or mise".to_owned(),
            );
        }
        return probe;
    };
    let (bin, target_info) = match managed_swift_driver(&found) {
        Some((driver, info)) => (driver, Some(info)),
        None => (found, None),
    };
    (probe.version, probe.cpp_include) =
        inspect_swift_toolchain(&bin, target_info, &mut probe.issues);
    probe.bin = Some(bin);
    probe
}

fn probe_xtool(
    host: HostPlatform,
    env: &EnvSnapshot,
    xtoolbox_bin: Option<&Path>,
    search_dirs: &[PathBuf],
) -> XtoolProbe {
    let mut probe = XtoolProbe {
        bin: resolve_managed_binary(env.xtoolbox_xtool.as_deref(), xtoolbox_bin, "xtool", env)
            .or_else(|| find_in_dirs(search_dirs, "xtool")),
        ..XtoolProbe::default()
    };
    (probe.version, probe.meets_floor) =
        inspect_xtool(probe.bin.as_deref(), host, env, &mut probe.issues);
    probe
}

fn resolve_simctl(
    host: HostPlatform,
    env: &EnvSnapshot,
    xtoolbox_bin: Option<&Path>,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    resolve_managed_binary(env.xtoolbox_simctl.as_deref(), xtoolbox_bin, "simctl", env)
        .or_else(|| find_in_dirs(search_dirs, "simctl"))
        .or_else(|| {
            (host == HostPlatform::MacOs && Path::new("/usr/bin/xcrun").is_file())
                .then(|| PathBuf::from("/usr/bin/xcrun"))
        })
}

fn resolve_managed_binary(
    override_path: Option<&Path>,
    xtoolbox_bin: Option<&Path>,
    tool: &str,
    env: &EnvSnapshot,
) -> Option<PathBuf> {
    if let Some(explicit) = override_path
        && executable(explicit)
    {
        return Some(explicit.to_path_buf());
    }
    xtoolbox_bin.and_then(|bin| query_xtoolbox_which(bin, tool, env))
}

fn query_xtoolbox_which(xtoolbox_bin: &Path, tool: &str, env: &EnvSnapshot) -> Option<PathBuf> {
    let mut cmd = Command::new(xtoolbox_bin);
    cmd.args(["which", tool, "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(home) = &env.xtoolbox_home {
        cmd.env("XTOOLBOX_HOME", home);
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        cmd.env("XTOOLBOX_DATA_DIR", data_dir);
    }
    if let Some(cache_dir) = &env.xtoolbox_cache_dir {
        cmd.env("XTOOLBOX_CACHE_DIR", cache_dir);
    }
    let val: serde_json::Value = serde_json::from_slice(&probe_output(&mut cmd)?).ok()?;
    let path_str = val.get("path")?.as_str()?;
    let resolved = PathBuf::from(path_str);
    executable(&resolved).then_some(resolved)
}

// Invoke xtoolbox's Swiftly proxy with its private configuration once. Pass the
// actual driver to downstream builds so SwiftPM also finds the sibling tools. The
// target info comes from that driver's toolchain, so return it instead of asking again.
fn managed_swift_driver(proxy: &Path) -> Option<(PathBuf, serde_json::Value)> {
    let bin = proxy.parent()?;
    let home = bin.parent()?.join("home");
    if !fs::read_link(proxy).ok()?.ends_with("swiftly") || !home.join("config.json").is_file() {
        return None;
    }
    let info = query_target_info(
        Command::new(bin.join("swiftc"))
            .env("SWIFTLY_HOME_DIR", home)
            .env("SWIFTLY_BIN_DIR", bin),
    )?;
    let driver = toolchain_root(&info)?.join("bin/swift");
    (driver.is_absolute() && executable(&driver)).then_some((driver, info))
}

fn query_target_info(swiftc: &mut Command) -> Option<serde_json::Value> {
    serde_json::from_slice(&probe_output(swiftc.arg("-print-target-info"))?).ok()
}

/// Toolchain `usr` directory: the parent of `lib/swift` in the reported resource path.
fn toolchain_root(target_info: &serde_json::Value) -> Option<&Path> {
    let resources = target_info
        .pointer("/paths/runtimeResourcePath")?
        .as_str()?;
    Path::new(resources).parent()?.parent()
}

/// Parses an `xtool --version` string (for example `"xtool 1.24.0"`) and checks the `>= 1.24.0, < 2.0` range.
#[must_use]
pub fn parse_and_check_xtool_version(raw: &str) -> (Option<String>, bool) {
    let token = raw
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()));
    let Some(ver_str) = token else {
        return (None, false);
    };
    let floor = Version::new(
        MIN_XTOOL_VERSION.0,
        MIN_XTOOL_VERSION.1,
        MIN_XTOOL_VERSION.2,
    );
    let ok = Version::parse(ver_str)
        .is_ok_and(|ver| ver >= floor && ver.major < MAX_EXCLUSIVE_XTOOL_MAJOR);
    (Some(ver_str.to_owned()), ok)
}

#[derive(serde::Deserialize)]
struct SwiftSdkDoc {
    #[serde(rename = "targetTriples")]
    target_triples: BTreeMap<String, TripleSpec>,
}

#[derive(serde::Deserialize)]
struct TripleSpec {
    #[serde(rename = "sdkRootPath")]
    sdk_root_path: String,
    #[serde(rename = "swiftResourcesPath")]
    swift_resources_path: String,
    #[serde(default, rename = "librarySearchPaths")]
    library_search_paths: Vec<String>,
}

#[derive(serde::Deserialize)]
struct SdkSettings {
    #[serde(rename = "Version")]
    version: String,
}

/// Parses `darwin.artifactbundle/swift-sdk.json` and `SDKSettings.json` into [`DarwinSdkInfo`].
///
/// # Errors
///
/// Returns [`XdevError`] when required SDK files, target triple metadata, or `libclang_rt.ios.a`
/// are absent or invalid.
pub fn inspect_darwin_sdk_bundle(bundle_root: &Path) -> Result<DarwinSdkInfo, XdevError> {
    let toolset_swb_json = bundle_root.join("toolset-swb.json");
    let ld64_lld = bundle_root.join("toolset").join("bin").join("ld64.lld");
    let sdk_json_path = bundle_root.join("swift-sdk.json");
    if !toolset_swb_json.is_file() || !sdk_json_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("Darwin SDK bundle incomplete at {}", bundle_root.display()),
        )
        .with_hint(remedy::SDK));
    }

    let sdk_bytes = fs::read(&sdk_json_path).map_err(|err| XdevError::io(&sdk_json_path, &err))?;
    let sdk_doc: SwiftSdkDoc = serde_json::from_slice(&sdk_bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid {}: {err}", sdk_json_path.display()),
        )
    })?;
    let triple = sdk_doc
        .target_triples
        .get("arm64-apple-ios")
        .ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "swift-sdk.json is missing target triple arm64-apple-ios",
            )
        })?;

    let sdk_root = bundle_root.join(&triple.sdk_root_path);
    let swift_resources = bundle_root.join(&triple.swift_resources_path);
    let settings_path = sdk_root.join("SDKSettings.json");
    let settings_bytes =
        fs::read(&settings_path).map_err(|err| XdevError::io(&settings_path, &err))?;
    let settings: SdkSettings = serde_json::from_slice(&settings_bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid {}: {err}", settings_path.display()),
        )
    })?;

    let clang_rt_ios = find_clang_rt_file(&swift_resources, "libclang_rt.ios.a")?;
    let library_search_paths = triple
        .library_search_paths
        .iter()
        .map(|rel| bundle_root.join(rel))
        .collect();
    let (sim_sdk_root, sim_clang_rt, sim_library_search_paths) =
        inspect_simulator_sdk_fields(bundle_root, &sdk_doc, &swift_resources);

    Ok(DarwinSdkInfo {
        bundle_root: bundle_root.to_path_buf(),
        toolset_swb_json,
        ld64_lld,
        sdk_root,
        swift_resources,
        sdk_version: settings.version,
        clang_rt_ios,
        library_search_paths,
        sim_sdk_root,
        sim_clang_rt,
        sim_library_search_paths,
    })
}

fn inspect_simulator_sdk_fields(
    bundle_root: &Path,
    sdk_doc: &SwiftSdkDoc,
    swift_resources: &Path,
) -> (Option<PathBuf>, Option<PathBuf>, Vec<PathBuf>) {
    let Some(sim_triple) = sdk_doc
        .target_triples
        .get("x86_64-apple-ios-simulator")
        .or_else(|| sdk_doc.target_triples.get("arm64-apple-ios-simulator"))
    else {
        return (None, None, Vec::new());
    };
    let sim_sdk_root = bundle_root.join(&sim_triple.sdk_root_path);
    let sim_clang_rt = find_clang_rt_file(swift_resources, "libclang_rt.iossim.a").ok();
    let sim_libs = sim_triple
        .library_search_paths
        .iter()
        .map(|rel| bundle_root.join(rel))
        .collect();
    (Some(sim_sdk_root), sim_clang_rt, sim_libs)
}

fn find_clang_rt_file(swift_resources: &Path, file_name: &str) -> Result<PathBuf, XdevError> {
    let clang_dir = swift_resources
        .parent()
        .unwrap_or(swift_resources)
        .join("clang");
    if clang_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&clang_dir)
    {
        for entry in entries.flatten() {
            let candidate = entry.path().join("lib").join("darwin").join(file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(XdevError::new(
        ErrorCode::ProjectNotFound,
        format!(
            "Darwin SDK missing {file_name} under {}",
            clang_dir.display()
        ),
    ))
}

fn build_search_dirs(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = &env.home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("Applications"));
        dirs.push(home.join(".bun").join("bin"));
    }
    dirs
}

pub(crate) fn find_in_dirs(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(name);
        if executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn find_executable_in_env(env: &EnvSnapshot, name: &str) -> Option<PathBuf> {
    let dirs = build_search_dirs(env);
    find_in_dirs(&dirs, name)
}

fn find_swift_binary(search_dirs: &[PathBuf], home: Option<&Path>) -> Option<PathBuf> {
    if let Some(found) = find_in_dirs(search_dirs, "swift") {
        return Some(found);
    }
    if let Some(home_dir) = home {
        let mise_latest = home_dir.join(".local/share/mise/installs/swift/latest/usr/bin/swift");
        if executable(&mise_latest) {
            return Some(mise_latest);
        }
    }
    None
}

fn inspect_swift_toolchain(
    swift_bin: &Path,
    target_info: Option<serde_json::Value>,
    issues: &mut Vec<String>,
) -> (Option<String>, Option<PathBuf>) {
    let swiftc = swift_bin.with_file_name("swiftc");
    let target_info = target_info.or_else(|| query_target_info(&mut Command::new(&swiftc)));
    let version = target_info
        .as_ref()
        .and_then(|info| reported_swift_version(swift_bin, &swiftc, info))
        .or_else(|| capture_first_line(swift_bin, &["--version"]));
    let cpp_include = target_info
        .as_ref()
        .and_then(toolchain_root)
        .map(|root| root.join("include"))
        .filter(|dir| dir.join("swift").join("bridging").is_file());
    if cpp_include.is_none() {
        issues.push(
            "selected Swift toolchain is missing C++ bridging header (include/swift/bridging)"
                .to_owned(),
        );
    }
    (version, cpp_include)
}

/// Returns the compiler version from `target_info` when it equals the first line of
/// `swift --version`.
///
/// The version is part of the native fingerprint, so a different spelling would invalidate or
/// mis-share native builds. Swift.org release compilers fill both from one function. Accept only
/// that banner, and only when `swift` and `swiftc` are the same file inside the reported
/// toolchain. Apple compilers, development snapshots, and shims must answer `--version`.
fn reported_swift_version(
    swift: &Path,
    swiftc: &Path,
    target_info: &serde_json::Value,
) -> Option<String> {
    let version = target_info.get("compilerVersion")?.as_str()?;
    let driver = swift.canonicalize().ok()?;
    let bin = toolchain_root(target_info)?
        .join("bin")
        .canonicalize()
        .ok()?;
    let same_toolchain =
        driver.parent() == Some(bin.as_path()) && swiftc.canonicalize().ok()? == driver;
    (same_toolchain && is_swift_release_banner(version)).then(|| version.to_owned())
}

/// Matches exactly `Swift version 6.4.3 (swift-6.4.3-RELEASE)`.
fn is_swift_release_banner(version: &str) -> bool {
    let is_number =
        |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    version
        .strip_prefix("Swift version ")
        .and_then(|rest| rest.strip_suffix("-RELEASE)"))
        .and_then(|rest| rest.split_once(" (swift-"))
        .is_some_and(|(number, tag)| is_number(number) && is_number(tag))
}

fn inspect_xtool(
    xtool_bin: Option<&Path>,
    host: HostPlatform,
    env: &EnvSnapshot,
    issues: &mut Vec<String>,
) -> (Option<String>, bool) {
    let Some(bin) = xtool_bin else {
        if host == HostPlatform::Linux {
            issues.push("xtool not found on PATH; install xtool >= 1.24.0".to_owned());
        }
        return (None, false);
    };
    let Some(line) = capture_first_line(bin, &["--version"]) else {
        issues.push(format!("failed querying version from {}", bin.display()));
        return (None, false);
    };
    let (ver, ok) = parse_and_check_xtool_version(&line);
    if let Some(version) = ver.as_deref()
        && let Some(advisory) = find_xtool_advisory(env, version)
    {
        issues.push(advisory.message(version));
    }
    if !ok {
        let is_unsupported_major = ver
            .as_deref()
            .and_then(|s| Version::parse(s).ok())
            .is_some_and(|v| v.major >= MAX_EXCLUSIVE_XTOOL_MAJOR);
        if is_unsupported_major {
            issues.push(format!(
                "xtool 2.x ('{}') is not yet supported by xdev (CLI changed); \
                 install xtool 1.x via 'xtoolbox install xtool --upstream' or 'xtoolbox rollback xtool'",
                ver.as_deref().unwrap_or("unknown")
            ));
        } else {
            issues.push(format!(
                "xtool version '{}' is below recommended floor 1.24.0 (needed for Apple GSA sign-in fixes)",
                ver.as_deref().unwrap_or("unknown")
            ));
        }
    }
    (ver, ok)
}

fn locate_darwin_sdk(
    env: &EnvSnapshot,
    issues: &mut Vec<String>,
    host: HostPlatform,
) -> Option<DarwinSdkInfo> {
    let mut candidates = Vec::new();
    if let Some(explicit) = &env.xtoolbox_darwin_sdk {
        candidates.push(explicit.clone());
    }
    if let Some(data_dir) = &env.xtoolbox_data_dir {
        candidates.push(data_dir.join("sdks/darwin.artifactbundle"));
    }
    if let Some(tb) = &env.xtoolbox_home {
        candidates.push(tb.join("data/sdks/darwin.artifactbundle"));
    }
    if let Some(xdg) = &env.xdg_data_home {
        candidates.push(xdg.join("xtoolbox/sdks/darwin.artifactbundle"));
    }
    if let Some(home) = &env.home {
        candidates.push(home.join(".local/share/xtoolbox/sdks/darwin.artifactbundle"));
        candidates.push(home.join(".swiftpm/swift-sdks/darwin.artifactbundle"));
    }
    for path in candidates {
        if path.is_dir() {
            match inspect_darwin_sdk_bundle(&path) {
                Ok(info) => return Some(info),
                Err(err) => issues.push(err.message().to_owned()),
            }
        }
    }
    if host == HostPlatform::Linux {
        issues.push("Darwin SDK bundle (XTOOLBOX_DARWIN_SDK, xtoolbox sdks, or ~/.swiftpm/swift-sdks/darwin.artifactbundle) not found; run `xtool setup`".to_owned());
    }
    None
}

fn capture_first_line(bin: &Path, args: &[&str]) -> Option<String> {
    let out = probe_output(Command::new(bin).args(args))?;
    let text = String::from_utf8_lossy(&out);
    text.lines().next().map(|line| line.trim().to_owned())
}

// Tool metadata must stay small. A broken shim must not hang every command that probes it.
const PROBE_BYTES_MAX: usize = 256 * 1024;
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn probe_output(cmd: &mut Command) -> Option<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let result = read_probe_output(&mut child);
    if result.is_none() {
        let _ = child.kill().ok();
        let _ = child.wait().ok();
    }
    result
}

fn read_probe_output(child: &mut std::process::Child) -> Option<Vec<u8>> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let mut pipe = child.stdout.take()?;
    fcntl_setfl(&pipe, fcntl_getfl(&pipe).ok()? | OFlags::NONBLOCK).ok()?;
    let start = std::time::Instant::now();
    let mut output = Vec::new();
    let mut buf = [0; 8192];
    while start.elapsed() < PROBE_TIMEOUT {
        match pipe.read(&mut buf) {
            Ok(0) => {
                if let Some(status) = child.try_wait().ok()? {
                    return status.success().then_some(output);
                }
            }
            Ok(n) => {
                if output.len().saturating_add(n) > PROBE_BYTES_MAX {
                    return None;
                }
                output.extend_from_slice(buf.get(..n)?);
                continue;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return None,
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    None
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn resolves_swiftly_proxy_with_private_configuration() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let bin = root.join("bin");
        let real = root.join("usr/bin/swift");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        let script = bin.join("swiftly");
        fs::write(
            &script,
            r#"#!/bin/sh
test "$SWIFTLY_BIN_DIR/swiftc" = "$0" || exit 1
test -f "$SWIFTLY_HOME_DIR/config.json" || exit 1
printf '{"paths":{"runtimeResourcePath":"%s/usr/lib/swift"}}' "$(dirname "$SWIFTLY_BIN_DIR")"
"#,
        )
        .unwrap();
        crate::test_support::make_executable(&script).unwrap();
        symlink("swiftly", bin.join("swift")).unwrap();
        symlink("swiftly", bin.join("swiftc")).unwrap();
        symlink(&script, &real).unwrap();
        assert_eq!(managed_swift_driver(&bin.join("swift")), None);
        fs::write(root.join("home/config.json"), "{}").unwrap();
        let (driver, _) = managed_swift_driver(&bin.join("swift")).unwrap();
        assert_eq!(driver, real);

        let via_override = probe_toolchain(
            HostPlatform::Linux,
            &EnvSnapshot {
                xtoolbox_swift: Some(bin.join("swift")),
                ..EnvSnapshot::default()
            },
        );
        assert_eq!(via_override.swift_bin.as_ref(), Some(&real));

        let via_path = probe_toolchain(
            HostPlatform::Linux,
            &EnvSnapshot {
                path: bin.to_string_lossy().into_owned(),
                ..EnvSnapshot::default()
            },
        );
        assert_eq!(via_path.swift_bin.as_ref(), Some(&real));
    }

    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        crate::test_support::make_executable(path).unwrap();
    }

    /// Writes a toolchain whose `swift` and `swiftc` link to one driver, like a Swift.org release.
    /// The driver logs each call. `--version` prints `version_line`.
    #[cfg(unix)]
    fn write_swift_toolchain(root: &Path, compiler_version: &str, version_line: &str) -> PathBuf {
        use std::os::unix::fs::symlink;
        let bin = root.join("usr/bin");
        write_script(
            &bin.join("swift-driver"),
            &format!(
                r#"echo "$(basename "$0") $*" >> "{root}/calls"
if [ "$1" = --version ]; then echo '{version_line}'; echo 'Target: x86_64-unknown-linux-gnu'; exit; fi
printf '%s' '{{{compiler_version}"paths":{{"runtimeResourcePath":"{root}/usr/lib/swift"}}}}'"#,
                root = root.display()
            ),
        );
        symlink("swift-driver", bin.join("swift")).unwrap();
        symlink("swift-driver", bin.join("swiftc")).unwrap();
        fs::create_dir_all(root.join("usr/include/swift")).unwrap();
        fs::write(root.join("usr/include/swift/bridging"), "").unwrap();
        bin.join("swift")
    }

    #[cfg(unix)]
    fn probe_with_swift(host: HostPlatform, swift: PathBuf) -> ToolchainProbe {
        let env = EnvSnapshot {
            xtoolbox_swift: Some(swift),
            ..EnvSnapshot::default()
        };
        probe_toolchain(host, &env)
    }

    #[cfg(unix)]
    #[test]
    fn swiftly_release_toolchain_is_queried_once() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let banner = "Swift version 6.4.3 (swift-6.4.3-RELEASE)";
        let compiler_version = format!(r#""compilerVersion":"{banner}","#);
        let driver = write_swift_toolchain(root, &compiler_version, banner);
        let proxy = root.join("managed/bin");
        write_script(
            &proxy.join("swiftly"),
            &format!(r#"exec "{}/usr/bin/$(basename "$0")" "$@""#, root.display()),
        );
        symlink("swiftly", proxy.join("swift")).unwrap();
        symlink("swiftly", proxy.join("swiftc")).unwrap();
        fs::create_dir_all(root.join("managed/home")).unwrap();
        fs::write(root.join("managed/home/config.json"), "{}").unwrap();

        let probe = probe_with_swift(HostPlatform::Linux, proxy.join("swift"));
        assert_eq!(probe.swift_bin, Some(driver));
        assert_eq!(probe.swift_version.as_deref(), Some(banner));
        assert_eq!(probe.swift_cpp_include, Some(root.join("usr/include")));
        assert_eq!(
            fs::read_to_string(root.join("calls")).unwrap(),
            "swiftc -print-target-info\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unverified_compiler_versions_still_ask_swift_for_its_version() {
        for reported in [
            None,
            Some("Apple Swift version 6.3.3 (swiftlang-6.3.3.1.3 clang-2100.1.1.101)"),
            Some("Swift version 6.5-dev (LLVM 0123456789abcde, Swift 0123456789abcde)"),
            Some("Swift version 6.4 (swift-DEVELOPMENT-SNAPSHOT-2026-08-01-a)"),
            Some("Swift version 6.4 (swift-6.4-RELEASE) "),
            Some("Swift version 6.4 effective-5.10 (swift-6.4-RELEASE)"),
            Some("Swift version  (swift--RELEASE)"),
        ] {
            let tmp = TempDir::new().unwrap();
            let field = reported.map_or_default(|v| format!(r#""compilerVersion":"{v}","#));
            let swift = write_swift_toolchain(tmp.path(), &field, "answer from --version");
            for host in [HostPlatform::Linux, HostPlatform::MacOs] {
                let probe = probe_with_swift(host, swift.clone());
                assert_eq!(
                    probe.swift_version.as_deref(),
                    Some("answer from --version"),
                    "{reported:?} {host:?}"
                );
                assert_eq!(
                    probe.swift_cpp_include,
                    Some(tmp.path().join("usr/include"))
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn swiftc_from_another_toolchain_does_not_supply_the_swift_version() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let other = tmp.path().join("other");
        write_swift_toolchain(
            &other,
            r#""compilerVersion":"Swift version 6.4.3 (swift-6.4.3-RELEASE)","#,
            "unused",
        );
        // `swift` and `swiftc` are different programs.
        let mixed = tmp.path().join("mixed");
        write_script(&mixed.join("swift"), "echo 'Swift version 6.2 (mixed)'");
        symlink(other.join("usr/bin/swiftc"), mixed.join("swiftc")).unwrap();
        // One shim serves both names and reports a toolchain that it does not belong to.
        let shims = tmp.path().join("shims");
        write_script(
            &shims.join("shim"),
            &format!(
                r#"[ "$1" = --version ] && echo 'Swift version 6.2 (shim)' && exit
exec "{}/usr/bin/swiftc" "$@""#,
                other.display()
            ),
        );
        symlink("shim", shims.join("swift")).unwrap();
        symlink("shim", shims.join("swiftc")).unwrap();

        for (dir, expected) in [
            (mixed, "Swift version 6.2 (mixed)"),
            (shims, "Swift version 6.2 (shim)"),
        ] {
            let probe = probe_with_swift(HostPlatform::Linux, dir.join("swift"));
            assert_eq!(probe.swift_version.as_deref(), Some(expected));
            assert_eq!(probe.swift_cpp_include, Some(other.join("usr/include")));
        }
    }

    /// `swiftc` cannot answer before `xtool` starts, and `xtool` cannot answer before `swiftc`
    /// reads. A sequential probe times out on one of them.
    #[cfg(unix)]
    #[test]
    fn swift_and_xtool_probes_overlap_and_keep_the_issue_order() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let gate = root.join("gate");
        assert!(
            Command::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap()
                .success()
        );
        write_script(&root.join("bin/swift"), "echo 'Swift version 6.2 (test)'");
        write_script(
            &root.join("bin/swiftc"),
            &format!(
                r#"read -r _ < "{}"; printf '%s' '{{"paths":{{"runtimeResourcePath":"/missing/lib/swift"}}}}'"#,
                gate.display()
            ),
        );
        let xtool = root.join("bin/xtool");
        write_script(
            &xtool,
            &format!(r#"echo go > "{}"; echo 'xtool 1.0.0'"#, gate.display()),
        );
        let env = EnvSnapshot {
            xtoolbox_xtool: Some(xtool),
            xtoolbox_swift: Some(root.join("bin/swift")),
            ..EnvSnapshot::default()
        };
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        assert_eq!(probe.xtool_version.as_deref(), Some("1.0.0"));
        assert_eq!(
            probe.swift_version.as_deref(),
            Some("Swift version 6.2 (test)")
        );
        let order: Vec<bool> = [
            "C++ bridging header",
            "below recommended floor",
            "Darwin SDK",
        ]
        .iter()
        .zip(&probe.issues)
        .map(|(text, issue)| issue.contains(text))
        .collect();
        assert_eq!(order, [true; 3], "{:?}", probe.issues);
        assert_eq!(probe.issues.len(), 3);
    }

    #[test]
    fn checks_xtool_version_floor_correctly() {
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.24.0"),
            (Some("1.24.0".to_owned()), true)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.26.0"),
            (Some("1.26.0".to_owned()), true)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 1.23.9"),
            (Some("1.23.9".to_owned()), false)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 2.0.0-beta.5"),
            (Some("2.0.0-beta.5".to_owned()), false)
        );
        assert_eq!(
            parse_and_check_xtool_version("xtool 2.0.0"),
            (Some("2.0.0".to_owned()), false)
        );
        assert_eq!(parse_and_check_xtool_version("unknown"), (None, false));
    }

    #[test]
    fn inspects_synthetic_darwin_sdk_bundle() {
        let dir = TempDir::new().unwrap();
        let bundle = dir.path().join("darwin.artifactbundle");
        fs::create_dir_all(bundle.join("toolset/bin")).unwrap();
        fs::write(bundle.join("toolset-swb.json"), "{}").unwrap();
        fs::write(bundle.join("toolset/bin/ld64.lld"), "").unwrap();

        let sdk_root =
            bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        fs::create_dir_all(&sdk_root).unwrap();
        fs::write(sdk_root.join("SDKSettings.json"), r#"{"Version": "18.2"}"#).unwrap();

        let clang_rt = bundle.join("usr/lib/clang/17/lib/darwin/libclang_rt.ios.a");
        fs::create_dir_all(clang_rt.parent().unwrap()).unwrap();
        fs::write(&clang_rt, b"!<arch>\n").unwrap();

        fs::write(
            bundle.join("swift-sdk.json"),
            r#"{
                "targetTriples": {
                    "arm64-apple-ios": {
                        "sdkRootPath": "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk",
                        "swiftResourcesPath": "usr/lib/swift",
                        "librarySearchPaths": ["usr/lib/swift/iphoneos"]
                    }
                }
            }"#,
        )
        .unwrap();

        let info = inspect_darwin_sdk_bundle(&bundle).unwrap();
        assert_eq!(info.sdk_version, "18.2");
        assert_eq!(info.clang_rt_ios, clang_rt);
    }

    #[test]
    fn resolves_managed_sibling_overrides_js_runtime_and_usbmuxd_socket() {
        let dir = TempDir::new().unwrap();
        let fake_swift = dir.path().join("swift");
        let fake_xtool = dir.path().join("xtool");
        let fake_node = dir.path().join("node");
        let fake_bun = dir.path().join("bun");
        for bin in [&fake_swift, &fake_xtool, &fake_node, &fake_bun] {
            fs::write(bin, "#!/bin/sh\nexit 0\n").unwrap();
        }

        let custom_sock = dir.path().join("custom.sock");
        let env = EnvSnapshot {
            xtoolbox_xtool: Some(fake_xtool.clone()),
            xtoolbox_swift: Some(fake_swift.clone()),
            usbmuxd_socket_address: Some(format!("UNIX:{}", custom_sock.display())),
            ..EnvSnapshot::default()
        };
        assert_eq!(resolve_usbmuxd_socket(&env), custom_sock);

        let mut probe = ToolchainProbe {
            host: HostPlatform::Linux,
            swift_bin: Some(fake_swift),
            swift_version: Some("6.4".to_owned()),
            swift_cpp_include: Some(dir.path().to_path_buf()),
            xtool_bin: Some(fake_xtool),
            xtool_version: Some("1.24.0".to_owned()),
            xtool_meets_floor: true,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: Some(fake_bun),
            usbmuxd_socket: custom_sock,
            usbmuxd_available: false,
            issues: Vec::new(),
        };
        assert_eq!(
            resolve_js_runtime(ProjectKind::NitroUi, &probe)
                .unwrap()
                .kind,
            JsRuntimeKind::Bun
        );
        assert!(resolve_js_runtime(ProjectKind::Expo, &probe).is_err());

        // ready_for_linux_build stays false while darwin_sdk is None, then succeeds for NitroUI without ruby/node.
        assert!(!probe.ready_for_linux_build());
        probe.darwin_sdk = Some(DarwinSdkInfo {
            bundle_root: dir.path().to_path_buf(),
            toolset_swb_json: dir.path().join("t.json"),
            ld64_lld: dir.path().join("ld"),
            sdk_root: dir.path().join("sdk"),
            swift_resources: dir.path().join("res"),
            sdk_version: "18.2".to_owned(),
            clang_rt_ios: dir.path().join("rt.a"),
            library_search_paths: Vec::new(),
            sim_sdk_root: None,
            sim_clang_rt: None,
            sim_library_search_paths: Vec::new(),
        });
        assert!(probe.ready_for_linux_build());
        assert!(probe.ready_for_project_linux_build(ProjectKind::NitroUi, false));
        assert!(!probe.ready_for_project_linux_build(ProjectKind::Expo, false));
        assert!(!probe.ready_for_project_linux_build(ProjectKind::NitroUi, true));
        probe.node_bin = Some(fake_node);
        assert!(probe.ready_for_project_linux_build(ProjectKind::Expo, false));
    }

    #[test]
    fn macos_ready_for_project_enforces_js_runtime_without_linux_tools() {
        let mut probe = ToolchainProbe {
            host: HostPlatform::MacOs,
            swift_bin: None,
            swift_version: None,
            swift_cpp_include: None,
            xtool_bin: None,
            xtool_version: None,
            xtool_meets_floor: false,
            simctl_bin: None,
            darwin_sdk: None,
            ruby_bin: None,
            node_bin: None,
            bun_bin: None,
            usbmuxd_socket: PathBuf::from("/var/run/usbmuxd"),
            usbmuxd_available: false,
            issues: Vec::new(),
        };

        assert!(!probe.ready_for_project(ProjectKind::Expo, false));
        assert!(!probe.ready_for_project(ProjectKind::BareReactNative, false));
        assert!(!probe.ready_for_project(ProjectKind::NitroUi, false));
        assert!(probe.ready_for_project(ProjectKind::SwiftPackage, false));
        assert!(probe.ready_for_project(ProjectKind::XcodeProject, false));
        assert!(probe.ready_for_project(ProjectKind::Flutter, false));
        assert!(probe.ready_for_project(ProjectKind::KotlinMultiplatform, false));
        assert!(probe.ready_for_project(ProjectKind::RustIos, false));
        assert!(probe.ready_for_project(ProjectKind::DotnetIos, false));

        probe.bun_bin = Some(PathBuf::from("/usr/local/bin/bun"));
        assert!(probe.ready_for_project(ProjectKind::NitroUi, false));
        assert!(!probe.ready_for_project(ProjectKind::Expo, false));

        probe.node_bin = Some(PathBuf::from("/usr/local/bin/node"));
        assert!(probe.ready_for_project(ProjectKind::Expo, false));
        assert!(probe.ready_for_project(ProjectKind::BareReactNative, true));
    }

    #[cfg(unix)]
    #[test]
    fn forwards_xtoolbox_home_and_discovers_sdk_under_data_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let tb_home = dir.path().join("tb-home");
        let sdk = tb_home.join("data/sdks/darwin.artifactbundle");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("swift-sdk.json"), "{}").unwrap();

        let fake_tb = dir.path().join("xtoolbox");
        let fake_tool = dir.path().join("real-tool");
        fs::write(&fake_tool, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake_tool, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            &fake_tb,
            format!(
                "#!/bin/sh\nif [ \"$XTOOLBOX_HOME\" = \"{}\" ]; then printf '{{\"path\":\"{}\"}}\\n'; else exit 1; fi\n",
                tb_home.display(),
                fake_tool.display()
            ),
        )
        .unwrap();
        crate::test_support::make_executable(&fake_tb).unwrap();

        let env = EnvSnapshot {
            xtoolbox_home: Some(tb_home.clone()),
            xtoolbox_data_dir: Some(tb_home.join("data")),
            ..EnvSnapshot::default()
        };
        assert_eq!(
            query_xtoolbox_which(&fake_tb, "xtool", &env),
            Some(fake_tool)
        );
        let mut issues = Vec::new();
        assert!(locate_darwin_sdk(&env, &mut issues, HostPlatform::Linux).is_none());
        assert_ne!(issues, Vec::<String>::new());
    }

    #[test]
    fn doctor_build_blockers_are_scoped_to_the_detected_framework() {
        use xdev_core::detect::detect_project;

        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Package.swift"), "").unwrap();
        let mut project = detect_project(dir.path(), HostPlatform::Linux).unwrap();
        fs::write(dir.path().join("Test.csproj"),
            "<Project><PropertyGroup><TargetFramework>net9.0-ios</TargetFramework></PropertyGroup></Project>").unwrap();
        let env = EnvSnapshot {
            usbmuxd_socket_address: Some(dir.path().join("absent").display().to_string()),
            ..EnvSnapshot::default()
        };
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        for (kind, tools) in [
            (ProjectKind::Expo, &["node"][..]),
            (ProjectKind::BareReactNative, &["node"]),
            (ProjectKind::NitroUi, &["bun"]),
            (ProjectKind::SwiftPackage, &[]),
            (ProjectKind::XcodeProject, &["swbuild"]),
            (ProjectKind::Flutter, &["flutter"]),
            (ProjectKind::KotlinMultiplatform, &["jdk", "gradle"]),
            (
                ProjectKind::RustIos,
                &[
                    "cargo",
                    "rustc",
                    "rustup",
                    "aarch64-apple-ios",
                    "x86_64-apple-ios",
                    "aarch64-apple-ios-sim",
                ],
            ),
            (ProjectKind::DotnetIos, &["dotnet", "native_aot"]),
        ] {
            project.kind = kind;
            let report = DoctorReport::inspect(probe.clone(), &env, Some(&project), false).unwrap();
            assert!(!report.ready);
            let required: Vec<_> = report
                .remediations
                .iter()
                .filter(|r| r.required)
                .map(|r| r.tool)
                .collect();
            let mut expected = vec!["swift", "xtool", "darwin_sdk"];
            expected.extend_from_slice(tools);
            assert_eq!(required, expected, "{kind:?}");
            for action in report.remediations {
                assert_ne!(action.command, "");
                assert!(!action.command.contains('\n'));
                assert!(!action.command.contains('\u{2014}'));
                assert!(!action.command.contains("/home/"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn probe_reports_published_advisory_for_the_installed_xtool() {
        let dir = TempDir::new().unwrap();
        let xtool = dir.path().join("xtool");
        fs::write(&xtool, "#!/bin/sh\necho 'xtool 1.24.0'\n").unwrap();
        crate::test_support::make_executable(&xtool).unwrap();
        fs::write(
            dir.path().join("manifest.json"),
            r#"{"advisories":[{"component":"xtool","known_bad":"<1.26.0","min_known_good":"1.26.0","reason":"known Apple sign-in failure"}]}"#,
        )
        .unwrap();
        let env = EnvSnapshot {
            xtoolbox_xtool: Some(xtool),
            xtoolbox_cache_dir: Some(dir.path().to_path_buf()),
            ..EnvSnapshot::default()
        };
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        assert!(probe.xtool_meets_floor);
        assert!(
            probe
                .issues
                .iter()
                .any(|issue| issue.contains("fixed in 1.26.0")),
            "{:?}",
            probe.issues
        );
    }

    #[test]
    fn probe_rejects_excess_output_and_non_executable_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let bad = dir.path().join("rustup");
        fs::write(
            &bad,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 1024 ]; do printf '%0300d' 0; i=$((i+1)); done\n",
        )
        .unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!executable(&bad));
        crate::test_support::make_executable(&bad).unwrap();
        assert!(installed_rust_targets(&bad, dir.path()).is_none());
    }

    #[test]
    fn distro_remedies_cover_arch_fedora_debian_opensuse_and_non_interactive_xtoolbox() {
        use remedy::{
            LinuxDistroFamily, XTOOLBOX, parse_os_release_distro, ruby_for_distro,
            usbmuxd_for_distro,
        };

        assert_eq!(XTOOLBOX, "curl -fsSL https://xtoolbox.dev/install.sh | sh");
        assert_eq!(
            parse_os_release_distro("ID=arch\nPRETTY_NAME=\"Arch Linux\"\n"),
            LinuxDistroFamily::Arch
        );
        assert_eq!(
            parse_os_release_distro("ID=cachyos\nID_LIKE=arch\n"),
            LinuxDistroFamily::Arch
        );
        assert_eq!(
            parse_os_release_distro("ID=\"fedora\"\nVERSION_ID=41\n"),
            LinuxDistroFamily::Fedora
        );
        assert_eq!(
            parse_os_release_distro("ID=pop\nID_LIKE=\"ubuntu debian\"\n"),
            LinuxDistroFamily::DebianUbuntu
        );
        assert_eq!(
            parse_os_release_distro("ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n"),
            LinuxDistroFamily::OpenSuse
        );
        assert_eq!(
            parse_os_release_distro("ID=nixos\n"),
            LinuxDistroFamily::Unknown
        );

        assert!(usbmuxd_for_distro(LinuxDistroFamily::Arch).contains("pacman -S --needed usbmuxd"));
        assert!(ruby_for_distro(LinuxDistroFamily::Arch).contains("pacman -S --needed ruby"));
        assert!(usbmuxd_for_distro(LinuxDistroFamily::Fedora).contains("dnf install usbmuxd"));
        assert!(ruby_for_distro(LinuxDistroFamily::Fedora).contains("dnf install ruby"));
        assert!(
            usbmuxd_for_distro(LinuxDistroFamily::DebianUbuntu).contains("apt-get install usbmuxd")
        );
        assert!(ruby_for_distro(LinuxDistroFamily::DebianUbuntu).contains("apt-get install ruby"));
        assert!(usbmuxd_for_distro(LinuxDistroFamily::OpenSuse).contains("zypper install usbmuxd"));
        assert!(ruby_for_distro(LinuxDistroFamily::OpenSuse).contains("zypper install ruby"));
        assert!(usbmuxd_for_distro(LinuxDistroFamily::Unknown).contains("systemctl start usbmuxd"));
    }
}
