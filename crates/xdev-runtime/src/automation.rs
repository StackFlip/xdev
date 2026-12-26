//! Local `0600` UNIX socket `RPC` daemon (`STATE/rpc.sock` protocol v1), `MCP` stdio `JSON-RPC`
//! 2.0 server, and live `Metro` / device / simulator controls for the `xtoolbox` `GPUI` desktop app.

use std::fs;
use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use xdev_core::automation::{
    MCP_PROTOCOL_VERSION, McpRequest, McpResponse, RPC_REQUEST_BYTES_MAX, RPC_RESPONSE_BYTES_MAX,
    XDEV_RPC_PROTOCOL_VERSION, XdevRpcRequest, XdevRpcResponse, export_unified_schema,
    find_operation_for_mcp_tool, gpui_control_manifest, mcp_tools_list,
};
use xdev_core::cli::XDEV_VERSION;
use xdev_core::detect::detect_project;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    BuildConfiguration, BundleMode, CacheResetPolicy, DEFAULT_METRO_PORT, HostPlatform,
    MetroHostMode, MinifyPolicy, NetworkMode, OutputFormat, ProjectKind, StartOptions,
    StartPlatforms, StartRuntimeTarget, TransportScheme,
};
use xdev_core::release::{
    ExportMethod, ReleaseBuildOptions, RemoteCacheKey, ShardStrategy, TestCaseSpec,
    plan_test_shards,
};

use crate::lazy_toolchain::LazyToolchain;
use crate::metro::{ManagedDevServer, plan_linux_dev_server, resolve_advertise_host};
use crate::plan::plan_project_build;
use crate::release::{RemoteBinaryCacheClient, RemoteCacheEnv, run_release_build};
use crate::simctl::{SimctlBackend, redact_output};
use crate::toolchain::{EnvSnapshot, resolve_js_runtime, resolve_usbmuxd_socket};
use crate::usbmux::{list_usb_devices, retry_interrupted};

const RPC_CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(120);
const RPC_CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const METRO_HTTP_TIMEOUT: Duration = Duration::from_millis(250);
/// How often an idle `RPC` server checks whether its `Metro` child has exited.
#[cfg(unix)]
const METRO_REAP_INTERVAL: Duration = Duration::from_secs(1);

/// Serialized status snapshot for [`MetroControlState`] exposed to `xtoolbox` `GPUI`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MetroStatusSnapshot {
    /// Whether a managed `Metro` / `NitroUI` dev server session is currently active.
    pub running: bool,
    /// Active Application Project directory, if started.
    pub project_dir: Option<PathBuf>,
    /// Detected Application Project kind, if started.
    pub kind: Option<ProjectKind>,
    /// Bound `Metro` TCP port.
    pub port: u16,
    /// Reachability mode (`lan`, `localhost`, `tunnel`).
    pub host_mode: MetroHostMode,
    /// Advertised host IP or hostname.
    pub advertise_host: Option<String>,
    /// Child process ID when spawned live (`None` for dry-run sessions or stopped state).
    pub pid: Option<u32>,
    /// Number of reload triggers issued in this session.
    pub reload_count: u64,
}

/// Bounded live `Metro` session controller managed by [`XdevRpcState`].
#[derive(Debug)]
pub struct MetroControlState {
    running: bool,
    project_dir: Option<PathBuf>,
    kind: Option<ProjectKind>,
    port: u16,
    host_mode: MetroHostMode,
    advertise_host: Option<String>,
    reload_count: u64,
    child: Option<ManagedDevServer>,
}

impl Default for MetroControlState {
    fn default() -> Self {
        Self {
            running: false,
            project_dir: None,
            kind: None,
            port: DEFAULT_METRO_PORT,
            host_mode: MetroHostMode::Lan,
            advertise_host: None,
            reload_count: 0,
            child: None,
        }
    }
}

impl Drop for MetroControlState {
    fn drop(&mut self) {
        self.terminate_child();
    }
}

impl MetroControlState {
    /// Returns the current [`MetroStatusSnapshot`], reaping any exited child process first.
    pub fn snapshot(&mut self) -> MetroStatusSnapshot {
        self.refresh_child_liveness();
        MetroStatusSnapshot {
            running: self.running,
            project_dir: self.project_dir.clone(),
            kind: self.kind,
            port: self.port,
            host_mode: self.host_mode,
            advertise_host: self.advertise_host.clone(),
            pid: self.child.as_ref().and_then(ManagedDevServer::id),
            reload_count: self.reload_count,
        }
    }

    fn refresh_child_liveness(&mut self) {
        if let Some(child) = self.child.as_mut()
            && !child.is_running()
        {
            self.child = None;
            self.running = false;
        }
    }

    fn terminate_child(&mut self) {
        self.child = None;
        self.running = false;
    }
}

/// Mutable runtime state backing [`dispatch_xdev_rpc`] and [`serve_mcp_stdio`].
#[derive(Debug)]
pub struct XdevRpcState {
    /// Default Application Project directory.
    pub project_dir: PathBuf,
    /// Active Host Platform.
    pub host: HostPlatform,
    /// Explicit environment snapshot.
    pub env: EnvSnapshot,
    /// Explicit release, remote cache, and `RPC` environment snapshot.
    pub remote_env: RemoteCacheEnv,
    /// Host toolchain, probed by the first request that needs it.
    pub toolchain: LazyToolchain,
    /// Managed live `Metro` session state.
    pub metro: MetroControlState,
}

impl XdevRpcState {
    /// Constructs [`XdevRpcState`] using explicit `project_dir`, `host`, and captured env snapshots.
    ///
    /// Starts no program, so a server answers its first request at once.
    #[must_use]
    pub fn new(
        project_dir: PathBuf,
        host: HostPlatform,
        env: EnvSnapshot,
        remote_env: RemoteCacheEnv,
    ) -> Self {
        let toolchain = LazyToolchain::new(host, env.clone());
        Self {
            project_dir,
            host,
            env,
            remote_env,
            toolchain,
            metro: MetroControlState::default(),
        }
    }
}

/// Runtime options controlling [`serve_xdev_rpc_socket`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RpcServeOptions {
    /// Explicit `0600` UNIX socket path override.
    pub socket_path: Option<PathBuf>,
    /// Optional bounded request count after which the daemon exits cleanly.
    pub max_requests: Option<u64>,
}

