//! Pure-Rust Stage 5.2 debugging, Tailnet wireless gate, crash symbolication, `xsim` Stage I
//! tooling hooks, and experimental `no-xcode` stub validation domain logic.
//!
//! All functions in this module are pure or operate exclusively within a validated
//! [`SafeOutputRoot`] inside `.xdev/build/`. Ambient `std::env` globals are never read,
//! `node_modules/` is never mutated, and pairing secrets/tokens are strictly redacted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::{ErrorCode, XdevError};
use crate::model::{HostPlatform, OutputFormat};
use crate::overlay::SafeOutputRoot;
use crate::simctl::SimArch;

/// Maximum accepted crash report payload size (16 MiB).
pub const IPS_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Maximum frames inspected per crash thread or backtrace.
pub const IPS_FRAMES_MAX: usize = 4096;

/// Maximum address queries sent to `llvm-symbolizer` in a single batch.
pub const SYMBOLIZER_BATCH_MAX: usize = 256;

/// Maximum accepted pairing record file size (256 KiB).
pub const PAIRING_RECORD_BYTES_MAX: u64 = 256 * 1024;

/// Minimum iOS major version supporting wireless `RemotePairing` over `Tailnet`.
pub const MIN_TAILNET_IOS_MAJOR: u32 = 27;

/// First TCP port in Apple's `RemotePairing` scan window.
pub const TAILNET_REMOTE_PAIRING_PORT_START: u16 = 49152;

/// Last TCP port in Apple's `RemotePairing` scan window.
pub const TAILNET_REMOTE_PAIRING_PORT_END: u16 = 49167;

/// Maximum `LLDB` init commands allowed in a generated session script.
pub const LLDB_INIT_COMMANDS_MAX: usize = 256;

/// Default `LLDB` memory module load level for tunnel/USB remote debugging.
pub const DEFAULT_LLDB_MEMORY_LOAD_LEVEL: &str = "minimal";

/// Maximum folded-stack input size accepted by the CPU profiler renderer (16 MiB).
pub const FOLDED_INPUT_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Maximum folded-stack sample lines accepted by the parser.
pub const FOLDED_STACK_LINES_MAX: usize = 200_000;

/// Maximum stack depth supported in folded-stack parsing and `FlameGraph` rendering.
pub const FLAMEGRAPH_MAX_DEPTH_CAP: usize = 128;

/// Maximum rendered SVG `<rect>` elements in a single `FlameGraph`.
pub const FLAMEGRAPH_RENDERED_RECTS_MAX: usize = 10_000;

/// Maximum mock rules permitted in one zero-proxy network capture configuration.
pub const NETWORK_RULES_MAX: usize = 256;

/// Maximum inline mock response body size (1 MiB).
pub const NETWORK_RESPONSE_BODY_BYTES_MAX: usize = 1024 * 1024;

/// Maximum capture ceiling configurable on a zero-proxy network capture hook (512 MiB).
pub const NETWORK_CAPTURE_BYTES_MAX: u64 = 512 * 1024 * 1024;

/// Maximum `.tbd` v4 text file size read in `no-xcode` stub mode (8 MiB).
pub const TBD_BYTES_MAX: usize = 8 * 1024 * 1024;

/// Maximum `.tbd` stub files processed in a single `no-xcode` workspace preparation.
pub const NO_XCODE_STUBS_MAX: usize = 512;

/// Canonical redacted placeholder string emitted instead of secrets or pairing keys.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC_BE: u32 = 0xcafe_babe;
const FAT_CIGAM_LE: u32 = 0xbeba_feca;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const LC_SYMTAB: u32 = 0x0000_0002;
const LC_SEGMENT_64: u32 = 0x0000_0019;
const LC_UUID: u32 = 0x0000_001b;
const N_STAB: u8 = 0xe0;
const N_TYPE: u8 = 0x0e;
const N_SECT: u8 = 0x0e;
const EXE_SECTION_FLAGS: u32 = 0x8000_0000 | 0x0000_0400;
const LOAD_COMMANDS_BYTES_MAX: usize = 8 * 1024 * 1024;
const FAT_ARCHS_MAX: usize = 32;
const SYMBOLS_COUNT_MAX: usize = 4_000_000;
const STR_TABLE_BYTES_MAX: usize = 128 * 1024 * 1024;

/// Zero-payload marker type that always formats and serializes as `[REDACTED]`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct RedactedSecret;

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl serde::Serialize for RedactedSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED_PLACEHOLDER)
    }
}

/// Redacts lines or assignments containing sensitive credential, pairing-key, or token markers.
#[must_use]
pub fn redact_sensitive_text(input: &str) -> String {
    const MARKERS: &[&str] = &[
        "privatekey",
        "pairingkey",
        "remotepairing",
        "pairingrecord",
        "pairingdata",
        "escrowbag",
        "hostcertificate",
        "rootcertificate",
        "secret",
        "password",
        "token",
        "appleid",
        "authorization",
        "cookie",
        "apikey",
        "authkey",
        "mobileprovision",
        "provisioningprofile",
        "verificationcode",
        "2facode",
    ];
    let mut lines = Vec::new();
    let mut block_end = None;
    let mut continuation = false;
    for line in input.lines() {
        let lower = line.to_ascii_lowercase();
        let key = lower.replace(['_', '-', ' '], "");
        if lower.contains("-----begin ") {
            block_end = Some("-----end ");
        } else if lower.contains("<data>") {
            block_end = Some("</data>");
        }
        let sensitive = block_end.is_some()
            || continuation
            || MARKERS.iter().any(|marker| key.contains(marker))
            || lower.contains("bearer ");
        continuation =
            sensitive && (line.trim_end().ends_with([':', '=']) || lower.ends_with("</key>"));
        if block_end.is_some_and(|end| lower.contains(end)) {
            block_end = None;
            continuation = false;
        }
        lines.push(if sensitive {
            REDACTED_PLACEHOLDER
        } else {
            line
        });
    }
    lines.join("\n")
}

/// Validates that `value` is non-empty after trimming and contains no ASCII control characters.
///
/// # Errors
///
/// Returns [`XdevError`] when `value` is blank or contains control characters such as `\n` or `\0`.
pub fn validate_non_empty_no_ctrl(label: &str, value: &str) -> Result<(), XdevError> {
    if value.trim().is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{label} must not be empty"),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{label} contains disallowed control characters"),
        ));
    }
    Ok(())
}

/// Validates that `host` refers strictly to loopback (`127.0.0.1`, `localhost`, or `::1`).
///
/// # Errors
///
/// Returns [`XdevError`] if `host` is empty or points to a non-loopback network address.
pub fn validate_loopback_host(host: &str) -> Result<(), XdevError> {
    let trimmed = host.trim();
    if matches!(trimmed, "127.0.0.1" | "localhost" | "::1" | "[::1]") {
        return Ok(());
    }
    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!(
            "non-loopback host '{trimmed}' is rejected; only 127.0.0.1/localhost/::1 are allowed"
        ),
    )
    .with_hint("bind simulator and tooling hooks strictly to loopback (127.0.0.1)"))
}

// ============================================================================
// 1. Managed LLDB & Isolated Private libpython
// ============================================================================

/// Isolated private `CPython` runtime metadata injected exclusively into `LLDB` child processes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PrivatePythonRuntime {
    /// Root directory passed as `PYTHONHOME` to `LLDB`.
    pub python_home: PathBuf,
    /// Shared library directory prepended to `LD_LIBRARY_PATH` for `LLDB`.
    pub lib_dir: PathBuf,
    /// Detected `libpython3.*.so*` soname filename, if discovered.
    pub libpython_soname: Option<String>,
    /// Extracted `CPython` major.minor version (for example `"3.12"`).
    pub python_version: Option<String>,
}

impl PrivatePythonRuntime {
    /// Constructs a validated [`PrivatePythonRuntime`] from an explicit `python_home` path.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] when `python_home` is empty or contains invalid path characters.
    pub fn new(
        python_home: PathBuf,
        libpython_soname: Option<String>,
        python_version: Option<String>,
    ) -> Result<Self, XdevError> {
        if python_home.as_os_str().is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "private Python home path must not be empty",
            ));
        }
        let lib_dir = python_home.join("lib");
        Ok(Self {
            python_home,
            lib_dir,
            libpython_soname,
            python_version,
        })
    }

    /// Computes child-only `PYTHONHOME`, `LD_LIBRARY_PATH`, and `PYTHONNOUSERSITE` variables
    /// so `LLDB` uses its private `libpython` without affecting `xdev` or other tools.
    #[must_use]
    pub fn isolated_env(&self, existing_ld_library_path: Option<&str>) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "PYTHONHOME".to_owned(),
            self.python_home.to_string_lossy().into_owned(),
        );
        let lib_str = self.lib_dir.to_string_lossy();
        let ld_value = match existing_ld_library_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(prev) => format!("{lib_str}:{prev}"),
            None => lib_str.into_owned(),
        };
        #[cfg(target_os = "macos")]
        env.insert("DYLD_LIBRARY_PATH".to_owned(), ld_value.clone());
        env.insert("LD_LIBRARY_PATH".to_owned(), ld_value);
        env.insert("PYTHONNOUSERSITE".to_owned(), "1".to_owned());
        env
    }
}

/// Target transport and endpoint specification for an `LLDB` attach session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LldbAttachTarget {
    /// Physical iOS/iPadOS device attached over `usbmuxd` (`debugserver` forwarded to loopback).
    UsbPhysical {
        /// Optional USB device UDID.
        udid: Option<String>,
        /// Target app bundle identifier.
        bundle_id: String,
        /// Local Mach-O executable path on Linux.
        local_executable: PathBuf,
        /// Remote on-device executable path for `SetPlatformFileSpec`.
        remote_executable: Option<String>,
        /// Loopback TCP port forwarding `debugserver`.
        forward_port: u16,
    },
    /// Physical iOS >= 27 device reached wirelessly over `Tailnet` `RemotePairing`.
    TailnetWireless {
        /// `Tailnet` IP or `MagicDNS` hostname of the iOS device.
        tailnet_host: String,
        /// Optional device UDID.
        udid: Option<String>,
        /// Reported iOS version string (must satisfy `>= 27`).
        ios_version: String,
        /// Optional resolved `RSD` tunnel address.
        rsd_host: Option<String>,
        /// Optional resolved `RSD` tunnel port.
        rsd_port: Option<u16>,
        /// Target app bundle identifier.
        bundle_id: String,
        /// Local Mach-O executable path on Linux.
        local_executable: PathBuf,
        /// Remote on-device executable path for `SetPlatformFileSpec`.
        remote_executable: Option<String>,
        /// Loopback TCP port forwarding `debugserver`.
        forward_port: u16,
    },
    /// Local `xsim` or Apple simulator `GDB` / `debugserver` stub reachable on loopback.
    SimulatorGdbStub {
        /// Target simulator UDID.
        device_udid: String,
        /// Optional app bundle identifier.
        bundle_id: Option<String>,
        /// Loopback hostname (`127.0.0.1`, `localhost`, or `::1`).
        gdb_host: String,
        /// Loopback `GDB` stub port.
        gdb_port: u16,
        /// Optional local Mach-O executable path.
        local_executable: Option<PathBuf>,
    },
}

fn serialize_commands<S: serde::Serializer>(
    commands: &[String],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(redact_sensitive_text(&commands.join("\n")).lines())
}

/// Options controlling generated `LLDB` initialization commands.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct LldbScriptOptions {
    /// Optional iOS `SysRoot` directory containing device `Symbols` for fast module loading.
    pub sysroot: Option<PathBuf>,
    /// Optional `iPhoneOS.sdk` path for Swift expression evaluation (`target.sdk-path`).
    pub sdk_path: Option<PathBuf>,
    /// Optional target process PID to attach once connected.
    pub pid: Option<u32>,
    /// `target.memory-module-load-level` value (`"minimal"` by default).
    pub memory_module_load_level: String,
    /// Additional user `LLDB` commands appended after connect/attach.
    #[serde(serialize_with = "serialize_commands")]
    pub extra_commands: Vec<String>,
    /// Whether to run `LLDB` in batch mode (`--batch`).
    pub batch_mode: bool,
}

impl fmt::Debug for LldbScriptOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LldbScriptOptions")
            .field("extra_commands", &RedactedSecret)
            .finish_non_exhaustive()
    }
}

impl Default for LldbScriptOptions {
    fn default() -> Self {
        Self {
            sysroot: None,
            sdk_path: None,
            pid: None,
            memory_module_load_level: DEFAULT_LLDB_MEMORY_LOAD_LEVEL.to_owned(),
            extra_commands: Vec::new(),
            batch_mode: false,
        }
    }
}

/// Operation requested by `debug lldb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LldbAction {
    /// Connect local LLDB to an existing stub.
    Attach,
    /// Inspect simulator debugging capabilities.
    Probe,
    /// Generate simulator LLDB commands.
    LldbConfig,
    /// Serve one loopback debugging session.
    Serve,
}

/// Simulator commands corresponding to a local LLDB session. Arguments exclude the
/// executable and its optional `simctl` prefix.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimctlDebugserverPlan {
    /// Only an explicit server operation invokes the Simulator Interface.
    pub action: LldbAction,
    /// Concrete instruction set used by the stub.
    pub arch: SimArch,
    /// Capability and attachment query.
    pub probe_argv: Vec<String>,
    /// Script generation command.
    pub lldb_config_argv: Vec<String>,
    /// Loopback listener command.
    pub serve_argv: Vec<String>,
}

impl SimctlDebugserverPlan {
    /// Returns the explicitly requested command, if any.
    #[must_use]
    pub fn selected_argv(&self) -> Option<&[String]> {
        match self.action {
            LldbAction::Attach => None,
            LldbAction::Probe => Some(&self.probe_argv),
            LldbAction::LldbConfig => Some(&self.lldb_config_argv),
            LldbAction::Serve => Some(&self.serve_argv),
        }
    }
}

/// Plans the Linux simulator commands using a previously contained script destination.
///
/// # Errors
///
/// Rejects invalid simulator selectors, architectures, or listener settings.
pub fn build_debugserver_plan(
    opts: &DebugLldbOptions,
    script_out: Option<&Path>,
) -> Result<SimctlDebugserverPlan, XdevError> {
    opts.validate_debugserver_options()?;
    let device = opts.device.as_deref().unwrap_or_default();
    validate_non_empty_no_ctrl("device", device)?;
    validate_loopback_host(&opts.gdb_host)?;
    if opts.port == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "invalid debugserver port",
        ));
    }
    let arch = opts.arch.unwrap_or(SimArch::X86_64);
    let command = |action: &str| {
        vec![
            "debugserver".to_owned(),
            action.to_owned(),
            device.to_owned(),
        ]
    };
    let mut probe_argv = command("probe");
    let mut serve_argv = command("serve");
    for argv in [&mut probe_argv, &mut serve_argv] {
        if let Some(bid) = &opts.bundle_id {
            validate_non_empty_no_ctrl("bundle_id", bid)?;
            argv.extend(["--bundle-id".to_owned(), bid.clone()]);
        } else if let Some(pid) = opts.pid {
            argv.extend(["--pid".to_owned(), pid.to_string()]);
        }
    }
    serve_argv.extend(["--listen".to_owned(), format!("127.0.0.1:{}", opts.port)]);
    let mut lldb_config_argv = command("lldb-config");
    lldb_config_argv.extend(["--port".to_owned(), opts.port.to_string()]);
    if let Some(binary) = &opts.local_executable {
        lldb_config_argv.extend(["--binary".to_owned(), binary.display().to_string()]);
    }
    for argv in [&mut probe_argv, &mut serve_argv, &mut lldb_config_argv] {
        argv.extend(["--arch".to_owned(), arch.to_string()]);
    }
    if let Some(limit) = opts.max_packets {
        serve_argv.extend(["--max-packets".to_owned(), limit.to_string()]);
    }
    if let Some(path) = script_out {
        lldb_config_argv.extend(["--out".to_owned(), path.display().to_string()]);
    }
    for argv in [&mut probe_argv, &mut serve_argv, &mut lldb_config_argv] {
        argv.push("--json".to_owned());
    }
    Ok(SimctlDebugserverPlan {
        action: opts.action,
        arch,
        probe_argv,
        lldb_config_argv,
        serve_argv,
    })
}

