//! Pure CLI argument parser for `xdev debug <subcommand>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::cli_run_ios::{parse_port, require_value};
use crate::debug::{
    DebugCommand, DebugInspectorOptions, DebugLldbOptions, DebugNetworkOptions,
    DebugNoXcodeOptions, DebugProfileOptions, DebugSymbolicateOptions, DebugTailnetOptions,
    DebugTargetKind, FLAMEGRAPH_MAX_DEPTH_CAP, LldbAction, NetworkFaultKind, NetworkMockRule,
    NoXcodeSourceKind, TAILNET_REMOTE_PAIRING_PORT_START, WebInspectorAction,
    WebInspectorTargetKind, inspector_endpoint, validate_network_mock_rule,
};
use crate::error::{ErrorCode, XdevError};
use crate::model::OutputFormat;
use crate::simctl::SimArch;

const DEFAULT_LLDB_USB_PORT: u16 = 49200;
const DEFAULT_LLDB_SIM_PORT: u16 = 2158;
const DEFAULT_INSPECTOR_DEPTH: u32 = 4;
const DEFAULT_INSPECTOR_PORT: u16 = 9222;
const DEFAULT_PROFILE_HZ: u32 = 999;
const DEFAULT_PROFILE_SECS: u16 = 10;
const DEFAULT_PROFILE_MAX_DEPTH: usize = 64;
const DEFAULT_NETWORK_CAPTURE_MB: u64 = 64;

/// Parses `xdev debug <subcommand> ...` arguments without reading ambient process globals.
///
/// # Errors
///
/// Returns [`XdevError`] when the subcommand is unknown or any flag/value fails validation.
pub(crate) fn parse_debug_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let Some(subcmd) = args.first() else {
        return Ok(Command::Help);
    };
    let rest = args.get(1..).unwrap_or(&[]);
    if matches!(subcmd.as_str(), "-h" | "--help" | "help")
        || rest.iter().any(|tok| tok == "-h" || tok == "--help")
    {
        return Ok(Command::Help);
    }

    let parsed = match subcmd.as_str() {
        "lldb" => DebugCommand::Lldb(Box::new(parse_lldb_args(rest, default_dir)?)),
        "tailnet" => DebugCommand::Tailnet(parse_tailnet_args(rest)?),
        "symbolicate" => DebugCommand::Symbolicate(parse_symbolicate_args(rest)?),
        "inspector" => DebugCommand::Inspector(parse_inspector_args(rest)?),
        "profile" => DebugCommand::Profile(parse_profile_args(rest, default_dir)?),
        "network" => DebugCommand::Network(parse_network_args(rest, default_dir)?),
        "no-xcode" => DebugCommand::NoXcode(parse_no_xcode_args(rest, default_dir)?),
        other => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unknown debug subcommand '{other}'"),
            )
            .with_hint(
                "expected one of: lldb, tailnet, symbolicate, inspector, profile, network, no-xcode",
            ));
        }
    };
    Ok(Command::Debug(parsed))
}

fn require_non_empty_arg<'a>(flag: &str, next: Option<&'a String>) -> Result<&'a str, XdevError> {
    match next {
        Some(val) if !val.is_empty() => Ok(val.as_str()),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("missing value for {flag}"),
        )),
    }
}

fn parse_u32_pos(flag: &str, raw: &str) -> Result<u32, XdevError> {
    let val = raw.parse::<u32>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid integer for {flag}: '{raw}'"),
        )
    })?;
    if val == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{flag} must be >= 1"),
        ));
    }
    Ok(val)
}

fn parse_u16_pos(flag: &str, raw: &str) -> Result<u16, XdevError> {
    let val = raw.parse::<u16>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid integer for {flag}: '{raw}'"),
        )
    })?;
    if val == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("{flag} must be >= 1"),
        ));
    }
    Ok(val)
}