/// Summary report emitted when `xdev rpc serve` terminates.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RpcServeReport {
    /// UNIX domain socket path served.
    pub socket_path: PathBuf,
    /// Total request frames handled.
    pub requests_served: u64,
    /// `true` if a `shutdown` `RPC` call requested exit.
    pub shutdown_requested: bool,
}

/// Summary report emitted when `xdev mcp` exits cleanly on `EOF`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpServeReport {
    /// Total `JSON-RPC` 2.0 requests or notifications processed.
    pub messages_processed: u64,
}

/// Dispatches one line-delimited `JSON` `RPC` request against `state`, returning `(response, should_shutdown)`.
#[must_use]
pub fn dispatch_xdev_rpc(state: &mut XdevRpcState, raw_line: &str) -> (XdevRpcResponse, bool) {
    let req: XdevRpcRequest = match serde_json::from_str(raw_line) {
        Ok(parsed) => parsed,
        Err(err) => {
            return (
                XdevRpcResponse::err(
                    serde_json::Value::Null,
                    "invalid_request",
                    format!(
                        "malformed JSON request at line {}, column {}",
                        err.line(),
                        err.column()
                    ),
                ),
                false,
            );
        }
    };
    if let Some(proto) = req.protocol
        && proto != XDEV_RPC_PROTOCOL_VERSION
    {
        return (
            XdevRpcResponse::err(
                req.id,
                "invalid_request",
                format!(
                    "unsupported RPC protocol version {proto} (expected {XDEV_RPC_PROTOCOL_VERSION})"
                ),
            ),
            false,
        );
    }
    dispatch_rpc_method(state, req.id, req.method.as_str(), &req.params)
}

fn dispatch_rpc_method(
    state: &mut XdevRpcState,
    id: serde_json::Value,
    method: &str,
    params: &serde_json::Value,
) -> (XdevRpcResponse, bool) {
    match method {
        "ping" => (
            XdevRpcResponse::ok(
                id,
                serde_json::json!({
                    "pong": true,
                    "protocol": XDEV_RPC_PROTOCOL_VERSION,
                    "product": "xdev",
                    "version": XDEV_VERSION,
                }),
            ),
            false,
        ),
        "shutdown" => {
            state.metro.terminate_child();
            (
                XdevRpcResponse::ok(id, serde_json::json!({ "shutting_down": true })),
                true,
            )
        }
        "status" => {
            // Probe first: Metro can exit while the probe runs.
            let probe = state.toolchain.probe();
            let metro = state.metro.snapshot();
            let payload = serde_json::json!({
                "protocol": XDEV_RPC_PROTOCOL_VERSION,
                "version": XDEV_VERSION,
                "host": state.host,
                "project_dir": state.project_dir,
                "toolchain_ready": probe.ready_for_linux_build(),
                "usbmuxd_available": probe.usbmuxd_available,
                "metro": metro,
            });
            (XdevRpcResponse::ok(id, payload), false)
        }
        "schema" => match handle_schema_rpc(params) {
            Ok(val) => (XdevRpcResponse::ok(id, val), false),
            Err((code, msg)) => (XdevRpcResponse::err(id, code, redact_output(&msg)), false),
        },
        other => dispatch_control_or_unknown(state, id, other, params),
    }
}

fn dispatch_control_or_unknown(
    state: &mut XdevRpcState,
    id: serde_json::Value,
    method: &str,
    params: &serde_json::Value,
) -> (XdevRpcResponse, bool) {
    let outcome = match method {
        "detect" => handle_detect_rpc(state, params),
        "plan" => handle_plan_rpc(state, params),
        "metro.start" => handle_metro_start(state, params),
        "metro.stop" => {
            state.metro.terminate_child();
            to_rpc_json(state.metro.snapshot())
        }
        "metro.status" => to_rpc_json(state.metro.snapshot()),
        "metro.reload" => handle_metro_reload(state),
        "devices.list" => handle_devices_list(state),
        "sim.list" => run_simctl_json(state, &["list", "devices", "--json"]),
        "sim.boot" => handle_sim_boot(state, params),
        "sim.shutdown" => handle_sim_shutdown(state, params),
        "build.release" => handle_build_release(state, params),
        "test.shard" => handle_test_shard(params),
        "cache.status" => handle_cache_status(state, params),
        _ => Err(("method_not_found", format!("unknown RPC method '{method}'"))),
    };
    match outcome {
        Ok(val) => (XdevRpcResponse::ok(id, val), false),
        Err((code, msg)) => (XdevRpcResponse::err(id, code, redact_output(&msg)), false),
    }
}

fn handle_schema_rpc(
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let fmt = optional_str_param(params, "format")?.unwrap_or("unified");
    match fmt {
        "unified" => Ok(export_unified_schema()),
        "mcp" => Ok(mcp_tools_list()),
        "gpui" => to_rpc_json(gpui_control_manifest()),
        other => Err((
            "invalid_request",
            format!("unsupported schema format '{other}' (expected unified, mcp, or gpui)"),
        )),
    }
}

fn handle_detect_rpc(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let dir = optional_str_param(params, "project_dir")?
        .map_or_else(|| state.project_dir.clone(), PathBuf::from);
    let summary =
        detect_project(&dir, state.host).map_err(|e| ("internal_error", e.to_string()))?;
    to_rpc_json(summary)
}

fn handle_plan_rpc(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let dir = optional_str_param(params, "project_dir")?
        .map_or_else(|| state.project_dir.clone(), PathBuf::from);
    let cfg_str = optional_str_param(params, "configuration")?.unwrap_or("Debug");
    let cfg = if cfg_str.eq_ignore_ascii_case("release") {
        BuildConfiguration::Release
    } else if cfg_str.eq_ignore_ascii_case("debug") {
        BuildConfiguration::Debug
    } else {
        return Err((
            "invalid_request",
            format!("invalid configuration '{cfg_str}' (expected Debug or Release)"),
        ));
    };
    let report = plan_project_build(&dir, cfg, state.host, state.toolchain.probe(), &state.env)
        .map_err(|e| ("internal_error", e.to_string()))?;
    to_rpc_json(report)
}