/// Planned `LLDB` debugging session including isolated Python env and generated script path.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct LldbSessionPlan {
    /// Companion stub commands for Linux simulators only.
    pub simctl_debugserver: Option<SimctlDebugserverPlan>,
    /// Resolved `lldb` executable path.
    pub lldb_bin: PathBuf,
    /// Validated attach target.
    pub target: LldbAttachTarget,
    /// Optional iOS symbol `SysRoot` path.
    pub sysroot: Option<PathBuf>,
    /// Optional Darwin SDK path.
    pub sdk_path: Option<PathBuf>,
    /// Optional target PID.
    pub pid: Option<u32>,
    /// Memory module load level setting.
    pub memory_module_load_level: String,
    /// Optional isolated private `libpython` runtime.
    pub private_python: Option<PrivatePythonRuntime>,
    /// Child-process environment variables (`PYTHONHOME` / `LD_LIBRARY_PATH`).
    pub isolated_env: BTreeMap<String, String>,
    /// Generated `LLDB` script path inside [`SafeOutputRoot`].
    pub init_script_path: PathBuf,
    /// Ordered `LLDB` script commands written to `init_script_path`.
    #[serde(serialize_with = "serialize_commands")]
    pub init_commands: Vec<String>,
    /// Final argument vector passed to `lldb`.
    pub lldb_args: Vec<String>,
}

impl fmt::Debug for LldbSessionPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LldbSessionPlan")
            .field("init_commands", &RedactedSecret)
            .finish_non_exhaustive()
    }
}

/// Validates an [`LldbAttachTarget`] including `Tailnet` iOS `>= 27` and loopback constraints.
///
/// # Errors
///
/// Returns [`XdevError`] when target fields are invalid, `Tailnet` is requested on iOS `< 27`,
/// or a simulator `GDB` stub uses a non-loopback host.
pub fn validate_lldb_target(target: &LldbAttachTarget) -> Result<(), XdevError> {
    match target {
        LldbAttachTarget::UsbPhysical {
            udid,
            bundle_id,
            local_executable,
            remote_executable,
            forward_port,
        } => {
            validate_physical_target_common(
                udid.as_deref(),
                bundle_id,
                local_executable,
                remote_executable.as_deref(),
                *forward_port,
            )?;
        }
        LldbAttachTarget::TailnetWireless {
            tailnet_host,
            udid,
            ios_version,
            rsd_host,
            bundle_id,
            local_executable,
            remote_executable,
            forward_port,
            ..
        } => {
            validate_tailnet_host(tailnet_host)?;
            let _ = validate_tailnet_ios_version(ios_version)?;
            if let Some(rsd) = rsd_host {
                validate_non_empty_no_ctrl("rsd_host", rsd)?;
            }
            validate_physical_target_common(
                udid.as_deref(),
                bundle_id,
                local_executable,
                remote_executable.as_deref(),
                *forward_port,
            )?;
        }
        LldbAttachTarget::SimulatorGdbStub {
            device_udid,
            bundle_id,
            gdb_host,
            gdb_port,
            ..
        } => {
            validate_non_empty_no_ctrl("device_udid", device_udid)?;
            if let Some(bid) = bundle_id {
                validate_non_empty_no_ctrl("bundle_id", bid)?;
            }
            validate_loopback_host(gdb_host)?;
            if *gdb_port == 0 {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "simulator GDB stub port must be in 1..=65535",
                ));
            }
        }
    }
    Ok(())
}

fn validate_physical_target_common(
    udid: Option<&str>,
    bundle_id: &str,
    local_executable: &Path,
    remote_executable: Option<&str>,
    forward_port: u16,
) -> Result<(), XdevError> {
    if let Some(id) = udid {
        validate_non_empty_no_ctrl("udid", id)?;
    }
    validate_non_empty_no_ctrl("bundle_id", bundle_id)?;
    let local_str = local_executable.to_string_lossy();
    validate_non_empty_no_ctrl("local_executable", &local_str)?;
    if let Some(remote) = remote_executable {
        validate_non_empty_no_ctrl("remote_executable", remote)?;
    }
    if forward_port == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "LLDB debugserver forward_port must be in 1..=65535",
        ));
    }
    Ok(())
}

fn lldb_quote(raw: &str) -> Result<String, XdevError> {
    if raw.chars().any(char::is_control) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "LLDB script argument contains control characters",
        ));
    }
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

/// Generates pure, deterministic `LLDB` initialization commands for `target` and `opts`.
///
/// # Errors
///
/// Returns [`XdevError`] when target validation fails, paths contain control characters, or
/// extra command count exceeds [`LLDB_INIT_COMMANDS_MAX`].
pub fn generate_lldb_init_commands(
    target: &LldbAttachTarget,
    opts: &LldbScriptOptions,
) -> Result<Vec<String>, XdevError> {
    validate_lldb_target(target)?;
    validate_non_empty_no_ctrl("memory_module_load_level", &opts.memory_module_load_level)?;
    if opts.extra_commands.len() > LLDB_INIT_COMMANDS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("extra LLDB commands exceed cap of {LLDB_INIT_COMMANDS_MAX}"),
        ));
    }

    let mut cmds = vec![format!(
        "settings set target.memory-module-load-level {}",
        opts.memory_module_load_level.trim()
    )];
    append_target_commands(target, opts, &mut cmds)?;
    for extra in &opts.extra_commands {
        validate_non_empty_no_ctrl("lldb command", extra)?;
        cmds.push(extra.clone());
    }
    Ok(cmds)
}

fn append_target_commands(
    target: &LldbAttachTarget,
    opts: &LldbScriptOptions,
    cmds: &mut Vec<String>,
) -> Result<(), XdevError> {
    match target {
        LldbAttachTarget::UsbPhysical {
            local_executable,
            remote_executable,
            forward_port,
            ..
        }
        | LldbAttachTarget::TailnetWireless {
            local_executable,
            remote_executable,
            forward_port,
            ..
        } => {
            append_remote_ios_commands(
                local_executable,
                remote_executable.as_deref(),
                *forward_port,
                opts,
                cmds,
            )?;
        }
        LldbAttachTarget::SimulatorGdbStub {
            gdb_host,
            gdb_port,
            local_executable,
            ..
        } => {
            append_simulator_gdb_commands(
                gdb_host,
                *gdb_port,
                local_executable.as_deref(),
                opts,
                cmds,
            )?;
        }
    }
    Ok(())
}

fn append_remote_ios_commands(
    local_executable: &Path,
    remote_executable: Option<&str>,
    forward_port: u16,
    opts: &LldbScriptOptions,
    cmds: &mut Vec<String>,
) -> Result<(), XdevError> {
    if let Some(sysroot) = &opts.sysroot {
        let q = lldb_quote(&sysroot.to_string_lossy())?;
        cmds.push(format!("platform select remote-ios --sysroot {q}"));
    } else {
        cmds.push("platform select remote-ios".to_owned());
    }
    if let Some(sdk_path) = &opts.sdk_path {
        let q = lldb_quote(&sdk_path.to_string_lossy())?;
        cmds.push(format!("settings set target.sdk-path {q}"));
    }
    let local_q = lldb_quote(&local_executable.to_string_lossy())?;
    cmds.push(format!("target create {local_q}"));
    if let Some(remote) = remote_executable {
        let remote_q = lldb_quote(remote)?;
        cmds.push(format!(
            "script lldb.target.module[0].SetPlatformFileSpec(lldb.SBFileSpec({remote_q}))"
        ));
    }
    cmds.push("script lldb.debugger.SetAsync(True)".to_owned());
    cmds.push(format!(
        "process connect connect://127.0.0.1:{forward_port}"
    ));
    cmds.push("script lldb.debugger.SetAsync(False)".to_owned());
    if let Some(pid) = opts.pid {
        cmds.push(format!("process attach --pid {pid}"));
    }
    Ok(())
}

fn append_simulator_gdb_commands(
    gdb_host: &str,
    gdb_port: u16,
    local_executable: Option<&Path>,
    opts: &LldbScriptOptions,
    cmds: &mut Vec<String>,
) -> Result<(), XdevError> {
    if let Some(sysroot) = &opts.sysroot {
        let q = lldb_quote(&sysroot.to_string_lossy())?;
        cmds.push(format!("platform select ios-simulator --sysroot {q}"));
    } else {
        cmds.push("platform select ios-simulator".to_owned());
    }
    if let Some(sdk_path) = &opts.sdk_path {
        let q = lldb_quote(&sdk_path.to_string_lossy())?;
        cmds.push(format!("settings set target.sdk-path {q}"));
    }
    if let Some(local) = local_executable {
        let local_q = lldb_quote(&local.to_string_lossy())?;
        cmds.push(format!("target create {local_q}"));
    }
    cmds.push(format!("gdb-remote {gdb_host}:{gdb_port}"));
    if let Some(pid) = opts.pid {
        cmds.push(format!("process attach --pid {pid}"));
    }
    Ok(())
}

/// Renders an ordered command slice into a deterministic `.lldb` script body.
#[must_use]
pub fn render_lldb_init_script(commands: &[String]) -> String {
    let mut out = String::from("# Generated by xdev debug lldb\n");
    for cmd in commands {
        out.push_str(cmd);
        out.push('\n');
    }
    out
}

/// Writes an `LLDB` initialization script strictly inside `output_root` via [`SafeOutputRoot`].
///
/// # Errors
///
/// Returns [`XdevError`] if `rel_path` attempts traversal/symlink escape or I/O fails.
pub fn write_lldb_init_script(
    output_root: &SafeOutputRoot,
    rel_path: &Path,
    script: &str,
) -> Result<PathBuf, XdevError> {
    output_root.write_if_changed(rel_path, script.as_bytes())
}

/// Builds a complete [`LldbSessionPlan`] without reading ambient process environment globals.
///
/// # Errors
///
/// Returns [`XdevError`] if target validation or `LLDB` script generation fails.
pub fn build_lldb_session_plan(
    lldb_bin: PathBuf,
    target: LldbAttachTarget,
    opts: &LldbScriptOptions,
    private_python: Option<PrivatePythonRuntime>,
    existing_ld_library_path: Option<&str>,
    init_script_path: PathBuf,
) -> Result<LldbSessionPlan, XdevError> {
    let init_commands = generate_lldb_init_commands(&target, opts)?;
    let isolated_env = private_python.as_ref().map_or_else(BTreeMap::new, |rt| {
        rt.isolated_env(existing_ld_library_path)
    });
    let mut lldb_args = Vec::new();
    if opts.batch_mode {
        lldb_args.push("--batch".to_owned());
    }
    lldb_args.push("-s".to_owned());
    lldb_args.push(init_script_path.to_string_lossy().into_owned());

    Ok(LldbSessionPlan {
        simctl_debugserver: None,
        lldb_bin,
        target,
        sysroot: opts.sysroot.clone(),
        sdk_path: opts.sdk_path.clone(),
        pid: opts.pid,
        memory_module_load_level: opts.memory_module_load_level.clone(),
        private_python,
        isolated_env,
        init_script_path,
        init_commands,
        lldb_args,
    })
}

// ============================================================================
// 2. USB & iOS 27 Tailnet Wireless Model
// ============================================================================

/// Parsed numeric iOS version (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct IosVersion {
    /// Major OS version (for example `27`).
    pub major: u32,
    /// Minor OS version (defaults to `0`).
    pub minor: u32,
    /// Patch OS version (defaults to `0`).
    pub patch: u32,
}

/// Parses an iOS version string such as `"27"`, `"27.0"`, or `"27.0.1"`.
///
/// # Errors
///
/// Returns [`XdevError`] if `raw` is empty, has more than three components, or contains non-digits.
pub fn parse_ios_version(raw: &str) -> Result<IosVersion, XdevError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "iOS version string must not be empty",
        ));
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid iOS version '{trimmed}' (expected major[.minor[.patch]])"),
        ));
    }
    let major = parse_version_part(parts.first().copied().unwrap_or_default(), trimmed)?;
    let minor = match parts.get(1) {
        Some(part) => parse_version_part(part, trimmed)?,
        None => 0,
    };
    let patch = match parts.get(2) {
        Some(part) => parse_version_part(part, trimmed)?,
        None => 0,
    };
    Ok(IosVersion {
        major,
        minor,
        patch,
    })
}

fn parse_version_part(part: &str, full: &str) -> Result<u32, XdevError> {
    if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid numeric iOS version component in '{full}'"),
        ));
    }
    part.parse::<u32>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("iOS version component overflow in '{full}'"),
        )
    })
}

/// Validates that `ios_version` satisfies the iOS `>= 27` requirement for wireless `Tailnet`
/// `RemotePairing`, rejecting iOS `< 27` with a diagnostic directing the user to USB.
///
/// # Errors
///
/// Returns [`XdevError`] when `ios_version` cannot be parsed or its major version is `< 27`.
pub fn validate_tailnet_ios_version(ios_version: &str) -> Result<IosVersion, XdevError> {
    let parsed = parse_ios_version(ios_version)?;
    if parsed.major < MIN_TAILNET_IOS_MAJOR {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "iOS {} does not support wireless RemotePairing over Tailnet (requires iOS >= {MIN_TAILNET_IOS_MAJOR})",
                ios_version.trim()
            ),
        )
        .with_hint(
            "connect the device via USB cable (`usbmuxd`) and run `xdev run:ios` or `xdev debug lldb --target usb` instead",
        ));
    }
    Ok(parsed)
}

/// Validates a `Tailnet` IPv4/IPv6/MagicDNS host string.
///
/// # Errors
///
/// Returns [`XdevError`] if `raw` is empty, contains whitespace/control chars, or includes path separators.
pub fn validate_tailnet_host(raw: &str) -> Result<String, XdevError> {
    let trimmed = raw.trim();
    validate_non_empty_no_ctrl("tailnet_host", trimmed)?;
    if trimmed.chars().any(char::is_whitespace) || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid Tailnet host '{trimmed}'"),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates a `RemotePairing` TCP port (`1..=65535`).
///
/// # Errors
///
/// Returns [`XdevError`] if `port` is `0`.
pub fn validate_remote_pairing_port(port: u16) -> Result<u16, XdevError> {
    if port == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "RemotePairing port cannot be 0 (default scan range is {TAILNET_REMOTE_PAIRING_PORT_START}..={TAILNET_REMOTE_PAIRING_PORT_END})"
            ),
        ));
    }
    Ok(port)
}

/// Physical device communication transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransport {
    /// USB cable via `usbmuxd`.
    Usb,
    /// Wireless `RemotePairing` tunnel over `Tailnet` (iOS `>= 27`).
    TailnetWireless,
}

/// Redacted `Tailnet` device metadata; pairing record contents/keys are never stored or serialized.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TailnetDeviceRecord {
    /// Optional Apple device UDID.
    pub udid: Option<String>,
    /// `Tailnet` address or `MagicDNS` host.
    pub tailnet_host: String,
    /// Validated device iOS version string (`>= 27`).
    pub ios_version: String,
    /// Target `RemotePairing` port.
    pub remote_pairing_port: u16,
    /// Selected device transport (`tailnet_wireless`).
    pub transport: DeviceTransport,
    /// Filesystem path to the local pairing record plist (path metadata only).
    pub pairing_record_path: PathBuf,
    /// Octal permissions observed on `pairing_record_path` (for example `"0600"`).
    pub pairing_record_mode_octal: Option<String>,
    /// Redacted placeholder ensuring secret keys never enter logs or `--json`.
    pub pairing_credentials: RedactedSecret,
}

// ============================================================================
// 3. Crash Symbolication (.ips NDJSON & legacy .crash)
// ============================================================================

/// Parsed crash report container encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CrashReportFormat {
    /// Two-part JSON `.ips` (`NDJSON`: JSON header on line 1 + JSON body).
    IpsJson,
    /// Legacy plain-text Apple `.crash` report.
    LegacyCrash,
}

/// Binary image entry recorded inside a crash report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CrashImageEntry {
    /// Zero-based image table index.
    pub index: usize,
    /// Image binary name.
    pub name: String,
    /// Optional device filesystem path.
    pub path: Option<String>,
    /// Normalized lowercase hex UUID without hyphens.
    pub uuid: Option<String>,
    /// Runtime `ASLR` load address (`base`).
    pub load_address: u64,
    /// Image byte span.
    pub size: u64,
    /// Architecture string, when present.
    pub arch: Option<String>,
}

/// Parsed raw frame entry prior to symbolication.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CrashFrameEntry {
    /// Frame depth index inside the thread backtrace.
    pub frame_index: usize,
    /// Optional index into `used_images`.
    pub image_index: Option<usize>,
    /// Image display name.
    pub image_name: String,
    /// Offset relative to image load base (`imageOffset`).
    pub image_offset: Option<u64>,
    /// Absolute runtime address if present in the report.
    pub runtime_address: Option<u64>,
    /// Symbol already captured on-device, if any.
    pub device_symbol: Option<String>,
    /// Offset within `device_symbol`.
    pub device_symbol_offset: Option<u64>,
    /// Source file path from the report, if present.
    pub source_file: Option<String>,
    /// Source line number from the report, if present.
    pub source_line: Option<u32>,
}