fn parse_lldb_args(args: &[String], default_dir: &Path) -> Result<DebugLldbOptions, XdevError> {
    let mut opts = DebugLldbOptions {
        action: LldbAction::Attach,
        arch: None,
        max_packets: None,
        script_out: None,
        lldb: None,
        project_dir: default_dir.to_path_buf(),
        build_dir: None,
        target_kind: DebugTargetKind::Usb,
        device: None,
        bundle_id: None,
        tailnet_host: None,
        ios_version: None,
        pairing_record: None,
        gdb_host: "127.0.0.1".to_owned(),
        port: 0,
        local_executable: None,
        remote_executable: None,
        pid: None,
        sysroot: None,
        sdk_path: None,
        python_home: None,
        extra_commands: Vec::new(),
        batch_mode: false,
        dry_run: false,
        output_format: OutputFormat::Human,
    };
    let mut positional_set = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        if !token.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for debug lldb: '{token}'"),
                ));
            }
            opts.project_dir = PathBuf::from(token);
            positional_set = true;
            idx += 1;
            continue;
        }
        idx += apply_lldb_flag(token, args.get(idx + 1), &mut opts)?;
    }
    finalize_lldb_options(&mut opts)?;
    Ok(opts)
}

fn apply_lldb_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut DebugLldbOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--batch" => {
            opts.batch_mode = true;
            Ok(1)
        }
        "--dry-run" => {
            opts.dry_run = true;
            Ok(1)
        }
        "--json" => {
            opts.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--target" => {
            let v = require_value(flag, next)?;
            opts.target_kind = match v {
                "usb" => DebugTargetKind::Usb,
                "tailnet" => DebugTargetKind::Tailnet,
                "simulator" | "sim" => DebugTargetKind::Simulator,
                _ => {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("invalid --target '{v}' (expected usb, tailnet, or simulator)"),
                    ));
                }
            };
            Ok(2)
        }
        "-d" | "--device" | "--udid" => {
            opts.device = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--bundle-id" => {
            opts.bundle_id = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--tailnet-host" => {
            opts.tailnet_host = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--ios-version" => {
            opts.ios_version = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        _ => apply_lldb_extra_flag(flag, next, opts),
    }
}

fn apply_lldb_extra_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut DebugLldbOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--pairing-record" => {
            opts.pairing_record = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--gdb-host" => {
            require_value(flag, next)?.clone_into(&mut opts.gdb_host);
            Ok(2)
        }
        "-p" | "--port" | "--gdb-port" => {
            opts.port = parse_port(flag, require_value(flag, next)?)?;
            Ok(2)
        }
        "--executable" | "--binary" => {
            opts.local_executable = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--remote-executable" => {
            opts.remote_executable = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--pid" => {
            opts.pid = Some(parse_u32_pos(flag, require_value(flag, next)?)?);
            Ok(2)
        }
        "--sysroot" => {
            opts.sysroot = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--sdk-path" => {
            opts.sdk_path = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--python-home" => {
            opts.python_home = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--build-dir" => {
            opts.build_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--cmd" => {
            opts.extra_commands
                .push(require_non_empty_arg(flag, next)?.to_owned());
            Ok(2)
        }
        _ => apply_debugger_flag(flag, next, opts),
    }
}

fn apply_debugger_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut DebugLldbOptions,
) -> Result<usize, XdevError> {
    let invalid = |msg| XdevError::new(ErrorCode::InvalidArgument, msg);
    match flag {
        "--action" => {
            opts.action = match require_value(flag, next)? {
                "attach" => LldbAction::Attach,
                "probe" => LldbAction::Probe,
                "lldb-config" => LldbAction::LldbConfig,
                "serve" => LldbAction::Serve,
                _ => {
                    return Err(invalid(
                        "expected --action attach, probe, lldb-config, or serve",
                    ));
                }
            };
        }
        "--arch" => {
            opts.arch = Some(match require_value(flag, next)? {
                "x86_64" => SimArch::X86_64,
                "arm64" => SimArch::Arm64,
                _ => return Err(invalid("expected --arch x86_64 or arm64")),
            });
        }
        "--max-packets" => {
            opts.max_packets = Some(
                require_value(flag, next)?
                    .parse()
                    .map_err(|_| invalid("--max-packets requires a nonnegative integer"))?,
            );
        }
        "-o" | "--out" => opts.script_out = Some(PathBuf::from(require_value(flag, next)?)),
        "--lldb" => opts.lldb = Some(PathBuf::from(require_value(flag, next)?)),
        other => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unknown flag for debug lldb: '{other}'"),
            ));
        }
    }
    Ok(2)
}