fn handle_metro_start(
    state: &mut XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let dir = optional_str_param(params, "project_dir")?
        .map_or_else(|| state.project_dir.clone(), PathBuf::from);
    let port = parse_optional_port(params)?;
    let host_mode = parse_optional_host_mode(params)?;
    let clear_cache = optional_bool_param(params, "clear_cache")?.unwrap_or(false);
    let dry_run = optional_bool_param(params, "dry_run")?.unwrap_or(false);

    let summary =
        detect_project(&dir, state.host).map_err(|e| ("internal_error", e.to_string()))?;
    let advertise_host = resolve_advertise_host(host_mode, &state.env);
    state.metro.refresh_child_liveness();
    if dry_run && state.metro.child.is_some() {
        return Err((
            "invalid_request",
            "cannot replace a live Metro session with a dry run".to_owned(),
        ));
    }

    if !dry_run {
        let start_opts = build_metro_start_options(&dir, port, host_mode, clear_cache);
        let runtime = resolve_js_runtime(summary.kind, state.toolchain.probe())
            .map_err(|e| ("internal_error", e.to_string()))?;
        let (node_bin, bun_bin) = match runtime.kind {
            crate::toolchain::JsRuntimeKind::Node => (Some(runtime.binary.as_path()), None),
            crate::toolchain::JsRuntimeKind::Bun => (None, Some(runtime.binary.as_path())),
        };
        let plan = plan_linux_dev_server(
            summary.kind,
            &start_opts,
            node_bin,
            bun_bin,
            &advertise_host,
        )
        .map_err(|e| ("internal_error", e.to_string()))?;
        state.metro.terminate_child();
        let child = ManagedDevServer::spawn_background(&plan, true)
            .map_err(|err| ("internal_error", err.to_string()))?;
        state.metro.child = Some(child);
    }

    state.metro.running = true;
    state.metro.project_dir = Some(dir);
    state.metro.kind = Some(summary.kind);
    state.metro.port = port;
    state.metro.host_mode = host_mode;
    state.metro.advertise_host = Some(advertise_host);
    state.metro.reload_count = 0;
    to_rpc_json(state.metro.snapshot())
}

fn build_metro_start_options(
    project_dir: &Path,
    port: u16,
    host_mode: MetroHostMode,
    clear_cache: bool,
) -> StartOptions {
    StartOptions {
        project_dir: project_dir.to_path_buf(),
        platforms: StartPlatforms {
            ios: true,
            android: false,
            web: false,
        },
        runtime_target: StartRuntimeTarget::DevClient,
        cache_reset: if clear_cache {
            CacheResetPolicy::Clear
        } else {
            CacheResetPolicy::Keep
        },
        max_workers: None,
        bundle_mode: BundleMode::Development,
        minify: MinifyPolicy::Default,
        host_mode,
        tunnel_provider: None,
        network_mode: NetworkMode::Online,
        transport: TransportScheme::Http,
        scheme: None,
        port,
        private_key_path: None,
        output_format: OutputFormat::Json,
    }
}

fn handle_metro_reload(
    state: &mut XdevRpcState,
) -> Result<serde_json::Value, (&'static str, String)> {
    state.metro.refresh_child_liveness();
    if !state.metro.running {
        return Err((
            "invalid_request",
            "Metro session is not active; call `metro.start` first".to_owned(),
        ));
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, state.metro.port));
    let http_triggered = state.metro.child.is_some();
    if http_triggered {
        let mut stream =
            retry_interrupted(|| TcpStream::connect_timeout(&addr, METRO_HTTP_TIMEOUT))
                .map_err(|err| ("internal_error", format!("Metro connection failed: {err}")))?;
        stream
            .set_write_timeout(Some(METRO_HTTP_TIMEOUT))
            .and_then(|()| {
                stream.write_all(
                    b"GET /reload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
            })
            .map_err(|err| ("internal_error", format!("Metro reload failed: {err}")))?;
    }
    state.metro.reload_count = state.metro.reload_count.saturating_add(1);
    Ok(serde_json::json!({
        "reloaded": true,
        "http_triggered": http_triggered,
        "metro": state.metro.snapshot(),
    }))
}

fn handle_devices_list(state: &XdevRpcState) -> Result<serde_json::Value, (&'static str, String)> {
    let sock = resolve_usbmuxd_socket(&state.env);
    let devices = list_usb_devices(&sock).map_err(|e| ("internal_error", e.to_string()))?;
    Ok(serde_json::json!({ "devices": devices }))
}

fn handle_sim_boot(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let device = require_safe_device_param(params)?;
    let fresh = optional_bool_param(params, "fresh")?.unwrap_or(false);
    let mut args = vec!["boot", device];
    if fresh {
        args.push("--fresh");
    }
    let _ = run_simctl_checked(state, &args)?;
    Ok(serde_json::json!({ "device": device, "fresh": fresh, "booted": true }))
}

fn handle_sim_shutdown(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let device = require_safe_device_param(params)?;
    let _ = run_simctl_checked(state, &["shutdown", device])?;
    Ok(serde_json::json!({ "device": device, "shutdown": true }))
}

fn handle_build_release(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let project_dir = optional_str_param(params, "project_dir")?
        .map_or_else(|| state.project_dir.clone(), PathBuf::from);
    let app_bundle = optional_str_param(params, "app_bundle")?.map(PathBuf::from);
    let output = optional_str_param(params, "output")?.map(PathBuf::from);
    let export_method = match optional_str_param(params, "export_method")? {
        Some(raw) => ExportMethod::parse(raw).map_err(|e| ("invalid_request", e.to_string()))?,
        None => ExportMethod::AppStore,
    };
    let upload = optional_bool_param(params, "upload")?.unwrap_or(false);
    let no_verify = optional_bool_param(params, "no_verify")?.unwrap_or(false);
    let dry_run = optional_bool_param(params, "dry_run")?.unwrap_or(false);
    let opts = ReleaseBuildOptions {
        project_dir,
        configuration: BuildConfiguration::Release,
        app_bundle,
        output,
        export_method,
        provisioning_profile: None,
        upload,
        no_verify,
        dry_run,
        output_format: OutputFormat::Json,
    };
    let report = run_release_build(&opts, &state.toolchain, &state.env, &state.remote_env)
        .map_err(|e| ("internal_error", e.to_string()))?;
    to_rpc_json(report)
}