/// Normalized Apple `.ips` or `.crash` crash report metadata and frames.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct IpsCrashReport {
    /// Report container format (`ips_json` or `legacy_crash`).
    pub format: CrashReportFormat,
    /// Process / application name.
    pub app_name: String,
    /// Application version string.
    pub app_version: String,
    /// Bundle identifier (`CFBundleIdentifier`).
    pub bundle_id: String,
    /// Device OS version string.
    pub os_version: String,
    /// Optional Apple incident UUID.
    pub incident_id: Option<String>,
    /// Optional exception summary line.
    pub exception_summary: Option<String>,
    /// Optional termination reason summary line.
    pub termination_summary: Option<String>,
    /// Zero-based faulting thread index, if identified.
    pub faulting_thread_index: Option<usize>,
    /// Loaded binary images reported by the crash report.
    pub used_images: Vec<CrashImageEntry>,
    /// Frames belonging to `faulting_thread_index`.
    pub faulting_frames: Vec<CrashFrameEntry>,
    /// Frames belonging to `lastExceptionBacktrace`, if present.
    pub last_exception_frames: Vec<CrashFrameEntry>,
}

/// Source that resolved a [`SymbolicatedFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolResolutionSource {
    /// Symbol was already resolved on-device in the crash report.
    DeviceReport,
    /// Resolved by `llvm-symbolizer` against a UUID-matched binary/`dSYM`.
    LlvmSymbolizer,
    /// Resolved locally from `MachO` `LC_SYMTAB`.
    LocalSymtab,
    /// Frame remained unresolved (missing matching binary or symbol).
    Unsymbolicated,
}

/// Symbolicated stack frame ready for human or JSON output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SymbolicatedFrame {
    /// Frame index in the thread backtrace.
    pub frame_index: usize,
    /// Image binary name.
    pub image_name: String,
    /// Matched or expected binary UUID (normalized lowercase hex).
    pub image_uuid: Option<String>,
    /// Offset relative to image base.
    pub image_offset: Option<u64>,
    /// Runtime address in process memory.
    pub runtime_address: Option<u64>,
    /// Unslid `MachO` VM address queried against `llvm-symbolizer`.
    pub unslid_address: Option<u64>,
    /// Resolved function/symbol name, when known.
    pub symbol: Option<String>,
    /// Byte offset past symbol start, when known.
    pub symbol_offset: Option<u64>,
    /// Source filename from debug info, when known.
    pub file: Option<String>,
    /// Source line number from debug info, when known.
    pub line: Option<u32>,
    /// Origin of symbol resolution.
    pub source: SymbolResolutionSource,
}

/// Complete crash symbolication output across faulting thread and exception backtrace.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SymbolicationReport {
    /// Source crash report format.
    pub format: CrashReportFormat,
    /// Application name.
    pub app_name: String,
    /// Application version.
    pub app_version: String,
    /// Bundle identifier.
    pub bundle_id: String,
    /// Device OS version.
    pub os_version: String,
    /// Optional incident identifier.
    pub incident_id: Option<String>,
    /// Optional exception summary.
    pub exception_summary: Option<String>,
    /// Optional termination summary.
    pub termination_summary: Option<String>,
    /// Faulting thread index.
    pub faulting_thread_index: Option<usize>,
    /// Symbolicated frames for the faulting thread.
    pub faulting_frames: Vec<SymbolicatedFrame>,
    /// Symbolicated frames for `lastExceptionBacktrace`.
    pub last_exception_frames: Vec<SymbolicatedFrame>,
    /// UUID -> local binary path mapping used during resolution.
    pub matched_binary_uuids: BTreeMap<String, PathBuf>,
    /// Non-fatal warnings encountered (for example unmatched binary slices).
    pub warnings: Vec<String>,
}

/// Normalized lowercase hexadecimal UUID without hyphens.
#[must_use]
pub fn normalize_macho_uuid(raw: &str) -> String {
    raw.chars()
        .filter(|ch| *ch != '-')
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Computes `ASLR` slide (`load_address - preferred_vm_addr`) with checked unsigned subtraction.
///
/// # Errors
///
/// Returns [`XdevError`] when `load_address < preferred_vm_addr`.
pub fn compute_aslr_slide(load_address: u64, preferred_vm_addr: u64) -> Result<u64, XdevError> {
    load_address.checked_sub(preferred_vm_addr).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "ASLR load address {load_address:#x} is below preferred VM address {preferred_vm_addr:#x}"
            ),
        )
    })
}

/// Computes `imageOffset = runtime_address - load_address` with checked arithmetic.
///
/// # Errors
///
/// Returns [`XdevError`] when `runtime_address < load_address`.
pub fn compute_image_offset(runtime_address: u64, load_address: u64) -> Result<u64, XdevError> {
    runtime_address.checked_sub(load_address).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "runtime address {runtime_address:#x} precedes image load base {load_address:#x}"
            ),
        )
    })
}

/// Computes unslid `MachO` VM address (`preferred_vm_addr + image_offset`) with overflow checks.
///
/// # Errors
///
/// Returns [`XdevError`] on `u64` overflow.
pub fn compute_unslid_address(preferred_vm_addr: u64, image_offset: u64) -> Result<u64, XdevError> {
    preferred_vm_addr.checked_add(image_offset).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            "unslid Mach-O address arithmetic overflow",
        )
    })
}

/// Extracted `LC_UUID`, `__TEXT` VM base address, and sorted `LC_SYMTAB` executable symbols for
/// one `arm64`/`arm64e` `MachO` slice.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MachoSymbolBinaryInfo {
    /// Local binary path.
    pub path: PathBuf,
    /// Normalized lowercase 32-hex-char `LC_UUID`.
    pub uuid: String,
    /// Preferred `__TEXT` segment VM address (`0x1_0000_0000` for typical arm64 executables).
    pub text_vm_addr: u64,
    /// Sorted `(image_offset, symbol_name)` pairs from executable sections in `LC_SYMTAB`.
    pub symbols: Vec<(u64, String)>,
}

/// Reads `LC_UUID`, `__TEXT` `vmaddr`, and executable `LC_SYMTAB` symbols across every `arm64`
/// slice of a thin or fat `MachO` binary without loading the full file into memory.
///
/// # Errors
///
/// Returns [`XdevError`] if reading or parsing the `MachO` headers or bounds fails.
pub fn read_macho_symbol_slices(path: &Path) -> Result<Vec<MachoSymbolBinaryInfo>, XdevError> {
    let mut file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let file_len = file
        .metadata()
        .map_err(|err| XdevError::io(path, &err))?
        .len();
    let slice_ranges = collect_arm64_slice_ranges(&mut file, file_len, path)?;
    let mut out = Vec::new();
    for (offset, size) in slice_ranges {
        let slice_end = offset.saturating_add(size).min(file_len);
        if let Some(info) = parse_macho_symbol_slice(&mut file, offset, slice_end, path)? {
            out.push(info);
        }
    }
    Ok(out)
}

fn collect_arm64_slice_ranges(
    file: &mut File,
    file_len: u64,
    path: &Path,
) -> Result<Vec<(u64, u64)>, XdevError> {
    if file_len < 8 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("binary too small to be Mach-O: {}", path.display()),
        ));
    }
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|err| XdevError::io(path, &err))?;
    let le = u32::from_le_bytes(magic);
    if le == MH_MAGIC_64 {
        return Ok(vec![(0, file_len)]);
    }
    let be = u32::from_be_bytes(magic);
    if be != FAT_MAGIC_BE && le != FAT_CIGAM_LE {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("non-Mach-O header in {}", path.display()),
        ));
    }
    let mut count_buf = [0u8; 4];
    file.read_exact(&mut count_buf)
        .map_err(|err| XdevError::io(path, &err))?;
    let nfat = usize::try_from(u32::from_be_bytes(count_buf)).unwrap_or(0);
    if nfat == 0 || nfat > FAT_ARCHS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid universal Mach-O slice count ({nfat})"),
        ));
    }
    let mut slices = Vec::new();
    for _ in 0..nfat {
        let mut entry = [0u8; 20];
        file.read_exact(&mut entry)
            .map_err(|err| XdevError::io(path, &err))?;
        let cpu = read_be_u32_slice(&entry, 0)?;
        let off = u64::from(read_be_u32_slice(&entry, 8)?);
        let sz = u64::from(read_be_u32_slice(&entry, 12)?);
        if cpu == CPU_TYPE_ARM64 && off < file_len && sz > 0 {
            slices.push((off, sz));
        }
    }
    Ok(slices)
}

fn parse_macho_symbol_slice(
    file: &mut File,
    slice_offset: u64,
    slice_end: u64,
    path: &Path,
) -> Result<Option<MachoSymbolBinaryInfo>, XdevError> {
    file.seek(SeekFrom::Start(slice_offset))
        .map_err(|err| XdevError::io(path, &err))?;
    let mut hdr = [0u8; 32];
    file.read_exact(&mut hdr)
        .map_err(|err| XdevError::io(path, &err))?;
    if read_le_u32_slice(&hdr, 0)? != MH_MAGIC_64 || read_le_u32_slice(&hdr, 4)? != CPU_TYPE_ARM64 {
        return Ok(None);
    }
    let ncmds = usize::try_from(read_le_u32_slice(&hdr, 16)?).unwrap_or(0);
    let sizeofcmds = usize::try_from(read_le_u32_slice(&hdr, 20)?).unwrap_or(0);
    if sizeofcmds > LOAD_COMMANDS_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "Mach-O load commands exceed safety cap",
        ));
    }
    let mut cmds = vec![0u8; sizeofcmds];
    file.read_exact(&mut cmds)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut meta = SliceCmdMeta::default();
    parse_slice_load_commands(&cmds, ncmds, &mut meta)?;
    let Some(uuid) = meta.uuid else {
        return Ok(None);
    };
    let text_vm_addr = meta.text_vm_addr.unwrap_or(0);
    let symbols = if let Some(symtab) = meta.symtab {
        read_slice_exec_symbols(
            file,
            slice_offset,
            slice_end,
            symtab,
            &meta.sec_flags,
            text_vm_addr,
            path,
        )?
    } else {
        Vec::new()
    };
    Ok(Some(MachoSymbolBinaryInfo {
        path: path.to_path_buf(),
        uuid,
        text_vm_addr,
        symbols,
    }))
}

#[derive(Default)]
struct SliceCmdMeta {
    uuid: Option<String>,
    text_vm_addr: Option<u64>,
    sec_flags: Vec<u32>,
    symtab: Option<(u32, u32, u32, u32)>,
}

fn push_hex_byte(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let hi = usize::from(byte >> 4);
    let lo = usize::from(byte & 0x0f);
    if let (Some(&a), Some(&b)) = (HEX.get(hi), HEX.get(lo)) {
        out.push(char::from(a));
        out.push(char::from(b));
    }
}

fn parse_slice_load_commands(
    cmds: &[u8],
    ncmds: usize,
    meta: &mut SliceCmdMeta,
) -> Result<(), XdevError> {
    let mut cursor = 0usize;
    for _ in 0..ncmds {
        if cursor.saturating_add(8) > cmds.len() {
            break;
        }
        let cmd = read_le_u32_slice(cmds, cursor)?;
        let cmdsize = usize::try_from(read_le_u32_slice(cmds, cursor + 4)?).unwrap_or(0);
        if cmdsize < 8 || cursor.saturating_add(cmdsize) > cmds.len() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                "malformed Mach-O load command size",
            ));
        }
        let slice = cmds.get(cursor..cursor + cmdsize).unwrap_or(&[]);
        if cmd == LC_UUID && slice.len() >= 24 {
            let uuid_bytes = slice.get(8..24).unwrap_or(&[]);
            let mut hex = String::with_capacity(32);
            for byte in uuid_bytes {
                push_hex_byte(&mut hex, *byte);
            }
            meta.uuid = Some(hex);
        } else if cmd == LC_SYMTAB && slice.len() >= 24 {
            meta.symtab = Some((
                read_le_u32_slice(slice, 8)?,
                read_le_u32_slice(slice, 12)?,
                read_le_u32_slice(slice, 16)?,
                read_le_u32_slice(slice, 20)?,
            ));
        } else if cmd == LC_SEGMENT_64 && slice.len() >= 72 {
            parse_segment64_sections(slice, meta)?;
        }
        cursor = cursor.saturating_add(cmdsize);
    }
    Ok(())
}

fn parse_segment64_sections(slice: &[u8], meta: &mut SliceCmdMeta) -> Result<(), XdevError> {
    let segname_raw = slice.get(8..24).unwrap_or(&[]);
    let segname = segname_raw
        .iter()
        .take_while(|&&b| b != 0)
        .copied()
        .collect::<Vec<u8>>();
    if segname.as_slice() == b"__TEXT" {
        meta.text_vm_addr = Some(read_le_u64_slice(slice, 24)?);
    }
    let nsects = usize::try_from(read_le_u32_slice(slice, 64)?).unwrap_or(0);
    for idx in 0..nsects {
        let off = 72usize.saturating_add(idx.saturating_mul(80));
        if off.saturating_add(80) > slice.len() {
            break;
        }
        meta.sec_flags.push(read_le_u32_slice(slice, off + 64)?);
    }
    Ok(())
}

fn read_slice_exec_symbols(
    file: &mut File,
    slice_offset: u64,
    slice_end: u64,
    symtab: (u32, u32, u32, u32),
    sec_flags: &[u32],
    text_vm_addr: u64,
    path: &Path,
) -> Result<Vec<(u64, String)>, XdevError> {
    let (symoff, nsyms_u32, stroff, strsize_u32) = symtab;
    let nsyms = usize::try_from(nsyms_u32).unwrap_or(0);
    let strsize = usize::try_from(strsize_u32).unwrap_or(0);
    if nsyms > SYMBOLS_COUNT_MAX || strsize > STR_TABLE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            "Mach-O LC_SYMTAB exceeds bounds",
        ));
    }
    let sym_bytes = nsyms.saturating_mul(16);
    let sym_start = slice_offset.saturating_add(u64::from(symoff));
    let str_start = slice_offset.saturating_add(u64::from(stroff));
    if sym_start.saturating_add(u64::try_from(sym_bytes).unwrap_or(u64::MAX)) > slice_end
        || str_start.saturating_add(u64::from(strsize_u32)) > slice_end
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "Mach-O LC_SYMTAB extends beyond slice end",
        ));
    }
    let mut str_buf = vec![0u8; strsize];
    file.seek(SeekFrom::Start(str_start))
        .map_err(|err| XdevError::io(path, &err))?;
    file.read_exact(&mut str_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut sym_buf = vec![0u8; sym_bytes];
    file.seek(SeekFrom::Start(sym_start))
        .map_err(|err| XdevError::io(path, &err))?;
    file.read_exact(&mut sym_buf)
        .map_err(|err| XdevError::io(path, &err))?;

    let mut syms = extract_exec_symbols(&sym_buf, &str_buf, nsyms, sec_flags, text_vm_addr)?;
    syms.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(syms)
}

fn extract_exec_symbols(
    sym_buf: &[u8],
    str_buf: &[u8],
    nsyms: usize,
    sec_flags: &[u32],
    text_vm_addr: u64,
) -> Result<Vec<(u64, String)>, XdevError> {
    let mut out = Vec::new();
    for idx in 0..nsyms {
        let off = idx.saturating_mul(16);
        let n_strx = usize::try_from(read_le_u32_slice(sym_buf, off)?).unwrap_or(usize::MAX);
        let n_type = sym_buf.get(off + 4).copied().unwrap_or(0);
        let n_sect = usize::from(sym_buf.get(off + 5).copied().unwrap_or(0));
        if (n_type & N_STAB) != 0 || (n_type & N_TYPE) != N_SECT || n_sect == 0 {
            continue;
        }
        let Some(&flags) = sec_flags.get(n_sect - 1) else {
            continue;
        };
        if (flags & EXE_SECTION_FLAGS) == 0 {
            continue;
        }
        let n_value = read_le_u64_slice(sym_buf, off + 8)?;
        let Some(raw_name) = read_c_str_slice(str_buf, n_strx) else {
            continue;
        };
        let clean = raw_name.strip_prefix('_').unwrap_or(&raw_name).to_owned();
        if !clean.is_empty() {
            let image_off = n_value.saturating_sub(text_vm_addr);
            out.push((image_off, clean));
        }
    }
    Ok(out)
}

/// Resolves the nearest preceding function symbol at or before `image_offset` in sorted `symbols`.
#[must_use]
pub fn resolve_frame_from_symtab(
    symbols: &[(u64, String)],
    image_offset: u64,
) -> Option<(String, u64)> {
    let pos = symbols.partition_point(|(addr, _)| *addr <= image_offset);
    if pos == 0 {
        return None;
    }
    symbols
        .get(pos - 1)
        .map(|(addr, name)| (name.clone(), image_offset.saturating_sub(*addr)))
}

fn read_c_str_slice(buf: &[u8], start: usize) -> Option<String> {
    let tail = buf.get(start..)?;
    let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    let slice = tail.get(..nul)?;
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn read_le_u32_slice(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidManifest, "unexpected EOF reading u32"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_le_u64_slice(buf: &[u8], offset: usize) -> Result<u64, XdevError> {
    let bytes: [u8; 8] = buf
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidManifest, "unexpected EOF reading u64"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_be_u32_slice(buf: &[u8], offset: usize) -> Result<u32, XdevError> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, "unexpected EOF reading big u32")
        })?;
    Ok(u32::from_be_bytes(bytes))
}