fn finalize_lldb_options(opts: &mut DebugLldbOptions) -> Result<(), XdevError> {
    opts.validate_debugserver_options()?;
    if opts.port == 0 {
        opts.port = match opts.target_kind {
            DebugTargetKind::Usb | DebugTargetKind::Tailnet => DEFAULT_LLDB_USB_PORT,
            DebugTargetKind::Simulator => DEFAULT_LLDB_SIM_PORT,
        };
    }
    match opts.target_kind {
        DebugTargetKind::Usb => {
            if opts.bundle_id.is_none() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "debug lldb --target usb requires --bundle-id <id>",
                ));
            }
        }
        DebugTargetKind::Tailnet => {
            if opts.tailnet_host.is_none() || opts.ios_version.is_none() || opts.bundle_id.is_none()
            {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "debug lldb --target tailnet requires --tailnet-host, --ios-version, and --bundle-id",
                ));
            }
        }
        DebugTargetKind::Simulator => {
            if opts.device.is_none() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "debug lldb --target simulator requires -d/--device <udid>",
                ));
            }
        }
    }
    Ok(())
}

fn parse_tailnet_args(args: &[String]) -> Result<DebugTailnetOptions, XdevError> {
    let mut state = TailnetParseState::default();
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        idx += apply_tailnet_token(token, args.get(idx + 1), &mut state)?;
    }
    let Some(tailnet_host) = state.tailnet_host else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug tailnet requires --host <tailnet_ip_or_host>",
        ));
    };
    let Some(ios_version) = state.ios_version else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug tailnet requires --ios-version <version>",
        ));
    };
    Ok(DebugTailnetOptions {
        artifact: state.artifact,
        tailnet_host,
        ios_version,
        udid: state.udid,
        port: state.port,
        pairing_record: state.pairing_record,
        bundle_id: state.bundle_id,
        dry_run: state.dry_run,
        output_format: state.output_format,
    })
}

struct TailnetParseState {
    artifact: Option<PathBuf>,
    tailnet_host: Option<String>,
    ios_version: Option<String>,
    udid: Option<String>,
    port: u16,
    pairing_record: Option<PathBuf>,
    bundle_id: Option<String>,
    dry_run: bool,
    output_format: OutputFormat,
}

impl Default for TailnetParseState {
    fn default() -> Self {
        Self {
            artifact: None,
            tailnet_host: None,
            ios_version: None,
            udid: None,
            port: TAILNET_REMOTE_PAIRING_PORT_START,
            pairing_record: None,
            bundle_id: None,
            dry_run: false,
            output_format: OutputFormat::Human,
        }
    }
}

fn apply_tailnet_token(
    token: &str,
    next: Option<&String>,
    state: &mut TailnetParseState,
) -> Result<usize, XdevError> {
    match token {
        "--dry-run" => {
            state.dry_run = true;
            Ok(1)
        }
        "--json" => {
            state.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--host" => {
            state.tailnet_host = Some(require_value(token, next)?.to_owned());
            Ok(2)
        }
        "--ios-version" => {
            state.ios_version = Some(require_value(token, next)?.to_owned());
            Ok(2)
        }
        "-d" | "--device" | "--udid" => {
            state.udid = Some(require_value(token, next)?.to_owned());
            Ok(2)
        }
        "-p" | "--port" => {
            state.port = parse_port(token, require_value(token, next)?)?;
            Ok(2)
        }
        "--pairing-record" => {
            state.pairing_record = Some(PathBuf::from(require_value(token, next)?));
            Ok(2)
        }
        "--bundle-id" => {
            state.bundle_id = Some(require_value(token, next)?.to_owned());
            Ok(2)
        }
        "--artifact" => {
            state.artifact = Some(PathBuf::from(require_value(token, next)?));
            Ok(2)
        }
        other if other.starts_with('-') => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for debug tailnet: '{other}'"),
        )),
        pos => {
            if state.artifact.is_some() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for debug tailnet: '{pos}'"),
                ));
            }
            state.artifact = Some(PathBuf::from(pos));
            Ok(1)
        }
    }
}