fn handle_test_shard(
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let devices_val = params
        .get("devices")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            (
                "invalid_request",
                "missing required array param 'devices'".to_owned(),
            )
        })?;
    let mut devices = Vec::with_capacity(devices_val.len());
    for item in devices_val {
        let s = item.as_str().ok_or_else(|| {
            (
                "invalid_request",
                "devices entries must be strings".to_owned(),
            )
        })?;
        devices.push(s.to_owned());
    }
    let tests_val = params.get("tests").ok_or_else(|| {
        (
            "invalid_request",
            "missing required array param 'tests'".to_owned(),
        )
    })?;
    let tests: Vec<TestCaseSpec> = serde_json::from_value(tests_val.clone())
        .map_err(|err| ("invalid_request", format!("invalid 'tests' array: {err}")))?;
    let strategy = match optional_str_param(params, "strategy")? {
        Some("round_robin") | None => ShardStrategy::RoundRobin,
        Some("duration_balanced") => ShardStrategy::DurationBalanced,
        Some(other) => {
            return Err((
                "invalid_request",
                format!("invalid strategy '{other}' (expected round_robin or duration_balanced)"),
            ));
        }
    };
    let shards = plan_test_shards(&devices, &tests, strategy)
        .map_err(|e| ("invalid_request", e.to_string()))?;
    to_rpc_json(shards)
}

fn handle_cache_status(
    state: &XdevRpcState,
    params: &serde_json::Value,
) -> Result<serde_json::Value, (&'static str, String)> {
    let client = RemoteBinaryCacheClient::from_env(
        &state.project_dir,
        &state.env,
        &state.remote_env,
        None,
        None,
        false,
    )
    .map_err(|e| ("internal_error", e.to_string()))?;
    let key = if let Some(fp) = optional_str_param(params, "fingerprint")? {
        Some(RemoteCacheKey {
            triple: optional_str_param(params, "triple")?
                .unwrap_or("arm64-apple-ios")
                .to_owned(),
            swift_version: optional_str_param(params, "swift_version")?
                .unwrap_or("6.2.0")
                .to_owned(),
            fingerprint: fp.to_owned(),
        })
    } else {
        None
    };
    let mut rep = client
        .status(key.as_ref())
        .map_err(|e| ("invalid_request", e.to_string()))?;
    if let Some(url) = &mut rep.base_url
        && let Some(index) = url.find(['?', '#'])
    {
        url.truncate(index);
    }
    to_rpc_json(rep)
}

fn run_simctl_json(
    state: &XdevRpcState,
    args: &[&str],
) -> Result<serde_json::Value, (&'static str, String)> {
    let stdout = run_simctl_checked(state, args)?;
    serde_json::from_slice(&stdout).map_err(|err| {
        (
            "internal_error",
            format!("decode simctl JSON output failed: {err}"),
        )
    })
}

fn run_simctl_checked(
    state: &XdevRpcState,
    args: &[&str],
) -> Result<Vec<u8>, (&'static str, String)> {
    let simctl_bin = state
        .toolchain
        .probe()
        .simctl_bin
        .as_deref()
        .ok_or_else(|| {
            (
                "internal_error",
                "simctl not found via XTOOLBOX_SIMCTL, xtoolbox, or PATH".to_owned(),
            )
        })?;
    let env = EnvSnapshot {
        xtoolbox_simctl: Some(simctl_bin.to_owned()),
        xsim_allow_host_ports: state.env.xsim_allow_host_ports.clone(),
        ..EnvSnapshot::default()
    };
    SimctlBackend::discover(state.toolchain.host(), &env)
        .and_then(|backend| backend.rpc_command(args))
        .map(String::into_bytes)
        .map_err(|err| ("internal_error", err.to_string()))
}

fn require_safe_device_param(params: &serde_json::Value) -> Result<&str, (&'static str, String)> {
    let device = require_str_param(params, "device")?;
    if device.starts_with('-') || device.contains('\0') {
        return Err((
            "invalid_request",
            format!("unsafe simulator device selector '{device}'"),
        ));
    }
    Ok(device)
}

fn require_str_param<'a>(
    params: &'a serde_json::Value,
    key: &str,
) -> Result<&'a str, (&'static str, String)> {
    let Some(val) = params.get(key) else {
        return Err((
            "invalid_request",
            format!("missing required string param '{key}'"),
        ));
    };
    let Some(text) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((
            "invalid_request",
            format!("param '{key}' must be a non-empty string"),
        ));
    };
    Ok(text)
}

fn optional_str_param<'a>(
    params: &'a serde_json::Value,
    key: &str,
) -> Result<Option<&'a str>, (&'static str, String)> {
    let Some(val) = params.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(text) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((
            "invalid_request",
            format!("param '{key}' must be a non-empty string"),
        ));
    };
    Ok(Some(text))
}

fn optional_bool_param(
    params: &serde_json::Value,
    key: &str,
) -> Result<Option<bool>, (&'static str, String)> {
    let Some(val) = params.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(flag) = val.as_bool() else {
        return Err((
            "invalid_request",
            format!("param '{key}' must be a boolean"),
        ));
    };
    Ok(Some(flag))
}

fn parse_optional_port(params: &serde_json::Value) -> Result<u16, (&'static str, String)> {
    let Some(val) = params.get("port") else {
        return Ok(DEFAULT_METRO_PORT);
    };
    let Some(raw) = val.as_u64() else {
        return Err((
            "invalid_request",
            "param 'port' must be an integer 1..=65535".to_owned(),
        ));
    };
    let Ok(port) = u16::try_from(raw) else {
        return Err((
            "invalid_request",
            "param 'port' must be in 1..=65535".to_owned(),
        ));
    };
    if port == 0 {
        return Err(("invalid_request", "param 'port' must not be 0".to_owned()));
    }
    Ok(port)
}

fn parse_optional_host_mode(
    params: &serde_json::Value,
) -> Result<MetroHostMode, (&'static str, String)> {
    match optional_str_param(params, "host_mode")? {
        None | Some("lan") => Ok(MetroHostMode::Lan),
        Some("localhost") => Ok(MetroHostMode::Localhost),
        Some("tunnel") => Ok(MetroHostMode::Tunnel),
        Some(other) => Err((
            "invalid_request",
            format!("invalid host_mode '{other}' (expected lan, localhost, or tunnel)"),
        )),
    }
}

fn to_rpc_json(val: impl serde::Serialize) -> Result<serde_json::Value, (&'static str, String)> {
    serde_json::to_value(val)
        .map_err(|err| ("internal_error", format!("encode JSON failed: {err}")))
}

/// Resolves the default `xdev` `RPC` socket path cleanly from explicit config without reading ambient globals.
#[must_use]
pub fn resolve_default_rpc_socket(
    env: &EnvSnapshot,
    remote_env: &RemoteCacheEnv,
    project_dir: &Path,
) -> PathBuf {
    if let Some(explicit) = &remote_env.xdev_rpc_socket {
        return explicit.clone();
    }
    if let Some(home) = &env.xtoolbox_home {
        return home.join("state").join("xdev-rpc.sock");
    }
    project_dir.join(".xdev").join("rpc.sock")
}