/// Parses an `.ips` (two-part JSON `NDJSON`) or legacy `.crash` plain-text report into
/// [`IpsCrashReport`].
///
/// # Errors
///
/// Returns [`XdevError`] if input exceeds [`IPS_BYTES_MAX`] or fails format validation.
pub fn parse_crash_report(raw: &str) -> Result<IpsCrashReport, XdevError> {
    if raw.len() > IPS_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("crash report exceeds {IPS_BYTES_MAX} byte safety cap"),
        ));
    }
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "crash report is empty",
        ));
    }
    if trimmed.starts_with('{') {
        parse_ips_ndjson(trimmed)
    } else {
        parse_legacy_crash_text(trimmed)
    }
}

fn parse_ips_ndjson(raw: &str) -> Result<IpsCrashReport, XdevError> {
    let (header_line, body_raw) = raw.split_once('\n').ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            ".ips report must contain JSON header on line 1 followed by JSON body",
        )
    })?;
    let header: serde_json::Value = serde_json::from_str(header_line).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid .ips JSON header: {err}"),
        )
    })?;
    let body: serde_json::Value = serde_json::from_str(body_raw.trim()).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid .ips JSON body: {err}"),
        )
    })?;
    if !header.is_object() || !body.is_object() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            ".ips header and body must both be JSON objects",
        ));
    }

    let used_images = parse_ips_used_images(&body);
    let threads = body
        .get("threads")
        .and_then(serde_json::Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let faulting_thread_index = resolve_ips_faulting_thread(&body, threads);
    let faulting_frames = faulting_thread_index
        .and_then(|idx| threads.get(idx))
        .and_then(|th| th.get("frames"))
        .and_then(serde_json::Value::as_array)
        .map_or_else(Vec::new, |arr| parse_ips_frames(arr, &used_images));
    let last_exception_frames = body
        .get("lastExceptionBacktrace")
        .and_then(serde_json::Value::as_array)
        .map_or_else(Vec::new, |arr| parse_ips_frames(arr, &used_images));

    Ok(IpsCrashReport {
        format: CrashReportFormat::IpsJson,
        app_name: json_str(&header, "app_name").unwrap_or_else(|| "?".to_owned()),
        app_version: json_str(&header, "app_version").unwrap_or_else(|| "?".to_owned()),
        bundle_id: json_str(&header, "bundleID").unwrap_or_else(|| "?".to_owned()),
        os_version: json_str(&header, "os_version").unwrap_or_else(|| "?".to_owned()),
        incident_id: json_str(&header, "incident_id"),
        exception_summary: format_ips_exception(&body),
        termination_summary: format_ips_termination(&body),
        faulting_thread_index,
        used_images,
        faulting_frames,
        last_exception_frames,
    })
}

fn json_str(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn format_ips_exception(body: &serde_json::Value) -> Option<String> {
    let exc = body.get("exception")?.as_object()?;
    let mut parts = Vec::new();
    if let Some(kind) = exc.get("type").and_then(serde_json::Value::as_str) {
        parts.push(kind.to_owned());
    }
    if let Some(sig) = exc.get("signal").and_then(serde_json::Value::as_str) {
        parts.push(format!("({sig})"));
    }
    if let Some(sub) = exc.get("subtype").and_then(serde_json::Value::as_str) {
        parts.push(sub.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn format_ips_termination(body: &serde_json::Value) -> Option<String> {
    let term = body.get("termination")?.as_object()?;
    let mut parts = Vec::new();
    if let Some(ns) = term.get("namespace").and_then(serde_json::Value::as_str) {
        parts.push(ns.to_owned());
    }
    if let Some(code) = term.get("code") {
        parts.push(code.to_string());
    }
    if let Some(ind) = term.get("indicator").and_then(serde_json::Value::as_str) {
        parts.push(format!("({ind})"));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn parse_ips_used_images(body: &serde_json::Value) -> Vec<CrashImageEntry> {
    let Some(arr) = body.get("usedImages").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for (index, item) in arr.iter().take(IPS_FRAMES_MAX).enumerate() {
        let name = json_str(item, "name").unwrap_or_else(|| "?".to_owned());
        let path = json_str(item, "path");
        let uuid = json_str(item, "uuid").map(|u| normalize_macho_uuid(&u));
        let load_address = item
            .get("base")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let size = item
            .get("size")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let arch = json_str(item, "arch");
        images.push(CrashImageEntry {
            index,
            name,
            path,
            uuid,
            load_address,
            size,
            arch,
        });
    }
    images
}

fn resolve_ips_faulting_thread(
    body: &serde_json::Value,
    threads: &[serde_json::Value],
) -> Option<usize> {
    if let Some(idx) = body
        .get("faultingThread")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        && idx < threads.len()
    {
        return Some(idx);
    }
    threads
        .iter()
        .position(|t| t.get("triggered").and_then(serde_json::Value::as_bool) == Some(true))
}

fn parse_ips_frames(
    arr: &[serde_json::Value],
    used_images: &[CrashImageEntry],
) -> Vec<CrashFrameEntry> {
    let mut frames = Vec::new();
    for (frame_index, item) in arr.iter().take(IPS_FRAMES_MAX).enumerate() {
        let image_index = item
            .get("imageIndex")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        let img = image_index.and_then(|idx| used_images.get(idx));
        let image_name = img.map_or_else(|| "?".to_owned(), |im| im.name.clone());
        let image_offset = item.get("imageOffset").and_then(serde_json::Value::as_u64);
        let runtime_address = img
            .zip(image_offset)
            .and_then(|(im, off)| im.load_address.checked_add(off));
        let device_symbol = json_str(item, "symbol");
        let device_symbol_offset = item
            .get("symbolLocation")
            .and_then(serde_json::Value::as_u64);
        let source_file = json_str(item, "sourceFile");
        let source_line = item
            .get("sourceLine")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        frames.push(CrashFrameEntry {
            frame_index,
            image_index,
            image_name,
            image_offset,
            runtime_address,
            device_symbol,
            device_symbol_offset,
            source_file,
            source_line,
        });
    }
    frames
}

#[derive(Default)]
struct LegacyCrashState {
    app_name: Option<String>,
    app_version: Option<String>,
    bundle_id: Option<String>,
    os_version: Option<String>,
    incident_id: Option<String>,
    exception_type: Option<String>,
    exception_subtype: Option<String>,
    termination_summary: Option<String>,
    faulting_thread_index: Option<usize>,
    used_images: Vec<CrashImageEntry>,
    faulting_frames: Vec<CrashFrameEntry>,
    last_exception_frames: Vec<CrashFrameEntry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LegacySection {
    Header,
    FaultingThread,
    OtherThread,
    LastException,
    BinaryImages,
}

fn parse_legacy_crash_text(raw: &str) -> Result<IpsCrashReport, XdevError> {
    let mut state = LegacyCrashState::default();
    let mut section = LegacySection::Header;
    let mut saw_marker = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(next_sec) = detect_legacy_section(trimmed, &mut state) {
            section = next_sec;
            saw_marker = true;
            continue;
        }
        if apply_legacy_section_line(section, trimmed, &mut state) {
            saw_marker = true;
        }
    }

    if !saw_marker || (state.faulting_frames.is_empty() && state.used_images.is_empty()) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "input is neither valid .ips NDJSON nor a recognized legacy .crash report",
        ));
    }

    link_legacy_frame_images(&mut state.faulting_frames, &state.used_images);
    link_legacy_frame_images(&mut state.last_exception_frames, &state.used_images);
    let exception_summary = combine_legacy_exception(state.exception_type, state.exception_subtype);

    Ok(IpsCrashReport {
        format: CrashReportFormat::LegacyCrash,
        app_name: state.app_name.unwrap_or_else(|| "?".to_owned()),
        app_version: state.app_version.unwrap_or_else(|| "?".to_owned()),
        bundle_id: state.bundle_id.unwrap_or_else(|| "?".to_owned()),
        os_version: state.os_version.unwrap_or_else(|| "?".to_owned()),
        incident_id: state.incident_id,
        exception_summary,
        termination_summary: state.termination_summary,
        faulting_thread_index: state.faulting_thread_index,
        used_images: state.used_images,
        faulting_frames: state.faulting_frames,
        last_exception_frames: state.last_exception_frames,
    })
}

fn apply_legacy_section_line(
    section: LegacySection,
    trimmed: &str,
    state: &mut LegacyCrashState,
) -> bool {
    match section {
        LegacySection::Header => parse_legacy_header_line(trimmed, state),
        LegacySection::FaultingThread => {
            if state.faulting_frames.len() < IPS_FRAMES_MAX
                && let Some(frame) = parse_legacy_frame_line(trimmed)
            {
                state.faulting_frames.push(frame);
            }
            false
        }
        LegacySection::LastException => {
            if state.last_exception_frames.len() < IPS_FRAMES_MAX
                && let Some(frame) = parse_legacy_frame_line(trimmed)
            {
                state.last_exception_frames.push(frame);
            }
            false
        }
        LegacySection::BinaryImages => {
            if state.used_images.len() < IPS_FRAMES_MAX
                && let Some(img) = parse_legacy_binary_image(trimmed, state.used_images.len())
            {
                state.used_images.push(img);
            }
            false
        }
        LegacySection::OtherThread => false,
    }
}

fn detect_legacy_section(trimmed: &str, state: &mut LegacyCrashState) -> Option<LegacySection> {
    if trimmed == "Binary Images:" {
        return Some(LegacySection::BinaryImages);
    }
    if trimmed == "Last Exception Backtrace:" {
        return Some(LegacySection::LastException);
    }
    if let Some(rest) = trimmed.strip_prefix("Thread ") {
        let tid = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse::<usize>().ok());
        if trimmed.contains("Crashed:") || tid.is_some() && tid == state.faulting_thread_index {
            if state.faulting_thread_index.is_none() {
                state.faulting_thread_index = tid;
            }
            return Some(LegacySection::FaultingThread);
        }
        if trimmed.ends_with(':') {
            return Some(LegacySection::OtherThread);
        }
    }
    None
}

fn parse_legacy_header_line(trimmed: &str, state: &mut LegacyCrashState) -> bool {
    let Some((key, raw_val)) = trimmed.split_once(':') else {
        return false;
    };
    let val = raw_val.trim();
    match key.trim() {
        "Process" => {
            let name = val.split_whitespace().next().unwrap_or("?").to_owned();
            state.app_name = Some(name);
            true
        }
        "Identifier" => {
            state.bundle_id = Some(val.to_owned());
            true
        }
        "Version" => {
            state.app_version = Some(val.to_owned());
            true
        }
        "OS Version" => {
            state.os_version = Some(val.to_owned());
            true
        }
        "Incident Identifier" => {
            state.incident_id = Some(val.to_owned());
            true
        }
        "Exception Type" => {
            state.exception_type = Some(val.to_owned());
            true
        }
        "Exception Subtype" => {
            state.exception_subtype = Some(val.to_owned());
            true
        }
        "Termination Reason" => {
            state.termination_summary = Some(val.to_owned());
            true
        }
        "Triggered by Thread" => {
            state.faulting_thread_index = val.parse::<usize>().ok();
            true
        }
        _ => false,
    }
}

fn parse_legacy_frame_line(trimmed: &str) -> Option<CrashFrameEntry> {
    let mut parts = trimmed.split_whitespace();
    let idx_raw = parts.next()?;
    let frame_index = idx_raw.parse::<usize>().ok()?;
    let image_name = parts.next()?.to_owned();
    let addr_raw = parts.next()?;
    let runtime_address = parse_hex_u64(addr_raw)?;
    let rest: Vec<&str> = parts.collect();
    let (device_symbol, device_symbol_offset, image_offset) = parse_legacy_frame_tail(&rest);

    Some(CrashFrameEntry {
        frame_index,
        image_index: None,
        image_name,
        image_offset,
        runtime_address: Some(runtime_address),
        device_symbol,
        device_symbol_offset,
        source_file: None,
        source_line: None,
    })
}

fn parse_legacy_frame_tail(rest: &[&str]) -> (Option<String>, Option<u64>, Option<u64>) {
    let Some(first) = rest.first().copied() else {
        return (None, None, None);
    };
    let plus_off = if rest.get(1).copied() == Some("+") {
        rest.get(2).and_then(|s| s.parse::<u64>().ok())
    } else {
        None
    };
    if first.starts_with("0x") || first.starts_with("0X") {
        (None, None, plus_off)
    } else {
        (Some(first.to_owned()), plus_off, None)
    }
}

fn parse_legacy_binary_image(trimmed: &str, index: usize) -> Option<CrashImageEntry> {
    let (start_raw, after_dash) = trimmed.split_once('-')?;
    let load_address = parse_hex_u64(start_raw.trim())?;
    let tokens: Vec<&str> = after_dash.split_whitespace().collect();
    let end_address = tokens
        .first()
        .and_then(|t| parse_hex_u64(t))
        .unwrap_or(load_address);
    let raw_name = tokens.get(1).copied().unwrap_or("?");
    let name = raw_name.strip_prefix('+').unwrap_or(raw_name).to_owned();
    let arch = tokens.get(2).map(|s| (*s).to_owned());
    let uuid = tokens
        .iter()
        .find(|t| t.starts_with('<') && t.ends_with('>'))
        .map(|t| normalize_macho_uuid(t.trim_matches(['<', '>'])));
    let path = tokens
        .last()
        .filter(|t| t.starts_with('/'))
        .map(|s| (*s).to_owned());
    let size = end_address.saturating_sub(load_address).saturating_add(1);
    Some(CrashImageEntry {
        index,
        name,
        path,
        uuid,
        load_address,
        size,
        arch,
    })
}

fn link_legacy_frame_images(frames: &mut [CrashFrameEntry], images: &[CrashImageEntry]) {
    for frame in frames {
        let matched = images.iter().find(|img| {
            let addr_match = frame.runtime_address.is_some_and(|addr| {
                addr >= img.load_address && addr < img.load_address.saturating_add(img.size)
            });
            addr_match || img.name == frame.image_name
        });
        if let Some(img) = matched {
            frame.image_index = Some(img.index);
            if frame.image_offset.is_none()
                && let Some(pc) = frame.runtime_address
                && let Ok(off) = compute_image_offset(pc, img.load_address)
            {
                frame.image_offset = Some(off);
            }
        }
    }
}

fn combine_legacy_exception(exc: Option<String>, sub: Option<String>) -> Option<String> {
    match (exc, sub) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn parse_hex_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

/// Formats a [`SymbolicationReport`] into readable multi-line diagnostic text.
#[must_use]
pub fn format_symbolication_report_human(report: &SymbolicationReport) -> String {
    let mut lines = vec![
        format!(
            "App: {} {} ({})",
            report.app_name, report.app_version, report.bundle_id
        ),
        format!("OS: {}", report.os_version),
    ];
    if let Some(inc) = &report.incident_id {
        lines.push(format!("Incident: {inc}"));
    }
    if let Some(exc) = &report.exception_summary {
        lines.push(format!("Exception: {exc}"));
    }
    if let Some(term) = &report.termination_summary {
        lines.push(format!("Termination: {term}"));
    }
    match report.faulting_thread_index {
        Some(idx) => lines.push(format!("Faulting thread: {idx}")),
        None => lines.push("Faulting thread: unknown".to_owned()),
    }
    for frame in &report.faulting_frames {
        lines.push(format!(
            "  {}  {}",
            frame.frame_index,
            format_frame_human(frame)
        ));
    }
    if !report.last_exception_frames.is_empty() {
        lines.push("Last exception backtrace:".to_owned());
        for frame in &report.last_exception_frames {
            lines.push(format!(
                "  {}  {}",
                frame.frame_index,
                format_frame_human(frame)
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

fn format_frame_human(frame: &SymbolicatedFrame) -> String {
    if let Some(sym) = &frame.symbol {
        let loc = match (&frame.file, frame.line) {
            (Some(file), Some(line)) => format!(" ({file}:{line})"),
            (Some(file), None) => format!(" ({file})"),
            _ => String::new(),
        };
        let off = frame
            .symbol_offset
            .map_or_else(String::new, |delta| format!("+{delta:#x}"));
        let tag = match frame.source {
            SymbolResolutionSource::LlvmSymbolizer => " [llvm-symbolizer]",
            SymbolResolutionSource::LocalSymtab => " [resolved locally]",
            SymbolResolutionSource::DeviceReport | SymbolResolutionSource::Unsymbolicated => "",
        };
        format!("{}  {sym}{off}{loc}{tag}", frame.image_name)
    } else if let Some(off) = frame.image_offset {
        format!("{}  +{off:#x} [unsymbolicated]", frame.image_name)
    } else {
        format!("{}  ? [unsymbolicated]", frame.image_name)
    }
}

/// Serializes a [`SymbolicationReport`] to pretty JSON.
///
/// # Errors
///
/// Returns [`XdevError`] if JSON serialization fails.
pub fn format_symbolication_report_json(report: &SymbolicationReport) -> Result<String, XdevError> {
    serde_json::to_string_pretty(report).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed serializing symbolication report: {err}"),
        )
    })
}

// ============================================================================
// 4. xsim Stage I Tooling Hooks (CLI-Contract Only)
// ============================================================================

/// Target browser or JavaScript runtime engine for `WebKit` Remote Web Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebInspectorTargetKind {
    /// Mobile Safari tabs.
    Safari,
    /// Embedded `WKWebView` inspection target.
    WkWebView,
    /// React Native / Hermes JS inspector target.
    ReactNativeHermes,
}

/// Action-specific Web Inspector arguments.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebInspectorAction {
    /// List available pages.
    Targets,
    /// Evaluate JavaScript in a page.
    Eval(String),
    /// Read the document tree to the supplied depth.
    Dom(u32),
    /// Navigate to the supplied URL.
    Navigate(String),
    /// Read console messages.
    Console,
}

impl WebInspectorAction {
    const fn name(&self) -> &'static str {
        match self {
            Self::Targets => "targets",
            Self::Eval(_) => "eval",
            Self::Dom(_) => "dom",
            Self::Navigate(_) => "navigate",
            Self::Console => "console",
        }
    }
}

/// Planned `WebKit` Remote Web Inspector request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WebInspectorPlan {
    /// Requested simulator operation.
    pub action: String,
    /// Manual inspection instructions on macOS.
    pub guidance: Option<String>,
    /// Selected target runtime.
    pub target_kind: WebInspectorTargetKind,
    /// Target simulator UDID.
    pub device_udid: String,
    /// Optional app bundle identifier.
    pub bundle_id: Option<String>,
    /// Loopback endpoint for legacy discovery URLs.
    pub listen_host: String,
    /// Loopback TCP port.
    pub listen_port: u16,
    /// Loopback `DevTools` WebSocket URL (`ws://127.0.0.1:<port>/...`).
    pub devtools_ws_url: String,
    /// Loopback `DevTools` discovery HTTP endpoint (`http://127.0.0.1:<port>/json`).
    pub inspector_http_url: String,
    /// Arguments after `simctl`. Empty when inspection is manual.
    #[serde(serialize_with = "serialize_commands")]
    pub simctl_argv: Vec<String>,
}

/// Parses an explicit inspector endpoint without DNS or wildcard bindings.
///
/// # Errors
///
/// Requires a literal loopback host with a nonzero TCP port.
pub(crate) fn inspector_endpoint(addr: &str) -> Result<(&str, u16), XdevError> {
    let invalid = || {
        XdevError::new(
            ErrorCode::InvalidArgument,
            "--addr requires a loopback address (127.0.0.1, localhost, or [::1]) and port 1..=65535",
        )
    };
    let (host, raw) = addr.rsplit_once(':').ok_or_else(invalid)?;
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let port = raw
        .parse::<u16>()
        .ok()
        .filter(|&n| n != 0)
        .ok_or_else(invalid)?;
    Ok((host, port))
}

fn web_inspector_argv(opts: &DebugInspectorOptions) -> Result<Vec<String>, XdevError> {
    let mut argv = vec![
        "web_inspector".to_owned(),
        opts.device_udid.clone(),
        opts.action.name().to_owned(),
    ];
    if let Some(id) = &opts.target_id {
        validate_non_empty_no_ctrl("target_id", id)?;
        if opts.action == WebInspectorAction::Targets {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "targets does not take --target-id",
            ));
        }
        argv.push(id.clone());
    }
    match &opts.action {
        WebInspectorAction::Eval(value) | WebInspectorAction::Navigate(value) => {
            validate_non_empty_no_ctrl(opts.action.name(), value)?;
            argv.push(value.clone());
        }
        WebInspectorAction::Dom(0) => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "--depth must be >= 1",
            ));
        }
        WebInspectorAction::Dom(depth) => argv.extend(["--depth".to_owned(), depth.to_string()]),
        WebInspectorAction::Targets | WebInspectorAction::Console => {}
    }
    if let Some(socket) = &opts.socket {
        validate_non_empty_no_ctrl("--socket", socket)?;
        argv.extend(["--socket".to_owned(), socket.clone()]);
    }
    if let Some(addr) = &opts.addr {
        argv.extend(["--addr".to_owned(), addr.clone()]);
    }
    argv.push("--json".to_owned());
    Ok(argv)
}