fn parse_symbolicate_args(args: &[String]) -> Result<DebugSymbolicateOptions, XdevError> {
    let mut report_path: Option<PathBuf> = None;
    let mut binaries = Vec::new();
    let mut llvm_symbolizer: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        let next = args.get(idx + 1);
        match token.as_str() {
            "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--binary" => {
                binaries.push(PathBuf::from(require_value(token, next)?));
                idx += 2;
            }
            "--llvm-symbolizer" => {
                llvm_symbolizer = Some(PathBuf::from(require_value(token, next)?));
                idx += 2;
            }
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for debug symbolicate: '{other}'"),
                ));
            }
            pos => {
                if report_path.is_some() {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for debug symbolicate: '{pos}'"),
                    ));
                }
                report_path = Some(PathBuf::from(pos));
                idx += 1;
            }
        }
    }
    let Some(report) = report_path else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug symbolicate requires <report.ips|.crash>",
        ));
    };
    Ok(DebugSymbolicateOptions {
        report_path: report,
        binaries,
        llvm_symbolizer,
        dry_run,
        output_format,
    })
}

#[derive(Default)]
struct InspectorActionArgs<'a> {
    action: Option<&'a str>,
    expr: Option<&'a str>,
    url: Option<&'a str>,
    depth: Option<u32>,
}

impl<'a> InspectorActionArgs<'a> {
    fn select(&mut self, name: &'a str) -> Result<(), XdevError> {
        if self.action.replace(name).is_some() {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "specify one inspector action",
            ));
        }
        Ok(())
    }

    fn finish(self) -> Result<WebInspectorAction, XdevError> {
        let invalid = |msg| XdevError::new(ErrorCode::InvalidArgument, msg);
        let action = self.action.unwrap_or("targets");
        if self.expr.is_some() && action != "eval" {
            return Err(invalid("--expr requires eval"));
        }
        if self.url.is_some() && action != "navigate" {
            return Err(invalid("--url requires navigate"));
        }
        if self.depth.is_some() && action != "dom" {
            return Err(invalid("--depth requires dom"));
        }
        match action {
            "targets" => Ok(WebInspectorAction::Targets),
            "eval" => self
                .expr
                .map(|s| WebInspectorAction::Eval(s.to_owned()))
                .ok_or_else(|| invalid("eval requires --expr <js>")),
            "navigate" => self
                .url
                .map(|s| WebInspectorAction::Navigate(s.to_owned()))
                .ok_or_else(|| invalid("navigate requires --url <url>")),
            "dom" => Ok(WebInspectorAction::Dom(
                self.depth.unwrap_or(DEFAULT_INSPECTOR_DEPTH),
            )),
            "console" => Ok(WebInspectorAction::Console),
            _ => Err(invalid(
                "expected inspector action targets, eval, dom, navigate, or console",
            )),
        }
    }
}

fn parse_inspector_args(args: &[String]) -> Result<DebugInspectorOptions, XdevError> {
    let mut action = InspectorActionArgs::default();
    let mut opts = DebugInspectorOptions {
        action: WebInspectorAction::Targets,
        target_id: None,
        socket: None,
        addr: None,
        target_kind: WebInspectorTargetKind::WkWebView,
        device_udid: String::new(),
        bundle_id: None,
        port: DEFAULT_INSPECTOR_PORT,
        dry_run: false,
        output_format: OutputFormat::Human,
    };
    let mut port = None;
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let mut value = || require_value(token, tokens.next());
        match token.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--json" => opts.output_format = OutputFormat::Json,
            "--target" => opts.target_kind = parse_inspector_target_kind(value()?)?,
            "-d" | "--device" | "--udid" => value()?.clone_into(&mut opts.device_udid),
            "--bundle-id" => opts.bundle_id = Some(value()?.to_owned()),
            "-p" | "--port" => port = Some(parse_port(token, value()?)?),
            "--action" => action.select(value()?)?,
            "--targets" | "--eval" | "--dom" | "--navigate" | "--console" => {
                action.select(token.trim_start_matches('-'))?;
            }
            "--target-id" => opts.target_id = Some(value()?.to_owned()),
            "--expr" | "--expression" => action.expr = Some(value()?),
            "--url" => action.url = Some(value()?),
            "--depth" => action.depth = Some(parse_u32_pos(token, value()?)?),
            "--socket" => opts.socket = Some(value()?.to_owned()),
            "--addr" => {
                let addr = value()?;
                opts.port = inspector_endpoint(addr)?.1;
                opts.addr = Some(addr.to_owned());
            }
            other if !other.starts_with('-') => action.select(other)?,
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for debug inspector: '{other}'"),
                ));
            }
        }
    }
    if opts.device_udid.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug inspector requires -d/--device <udid>",
        ));
    }
    if let Some(port) = port {
        if opts.addr.is_some() && port != opts.port {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "conflicting --addr and --port",
            ));
        }
        opts.port = port;
        if opts.addr.is_none() && opts.socket.is_none() {
            opts.addr = Some(format!("127.0.0.1:{port}"));
        }
    }
    opts.action = action.finish()?;
    Ok(opts)
}