/// Runs the local line-delimited `JSON` `RPC` daemon over a `0600` UNIX socket, refusing symlinks
/// and non-socket existing files cleanly matching `xtoolbox`.
///
/// # Errors
///
/// Returns [`XdevError`] on unsafe socket paths, `chmod` failures, or listener errors.
#[cfg(unix)]
pub fn serve_xdev_rpc_socket(
    state: &mut XdevRpcState,
    options: &RpcServeOptions,
) -> Result<RpcServeReport, XdevError> {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    use std::os::unix::net::UnixListener;

    let socket_path = options.socket_path.clone().unwrap_or_else(|| {
        resolve_default_rpc_socket(&state.env, &state.remote_env, &state.project_dir)
    });
    let parent = prepare_socket_parent(&socket_path)?;
    // Serialize stale-socket detection through bind. Do not unlink a live peer.
    rustix::io::retry_on_intr(|| {
        rustix::fs::flock(&parent, rustix::fs::FlockOperation::LockExclusive)
    })
    .map_err(|err| XdevError::io(&socket_path, &err.into()))?;
    match fs::symlink_metadata(&socket_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("refusing symlink at RPC socket '{}'", socket_path.display()),
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "refusing to replace non-socket file at '{}'",
                        socket_path.display()
                    ),
                ));
            }
            match retry_interrupted(|| std::os::unix::net::UnixStream::connect(&socket_path)) {
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Err(err) => return Err(XdevError::io(&socket_path, &err)),
                Ok(_) => {
                    return Err(XdevError::new(
                        ErrorCode::IoError,
                        "RPC socket is already in use",
                    ));
                }
            }
            fs::remove_file(&socket_path).map_err(|err| XdevError::io(&socket_path, &err))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(XdevError::io(&socket_path, &err)),
    }

    let listener =
        UnixListener::bind(&socket_path).map_err(|err| XdevError::io(&socket_path, &err))?;
    let _guard = SocketGuard {
        path: socket_path.clone(),
        original: fs::symlink_metadata(&socket_path)
            .map_err(|err| XdevError::io(&socket_path, &err))?,
    };
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|err| XdevError::io(&socket_path, &err))?;

    drop(parent);
    accept_rpc_loop(state, &listener, &socket_path, options.max_requests)
}

#[cfg(unix)]
struct SocketGuard {
    path: PathBuf,
    original: fs::Metadata,
}

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        if let Ok(current) = fs::symlink_metadata(&self.path)
            && current.dev() == self.original.dev()
            && current.ino() == self.original.ino()
        {
            drop(fs::remove_file(&self.path));
        }
    }
}

#[cfg(unix)]
fn prepare_socket_parent(socket_path: &Path) -> Result<fs::File, XdevError> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let parent = socket_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|err| XdevError::io(parent, &err))?;
    let meta = fs::symlink_metadata(parent).map_err(|err| XdevError::io(parent, &err))?;
    if !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "refusing symlink or shared writable RPC socket directory: {}",
                parent.display()
            ),
        ));
    }
    if parent.file_name() == Some(std::ffi::OsStr::new(".xdev")) {
        xdev_core::overlay::ensure_xdev_dir_markers(parent)?;
    }
    fs::File::open(parent).map_err(|err| XdevError::io(parent, &err))
}

#[cfg(unix)]
fn accept_rpc_loop(
    state: &mut XdevRpcState,
    listener: &std::os::unix::net::UnixListener,
    socket_path: &Path,
    max_requests: Option<u64>,
) -> Result<RpcServeReport, XdevError> {
    let mut requests_served: u64 = 0;
    let mut shutdown_requested = false;

    while max_requests.is_none_or(|cap| requests_served < cap) {
        state.metro.refresh_child_liveness();
        listener
            .set_nonblocking(state.metro.child.is_some())
            .map_err(|err| XdevError::io(socket_path, &err))?;
        let (mut stream, _) = match retry_interrupted(|| listener.accept()) {
            Ok(peer) => peer,
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionAborted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                // Wake up now and then to reap a Metro that exits while no client connects.
                wait_for_rpc_client(listener, METRO_REAP_INTERVAL)
                    .map_err(|err| XdevError::io(socket_path, &err))?;
                continue;
            }
            Err(err) => return Err(XdevError::io(socket_path, &err)),
        };
        stream
            .set_nonblocking(false)
            .map_err(|err| XdevError::io(socket_path, &err))?;
        let Some(should_stop) = handle_rpc_client(state, &mut stream, socket_path)? else {
            continue;
        };
        requests_served = requests_served.saturating_add(1);
        if should_stop {
            shutdown_requested = true;
            break;
        }
    }

    Ok(RpcServeReport {
        socket_path: socket_path.to_path_buf(),
        requests_served,
        shutdown_requested,
    })
}

/// Waits until a client connects to `listener`, `timeout` passes, or a signal arrives.
#[cfg(unix)]
fn wait_for_rpc_client(
    listener: &std::os::unix::net::UnixListener,
    timeout: Duration,
) -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = Timespec::try_from(timeout)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    match poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&timeout)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

// Each RPC uses a fresh connection. Bound the entire frame, including fragmented
// writes, and never dispatch a partial command on EOF.
#[cfg(unix)]
fn read_rpc_frame(
    stream: &mut std::os::unix::net::UnixStream,
    limit: usize,
    timeout: Duration,
) -> std::io::Result<Vec<u8>> {
    use std::io::ErrorKind;
    let mut raw = Vec::new();
    let start = std::time::Instant::now();
    let mut buf = [0u8; 4096];
    while raw.len() <= limit {
        let n = retry_interrupted(|| {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(remaining))?;
            stream.read(&mut buf)
        })?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let chunk = buf.get(..n).ok_or(ErrorKind::InvalidData)?;
        if let Some(end) = chunk.iter().position(|&b| b == b'\n') {
            raw.extend_from_slice(chunk.get(..=end).ok_or(ErrorKind::InvalidData)?);
            break;
        }
        raw.extend_from_slice(chunk);
    }
    Ok(raw)
}