/// Builds a Web Inspector request or manual macOS inspection plan.
///
/// # Errors
///
/// Rejects invalid identifiers, arguments, and non-loopback addresses.
pub fn build_web_inspector_plan(
    opts: &DebugInspectorOptions,
    host: HostPlatform,
) -> Result<WebInspectorPlan, XdevError> {
    validate_non_empty_no_ctrl("device_udid", &opts.device_udid)?;
    if let Some(bid) = &opts.bundle_id {
        validate_non_empty_no_ctrl("bundle_id", bid)?;
    }
    let (listen_host, port) = match &opts.addr {
        Some(addr) => inspector_endpoint(addr)?,
        None => ("127.0.0.1", opts.port),
    };
    if port == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "Web Inspector port must be in 1..=65535",
        ));
    }
    let kind_slug = match opts.target_kind {
        WebInspectorTargetKind::Safari => "safari",
        WebInspectorTargetKind::WkWebView => "wkwebview",
        WebInspectorTargetKind::ReactNativeHermes => "react-native",
    };
    let mut simctl_argv = web_inspector_argv(opts)?;
    let guidance = match host {
        HostPlatform::Linux => None,
        HostPlatform::MacOs => {
            simctl_argv.clear();
            Some("On macOS, use the Safari Develop menu for WebKit or the Metro inspector for --target react-native.".to_owned())
        }
        HostPlatform::Unsupported => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "unsupported Web Inspector host",
            ));
        }
    };
    Ok(WebInspectorPlan {
        action: opts.action.name().to_owned(),
        guidance,
        target_kind: opts.target_kind,
        device_udid: opts.device_udid.clone(),
        bundle_id: opts.bundle_id.clone(),
        listen_host: listen_host.to_owned(),
        listen_port: port,
        devtools_ws_url: format!("ws://{listen_host}:{port}/devtools/page/{kind_slug}"),
        inspector_http_url: format!("http://{listen_host}:{port}/json"),
        simctl_argv,
    })
}

/// Source of CPU profile stacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CpuProfileSource {
    /// Guest `perf_event_open` sampling invoked via `simctl` hook.
    GuestPerfEventOpen,
    /// Pre-captured folded stack trace (`frame1;frame2 count`).
    FoldedStacksFile,
}

/// CPU profiler hook and SVG `FlameGraph` generation plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CpuProfilePlan {
    /// Optional target simulator UDID.
    pub device_udid: Option<String>,
    /// Optional app bundle identifier.
    pub bundle_id: Option<String>,
    /// Sampling frequency in Hz.
    pub sample_hz: u32,
    /// Capture window in seconds.
    pub duration_secs: u16,
    /// Stack input origin.
    pub source: CpuProfileSource,
    /// Path to folded-stack file inside [`SafeOutputRoot`].
    pub folded_output_path: PathBuf,
    /// Path to rendered SVG `FlameGraph` inside [`SafeOutputRoot`].
    pub svg_output_path: PathBuf,
    /// CLI-contract `simctl` argv for guest `perf_event_open` capture.
    pub simctl_argv: Vec<String>,
}

/// One parsed folded-stack line (`frame1;frame2;... count`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FoldedStackSample {
    /// Call stack ordered from root caller to leaf frame.
    pub frames: Vec<String>,
    /// Positive sample count.
    pub count: u64,
}

/// Deterministic call-tree node aggregated from folded stacks using [`BTreeMap`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlamegraphNode {
    /// Frame label.
    pub name: String,
    /// Inclusive sample count across self and children.
    pub total_samples: u64,
    /// Samples terminating directly at this frame.
    pub self_samples: u64,
    /// Ordered child frames keyed deterministically by frame name.
    pub children: BTreeMap<String, FlamegraphNode>,
}

/// Aggregated deterministic `FlameGraph` call tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlamegraphTree {
    /// Sum of all sample counts across the profile.
    pub total_samples: u64,
    /// Maximum call depth observed in input stacks.
    pub max_depth_seen: usize,
    /// Synthetic root node (`"all"`).
    pub root: FlamegraphNode,
}

/// SVG `FlameGraph` rendering parameters.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlamegraphConfig {
    /// Chart heading rendered in the SVG.
    pub title: String,
    /// SVG canvas width in pixels.
    pub width_px: u32,
    /// Frame bar height in pixels.
    pub row_height_px: u32,
    /// Maximum call depth rendered (capped at [`FLAMEGRAPH_MAX_DEPTH_CAP`]).
    pub max_depth: usize,
}

impl Default for FlamegraphConfig {
    fn default() -> Self {
        Self {
            title: "xdev CPU Profile".to_owned(),
            width_px: 1200,
            row_height_px: 18,
            max_depth: 64,
        }
    }
}

/// Builds a [`CpuProfilePlan`] validating Hz, duration, and output paths inside `output_root`.
///
/// # Errors
///
/// Returns [`XdevError`] when parameters are out of range or outputs escape `output_root`.
pub fn build_cpu_profile_plan(
    output_root: &SafeOutputRoot,
    device_udid: Option<&str>,
    bundle_id: Option<&str>,
    sample_hz: u32,
    duration_secs: u16,
    source: CpuProfileSource,
    svg_rel_or_contained: &Path,
) -> Result<CpuProfilePlan, XdevError> {
    if sample_hz == 0 || sample_hz > 100_000 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("sample_hz {sample_hz} out of supported range 1..=100000"),
        ));
    }
    if duration_secs == 0 || duration_secs > 3600 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("duration_secs {duration_secs} out of supported range 1..=3600"),
        ));
    }
    let folded_output_path = output_root.assert_contained(Path::new("debug/profile.folded"))?;
    let svg_output_path = output_root.assert_contained(svg_rel_or_contained)?;
    let simctl_argv = build_profile_simctl_argv(
        source,
        device_udid,
        bundle_id,
        sample_hz,
        duration_secs,
        &folded_output_path,
    )?;
    Ok(CpuProfilePlan {
        device_udid: device_udid.map(str::to_owned),
        bundle_id: bundle_id.map(str::to_owned),
        sample_hz,
        duration_secs,
        source,
        folded_output_path,
        svg_output_path,
        simctl_argv,
    })
}

fn build_profile_simctl_argv(
    source: CpuProfileSource,
    device_udid: Option<&str>,
    bundle_id: Option<&str>,
    sample_hz: u32,
    duration_secs: u16,
    folded_output_path: &Path,
) -> Result<Vec<String>, XdevError> {
    match (source, device_udid) {
        (CpuProfileSource::GuestPerfEventOpen, Some(udid)) => {
            validate_non_empty_no_ctrl("device_udid", udid)?;
            let mut argv = vec![
                "spawn".to_owned(),
                udid.to_owned(),
                "perf-profile".to_owned(),
                "--hz".to_owned(),
                sample_hz.to_string(),
                "--duration".to_owned(),
                duration_secs.to_string(),
                "--out".to_owned(),
                folded_output_path.to_string_lossy().into_owned(),
            ];
            if let Some(bid) = bundle_id {
                validate_non_empty_no_ctrl("bundle_id", bid)?;
                argv.push("--bundle-id".to_owned());
                argv.push(bid.to_owned());
            }
            Ok(argv)
        }
        (CpuProfileSource::GuestPerfEventOpen, None) => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "device UDID is required for guest perf_event_open profiling (or pass --input-folded)",
        )),
        (CpuProfileSource::FoldedStacksFile, _) => Ok(Vec::new()),
    }
}

/// Parses folded stack samples (`frame1;frame2 count`) with strict byte, line, and depth caps.
///
/// # Errors
///
/// Returns [`XdevError`] when input exceeds bounds, contains malformed lines, or yields zero samples.
pub fn parse_folded_stacks(raw: &str) -> Result<Vec<FoldedStackSample>, XdevError> {
    if raw.len() > FOLDED_INPUT_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("folded stack input exceeds {FOLDED_INPUT_BYTES_MAX} bytes"),
        ));
    }
    let mut samples = Vec::new();
    for (line_idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if samples.len() >= FOLDED_STACK_LINES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("folded stack lines exceed cap of {FOLDED_STACK_LINES_MAX}"),
            ));
        }
        let sample = parse_single_folded_line(trimmed, line_idx + 1)?;
        samples.push(sample);
    }
    if samples.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "folded stack input contains zero valid stack samples",
        ));
    }
    Ok(samples)
}

fn parse_single_folded_line(
    trimmed: &str,
    line_num: usize,
) -> Result<FoldedStackSample, XdevError> {
    let split_pos = trimmed.rfind(char::is_whitespace).ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("folded stack line {line_num} missing trailing sample count"),
        )
    })?;
    let stack_raw = trimmed.get(..split_pos).unwrap_or("").trim();
    let count_raw = trimmed.get(split_pos..).unwrap_or("").trim();
    let count = count_raw.parse::<u64>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("folded stack line {line_num} has invalid count '{count_raw}'"),
        )
    })?;
    if count == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("folded stack line {line_num} has zero sample count"),
        ));
    }
    let frames: Vec<String> = stack_raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if frames.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("folded stack line {line_num} has empty stack path"),
        ));
    }
    if frames.len() > FLAMEGRAPH_MAX_DEPTH_CAP * 2 {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("folded stack line {line_num} exceeds max frame depth"),
        ));
    }
    Ok(FoldedStackSample { frames, count })
}

/// Aggregates parsed folded stack samples into a deterministic [`FlamegraphTree`].
///
/// # Errors
///
/// Returns [`XdevError`] if `samples` is empty or total sample counts overflow `u64`.
pub fn aggregate_folded_stacks(samples: &[FoldedStackSample]) -> Result<FlamegraphTree, XdevError> {
    if samples.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "cannot build flamegraph from empty sample set",
        ));
    }
    let mut root = FlamegraphNode {
        name: "all".to_owned(),
        total_samples: 0,
        self_samples: 0,
        children: BTreeMap::new(),
    };
    let mut max_depth_seen = 0usize;

    for sample in samples {
        root.total_samples = root
            .total_samples
            .checked_add(sample.count)
            .ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "flamegraph sample count overflow",
                )
            })?;
        max_depth_seen = max_depth_seen.max(sample.frames.len());
        insert_stack_into_node(&mut root, &sample.frames, sample.count)?;
    }

    Ok(FlamegraphTree {
        total_samples: root.total_samples,
        max_depth_seen,
        root,
    })
}

fn insert_stack_into_node(
    node: &mut FlamegraphNode,
    frames: &[String],
    count: u64,
) -> Result<(), XdevError> {
    let mut current = node;
    for (idx, frame) in frames.iter().enumerate() {
        let child = current
            .children
            .entry(frame.clone())
            .or_insert_with(|| FlamegraphNode {
                name: frame.clone(),
                total_samples: 0,
                self_samples: 0,
                children: BTreeMap::new(),
            });
        child.total_samples = child.total_samples.checked_add(count).ok_or_else(|| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                "flamegraph node sample overflow",
            )
        })?;
        if idx + 1 == frames.len() {
            child.self_samples = child.self_samples.checked_add(count).ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidManifest,
                    "flamegraph self sample overflow",
                )
            })?;
        }
        current = child;
    }
    Ok(())
}

/// Escapes special `XML` characters (`&`, `<`, `>`, `"`, `'`) for safe `SVG` text and attributes.
#[must_use]
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

struct SvgRenderCtx {
    width_px: u32,
    row_height_px: u32,
    height_px: u32,
    max_depth: usize,
    total_samples: u64,
    rects_emitted: usize,
    body: String,
}

/// Renders a pure-Rust static `SVG` `FlameGraph` with zero external script dependencies and
/// strict `XML` escaping.
///
/// # Errors
///
/// Returns [`XdevError`] when `tree` has zero total samples or `config` dimensions are invalid.
pub fn render_flamegraph_svg(
    tree: &FlamegraphTree,
    config: &FlamegraphConfig,
) -> Result<String, XdevError> {
    if tree.total_samples == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "cannot render SVG flamegraph with zero total samples",
        ));
    }
    if config.width_px < 100 || config.row_height_px < 8 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "flamegraph width_px must be >= 100 and row_height_px >= 8",
        ));
    }
    let max_depth = config.max_depth.clamp(1, FLAMEGRAPH_MAX_DEPTH_CAP);
    let levels = tree.max_depth_seen.min(max_depth).saturating_add(1);
    let top_pad = 36u32;
    let bottom_pad = 16u32;
    let level_u32 = u32::try_from(levels).unwrap_or(128);
    let height_px = top_pad
        .saturating_add(level_u32.saturating_mul(config.row_height_px))
        .saturating_add(bottom_pad);

    let mut ctx = SvgRenderCtx {
        width_px: config.width_px,
        row_height_px: config.row_height_px,
        height_px,
        max_depth,
        total_samples: tree.total_samples,
        rects_emitted: 0,
        body: String::new(),
    };
    render_flamegraph_node(&tree.root, 0, 0, &mut ctx)?;

    let title_esc = xml_escape(&config.title);
    let w = config.width_px;
    let h = height_px;
    let header = format!(
        "<?xml version=\"1.0\" standalone=\"no\"?>\n\
<svg version=\"1.1\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\" \
xmlns=\"http://www.w3.org/2000/svg\">\n\
<rect x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\" fill=\"#fffcf5\"/>\n\
<text x=\"12\" y=\"24\" font-family=\"monospace\" font-size=\"15\" font-weight=\"bold\" fill=\"#1f2328\">{title_esc} ({total} samples)</text>\n",
        total = tree.total_samples
    );
    Ok(format!("{header}{}</svg>\n", ctx.body))
}