fn parse_inspector_target_kind(raw: &str) -> Result<WebInspectorTargetKind, XdevError> {
    match raw {
        "safari" => Ok(WebInspectorTargetKind::Safari),
        "wkwebview" | "webview" => Ok(WebInspectorTargetKind::WkWebView),
        "react-native" | "react_native" | "rn" => Ok(WebInspectorTargetKind::ReactNativeHermes),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "invalid inspector --target '{raw}' (expected safari, wkwebview, or react-native)"
            ),
        )),
    }
}

fn parse_profile_args(
    args: &[String],
    default_dir: &Path,
) -> Result<DebugProfileOptions, XdevError> {
    let mut opts = DebugProfileOptions {
        project_dir: default_dir.to_path_buf(),
        build_dir: None,
        input_folded: None,
        device_udid: None,
        bundle_id: None,
        sample_hz: DEFAULT_PROFILE_HZ,
        duration_secs: DEFAULT_PROFILE_SECS,
        max_depth: DEFAULT_PROFILE_MAX_DEPTH,
        title: "xdev CPU Profile".to_owned(),
        svg_out: PathBuf::from("debug/profile.svg"),
        dry_run: false,
        output_format: OutputFormat::Human,
    };
    let mut positional_set = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        if !token.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for debug profile: '{token}'"),
                ));
            }
            opts.project_dir = PathBuf::from(token);
            positional_set = true;
            idx += 1;
            continue;
        }
        idx += apply_profile_flag(token, args.get(idx + 1), &mut opts)?;
    }
    if opts.input_folded.is_none() && opts.device_udid.is_none() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug profile requires either --input-folded <path> or -d/--device <udid>",
        ));
    }
    Ok(opts)
}

fn apply_profile_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut DebugProfileOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--dry-run" => {
            opts.dry_run = true;
            Ok(1)
        }
        "--json" => {
            opts.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--build-dir" => {
            opts.build_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--input-folded" => {
            opts.input_folded = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "-d" | "--device" | "--udid" => {
            opts.device_udid = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--bundle-id" => {
            opts.bundle_id = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--hz" => {
            opts.sample_hz = parse_u32_pos(flag, require_value(flag, next)?)?;
            Ok(2)
        }
        "--duration" => {
            opts.duration_secs = parse_u16_pos(flag, require_value(flag, next)?)?;
            Ok(2)
        }
        "--max-depth" => {
            let depth = usize::try_from(parse_u32_pos(flag, require_value(flag, next)?)?)
                .unwrap_or(FLAMEGRAPH_MAX_DEPTH_CAP);
            if depth > FLAMEGRAPH_MAX_DEPTH_CAP {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("--max-depth exceeds cap of {FLAMEGRAPH_MAX_DEPTH_CAP}"),
                ));
            }
            opts.max_depth = depth;
            Ok(2)
        }
        "--title" => {
            require_non_empty_arg(flag, next)?.clone_into(&mut opts.title);
            Ok(2)
        }
        "-o" | "--out" | "--svg-out" => {
            opts.svg_out = PathBuf::from(require_value(flag, next)?);
            Ok(2)
        }
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for debug profile: '{other}'"),
        )),
    }
}

fn parse_network_args(
    args: &[String],
    default_dir: &Path,
) -> Result<DebugNetworkOptions, XdevError> {
    let mut state = NetworkParseState::new(default_dir);
    let mut positional_set = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        if !token.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for debug network: '{token}'"),
                ));
            }
            state.project_dir = PathBuf::from(token);
            positional_set = true;
            idx += 1;
            continue;
        }
        idx += apply_network_flag(token, args.get(idx + 1), &mut state)?;
    }
    let Some(device_udid) = state.device_udid else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "debug network requires -d/--device <udid>",
        ));
    };
    Ok(DebugNetworkOptions {
        project_dir: state.project_dir,
        build_dir: state.build_dir,
        device_udid,
        bundle_id: state.bundle_id,
        capture_out: state.capture_out,
        max_capture_bytes: state.max_capture_mb.saturating_mul(1024 * 1024),
        redact_auth_headers: state.redact_auth_headers,
        mock_rules: state.mock_rules,
        rules_file: state.rules_file,
        dry_run: state.dry_run,
        output_format: state.output_format,
    })
}