#[cfg(unix)]
fn handle_rpc_client(
    state: &mut XdevRpcState,
    stream: &mut std::os::unix::net::UnixStream,
    _socket_path: &Path,
) -> Result<Option<bool>, XdevError> {
    // A stalled or disconnected client must not take down the single-threaded daemon.
    // On macOS/XNU, setsockopt(SO_SNDTIMEO) returns EINVAL if the peer already closed.
    if stream
        .set_write_timeout(Some(RPC_CLIENT_WRITE_TIMEOUT))
        .is_err()
    {
        return Ok(None);
    }
    let Ok(raw) = read_rpc_frame(stream, RPC_REQUEST_BYTES_MAX, RPC_CLIENT_WRITE_TIMEOUT) else {
        return Ok(None);
    };

    let (response, should_stop) = if raw.len() > RPC_REQUEST_BYTES_MAX {
        (
            XdevRpcResponse::err(
                serde_json::Value::Null,
                "invalid_request",
                format!("RPC line exceeds {RPC_REQUEST_BYTES_MAX} byte limit"),
            ),
            false,
        )
    } else {
        match String::from_utf8(raw) {
            Ok(line) => dispatch_xdev_rpc(state, line.trim()),
            Err(err) => (
                XdevRpcResponse::err(
                    serde_json::Value::Null,
                    "invalid_request",
                    format!("non-UTF-8 RPC request: {err}"),
                ),
                false,
            ),
        }
    };

    let mut encoded = encode_bounded_rpc_response(&response)?;
    encoded.push(b'\n');
    let _ = stream
        .write_all(&encoded)
        .and_then(|()| retry_interrupted(|| stream.flush()))
        .ok();
    Ok(Some(should_stop))
}

fn encode_bounded_rpc_response(resp: &XdevRpcResponse) -> Result<Vec<u8>, XdevError> {
    let encoded = serde_json::to_vec(resp).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed encoding RPC response: {err}"),
        )
    })?;
    if encoded.len() >= RPC_RESPONSE_BYTES_MAX {
        let fallback = XdevRpcResponse::err(
            resp.id.clone(),
            "internal_error",
            format!("RPC response exceeded {RPC_RESPONSE_BYTES_MAX} byte limit"),
        );
        return serde_json::to_vec(&fallback).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed encoding RPC fallback error: {err}"),
            )
        });
    }
    Ok(encoded)
}

/// Sends one line-delimited [`XdevRpcRequest`] to a running `xdev rpc serve` UNIX socket and
/// returns the bounded parsed [`XdevRpcResponse`].
///
/// # Errors
///
/// Returns [`XdevError`] when request size exceeds limits, socket I/O fails, or response decoding fails.
#[cfg(unix)]
pub fn send_xdev_rpc_request(
    socket_path: &Path,
    request: &XdevRpcRequest,
) -> Result<XdevRpcResponse, XdevError> {
    use std::os::unix::net::UnixStream;

    let mut payload = serde_json::to_vec(request).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("encode RPC request: {err}"),
        )
    })?;
    payload.push(b'\n');
    if payload.len() > RPC_REQUEST_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("RPC request exceeds {RPC_REQUEST_BYTES_MAX} byte limit"),
        ));
    }

    let mut stream = retry_interrupted(|| UnixStream::connect(socket_path))
        .map_err(|err| XdevError::io(socket_path, &err))?;
    stream
        .set_write_timeout(Some(RPC_CLIENT_WRITE_TIMEOUT))
        .map_err(|err| XdevError::io(socket_path, &err))?;
    stream
        .write_all(&payload)
        .and_then(|()| retry_interrupted(|| stream.flush()))
        .map_err(|err| XdevError::io(socket_path, &err))?;

    let raw = read_rpc_frame(&mut stream, RPC_RESPONSE_BYTES_MAX, RPC_CLIENT_READ_TIMEOUT)
        .map_err(|err| XdevError::io(socket_path, &err))?;
    if raw.len() > RPC_RESPONSE_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("RPC response exceeds {RPC_RESPONSE_BYTES_MAX} byte limit"),
        ));
    }
    serde_json::from_slice(&raw).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("decode RPC response: {err}"),
        )
    })
}

/// Runs the bounded line-delimited `MCP` `JSON-RPC` 2.0 server loop over `reader` and `writer`.
///
/// `writer` emits strictly valid newline-delimited `JSON-RPC` 2.0 response frames and never
/// human diagnostics.
///
/// # Errors
///
/// Returns [`XdevError`] when reading from `reader` or writing to `writer` fails.
pub fn serve_mcp_stdio(
    state: &mut XdevRpcState,
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
) -> Result<McpServeReport, XdevError> {
    let mut messages_processed: u64 = 0;

    while let Some(raw) = read_bounded_mcp_line(reader)? {
        if raw.trim().is_empty() {
            continue;
        }
        messages_processed = messages_processed.saturating_add(1);
        if raw.len() > RPC_REQUEST_BYTES_MAX {
            let err_resp = McpResponse::err(
                serde_json::Value::Null,
                -32600,
                format!("MCP request exceeds {RPC_REQUEST_BYTES_MAX} byte limit"),
            );
            write_mcp_response(writer, &err_resp)?;
            continue;
        }
        if let Some(response) = dispatch_mcp_line(state, raw.trim()) {
            write_mcp_response(writer, &response)?;
        }
    }

    Ok(McpServeReport { messages_processed })
}

fn read_bounded_mcp_line(reader: &mut dyn BufRead) -> Result<Option<String>, XdevError> {
    let mut raw = Vec::new();
    let cap = u64::try_from(RPC_REQUEST_BYTES_MAX)
        .unwrap_or(65_536)
        .saturating_add(1);
    let bytes = reader
        .take(cap)
        .read_until(b'\n', &mut raw)
        .map_err(|err| {
            XdevError::new(ErrorCode::IoError, format!("MCP stdin read error: {err}"))
        })?;
    if bytes == 0 {
        return Ok(None);
    }
    if raw.len() > RPC_REQUEST_BYTES_MAX && !raw.ends_with(b"\n") {
        // skip_until consumes exactly one frame, even if the next one is already buffered.
        reader.skip_until(b'\n').map_err(|err| {
            XdevError::new(ErrorCode::IoError, format!("MCP stdin drain error: {err}"))
        })?;
    }
    Ok(Some(String::from_utf8_lossy(&raw).into_owned()))
}

fn write_mcp_response(writer: &mut dyn Write, response: &McpResponse) -> Result<(), XdevError> {
    let mut line = serde_json::to_vec(response).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("encode MCP response: {err}"),
        )
    })?;
    if line.len() >= RPC_RESPONSE_BYTES_MAX {
        let error = McpResponse::err(
            response.id.clone(),
            -32603,
            "MCP response size limit exceeded",
        );
        line = serde_json::to_vec(&error).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("encode MCP error: {err}"),
            )
        })?;
    }
    line.push(b'\n');
    writer
        .write_all(&line)
        .and_then(|()| retry_interrupted(|| writer.flush()))
        .map_err(|err| XdevError::new(ErrorCode::IoError, format!("MCP stdout write error: {err}")))
}