fn render_flamegraph_node(
    node: &FlamegraphNode,
    depth: usize,
    sample_offset: u64,
    ctx: &mut SvgRenderCtx,
) -> Result<(), XdevError> {
    if depth > ctx.max_depth || ctx.rects_emitted >= FLAMEGRAPH_RENDERED_RECTS_MAX {
        return Ok(());
    }
    emit_flamegraph_rect(node, depth, sample_offset, ctx)?;
    let mut cursor = sample_offset;
    for child in node.children.values() {
        render_flamegraph_node(child, depth + 1, cursor, ctx)?;
        cursor = cursor.saturating_add(child.total_samples);
    }
    Ok(())
}

fn emit_flamegraph_rect(
    node: &FlamegraphNode,
    depth: usize,
    sample_offset: u64,
    ctx: &mut SvgRenderCtx,
) -> Result<(), XdevError> {
    if node.total_samples == 0 {
        return Ok(());
    }
    let scale = 100u128;
    let usable_w = u128::from(ctx.width_px.saturating_sub(20));
    let total = u128::from(ctx.total_samples);
    let x_x100 = 1000u128.saturating_add(
        u128::from(sample_offset)
            .saturating_mul(usable_w)
            .saturating_mul(scale)
            / total,
    );
    let w_x100 = u128::from(node.total_samples)
        .saturating_mul(usable_w)
        .saturating_mul(scale)
        / total;
    if w_x100 < 50 {
        return Ok(());
    }
    ctx.rects_emitted += 1;

    let depth_u32 = u32::try_from(depth).unwrap_or(0);
    let row_h = ctx.row_height_px;
    let y = ctx
        .height_px
        .saturating_sub(16)
        .saturating_sub(depth_u32.saturating_add(1).saturating_mul(row_h));
    let rect_h = row_h.saturating_sub(1);
    let color = flame_color_hex(&node.name);
    let pct_x10 = u128::from(node.total_samples).saturating_mul(1000) / total;
    let pct_whole = pct_x10 / 10;
    let pct_frac = pct_x10 % 10;
    let label_esc = xml_escape(&node.name);
    let x_str = format_x100(x_x100);
    let w_str = format_x100(w_x100);
    let text_x_str = format_x100(x_x100.saturating_add(300));
    let text_y = y.saturating_add(row_h.saturating_sub(5));

    write!(
        ctx.body,
        "<g><title>{label_esc} ({samples} samples, {pct_whole}.{pct_frac}%)</title>\
<rect x=\"{x_str}\" y=\"{y}\" width=\"{w_str}\" height=\"{rect_h}\" fill=\"{color}\" rx=\"2\"/>",
        samples = node.total_samples
    )
    .map_err(|err| XdevError::new(ErrorCode::IoError, err.to_string()))?;
    if w_x100 >= 3200 {
        let short_label = truncate_label(&node.name, 28);
        let short_esc = xml_escape(&short_label);
        write!(
            ctx.body,
            "<text x=\"{text_x_str}\" y=\"{text_y}\" font-family=\"monospace\" font-size=\"11\" fill=\"#1f2328\">{short_esc}</text>"
        )
        .map_err(|err| XdevError::new(ErrorCode::IoError, err.to_string()))?;
    }
    ctx.body.push_str("</g>\n");
    Ok(())
}

fn format_x100(val_x100: u128) -> String {
    let whole = val_x100 / 100;
    let frac = val_x100 % 100;
    format!("{whole}.{frac:02}")
}

fn truncate_label(label: &str, max_chars: usize) -> String {
    let count = label.chars().count();
    if count <= max_chars {
        return label.to_owned();
    }
    let mut out: String = label.chars().take(max_chars.saturating_sub(2)).collect();
    out.push_str("..");
    out
}

fn flame_color_hex(name: &str) -> &'static str {
    const PALETTE: [&str; 8] = [
        "#f9a03f", "#f6bd60", "#f28482", "#f5cac3", "#f7b267", "#f79d65", "#f4845f", "#f27059",
    ];
    let mut hash: u32 = 2_166_136_261;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    let idx = usize::try_from(hash % 8).unwrap_or(0);
    PALETTE.get(idx).copied().unwrap_or("#f9a03f")
}

/// Fault injection mode for `xsim` Stage I zero-proxy network hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum NetworkFaultKind {
    /// Immediately abort the connection before response headers.
    Abort,
    /// Stall until client request timeout.
    Timeout,
    /// Send TCP `RST`.
    Reset,
    /// Inject bounded latency in milliseconds (`1..=600_000`).
    DelayMs(u32),
}

fn serialize_headers<S: serde::Serializer>(
    headers: &BTreeMap<String, String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(headers.iter().map(|(name, value)| {
        let safe = if redact_sensitive_text(name) == REDACTED_PLACEHOLDER {
            REDACTED_PLACEHOLDER.to_owned()
        } else {
            redact_sensitive_text(value)
        };
        (name, safe)
    }))
}

/// Declarative zero-proxy network mock / fault rule.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NetworkMockRule {
    /// Stable rule identifier.
    pub id: String,
    /// Match pattern (URL prefix, exact URL, or wildcard `*`).
    pub url_pattern: String,
    /// Optional uppercase HTTP method filter (`GET`, `POST`, etc.).
    #[serde(default)]
    pub method: Option<String>,
    /// Optional injected network fault.
    #[serde(default)]
    pub fault: Option<NetworkFaultKind>,
    /// Optional mocked HTTP status code (`100..=599`).
    #[serde(default)]
    pub status_code: Option<u16>,
    /// Deterministic response headers (`BTreeMap`).
    #[serde(default)]
    #[serde(serialize_with = "serialize_headers")]
    pub response_headers: BTreeMap<String, String>,
    /// Optional inline mocked response body.
    #[serde(default)]
    pub response_body: Option<String>,
}

impl fmt::Debug for NetworkMockRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkMockRule")
            .field("response_headers", &RedactedSecret)
            .finish_non_exhaustive()
    }
}

/// Zero-proxy network capture and mocking hook configuration.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NetworkCaptureConfig {
    /// Target simulator UDID.
    pub device_udid: String,
    /// Optional app bundle identifier.
    pub bundle_id: Option<String>,
    /// Strictly loopback IPC host (`127.0.0.1`), enforcing zero external proxy.
    pub listen_host: String,
    /// Optional capture file path inside [`SafeOutputRoot`].
    pub capture_output_path: Option<PathBuf>,
    /// Maximum capture bytes (`1..=512 MiB`).
    pub max_capture_bytes: u64,
    /// Redact `Authorization`, `Cookie`, and `Set-Cookie` headers in captures.
    pub redact_auth_headers: bool,
    /// Ordered mock and fault rules.
    pub mock_rules: Vec<NetworkMockRule>,
}

/// Validates a single [`NetworkMockRule`].
///
/// # Errors
///
/// Returns [`XdevError`] when fields are empty, contain control characters, use invalid HTTP
/// methods/status codes, specify `DelayMs(0)`, or combine terminal faults with HTTP status overrides.
pub fn validate_network_mock_rule(rule: &NetworkMockRule) -> Result<(), XdevError> {
    validate_non_empty_no_ctrl("rule.id", &rule.id)?;
    validate_non_empty_no_ctrl("rule.url_pattern", &rule.url_pattern)?;
    validate_network_rule_method_and_fault(rule)?;
    validate_network_rule_response(rule)
}

fn validate_network_rule_method_and_fault(rule: &NetworkMockRule) -> Result<(), XdevError> {
    if let Some(method) = &rule.method
        && !matches!(
            method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
        )
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "unsupported HTTP method '{method}' in network mock rule '{}'",
                rule.id
            ),
        ));
    }
    if let Some(NetworkFaultKind::DelayMs(ms)) = rule.fault
        && (ms == 0 || ms > 600_000)
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("delay_ms {ms} must be in 1..=600000 in rule '{}'", rule.id),
        ));
    }
    if rule.fault.is_none() && rule.status_code.is_none() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "network mock rule '{}' must specify either fault or status_code",
                rule.id
            ),
        ));
    }
    if matches!(
        rule.fault,
        Some(NetworkFaultKind::Abort | NetworkFaultKind::Timeout | NetworkFaultKind::Reset)
    ) && (rule.status_code.is_some() || rule.response_body.is_some())
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "rule '{}' cannot combine abort/timeout/reset fault with HTTP response status/body",
                rule.id
            ),
        ));
    }
    Ok(())
}

fn validate_network_rule_response(rule: &NetworkMockRule) -> Result<(), XdevError> {
    if let Some(status) = rule.status_code
        && !(100..=599).contains(&status)
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid HTTP status_code {status} in rule '{}'", rule.id),
        ));
    }
    for (k, v) in &rule.response_headers {
        validate_non_empty_no_ctrl("header name", k)?;
        validate_non_empty_no_ctrl("header value", v)?;
    }
    if let Some(body) = &rule.response_body
        && body.len() > NETWORK_RESPONSE_BODY_BYTES_MAX
    {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(
                "response_body in rule '{}' exceeds {NETWORK_RESPONSE_BODY_BYTES_MAX} bytes",
                rule.id
            ),
        ));
    }
    Ok(())
}

/// Validates a complete [`NetworkCaptureConfig`], enforcing loopback-only binding, bounded
/// capture sizes, rule limits, and unique rule IDs.
///
/// # Errors
///
/// Returns [`XdevError`] if any constraint or mock rule validation fails.
pub fn validate_network_capture_config(cfg: &NetworkCaptureConfig) -> Result<(), XdevError> {
    validate_non_empty_no_ctrl("device_udid", &cfg.device_udid)?;
    if let Some(bid) = &cfg.bundle_id {
        validate_non_empty_no_ctrl("bundle_id", bid)?;
    }
    validate_loopback_host(&cfg.listen_host)?;
    if cfg.max_capture_bytes == 0 || cfg.max_capture_bytes > NETWORK_CAPTURE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "max_capture_bytes {} must be in 1..={NETWORK_CAPTURE_BYTES_MAX}",
                cfg.max_capture_bytes
            ),
        ));
    }
    if cfg.mock_rules.len() > NETWORK_RULES_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("mock_rules count exceeds cap of {NETWORK_RULES_MAX}"),
        ));
    }
    let mut seen_ids = BTreeSet::new();
    for rule in &cfg.mock_rules {
        validate_network_mock_rule(rule)?;
        if !seen_ids.insert(rule.id.as_str()) {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("duplicate network mock rule id '{}'", rule.id),
            ));
        }
    }
    Ok(())
}

/// Validates and serializes [`NetworkCaptureConfig`] into deterministic pretty JSON.
///
/// # Errors
///
/// Returns [`XdevError`] when validation or JSON serialization fails.
pub fn serialize_network_capture_config_json(
    cfg: &NetworkCaptureConfig,
) -> Result<String, XdevError> {
    validate_network_capture_config(cfg)?;
    // Only the private hook input needs the original headers. Reports use redacted serde output.
    let mut wire = serde_json::to_value(cfg)
        .map_err(|err| XdevError::new(ErrorCode::IoError, err.to_string()))?;
    if let Some(rules) = wire
        .get_mut("mock_rules")
        .and_then(serde_json::Value::as_array_mut)
    {
        for (item, rule) in rules.iter_mut().zip(&cfg.mock_rules) {
            if let Some(headers) = item.get_mut("response_headers") {
                *headers = serde_json::json!(rule.response_headers);
            }
        }
    }
    serde_json::to_string_pretty(&wire).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed serializing network capture config: {err}"),
        )
    })
}

/// Builds the `simctl` hook argument list for a validated [`NetworkCaptureConfig`].
///
/// # Errors
///
/// Returns [`XdevError`] if validation fails.
pub fn build_network_hook_argv(
    cfg: &NetworkCaptureConfig,
    config_json_path: &Path,
) -> Result<Vec<String>, XdevError> {
    validate_network_capture_config(cfg)?;
    let mut argv = vec![
        "spawn".to_owned(),
        cfg.device_udid.clone(),
        "network-hook".to_owned(),
        "--config".to_owned(),
        config_json_path.to_string_lossy().into_owned(),
    ];
    if let Some(bid) = &cfg.bundle_id {
        argv.push("--bundle-id".to_owned());
        argv.push(bid.clone());
    }
    Ok(argv)
}

// ============================================================================
// 5. Experimental no-xcode (sdk-free) Link-Stub Mode
// ============================================================================

/// Darwin SDK provisioning mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkMode {
    /// Full Darwin SDK extracted from user-provided `Xcode.xip` / `Xcode.app`.
    Full,
    /// Experimental `no-xcode` (`sdk-free`) link-stub mode using user-supplied local `.tbd` stubs.
    NoXcodeExperimental,
}

/// Provenance recorded for user-supplied local `.tbd` stubs in `no-xcode` mode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoXcodeStubSource {
    /// Stubs cut locally by the user from a connected physical iOS device.
    ConnectedDevice {
        /// Optional device UDID.
        udid: Option<String>,
    },
    /// Stubs cut locally by the user from Apple's public iOS update archive.
    LocalPublicIosUpdate {
        /// User-supplied local `.tbd` directory path (never downloaded or redistributed by `xdev`).
        source_dir: PathBuf,
        /// Optional iOS version string.
        ios_version: Option<String>,
        /// Optional Apple iOS build identifier (for example `"24A446"`).
        build_id: Option<String>,
    },
}

/// One export section inside a parsed Apple `TBD` v4 stub file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TbdV4ExportGroup {
    /// Target triples covered by this export group.
    pub targets: Vec<String>,
    /// Exported C/Swift symbols.
    pub symbols: Vec<String>,
    /// Exported Objective-C classes.
    pub objc_classes: Vec<String>,
    /// Exported Objective-C ivars.
    pub objc_ivars: Vec<String>,
    /// Re-exported libraries.
    pub reexports: Vec<String>,
}

/// Parsed pure-Rust representation of an Apple `TBD` v4 (`.tbd`) link-stub file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TbdV4Stub {
    /// `tbd-version` field (strictly `4`).
    pub tbd_version: u32,
    /// Top-level `targets` list (for example `arm64-ios`, `arm64e-ios`).
    pub targets: Vec<String>,
    /// Mach-O `install-name` path inside the iOS runtime.
    pub install_name: String,
    /// Optional `current-version`.
    pub current_version: Option<String>,
    /// Optional `compatibility-version`.
    pub compatibility_version: Option<String>,
    /// Parsed `exports` sections.
    pub exports: Vec<TbdV4ExportGroup>,
}

/// Single validated `.tbd` entry linked read-only inside [`SafeOutputRoot`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NoXcodeStubEntry {
    /// Mach-O `install-name` declared by the `.tbd` stub.
    pub install_name: String,
    /// Relative path inside the `no-xcode` `iPhoneOS.sdk` layout.
    pub relative_sdk_path: PathBuf,
    /// Contained symlink path inside [`SafeOutputRoot`].
    pub linked_sdk_path: PathBuf,
    /// User-supplied read-only source `.tbd` path.
    pub source_tbd_path: PathBuf,
    /// Validated `tbd-version` (`4`).
    pub tbd_version: u32,
    /// Top-level `TBD` targets.
    pub targets: Vec<String>,
    /// Total exported symbols across export groups.
    pub symbol_count: usize,
    /// Total exported Objective-C classes across export groups.
    pub objc_class_count: usize,
}

/// Deterministic manifest emitted inside [`SafeOutputRoot`] by `no-xcode` workspace preparation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NoXcodeManifest {
    /// Manifest schema version (`1`).
    pub schema_version: u32,
    /// Active SDK mode (`no_xcode_experimental`).
    pub sdk_mode: SdkMode,
    /// Declared user-supplied stub origin.
    pub stub_source: NoXcodeStubSource,
    /// Generated read-only symlink sysroot path inside [`SafeOutputRoot`].
    pub sysroot_dir: PathBuf,
    /// Optional target iOS version.
    pub ios_version: Option<String>,
    /// Optional target iOS build ID.
    pub build_id: Option<String>,
    /// Validated stubs linked into `sysroot_dir`.
    pub stubs: Vec<NoXcodeStubEntry>,
    /// Core system frameworks supported by the experimental `no-xcode` stub surface.
    pub supported_core_frameworks: Vec<String>,
    /// Features explicitly blocked in `no-xcode` mode (extensions, widgets, `macOS` targets).
    pub unsupported_boundaries: Vec<String>,
}