struct NetworkParseState {
    project_dir: PathBuf,
    build_dir: Option<PathBuf>,
    device_udid: Option<String>,
    bundle_id: Option<String>,
    capture_out: Option<PathBuf>,
    max_capture_mb: u64,
    redact_auth_headers: bool,
    mock_rules: Vec<NetworkMockRule>,
    rules_file: Option<PathBuf>,
    dry_run: bool,
    output_format: OutputFormat,
}

impl NetworkParseState {
    fn new(default_dir: &Path) -> Self {
        Self {
            project_dir: default_dir.to_path_buf(),
            build_dir: None,
            device_udid: None,
            bundle_id: None,
            capture_out: None,
            max_capture_mb: DEFAULT_NETWORK_CAPTURE_MB,
            redact_auth_headers: true,
            mock_rules: Vec::new(),
            rules_file: None,
            dry_run: false,
            output_format: OutputFormat::Human,
        }
    }
}

fn apply_network_flag(
    flag: &str,
    next: Option<&String>,
    state: &mut NetworkParseState,
) -> Result<usize, XdevError> {
    match flag {
        "--dry-run" => {
            state.dry_run = true;
            Ok(1)
        }
        "--json" => {
            state.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--no-redact-auth" => {
            state.redact_auth_headers = false;
            Ok(1)
        }
        "--build-dir" => {
            state.build_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "-d" | "--device" | "--udid" => {
            state.device_udid = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--bundle-id" => {
            state.bundle_id = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--capture-out" => {
            state.capture_out = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--max-capture-mb" => {
            state.max_capture_mb = u64::from(parse_u32_pos(flag, require_value(flag, next)?)?);
            Ok(2)
        }
        "--rule" => {
            let raw_rule = require_non_empty_arg(flag, next)?;
            let parsed = parse_network_rule_spec(raw_rule, state.mock_rules.len() + 1)?;
            validate_network_mock_rule(&parsed)?;
            state.mock_rules.push(parsed);
            Ok(2)
        }
        "--rules-file" => {
            state.rules_file = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for debug network: '{other}'"),
        )),
    }
}

fn parse_network_rule_spec(raw: &str, ordinal: usize) -> Result<NetworkMockRule, XdevError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<NetworkMockRule>(trimmed).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidArgument,
                format!("invalid JSON --rule payload: {err}"),
            )
        });
    }
    let mut rule = NetworkMockRule {
        id: format!("rule-{ordinal}"),
        url_pattern: String::new(),
        method: None,
        fault: None,
        status_code: None,
        response_headers: BTreeMap::new(),
        response_body: None,
    };
    for part in trimmed.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("invalid --rule segment '{part}' (expected key=value)"),
            ));
        };
        apply_rule_kv(k.trim(), v.trim(), &mut rule)?;
    }
    Ok(rule)
}

fn apply_rule_kv(key: &str, val: &str, rule: &mut NetworkMockRule) -> Result<(), XdevError> {
    match key {
        "id" => val.clone_into(&mut rule.id),
        "url" => val.clone_into(&mut rule.url_pattern),
        "method" => rule.method = Some(val.to_ascii_uppercase()),
        "fault" => rule.fault = Some(parse_fault_kind(val)?),
        "status" => {
            let code = val.parse::<u16>().map_err(|_| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid HTTP status '{val}' in --rule"),
                )
            })?;
            rule.status_code = Some(code);
        }
        "body" => rule.response_body = Some(val.to_owned()),
        _ => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unknown --rule key '{key}'"),
            ));
        }
    }
    Ok(())
}

fn parse_fault_kind(val: &str) -> Result<NetworkFaultKind, XdevError> {
    if val.eq_ignore_ascii_case("abort") {
        return Ok(NetworkFaultKind::Abort);
    }
    if val.eq_ignore_ascii_case("timeout") {
        return Ok(NetworkFaultKind::Timeout);
    }
    if val.eq_ignore_ascii_case("reset") {
        return Ok(NetworkFaultKind::Reset);
    }
    if let Some(ms_raw) = val.strip_prefix("delay:") {
        let ms = ms_raw.parse::<u32>().map_err(|_| {
            XdevError::new(
                ErrorCode::InvalidArgument,
                format!("invalid delay milliseconds '{ms_raw}' in --rule"),
            )
        })?;
        return Ok(NetworkFaultKind::DelayMs(ms));
    }
    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        format!("invalid fault '{val}' (expected abort, timeout, reset, or delay:<ms>)"),
    ))
}