fn dispatch_mcp_line(state: &mut XdevRpcState, line: &str) -> Option<McpResponse> {
    let req: McpRequest = match serde_json::from_str(line) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Some(McpResponse::err(
                serde_json::Value::Null,
                -32700,
                format!(
                    "Parse error at line {}, column {}",
                    err.line(),
                    err.column()
                ),
            ));
        }
    };
    if req.jsonrpc != "2.0" {
        return Some(McpResponse::err(
            req.id.unwrap_or(serde_json::Value::Null),
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
        ));
    }
    let Some(id) = req.id else {
        // JSON-RPC 2.0 notifications omit `id` and expect no response frame.
        return None;
    };
    Some(dispatch_mcp_request(
        state,
        id,
        req.method.as_str(),
        &req.params,
    ))
}

fn dispatch_mcp_request(
    state: &mut XdevRpcState,
    id: serde_json::Value,
    method: &str,
    params: &serde_json::Value,
) -> McpResponse {
    match method {
        "initialize" => McpResponse::ok(
            id,
            serde_json::json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "xdev",
                    "version": XDEV_VERSION
                }
            }),
        ),
        "ping" => McpResponse::ok(id, serde_json::json!({})),
        "tools/list" => McpResponse::ok(id, mcp_tools_list()),
        "tools/call" => dispatch_mcp_tools_call(state, id, params),
        _ => McpResponse::err(id, -32601, "Method not found"),
    }
}