/// Canonical core iOS frameworks supported by experimental `no-xcode` mode.
pub const NO_XCODE_CORE_FRAMEWORKS: [&str; 12] = [
    "CoreFoundation",
    "CoreGraphics",
    "CoreTransferable",
    "DeveloperToolsSupport",
    "Foundation",
    "QuartzCore",
    "SwiftUI",
    "SwiftUICore",
    "UIKit",
    "UIKitCore",
    "UserNotifications",
    "Combine",
];

/// Parses and validates an Apple `TBD` v4 (`.tbd`) stub text document in pure Rust.
///
/// # Errors
///
/// Returns [`XdevError`] if input exceeds [`TBD_BYTES_MAX`], lacks `--- !tapi-tbd`, specifies a
/// `tbd-version` other than `4`, or omits `targets` / `install-name`.
pub fn parse_tbd_v4(raw: &str) -> Result<TbdV4Stub, XdevError> {
    if raw.len() > TBD_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!(".tbd stub exceeds {TBD_BYTES_MAX} bytes"),
        ));
    }
    let mut lines = raw.lines().peekable();
    let header_ok = lines
        .by_ref()
        .find(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
        .is_some_and(|first| first.trim().starts_with("--- !tapi-tbd"));
    if !header_ok {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "invalid .tbd stub: expected `--- !tapi-tbd` header",
        ));
    }

    let mut parser = TbdParserState::default();
    parser.parse_lines(lines)?;
    parser.finish()
}

#[derive(Default)]
struct TbdParserState {
    tbd_version: Option<u32>,
    targets: Vec<String>,
    install_name: Option<String>,
    current_version: Option<String>,
    compatibility_version: Option<String>,
    exports: Vec<TbdV4ExportGroup>,
    in_exports: bool,
    active_list: Option<TbdListTarget>,
    current_export: Option<TbdV4ExportGroup>,
}

#[derive(Clone, Copy)]
enum TbdListTarget {
    TopTargets,
    ExportTargets,
    ExportSymbols,
    ExportObjcClasses,
    ExportObjcIvars,
    ExportReexports,
}

impl TbdParserState {
    fn parse_lines<'a>(&mut self, lines: impl Iterator<Item = &'a str>) -> Result<(), XdevError> {
        for raw_line in lines {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "..." || trimmed == "---" {
                break;
            }
            if let Some(after_dash) = trimmed.strip_prefix("- ") {
                self.handle_dash_line(after_dash.trim(), raw_line);
                continue;
            }
            if trimmed.starts_with('[') || trimmed.ends_with(']') && !trimmed.contains(':') {
                self.append_continuation_items(trimmed);
                continue;
            }
            self.handle_kv_line(trimmed, raw_line)?;
        }
        Ok(())
    }

    fn handle_dash_line(&mut self, item: &str, raw_line: &str) {
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        if self.in_exports && indent <= 4 && item.contains(':') {
            self.flush_export();
            self.current_export = Some(empty_export_group());
            self.handle_export_kv(item);
            return;
        }
        if let Some(target) = self.active_list {
            let cleaned = strip_tbd_quotes(item.trim_end_matches(','));
            if !cleaned.is_empty() {
                self.push_list_item(target, cleaned);
            }
        }
    }

    fn handle_kv_line(&mut self, trimmed: &str, raw_line: &str) -> Result<(), XdevError> {
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        if self.in_exports && indent >= 2 && self.current_export.is_some() {
            self.handle_export_kv(trimmed);
            return Ok(());
        }
        self.flush_export();
        self.in_exports = false;
        self.active_list = None;
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            return Ok(());
        };
        let val = raw_val.trim();
        match key.trim() {
            "tbd-version" => {
                let parsed = val.parse::<u32>().map_err(|_| {
                    XdevError::new(
                        ErrorCode::InvalidManifest,
                        format!("invalid tbd-version '{val}'"),
                    )
                })?;
                self.tbd_version = Some(parsed);
            }
            "targets" => {
                self.targets.extend(parse_tbd_inline_list(val));
                if !val.ends_with(']') {
                    self.active_list = Some(TbdListTarget::TopTargets);
                }
            }
            "install-name" => {
                let cleaned = strip_tbd_quotes(val);
                if !cleaned.is_empty() {
                    self.install_name = Some(cleaned);
                }
            }
            "current-version" => self.current_version = Some(strip_tbd_quotes(val)),
            "compatibility-version" => self.compatibility_version = Some(strip_tbd_quotes(val)),
            "exports" => self.in_exports = true,
            _ => {}
        }
        Ok(())
    }

    fn handle_export_kv(&mut self, trimmed: &str) {
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        let val = raw_val.trim();
        let target = match key.trim() {
            "targets" => TbdListTarget::ExportTargets,
            "symbols" => TbdListTarget::ExportSymbols,
            "objc-classes" => TbdListTarget::ExportObjcClasses,
            "objc-ivars" => TbdListTarget::ExportObjcIvars,
            "reexports" | "re-exports" => TbdListTarget::ExportReexports,
            _ => {
                self.active_list = None;
                return;
            }
        };
        for item in parse_tbd_inline_list(val) {
            self.push_list_item(target, item);
        }
        self.active_list = if val.ends_with(']') {
            None
        } else {
            Some(target)
        };
    }

    fn append_continuation_items(&mut self, trimmed: &str) {
        let Some(target) = self.active_list else {
            return;
        };
        for item in parse_tbd_inline_list(trimmed) {
            self.push_list_item(target, item);
        }
        if trimmed.ends_with(']') {
            self.active_list = None;
        }
    }

    fn push_list_item(&mut self, target: TbdListTarget, item: String) {
        match target {
            TbdListTarget::TopTargets => self.targets.push(item),
            TbdListTarget::ExportTargets => {
                if let Some(exp) = &mut self.current_export {
                    exp.targets.push(item);
                }
            }
            TbdListTarget::ExportSymbols => {
                if let Some(exp) = &mut self.current_export {
                    exp.symbols.push(item);
                }
            }
            TbdListTarget::ExportObjcClasses => {
                if let Some(exp) = &mut self.current_export {
                    exp.objc_classes.push(item);
                }
            }
            TbdListTarget::ExportObjcIvars => {
                if let Some(exp) = &mut self.current_export {
                    exp.objc_ivars.push(item);
                }
            }
            TbdListTarget::ExportReexports => {
                if let Some(exp) = &mut self.current_export {
                    exp.reexports.push(item);
                }
            }
        }
    }

    fn flush_export(&mut self) {
        if let Some(exp) = self.current_export.take() {
            self.exports.push(exp);
        }
    }

    fn finish(mut self) -> Result<TbdV4Stub, XdevError> {
        self.flush_export();
        let tbd_version = self.tbd_version.ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, ".tbd stub missing tbd-version")
        })?;
        if tbd_version != 4 {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unsupported .tbd version {tbd_version} (expected tbd-version: 4)"),
            ));
        }
        let install_name = self.install_name.ok_or_else(|| {
            XdevError::new(ErrorCode::InvalidManifest, ".tbd stub missing install-name")
        })?;
        if self.targets.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(".tbd stub '{install_name}' has empty targets list"),
            ));
        }
        Ok(TbdV4Stub {
            tbd_version,
            targets: self.targets,
            install_name,
            current_version: self.current_version,
            compatibility_version: self.compatibility_version,
            exports: self.exports,
        })
    }
}

fn empty_export_group() -> TbdV4ExportGroup {
    TbdV4ExportGroup {
        targets: Vec::new(),
        symbols: Vec::new(),
        objc_classes: Vec::new(),
        objc_ivars: Vec::new(),
        reexports: Vec::new(),
    }
}

fn strip_tbd_quotes(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        trimmed
            .get(1..trimmed.len() - 1)
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_tbd_inline_list(raw: &str) -> Vec<String> {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(strip_tbd_quotes)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Maps a Mach-O `install-name` from a `.tbd` stub to its relative `iPhoneOS.sdk` layout path.
///
/// # Errors
///
/// Returns [`XdevError`] when `install_name` is empty, escapes with `..`, or is not a valid
/// `/usr/lib/...` or `/System/Library/Frameworks/...` path.
pub fn map_tbd_install_name_to_sdk_rel_path(install_name: &str) -> Result<PathBuf, XdevError> {
    validate_non_empty_no_ctrl("install-name", install_name)?;
    if install_name.contains("..") {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("refusing traversal in .tbd install-name '{install_name}'"),
        ));
    }
    if let Some(after_fw) = install_name.strip_prefix("/System/Library/Frameworks/") {
        let mut parts = after_fw.split('/');
        let fw_dir = parts.next().unwrap_or("");
        let fw_stem = fw_dir.strip_suffix(".framework").unwrap_or(fw_dir);
        if fw_stem.is_empty() {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid framework install-name '{install_name}'"),
            ));
        }
        return Ok(PathBuf::from(format!(
            "System/Library/Frameworks/{fw_stem}.framework/{fw_stem}.tbd"
        )));
    }
    if let Some(after_swift) = install_name.strip_prefix("/usr/lib/swift/") {
        let stem = after_swift.strip_suffix(".dylib").unwrap_or(after_swift);
        if stem.is_empty() || stem.contains('/') {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid swift dylib install-name '{install_name}'"),
            ));
        }
        return Ok(PathBuf::from(format!("usr/lib/swift/{stem}.tbd")));
    }
    if let Some(after_lib) = install_name.strip_prefix("/usr/lib/") {
        let normalized = match after_lib {
            "libSystem.B.dylib" => "libSystem",
            "libobjc.A.dylib" => "libobjc",
            "libc++.1.dylib" => "libc++",
            other => other.strip_suffix(".dylib").unwrap_or(other),
        };
        if normalized.is_empty() || normalized.contains('/') {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("invalid /usr/lib install-name '{install_name}'"),
            ));
        }
        return Ok(PathBuf::from(format!("usr/lib/{normalized}.tbd")));
    }
    Err(XdevError::new(
        ErrorCode::InvalidManifest,
        format!("unsupported .tbd install-name '{install_name}' for no-xcode SDK layout"),
    ))
}

/// Validates requested capabilities and system frameworks against the experimental `no-xcode`
/// feature boundary (explicitly blocking app extensions, widgets, `macOS` targets, and
/// unstubbed system frameworks).
///
/// # Errors
///
/// Returns [`XdevError`] when an unsupported feature or missing framework stub is requested.
pub fn validate_no_xcode_feature_boundary(
    requested_features: &[String],
    requested_frameworks: &[String],
    present_frameworks: &BTreeSet<String>,
) -> Result<(), XdevError> {
    for feat in requested_features {
        let norm = feat.trim().to_ascii_lowercase();
        if matches!(
            norm.as_str(),
            "extension"
                | "extensions"
                | "app-extension"
                | "app-extensions"
                | "app_extensions"
                | "widget"
                | "widgets"
                | "widgetkit"
                | "macos"
        ) {
            return Err(XdevError::new(
                ErrorCode::StageUnimplemented,
                format!("feature '{feat}' is not supported in experimental no-xcode mode"),
            )
            .with_hint(
                "app extensions, widgets, and macOS targets require `SdkMode::Full` with a local Xcode Darwin SDK",
            ));
        }
    }
    for fw in requested_frameworks {
        let trimmed = fw.trim();
        let is_core = NO_XCODE_CORE_FRAMEWORKS
            .iter()
            .any(|core| core.eq_ignore_ascii_case(trimmed));
        let has_stub = present_frameworks
            .iter()
            .any(|p| p.eq_ignore_ascii_case(trimmed));
        if !is_core || !has_stub {
            return Err(XdevError::new(
                ErrorCode::StageUnimplemented,
                format!(
                    "system framework '{trimmed}' is unavailable in experimental no-xcode stub workspace"
                ),
            )
            .with_hint(
                "provide a local TBD v4 stub for core frameworks or switch to `SdkMode::Full` (Xcode Darwin SDK)",
            ));
        }
    }
    Ok(())
}

// ============================================================================
// 6. CLI Option Models for `xdev debug <subcommand>`
// ============================================================================

/// Selected target class for `xdev debug lldb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugTargetKind {
    /// USB-attached physical device (`usbmuxd`).
    Usb,
    /// Wireless iOS `>= 27` physical device over `Tailnet`.
    Tailnet,
    /// Local `xsim` or Apple simulator `GDB` stub over loopback.
    Simulator,
}

/// Selected stub provenance mode for `xdev debug no-xcode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoXcodeSourceKind {
    /// Cut/validated from user-supplied stubs extracted from a connected device.
    ConnectedDevice,
    /// Cut/validated from user-supplied local public iOS update stubs.
    LocalPublicIosUpdate,
}

/// Parsed CLI options for `xdev debug lldb`.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugLldbOptions {
    /// Local attach or simulator server command.
    pub action: LldbAction,
    /// Simulator instruction set, defaulting to `x86_64`.
    pub arch: Option<SimArch>,
    /// Optional packet cap for the simulator listener.
    pub max_packets: Option<u64>,
    /// Optional script destination relative to the build root.
    pub script_out: Option<PathBuf>,
    /// Explicit local debugger executable.
    pub lldb: Option<PathBuf>,
    /// Project root directory used to resolve default `.xdev/build/`.
    pub project_dir: PathBuf,
    /// Optional explicit build root override.
    pub build_dir: Option<PathBuf>,
    /// Selected attach target kind.
    pub target_kind: DebugTargetKind,
    /// Device or simulator UDID.
    pub device: Option<String>,
    /// Target application bundle identifier.
    pub bundle_id: Option<String>,
    /// `Tailnet` IP or hostname (when `target_kind == Tailnet`).
    pub tailnet_host: Option<String>,
    /// Device iOS version string (required for `Tailnet` iOS `>= 27` validation).
    pub ios_version: Option<String>,
    /// Optional explicit pairing record plist path.
    pub pairing_record: Option<PathBuf>,
    /// Loopback `GDB` stub host for simulator attaches.
    pub gdb_host: String,
    /// Port for `debugserver` forwarder or simulator `GDB` stub.
    pub port: u16,
    /// Local `MachO` executable path.
    pub local_executable: Option<PathBuf>,
    /// Remote on-device executable path.
    pub remote_executable: Option<String>,
    /// Optional PID to attach.
    pub pid: Option<u32>,
    /// Optional iOS symbol `SysRoot` directory.
    pub sysroot: Option<PathBuf>,
    /// Optional Darwin SDK path (`target.sdk-path`).
    pub sdk_path: Option<PathBuf>,
    /// Optional explicit private `libpython` `PYTHONHOME`.
    pub python_home: Option<PathBuf>,
    /// Additional `LLDB` commands appended to the init script.
    #[serde(serialize_with = "serialize_commands")]
    pub extra_commands: Vec<String>,
    /// Whether to pass `--batch` to `LLDB`.
    pub batch_mode: bool,
    /// Plan only without executing `LLDB`.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

impl DebugLldbOptions {
    /// Checks simulator-only arguments before planning or invoking tools.
    ///
    /// # Errors
    ///
    /// Reports incompatible actions, selectors, or target kinds.
    pub fn validate_debugserver_options(&self) -> Result<(), XdevError> {
        let invalid = |msg| XdevError::new(ErrorCode::InvalidArgument, msg);
        if self.target_kind != DebugTargetKind::Simulator {
            if self.action != LldbAction::Attach
                || self.arch.is_some()
                || self.max_packets.is_some()
                || self.script_out.is_some()
            {
                return Err(invalid("debugserver options require --target simulator"));
            }
            return Ok(());
        }
        if self.pid.is_some() && self.bundle_id.is_some() {
            return Err(invalid(
                "--bundle-id and --pid are mutually exclusive on a simulator",
            ));
        }
        if self.arch == Some(SimArch::Universal) || self.pid == Some(0) {
            return Err(invalid(
                "expected --arch x86_64 or arm64 and a positive --pid",
            ));
        }
        if self.action == LldbAction::LldbConfig && (self.pid.is_some() || self.bundle_id.is_some())
        {
            return Err(invalid("lldb-config does not accept --pid or --bundle-id"));
        }
        if self.script_out.is_some() && self.action != LldbAction::LldbConfig {
            return Err(invalid("--out requires --action lldb-config"));
        }
        if self.max_packets.is_some() && self.action != LldbAction::Serve {
            return Err(invalid("--max-packets requires --action serve"));
        }
        Ok(())
    }
}

impl fmt::Debug for DebugLldbOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DebugLldbOptions")
            .field("extra_commands", &RedactedSecret)
            .finish_non_exhaustive()
    }
}