fn parse_no_xcode_args(
    args: &[String],
    default_dir: &Path,
) -> Result<DebugNoXcodeOptions, XdevError> {
    let mut opts = DebugNoXcodeOptions {
        project_dir: default_dir.to_path_buf(),
        build_dir: None,
        source_kind: NoXcodeSourceKind::LocalPublicIosUpdate,
        stubs_dir: None,
        device_udid: None,
        ios_version: None,
        build_id: None,
        requested_features: Vec::new(),
        requested_frameworks: Vec::new(),
        dry_run: false,
        output_format: OutputFormat::Human,
    };
    let mut positional_set = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        if !token.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for debug no-xcode: '{token}'"),
                ));
            }
            opts.project_dir = PathBuf::from(token);
            positional_set = true;
            idx += 1;
            continue;
        }
        idx += apply_no_xcode_flag(token, args.get(idx + 1), &mut opts)?;
    }
    Ok(opts)
}

fn apply_no_xcode_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut DebugNoXcodeOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--dry-run" => {
            opts.dry_run = true;
            Ok(1)
        }
        "--json" => {
            opts.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--build-dir" => {
            opts.build_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--source" => {
            let raw = require_value(flag, next)?;
            opts.source_kind = match raw {
                "connected-device" | "device" => NoXcodeSourceKind::ConnectedDevice,
                "local-update" | "ipsw" | "public-ios-update" => {
                    NoXcodeSourceKind::LocalPublicIosUpdate
                }
                _ => {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "invalid --source '{raw}' (expected connected-device or local-update)"
                        ),
                    ));
                }
            };
            Ok(2)
        }
        "--stubs-dir" => {
            opts.stubs_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "-d" | "--device" | "--udid" => {
            opts.device_udid = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--ios-version" => {
            opts.ios_version = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--build-id" => {
            opts.build_id = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--feature" => {
            opts.requested_features
                .push(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--framework" => {
            opts.requested_frameworks
                .push(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for debug no-xcode: '{other}'"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_debug_subcommands_with_dry_run_and_json() {
        let cmd = parse_debug_args(
            &vec_args(&[
                "lldb",
                "--target",
                "simulator",
                "-d",
                "SIM-UDID-1",
                "--gdb-port",
                "2345",
                "--cmd",
                "bt",
                "--dry-run",
                "--json",
            ]),
            Path::new("/proj"),
        )
        .unwrap();
        let Command::Debug(DebugCommand::Lldb(lldb)) = cmd else {
            panic!("expected Lldb");
        };
        assert_eq!(lldb.target_kind, DebugTargetKind::Simulator);
        assert_eq!(lldb.port, 2345);
        assert!(lldb.dry_run);
        assert_eq!(lldb.output_format, OutputFormat::Json);

        let net = parse_debug_args(
            &vec_args(&[
                "network",
                "-d",
                "SIM-1",
                "--rule",
                "id=slow,url=https://api.test/*,method=get,fault=delay:250,status=200",
                "--dry-run",
                "--json",
            ]),
            Path::new("/proj"),
        )
        .unwrap();
        let Command::Debug(DebugCommand::Network(n)) = net else {
            panic!("expected Network");
        };
        assert_eq!(n.mock_rules.len(), 1);
        assert_eq!(n.mock_rules[0].fault, Some(NetworkFaultKind::DelayMs(250)));
        assert_eq!(n.mock_rules[0].method.as_deref(), Some("GET"));
    }

    #[test]
    fn rejects_invalid_debug_subcommands_and_missing_required_flags() {
        assert_eq!(
            parse_debug_args(&vec_args(&["bogus"]), Path::new("/proj"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_debug_args(
                &vec_args(&["tailnet", "--host", "100.1.2.3"]),
                Path::new("/proj")
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_debug_args(&vec_args(&["symbolicate"]), Path::new("/proj"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_debug_args(&vec_args(&["profile"]), Path::new("/proj"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }
}