fn dispatch_mcp_tools_call(
    state: &mut XdevRpcState,
    id: serde_json::Value,
    params: &serde_json::Value,
) -> McpResponse {
    let Some(tool_name) = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return McpResponse::err(id, -32602, "Invalid params: missing tool 'name'");
    };
    let Some(spec) = find_operation_for_mcp_tool(tool_name) else {
        return McpResponse::err(id, -32601, "Unknown MCP tool");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if !arguments.is_object() {
        return McpResponse::err(
            id,
            -32602,
            "Invalid params: 'arguments' must be a JSON object",
        );
    }

    let (rpc_resp, _) = dispatch_rpc_method(state, id.clone(), spec.rpc_method, &arguments);
    if rpc_resp.ok {
        let payload = rpc_resp.result.unwrap_or(serde_json::Value::Null);
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned());
        McpResponse::ok(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": payload,
                "isError": false
            }),
        )
    } else {
        let msg = rpc_resp
            .error
            .map_or_else(|| "tool execution failed".to_owned(), |e| e.message);
        McpResponse::ok(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": msg }],
                "isError": true
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn interrupted_flush_and_oversize_drain_preserve_the_next_mcp_frame() {
        #[derive(Default)]
        struct Output {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for Output {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.bytes.write(data)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                if self.flushes == 1 {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                Ok(())
            }
        }
        let mut input = vec![b'a'; RPC_REQUEST_BYTES_MAX + 5];
        input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n");
        let mut reader = Cursor::new(input);
        let mut output = Output::default();
        let dir = TempDir::new().unwrap();
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );
        let report = serve_mcp_stdio(&mut state, &mut reader, &mut output).unwrap();
        assert_eq!(report.messages_processed, 2);
        assert_eq!(output.flushes, 3);
        let text = String::from_utf8(output.bytes).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("\"id\":42"));
    }

    #[test]
    fn rpc_frame_deadline_and_mcp_response_limit_are_enforced() {
        let (mut client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        client.write_all(b"unfinished").unwrap();
        let err = read_rpc_frame(&mut server, 32, Duration::from_millis(20)).unwrap_err();
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ));
        let id = serde_json::json!(13);
        let message = McpResponse::ok(
            id.clone(),
            serde_json::Value::String("x".repeat(RPC_RESPONSE_BYTES_MAX)),
        );
        let mut output = Vec::new();
        write_mcp_response(&mut output, &message).unwrap();
        assert!(output.len() <= RPC_RESPONSE_BYTES_MAX);
        let response: McpResponse = serde_json::from_slice(&output).unwrap();
        assert_eq!(response.id, id);
        assert!(response.error.is_some());
    }

    #[test]
    fn rpc_preserves_live_socket_and_existing_parent_permissions() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
        let path = dir.path().join("rpc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );
        let options = RpcServeOptions {
            socket_path: Some(path.clone()),
            max_requests: Some(0),
        };
        let err = serve_xdev_rpc_socket(&mut state, &options).unwrap_err();
        assert!(err.message().contains("already in use"));
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::metadata(dir.path()).unwrap().mode() & 0o777, 0o750);
        drop(listener);
        // A child that another test is starting holds a copy of the socket until it executes.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(&path).is_ok() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            serve_xdev_rpc_socket(&mut state, &options)
                .unwrap()
                .requests_served,
            0
        );
        assert!(!path.exists());
    }

    #[test]
    fn rpc_socket_cleanup_preserves_replacements_and_drops_incomplete_frames() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rpc.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let guard = SocketGuard {
            path: path.clone(),
            original: fs::symlink_metadata(&path).unwrap(),
        };
        fs::remove_file(&path).unwrap();
        fs::write(&path, "keep").unwrap();
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.write_all(br#"{"method":"shutdown"}"#).unwrap();
        drop(client);
        assert_eq!(
            handle_rpc_client(&mut state, &mut server, &path).unwrap(),
            None
        );
    }

    #[test]
    fn waiting_rpc_client_ends_the_wait_before_the_timeout() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rpc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();

        wait_for_rpc_client(&listener, Duration::ZERO).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        let _client = UnixStream::connect(&path).unwrap();
        let timeout = Duration::from_secs(60);
        let started = std::time::Instant::now();
        wait_for_rpc_client(&listener, timeout).unwrap();
        assert!(started.elapsed() < timeout);
        listener.accept().unwrap();
    }

    #[test]
    fn idle_rpc_server_reaps_a_dead_metro_and_reports_it_stopped() {
        use rustix::process::{Pid, Signal, kill_process, test_kill_process};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rpc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let plan = crate::metro::DevServerPlan {
            program: PathBuf::from("/bin/sleep"),
            args: vec!["600".to_owned()],
            cwd: dir.path().to_owned(),
            env_overrides: std::collections::BTreeMap::new(),
            advertise_host: "localhost".to_owned(),
            port: DEFAULT_METRO_PORT,
        };
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );
        state.metro.child = Some(ManagedDevServer::spawn_background(&plan, true).unwrap());
        state.metro.running = true;
        let raw_pid = state.metro.snapshot().pid.unwrap();
        let pid = Pid::from_raw(i32::try_from(raw_pid).unwrap()).unwrap();

        let socket = path.clone();
        let server =
            std::thread::spawn(move || accept_rpc_loop(&mut state, &listener, &socket, Some(2)));
        let status = || {
            let request = XdevRpcRequest {
                id: serde_json::json!(1),
                method: "metro.status".to_owned(),
                params: serde_json::json!({}),
                protocol: None,
            };
            send_xdev_rpc_request(&path, &request)
                .unwrap()
                .result
                .unwrap()
        };
        assert_eq!(status()["pid"], raw_pid);

        // A zombie still accepts signals, so this ends only once the idle server has reaped it.
        kill_process(pid, Signal::KILL).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while test_kill_process(pid).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "Metro is still a zombie"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let stopped = status();
        assert_eq!(stopped["running"], false);
        assert_eq!(stopped["pid"], serde_json::Value::Null);
        assert_eq!(server.join().unwrap().unwrap().requests_served, 2);
    }

    #[test]
    fn metro_dry_run_never_sends_http_or_replaces_a_running_process() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"dependencies":{"expo":"58"}}"#,
        )
        .unwrap();
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let params = serde_json::json!({"dry_run":true, "port":port, "host_mode":"localhost"});
        handle_metro_start(&mut state, &params).unwrap();
        let reload = handle_metro_reload(&mut state).unwrap();
        assert_eq!(reload["http_triggered"], false);
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let plan = crate::metro::DevServerPlan {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "exec /bin/sleep 10".to_owned()],
            cwd: dir.path().to_owned(),
            env_overrides: std::collections::BTreeMap::new(),
            advertise_host: "localhost".to_owned(),
            port,
        };
        state.metro.child = Some(ManagedDevServer::spawn_background(&plan, true).unwrap());
        let pid = state.metro.snapshot().pid;
        assert!(pid.is_some());
        assert!(handle_metro_start(&mut state, &params).is_err());
        assert_eq!(state.metro.snapshot().pid, pid);
        state.metro.terminate_child();
        assert!(!state.metro.snapshot().running);
    }

    #[test]
    fn mcp_stdio_handles_initialize_tools_list_and_tools_call() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "mcp-demo", "dependencies": {"expo": "~58.0.26"}}"#,
        )
        .unwrap();
        let mut state = XdevRpcState::new(
            dir.path().to_path_buf(),
            HostPlatform::Linux,
            EnvSnapshot::default(),
            RemoteCacheEnv::default(),
        );

        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"xdev_detect\",\"arguments\":{}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"xdev_metro_start\",\"arguments\":{\"dry_run\":true}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"xdev_metro_reload\",\"arguments\":{}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"xdev_metro_stop\",\"arguments\":{}}}\n"
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let rep = serve_mcp_stdio(&mut state, &mut reader, &mut out).unwrap();
        assert_eq!(rep.messages_processed, 7);

        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 6);
        let init: McpResponse = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            init.result.unwrap()["protocolVersion"],
            MCP_PROTOCOL_VERSION
        );
        let list: McpResponse = serde_json::from_str(lines[1]).unwrap();
        assert_ne!(list.result.unwrap()["tools"].as_array().unwrap().len(), 0);
        let detect_call: McpResponse = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(
            detect_call.result.unwrap()["structuredContent"]["kind"],
            "expo"
        );
        let reload_call: McpResponse = serde_json::from_str(lines[4]).unwrap();
        assert_eq!(
            reload_call.result.unwrap()["structuredContent"]["reloaded"],
            true
        );
    }

    /// Mock tools that append their name and arguments to `<root>/calls`.
    fn recorded_toolchain(root: &Path) -> EnvSnapshot {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["xtoolbox", "swift", "swiftc", "xtool"] {
            let path = bin.join(tool);
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"{tool} $*\" >> '{}/calls'\n",
                root.display()
            );
            fs::write(&path, script).unwrap();
            crate::test_support::make_executable(&path).unwrap();
        }
        EnvSnapshot {
            path: bin.to_string_lossy().into_owned(),
            usbmuxd_socket_address: Some(root.join("usbmuxd").display().to_string()),
            ..EnvSnapshot::default()
        }
    }

    fn rpc_result(state: &mut XdevRpcState, method: &str) -> serde_json::Value {
        let request = serde_json::json!({ "id": 1, "method": method, "params": {"dry_run": true} });
        let (response, _) = dispatch_xdev_rpc(state, &request.to_string());
        assert!(response.ok, "{method}: {response:?}");
        response.result.unwrap()
    }

    #[test]
    fn toolchain_is_probed_once_by_the_first_request_that_needs_it() {
        let dir = TempDir::new().unwrap();
        let manifest = r#"{"dependencies":{"expo":"58"}}"#;
        fs::write(dir.path().join("package.json"), manifest).unwrap();
        let env = recorded_toolchain(dir.path());
        let calls = dir.path().join("calls");
        let mut state = XdevRpcState::new(
            dir.path().to_owned(),
            HostPlatform::Linux,
            env,
            RemoteCacheEnv::default(),
        );

        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n"
        );
        let mut output = Vec::new();
        serve_mcp_stdio(&mut state, &mut Cursor::new(input), &mut output).unwrap();
        assert_eq!(String::from_utf8(output).unwrap().lines().count(), 2);
        for method in ["ping", "schema", "detect", "metro.start", "metro.reload"] {
            rpc_result(&mut state, method);
        }
        rpc_result(&mut state, "metro.status");
        assert!(!calls.exists(), "{:?}", fs::read_to_string(&calls));

        // A tool installed after the server started is still found.
        fs::write(dir.path().join("usbmuxd"), "").unwrap();
        let status = rpc_result(&mut state, "status");
        let first = fs::read_to_string(&calls).unwrap();
        assert!(first.contains("swift --version\n"), "{first}");
        assert!(first.contains("xtool --version\n"), "{first}");
        assert_eq!(status["usbmuxd_available"], true);
        assert_eq!(status["toolchain_ready"], false);

        assert_eq!(rpc_result(&mut state, "status"), status);
        assert!(state.toolchain.probe().swift_bin.is_some());
        assert_eq!(fs::read_to_string(&calls).unwrap(), first);
    }
}