/// Parsed CLI options for `xdev debug tailnet`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugTailnetOptions {
    /// Optional `.app` or `.ipa` artifact path to install over `Tailnet`.
    pub artifact: Option<PathBuf>,
    /// Target device `Tailnet` IP or hostname.
    pub tailnet_host: String,
    /// Device iOS version (must satisfy `>= 27`).
    pub ios_version: String,
    /// Optional device UDID.
    pub udid: Option<String>,
    /// `RemotePairing` TCP port (default `49152`).
    pub port: u16,
    /// Optional explicit pairing record path.
    pub pairing_record: Option<PathBuf>,
    /// Optional bundle identifier to launch after install.
    pub bundle_id: Option<String>,
    /// Plan and validate only without running external tools.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed CLI options for `xdev debug symbolicate`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugSymbolicateOptions {
    /// Path to `.ips` or `.crash` crash report file.
    pub report_path: PathBuf,
    /// Local `MachO` or `dSYM` `DWARF` binaries for UUID matching.
    pub binaries: Vec<PathBuf>,
    /// Optional explicit `llvm-symbolizer` executable override.
    pub llvm_symbolizer: Option<PathBuf>,
    /// Plan and parse without invoking `llvm-symbolizer`.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed CLI options for `xdev debug inspector`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugInspectorOptions {
    /// Operation and its required input.
    pub action: WebInspectorAction,
    /// Optional page identifier.
    pub target_id: Option<String>,
    /// Explicit Unix socket path.
    pub socket: Option<String>,
    /// Explicit loopback address, including any legacy port override.
    pub addr: Option<String>,
    /// Selected `WebKit` / `WKWebView` / React Native target.
    pub target_kind: WebInspectorTargetKind,
    /// Target simulator UDID.
    pub device_udid: String,
    /// Optional bundle identifier.
    pub bundle_id: Option<String>,
    /// Loopback `DevTools` port.
    pub port: u16,
    /// Plan only without invoking `simctl`.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed CLI options for `xdev debug profile`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugProfileOptions {
    /// Project root directory.
    pub project_dir: PathBuf,
    /// Optional explicit build root override.
    pub build_dir: Option<PathBuf>,
    /// Optional pre-captured folded stack file to convert directly to SVG.
    pub input_folded: Option<PathBuf>,
    /// Target simulator UDID for guest `perf_event_open` sampling.
    pub device_udid: Option<String>,
    /// Optional bundle identifier.
    pub bundle_id: Option<String>,
    /// Sampling rate in Hz.
    pub sample_hz: u32,
    /// Capture duration in seconds.
    pub duration_secs: u16,
    /// Maximum rendered stack depth.
    pub max_depth: usize,
    /// SVG flamegraph title.
    pub title: String,
    /// Output SVG path relative to or contained inside build root.
    pub svg_out: PathBuf,
    /// Plan only without executing `simctl` or writing SVG.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed CLI options for `xdev debug network`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugNetworkOptions {
    /// Project root directory.
    pub project_dir: PathBuf,
    /// Optional explicit build root override.
    pub build_dir: Option<PathBuf>,
    /// Target simulator UDID.
    pub device_udid: String,
    /// Optional bundle identifier.
    pub bundle_id: Option<String>,
    /// Optional capture artifact path inside [`SafeOutputRoot`].
    pub capture_out: Option<PathBuf>,
    /// Capture size ceiling in bytes.
    pub max_capture_bytes: u64,
    /// Redact `Authorization`, `Cookie`, and `Set-Cookie` headers.
    pub redact_auth_headers: bool,
    /// Inline CLI mock/fault rules.
    pub mock_rules: Vec<NetworkMockRule>,
    /// Optional JSON file containing additional [`NetworkMockRule`] entries.
    pub rules_file: Option<PathBuf>,
    /// Plan and validate only without writing files or invoking `simctl`.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed CLI options for `xdev debug no-xcode`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DebugNoXcodeOptions {
    /// Project root directory.
    pub project_dir: PathBuf,
    /// Optional explicit build root override.
    pub build_dir: Option<PathBuf>,
    /// Stub source kind (`ConnectedDevice` or `LocalPublicIosUpdate`).
    pub source_kind: NoXcodeSourceKind,
    /// User-supplied local `.tbd` stub directory.
    pub stubs_dir: Option<PathBuf>,
    /// Optional device UDID (when `ConnectedDevice`).
    pub device_udid: Option<String>,
    /// Optional target iOS version string.
    pub ios_version: Option<String>,
    /// Optional iOS build identifier.
    pub build_id: Option<String>,
    /// Requested project features checked against `no-xcode` boundaries.
    pub requested_features: Vec<String>,
    /// Requested system frameworks checked against `no-xcode` boundaries.
    pub requested_frameworks: Vec<String>,
    /// Plan and validate without creating symlinks/manifest on disk.
    pub dry_run: bool,
    /// Human or JSON output mode.
    pub output_format: OutputFormat,
}

/// Parsed `xdev debug <subcommand>` action.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "subcommand", rename_all = "snake_case")]
pub enum DebugCommand {
    /// Attach or plan managed `LLDB` with isolated private `libpython`.
    Lldb(Box<DebugLldbOptions>),
    /// Deploy/verify over iOS `>= 27` `Tailnet` `RemotePairing` with redacted pairing metadata.
    Tailnet(DebugTailnetOptions),
    /// Symbolicate `.ips` or legacy `.crash` reports locally.
    Symbolicate(DebugSymbolicateOptions),
    /// Run or plan a Web Inspector request.
    Inspector(DebugInspectorOptions),
    /// Run guest `perf_event_open` profiler hook or convert folded stacks to SVG `FlameGraph`.
    Profile(DebugProfileOptions),
    /// Validate and launch zero-proxy network capture/mocking hooks.
    Network(DebugNetworkOptions),
    /// Prepare and validate an experimental `no-xcode` (`sdk-free`) link-stub workspace.
    NoXcode(DebugNoXcodeOptions),
}

impl DebugCommand {
    /// Returns the configured output format (`Human` or `Json`) for this debug command.
    #[must_use]
    pub const fn output_format(&self) -> OutputFormat {
        match self {
            Self::Lldb(o) => o.output_format,
            Self::Tailnet(o) => o.output_format,
            Self::Symbolicate(o) => o.output_format,
            Self::Inspector(o) => o.output_format,
            Self::Profile(o) => o.output_format,
            Self::Network(o) => o.output_format,
            Self::NoXcode(o) => o.output_format,
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn private_python_isolates_env_and_generates_lldb_scripts_per_target() {
        let py = PrivatePythonRuntime::new(
            PathBuf::from("/opt/xdev/python-3.12"),
            Some("libpython3.12.so.1.0".to_owned()),
            Some("3.12".to_owned()),
        )
        .unwrap();
        let env = py.isolated_env(Some("/usr/local/lib"));
        assert_eq!(
            env.get("PYTHONHOME").map(String::as_str),
            Some("/opt/xdev/python-3.12")
        );
        assert_eq!(
            env.get("LD_LIBRARY_PATH").map(String::as_str),
            Some("/opt/xdev/python-3.12/lib:/usr/local/lib")
        );
        assert_eq!(env.get("PYTHONNOUSERSITE").map(String::as_str), Some("1"));

        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join(".xdev/build")).unwrap();
        let target = LldbAttachTarget::UsbPhysical {
            udid: Some("00008130-001".to_owned()),
            bundle_id: "com.stackflip.demo".to_owned(),
            local_executable: dir.path().join("Demo.app/Demo"),
            remote_executable: Some("/private/var/containers/Bundle/Demo.app/Demo".to_owned()),
            forward_port: 49200,
        };
        let opts = LldbScriptOptions {
            sysroot: Some(dir.path().join("Symbols")),
            sdk_path: Some(dir.path().join("iPhoneOS.sdk")),
            pid: Some(4242),
            memory_module_load_level: "minimal".to_owned(),
            extra_commands: vec!["breakpoint set -n main".to_owned()],
            batch_mode: true,
        };
        let cmds = generate_lldb_init_commands(&target, &opts).unwrap();
        let script = render_lldb_init_script(&cmds);
        assert!(script.contains("platform select remote-ios --sysroot"));
        assert!(script.contains("process connect connect://127.0.0.1:49200"));
        assert!(script.contains("process attach --pid 4242"));
        assert!(script.contains("breakpoint set -n main"));

        let out_script =
            write_lldb_init_script(&root, Path::new("debug/init.lldb"), &script).unwrap();
        assert!(out_script.starts_with(root.path()));

        // Simulator target rejects non-loopback host.
        let bad_sim = LldbAttachTarget::SimulatorGdbStub {
            device_udid: "SIM-1".to_owned(),
            bundle_id: None,
            gdb_host: "10.0.0.5".to_owned(),
            gdb_port: 1234,
            local_executable: None,
        };
        assert_eq!(
            validate_lldb_target(&bad_sim).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn enforces_ios27_tailnet_gate_and_redacts_secrets() {
        let err_26 = validate_tailnet_ios_version("26.5").unwrap_err();
        assert_eq!(err_26.code(), ErrorCode::InvalidArgument);
        assert!(err_26.message().contains("iOS >= 27"));
        assert!(err_26.hint().unwrap().contains("USB"));

        let ok_27 = validate_tailnet_ios_version("27.0.1").unwrap();
        assert_eq!(ok_27.major, 27);
        assert_eq!(ok_27.patch, 1);

        let rec = TailnetDeviceRecord {
            udid: Some("00008130-ABCD".to_owned()),
            tailnet_host: "100.64.0.10".to_owned(),
            ios_version: "27.0.1".to_owned(),
            remote_pairing_port: 49152,
            transport: DeviceTransport::TailnetWireless,
            pairing_record_path: PathBuf::from("/secure/remote_00008130-ABCD.plist"),
            pairing_record_mode_octal: Some("0600".to_owned()),
            pairing_credentials: RedactedSecret,
        };
        let json = serde_json::to_string(&rec).unwrap();
        assert!(json.contains("[REDACTED]"));
        assert_eq!(
            redact_sensitive_text("ok line\nprivateKey=SUPERSECRET123\nsafe line"),
            "ok line\n[REDACTED]\nsafe line"
        );
    }

    #[test]
    fn parses_ips_and_legacy_crash_and_computes_aslr_slide() {
        assert_eq!(
            compute_aslr_slide(0x1_04a0_0000, 0x1_0000_0000).unwrap(),
            0x4a0_0000
        );
        assert_eq!(
            compute_image_offset(0x1_04a1_2340, 0x1_04a0_0000).unwrap(),
            0x1_2340
        );
        assert_eq!(
            compute_unslid_address(0x1_0000_0000, 0x1_2340).unwrap(),
            0x1_0001_2340
        );

        let ips = concat!(
            r#"{"app_name":"Demo","app_version":"1.2","bundleID":"dev.demo","os_version":"iOS 27.0","incident_id":"INC-1"}"#,
            "\n",
            r#"{"faultingThread":0,"usedImages":[{"name":"Demo","uuid":"11223344-5566-7788-9900-AABBCCDDEEFF","base":4362076160,"size":65536}],"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":4660}]}]}"#
        );
        let parsed = parse_crash_report(ips).unwrap();
        assert_eq!(parsed.format, CrashReportFormat::IpsJson);
        assert_eq!(parsed.faulting_frames.len(), 1);
        assert_eq!(parsed.faulting_frames[0].image_offset, Some(4660));
        assert_eq!(
            parsed.used_images[0].uuid.as_deref(),
            Some("11223344556677889900aabbccddeeff")
        );

        let legacy = "\
Process: Demo [999]\n\
Identifier: dev.demo\n\
Version: 1.0 (2)\n\
OS Version: iPhone OS 27.0 (24A446)\n\
Exception Type: EXC_CRASH (SIGABRT)\n\
Triggered by Thread: 0\n\
\n\
Thread 0 Crashed:\n\
0   Demo  0x0000000104a12340 0x104a00000 + 74560\n\
\n\
Binary Images:\n\
0x104a00000 - 0x104a0ffff Demo arm64 <11223344556677889900AABBCCDDEEFF> /var/Demo.app/Demo\n";
        let legacy_parsed = parse_crash_report(legacy).unwrap();
        assert_eq!(legacy_parsed.format, CrashReportFormat::LegacyCrash);
        assert_eq!(legacy_parsed.faulting_frames.len(), 1);
        assert_eq!(legacy_parsed.faulting_frames[0].image_offset, Some(74560));
    }

    #[test]
    fn parses_folded_stacks_and_renders_escaped_svg_flamegraph() {
        let input = "main;render<Tag>;compute&fast 12\nmain;idle 8\n";
        let samples = parse_folded_stacks(input).unwrap();
        let tree = aggregate_folded_stacks(&samples).unwrap();
        assert_eq!(tree.total_samples, 20);
        let svg = render_flamegraph_svg(&tree, &FlamegraphConfig::default()).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("render&lt;Tag&gt;"));
        assert!(svg.contains("compute&amp;fast"));
        assert!(!svg.contains("<script"));
    }

    #[test]
    fn validates_network_rules_and_tbd_v4_no_xcode_boundaries() {
        let good_rule = NetworkMockRule {
            id: "delay-api".to_owned(),
            url_pattern: "https://api.example.com/*".to_owned(),
            method: Some("GET".to_owned()),
            fault: Some(NetworkFaultKind::DelayMs(150)),
            status_code: Some(200),
            response_headers: BTreeMap::new(),
            response_body: Some("{\"ok\":true}".to_owned()),
        };
        validate_network_mock_rule(&good_rule).unwrap();

        let bad_rule = NetworkMockRule {
            id: "bad-abort".to_owned(),
            url_pattern: "*".to_owned(),
            method: None,
            fault: Some(NetworkFaultKind::Abort),
            status_code: Some(500),
            response_headers: BTreeMap::new(),
            response_body: None,
        };
        assert_eq!(
            validate_network_mock_rule(&bad_rule).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );

        let tbd = "\
--- !tapi-tbd
tbd-version:     4
targets:         [ arm64-ios, arm64e-ios ]
install-name:    '/System/Library/Frameworks/UIKit.framework/UIKit'
exports:
  - targets:       [ arm64-ios, arm64e-ios ]
    symbols:       [ _UIApplicationMain ]
    objc-classes:  [ UIView, UIWindow ]
...
";
        let parsed = parse_tbd_v4(tbd).unwrap();
        assert_eq!(parsed.tbd_version, 4);
        assert_eq!(parsed.exports[0].objc_classes, vec!["UIView", "UIWindow"]);
        assert_eq!(
            map_tbd_install_name_to_sdk_rel_path(&parsed.install_name).unwrap(),
            PathBuf::from("System/Library/Frameworks/UIKit.framework/UIKit.tbd")
        );

        let present = BTreeSet::from(["UIKit".to_owned()]);
        assert_eq!(
            validate_no_xcode_feature_boundary(
                &["widgets".to_owned()],
                &["UIKit".to_owned()],
                &present
            )
            .unwrap_err()
            .code(),
            ErrorCode::StageUnimplemented
        );
        assert_eq!(
            validate_no_xcode_feature_boundary(&[], &["WebKit".to_owned()], &present)
                .unwrap_err()
                .code(),
            ErrorCode::StageUnimplemented
        );
    }

    #[test]
    fn redacts_multiline_keys_pairing_data_and_http_credentials() {
        let raw = "ok\n-----BEGIN PRIVATE KEY-----\nopaque1\n-----END PRIVATE KEY-----\n<key>PairingKey</key>\n<data>\nopaque2\n</data>\nAuthorization: Basic opaque3\nSet-Cookie: opaque4\nXDEV_REMOTE_CACHE_TOKEN=opaque5\nok";
        let clean = redact_sensitive_text(raw);
        assert!(!clean.contains("opaque"));
        assert!(clean.starts_with("ok\n"));
        assert!(clean.ends_with("\nok"));
        let opts = LldbScriptOptions {
            extra_commands: vec![raw.to_owned()],
            ..LldbScriptOptions::default()
        };
        assert!(!serde_json::to_string(&opts).unwrap().contains("opaque"));
        assert!(!format!("{opts:?}").contains("opaque"));
    }

    #[test]
    fn private_network_hook_headers_are_excluded_from_reports() {
        let rule: NetworkMockRule = serde_json::from_str(r#"{"id":"r1","url_pattern":"*","status_code":200,"response_headers":{"aUthoRization":"opaque","Content-Type":"text/plain"}}"#).unwrap();
        let cfg = NetworkCaptureConfig {
            device_udid: "test".into(),
            bundle_id: None,
            listen_host: "127.0.0.1".into(),
            capture_output_path: None,
            max_capture_bytes: 128,
            redact_auth_headers: true,
            mock_rules: vec![rule],
        };
        let report = serde_json::to_string(&cfg).unwrap();
        assert!(report.contains("text/plain"));
        assert!(!report.contains("opaque"));
        assert!(!format!("{cfg:?}").contains("opaque"));
        assert!(
            serialize_network_capture_config_json(&cfg)
                .unwrap()
                .contains("opaque")
        );
    }
}
