//! Unified `CLI`, `RPC`, `MCP`, and `xtoolbox` `GPUI` automation schemas aligned with `xsim` Stage I
//! and `xtoolbox`'s `STATE/rpc.sock` wire protocol (`RPC_PROTOCOL_VERSION = 1`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cli::XDEV_VERSION;

/// Wire protocol version matching `xtoolbox` `STATE/rpc.sock`.
pub const XDEV_RPC_PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted single-line JSON `RPC` / `MCP` request size (64 KiB).
pub const RPC_REQUEST_BYTES_MAX: usize = 65_536;

/// Maximum accepted single-line JSON `RPC` / `MCP` response size (1 MiB).
pub const RPC_RESPONSE_BYTES_MAX: usize = 1_048_576;

/// `JSON-RPC` version string used by `xdev mcp`.
pub const MCP_JSONRPC_VERSION: &str = "2.0";

/// Negotiated `MCP` specification protocol version returned by `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Typed parameter descriptor inside [`OperationSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ParamSpec {
    /// JSON parameter property name.
    pub name: &'static str,
    /// JSON Schema primitive type (`string`, `integer`, `boolean`, `array`).
    pub param_type: &'static str,
    /// Whether callers must supply this parameter.
    pub required: bool,
    /// Concise human-readable description.
    pub description: &'static str,
}

/// Single authoritative operation descriptor driving `CLI`, `RPC`, `MCP`, and `GPUI` schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OperationSpec {
    /// Canonical operation identifier (for example `metro.start`).
    pub id: &'static str,
    /// Equivalent `xdev` `CLI` command string.
    pub cli_command: &'static str,
    /// `RPC` method name dispatched over `xdev rpc serve`.
    pub rpc_method: &'static str,
    /// `MCP` tool name exposed in `tools/list` (`[a-zA-Z0-9_-]`).
    pub mcp_tool: &'static str,
    /// Optional `xtoolbox` `GPUI` control group (`metro`, `devices`, `simulator`, `release`, `testing`, `cache`).
    pub gpui_group: Option<&'static str>,
    /// Optional `GPUI` action button label.
    pub gpui_label: Option<&'static str>,
    /// Whether the operation mutates runtime, build, or device state.
    pub mutating: bool,
    /// Concise description shared across `CLI`, `MCP`, and `GPUI`.
    pub description: &'static str,
    /// Typed parameter specifications.
    pub params: &'static [ParamSpec],
}

const DETECT_PARAMS: &[ParamSpec] = &[ParamSpec {
    name: "project_dir",
    param_type: "string",
    required: false,
    description: "Application Project directory (defaults to server working directory).",
}];

const PLAN_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "project_dir",
        param_type: "string",
        required: false,
        description: "Application Project directory (defaults to server working directory).",
    },
    ParamSpec {
        name: "configuration",
        param_type: "string",
        required: false,
        description: "Build configuration: Debug or Release.",
    },
];

const SCHEMA_PARAMS: &[ParamSpec] = &[ParamSpec {
    name: "format",
    param_type: "string",
    required: false,
    description: "Schema view: unified, mcp, or gpui.",
}];

const METRO_START_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "project_dir",
        param_type: "string",
        required: false,
        description: "Application Project directory to start Metro for.",
    },
    ParamSpec {
        name: "port",
        param_type: "integer",
        required: false,
        description: "Metro bundler TCP port (1..=65535, default 8081).",
    },
    ParamSpec {
        name: "host_mode",
        param_type: "string",
        required: false,
        description: "Reachability mode: lan, localhost, or tunnel.",
    },
    ParamSpec {
        name: "clear_cache",
        param_type: "boolean",
        required: false,
        description: "Clear Metro transformer caches on startup.",
    },
    ParamSpec {
        name: "dry_run",
        param_type: "boolean",
        required: false,
        description: "Plan and arm Metro control state without spawning an OS child process.",
    },
];

const SIM_BOOT_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "device",
        param_type: "string",
        required: true,
        description: "Target simulator UDID or device name.",
    },
    ParamSpec {
        name: "fresh",
        param_type: "boolean",
        required: false,
        description: "Pass --fresh to simctl boot.",
    },
];

const SIM_SHUTDOWN_PARAMS: &[ParamSpec] = &[ParamSpec {
    name: "device",
    param_type: "string",
    required: true,
    description: "Target simulator UDID or device name.",
}];

const BUILD_RELEASE_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "project_dir",
        param_type: "string",
        required: false,
        description: "Application Project directory.",
    },
    ParamSpec {
        name: "app_bundle",
        param_type: "string",
        required: false,
        description: "Existing compiled .app bundle path to package into an .ipa.",
    },
    ParamSpec {
        name: "output",
        param_type: "string",
        required: false,
        description: "Destination .ipa file path.",
    },
    ParamSpec {
        name: "export_method",
        param_type: "string",
        required: false,
        description: "Distribution export method: app-store, ad-hoc, or development.",
    },
    ParamSpec {
        name: "upload",
        param_type: "boolean",
        required: false,
        description: "Hand off verified .ipa to xtoolbox upload.",
    },
    ParamSpec {
        name: "no_verify",
        param_type: "boolean",
        required: false,
        description: "Skip offline App Store .ipa validation gates.",
    },
    ParamSpec {
        name: "dry_run",
        param_type: "boolean",
        required: false,
        description: "Validate inputs without writing .ipa or calling xtoolbox upload.",
    },
];

const TEST_SHARD_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "devices",
        param_type: "array",
        required: true,
        description: "Target device or simulator identifiers in the test pool.",
    },
    ParamSpec {
        name: "tests",
        param_type: "array",
        required: true,
        description: "Test case entries ({id, estimated_duration_ms}) to shard.",
    },
    ParamSpec {
        name: "strategy",
        param_type: "string",
        required: false,
        description: "Sharding strategy: round_robin or duration_balanced.",
    },
];

const CACHE_STATUS_PARAMS: &[ParamSpec] = &[
    ParamSpec {
        name: "triple",
        param_type: "string",
        required: false,
        description: "Target triple (for example arm64-apple-ios).",
    },
    ParamSpec {
        name: "swift_version",
        param_type: "string",
        required: false,
        description: "Swift toolchain version string.",
    },
    ParamSpec {
        name: "fingerprint",
        param_type: "string",
        required: false,
        description: "Native Fingerprint digest to inspect in local cache.",
    },
];

/// Single unified registry of all `xdev` `RPC`, `MCP`, and `GPUI` automation operations.
pub const AUTOMATION_OPERATIONS: &[OperationSpec] = &[
    OperationSpec {
        id: "ping",
        cli_command: "xdev rpc serve",
        rpc_method: "ping",
        mcp_tool: "xdev_ping",
        gpui_group: None,
        gpui_label: None,
        mutating: false,
        description: "Check liveness and protocol version of the xdev automation daemon.",
        params: &[],
    },
    OperationSpec {
        id: "status",
        cli_command: "xdev doctor --json",
        rpc_method: "status",
        mcp_tool: "xdev_status",
        gpui_group: Some("session"),
        gpui_label: Some("Daemon Status"),
        mutating: false,
        description: "Inspect host toolchain readiness, active project, and Metro control state.",
        params: &[],
    },
    OperationSpec {
        id: "schema",
        cli_command: "xdev schema --json",
        rpc_method: "schema",
        mcp_tool: "xdev_schema",
        gpui_group: None,
        gpui_label: None,
        mutating: false,
        description: "Export unified CLI, RPC, MCP, and GPUI automation schemas.",
        params: SCHEMA_PARAMS,
    },
    OperationSpec {
        id: "detect",
        cli_command: "xdev detect --json",
        rpc_method: "detect",
        mcp_tool: "xdev_detect",
        gpui_group: None,
        gpui_label: None,
        mutating: false,
        description: "Classify an Application Project (Expo, bare React Native, NitroUI, SwiftPM).",
        params: DETECT_PARAMS,
    },
    OperationSpec {
        id: "plan",
        cli_command: "xdev plan --json",
        rpc_method: "plan",
        mcp_tool: "xdev_plan",
        gpui_group: None,
        gpui_label: None,
        mutating: false,
        description: "Compute the read-only SwiftPM Build Graph plan and Native Fingerprint.",
        params: PLAN_PARAMS,
    },
    OperationSpec {
        id: "metro.start",
        cli_command: "xdev start",
        rpc_method: "metro.start",
        mcp_tool: "xdev_metro_start",
        gpui_group: Some("metro"),
        gpui_label: Some("Start Metro"),
        mutating: true,
        description: "Start or plan a managed Metro / NitroUI dev server session.",
        params: METRO_START_PARAMS,
    },
    OperationSpec {
        id: "metro.stop",
        cli_command: "xdev start",
        rpc_method: "metro.stop",
        mcp_tool: "xdev_metro_stop",
        gpui_group: Some("metro"),
        gpui_label: Some("Stop Metro"),
        mutating: true,
        description: "Stop the active managed Metro dev server session cleanly.",
        params: &[],
    },
    OperationSpec {
        id: "metro.status",
        cli_command: "xdev start",
        rpc_method: "metro.status",
        mcp_tool: "xdev_metro_status",
        gpui_group: Some("metro"),
        gpui_label: Some("Metro Status"),
        mutating: false,
        description: "Query live Metro dev server running state, port, and reload counter.",
        params: &[],
    },
    OperationSpec {
        id: "metro.reload",
        cli_command: "xdev start",
        rpc_method: "metro.reload",
        mcp_tool: "xdev_metro_reload",
        gpui_group: Some("metro"),
        gpui_label: Some("Reload JS Bundle"),
        mutating: true,
        description: "Trigger a Fast Refresh / JS reload on the active Metro session.",
        params: &[],
    },
    OperationSpec {
        id: "devices.list",
        cli_command: "xdev devices --json",
        rpc_method: "devices.list",
        mcp_tool: "xdev_devices_list",
        gpui_group: Some("devices"),
        gpui_label: Some("Refresh USB Devices"),
        mutating: false,
        description: "List USB-attached iOS devices reported by usbmuxd.",
        params: &[],
    },
    OperationSpec {
        id: "sim.list",
        cli_command: "xtoolbox simctl list devices --json",
        rpc_method: "sim.list",
        mcp_tool: "xdev_sim_list",
        gpui_group: Some("simulator"),
        gpui_label: Some("List Simulators"),
        mutating: false,
        description: "List available iOS simulators via simctl CLI contract.",
        params: &[],
    },
    OperationSpec {
        id: "sim.boot",
        cli_command: "xtoolbox simctl boot",
        rpc_method: "sim.boot",
        mcp_tool: "xdev_sim_boot",
        gpui_group: Some("simulator"),
        gpui_label: Some("Boot Simulator"),
        mutating: true,
        description: "Boot a target iOS simulator via simctl.",
        params: SIM_BOOT_PARAMS,
    },
    OperationSpec {
        id: "sim.shutdown",
        cli_command: "xtoolbox simctl shutdown",
        rpc_method: "sim.shutdown",
        mcp_tool: "xdev_sim_shutdown",
        gpui_group: Some("simulator"),
        gpui_label: Some("Shutdown Simulator"),
        mutating: true,
        description: "Shut down a running iOS simulator via simctl.",
        params: SIM_SHUTDOWN_PARAMS,
    },
    OperationSpec {
        id: "build.release",
        cli_command: "xdev build --release",
        rpc_method: "build.release",
        mcp_tool: "xdev_build_release",
        gpui_group: Some("release"),
        gpui_label: Some("Build Release IPA"),
        mutating: true,
        description: "Package, validate offline for App Store distribution, and optionally upload an .ipa.",
        params: BUILD_RELEASE_PARAMS,
    },
    OperationSpec {
        id: "test.shard",
        cli_command: "xdev ci init",
        rpc_method: "test.shard",
        mcp_tool: "xdev_test_shard",
        gpui_group: Some("testing"),
        gpui_label: Some("Plan Test Shards"),
        mutating: false,
        description: "Plan deterministic multi-device XCTest / XCUITest shards across a pool.",
        params: TEST_SHARD_PARAMS,
    },
    OperationSpec {
        id: "cache.status",
        cli_command: "xdev cache status --json",
        rpc_method: "cache.status",
        mcp_tool: "xdev_cache_status",
        gpui_group: Some("cache"),
        gpui_label: Some("Remote Cache Status"),
        mutating: false,
        description: "Inspect remote SwiftPM / XCFramework binary cache configuration without exposing secrets.",
        params: CACHE_STATUS_PARAMS,
    },
    OperationSpec {
        id: "shutdown",
        cli_command: "xdev rpc serve",
        rpc_method: "shutdown",
        mcp_tool: "xdev_rpc_shutdown",
        gpui_group: None,
        gpui_label: None,
        mutating: true,
        description: "Gracefully stop the running xdev RPC socket daemon.",
        params: &[],
    },
];

/// Incoming line-delimited `JSON` `RPC` request frame aligned with `xtoolbox` `STATE/rpc.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XdevRpcRequest {
    /// Wire protocol version (optional; defaults to [`XDEV_RPC_PROTOCOL_VERSION`]).
    #[serde(default)]
    pub protocol: Option<u32>,
    /// Caller request identifier echoed in [`XdevRpcResponse`].
    #[serde(default)]
    pub id: serde_json::Value,
    /// `RPC` method name (for example `ping`, `metro.start`, `sim.list`).
    pub method: String,
    /// Method parameters `JSON` value.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Structured error payload embedded in [`XdevRpcResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XdevRpcError {
    /// Machine-readable error code (`invalid_request`, `method_not_found`, `internal_error`).
    pub code: String,
    /// Human-readable diagnostic error message.
    pub message: String,
}

/// Outgoing line-delimited `JSON` `RPC` response frame aligned with `xtoolbox` `STATE/rpc.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XdevRpcResponse {
    /// Wire protocol version ([`XDEV_RPC_PROTOCOL_VERSION`]).
    pub protocol: u32,
    /// Echoed caller request identifier.
    pub id: serde_json::Value,
    /// `true` when the request succeeded.
    pub ok: bool,
    /// Result payload when `ok == true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Structured error payload when `ok == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<XdevRpcError>,
}

impl XdevRpcResponse {
    /// Builds a successful `RPC` response frame for `id` and `result`.
    #[must_use]
    pub const fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            protocol: XDEV_RPC_PROTOCOL_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error `RPC` response frame for `id`, `code`, and `message`.
    #[must_use]
    pub fn err(id: serde_json::Value, code: &str, message: impl Into<String>) -> Self {
        Self {
            protocol: XDEV_RPC_PROTOCOL_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(XdevRpcError {
                code: code.to_owned(),
                message: message.into(),
            }),
        }
    }
}

/// Incoming `MCP` `JSON-RPC` 2.0 request or notification frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRequest {
    /// `JSON-RPC` version (`"2.0"`).
    pub jsonrpc: String,
    /// Optional request identifier (`None` for notifications).
    #[serde(default)]
    pub id: Option<serde_json::Value>,
    /// `MCP` method name (`initialize`, `ping`, `tools/list`, `tools/call`).
    pub method: String,
    /// Optional method parameters object.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Structured `JSON-RPC` 2.0 error object inside [`McpResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpError {
    /// Standard `JSON-RPC` 2.0 numeric error code (for example `-32601`).
    pub code: i64,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error details.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// Outgoing `MCP` `JSON-RPC` 2.0 response frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResponse {
    /// `JSON-RPC` version (`"2.0"`).
    pub jsonrpc: String,
    /// Echoed request identifier (or `null` for parse errors).
    pub id: serde_json::Value,
    /// Result payload on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error payload on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<McpError>,
}

impl McpResponse {
    /// Builds a successful `JSON-RPC` 2.0 `MCP` response frame.
    #[must_use]
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: MCP_JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Builds a `JSON-RPC` 2.0 `MCP` error response frame.
    #[must_use]
    pub fn err(id: serde_json::Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: MCP_JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(McpError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Control descriptor emitted inside [`GpuiControlManifest`] for the `xtoolbox` `GPUI` desktop app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpuiControlEntry {
    /// Stable operation id (`metro.start`, `sim.boot`, etc.).
    pub id: &'static str,
    /// Display label for `GPUI` button or panel control.
    pub label: &'static str,
    /// Backing `RPC` method invoked over `xdev`'s `0600` UNIX socket.
    pub rpc_method: &'static str,
    /// Whether this control mutates live state.
    pub mutating: bool,
    /// Action description.
    pub description: &'static str,
    /// Typed parameter definitions.
    pub params: &'static [ParamSpec],
}

/// Grouped live control manifest exported for the `xtoolbox` `GPUI` desktop application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpuiControlManifest {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Wire protocol version aligned with `xtoolbox` `STATE/rpc.sock`.
    pub rpc_protocol_version: u32,
    /// Default socket filename inside `xtoolbox` `STATE` directory.
    pub default_socket_name: &'static str,
    /// `xdev` version producing this manifest.
    pub xdev_version: &'static str,
    /// Controls grouped deterministically by `gpui_group`.
    pub groups: BTreeMap<String, Vec<GpuiControlEntry>>,
}

/// Exports the single unified `CLI` / `RPC` / `MCP` / `GPUI` schema document as `JSON`.
#[must_use]
pub fn export_unified_schema() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "product": "xdev",
        "version": XDEV_VERSION,
        "rpc_protocol_version": XDEV_RPC_PROTOCOL_VERSION,
        "mcp_protocol_version": MCP_PROTOCOL_VERSION,
        "rpc_request_bytes_max": RPC_REQUEST_BYTES_MAX,
        "rpc_response_bytes_max": RPC_RESPONSE_BYTES_MAX,
        "operations": AUTOMATION_OPERATIONS,
        "mcp": mcp_tools_list(),
        "gpui": gpui_control_manifest(),
    })
}

/// Exports the `MCP` `tools/list` response payload derived directly from [`AUTOMATION_OPERATIONS`].
#[must_use]
pub fn mcp_tools_list() -> serde_json::Value {
    let tools: Vec<serde_json::Value> = AUTOMATION_OPERATIONS
        .iter()
        .map(|op| {
            let mut props = serde_json::Map::new();
            let mut required = Vec::new();
            for p in op.params {
                props.insert(
                    p.name.to_owned(),
                    serde_json::json!({
                        "type": p.param_type,
                        "description": p.description,
                    }),
                );
                if p.required {
                    required.push(serde_json::Value::String(p.name.to_owned()));
                }
            }
            serde_json::json!({
                "name": op.mcp_tool,
                "description": op.description,
                "inputSchema": {
                    "type": "object",
                    "properties": props,
                    "required": required,
                    "additionalProperties": false,
                }
            })
        })
        .collect();
    serde_json::json!({ "tools": tools })
}

/// Exports the grouped [`GpuiControlManifest`] for the `xtoolbox` `GPUI` desktop app.
#[must_use]
pub fn gpui_control_manifest() -> GpuiControlManifest {
    let mut groups: BTreeMap<String, Vec<GpuiControlEntry>> = BTreeMap::new();
    for op in AUTOMATION_OPERATIONS {
        if let Some(group) = op.gpui_group {
            groups
                .entry(group.to_owned())
                .or_default()
                .push(GpuiControlEntry {
                    id: op.id,
                    label: op.gpui_label.unwrap_or(op.id),
                    rpc_method: op.rpc_method,
                    mutating: op.mutating,
                    description: op.description,
                    params: op.params,
                });
        }
    }
    GpuiControlManifest {
        schema_version: 1,
        rpc_protocol_version: XDEV_RPC_PROTOCOL_VERSION,
        default_socket_name: "xdev-rpc.sock",
        xdev_version: XDEV_VERSION,
        groups,
    }
}

/// Looks up an [`OperationSpec`] by either its `MCP` tool name or its `RPC` method name.
#[must_use]
pub fn find_operation_for_mcp_tool(tool_name: &str) -> Option<&'static OperationSpec> {
    AUTOMATION_OPERATIONS
        .iter()
        .find(|op| op.mcp_tool == tool_name || op.rpc_method == tool_name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn unified_registry_drives_mcp_and_gpui_with_unique_names() {
        let mut ids = BTreeSet::new();
        let mut mcp_names = BTreeSet::new();
        for op in AUTOMATION_OPERATIONS {
            assert!(ids.insert(op.id));
            assert!(mcp_names.insert(op.mcp_tool));
            assert!(
                op.mcp_tool
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            );
        }

        let unified = export_unified_schema();
        assert_eq!(unified["rpc_protocol_version"], 1);
        assert_eq!(
            unified["mcp"]["tools"].as_array().unwrap().len(),
            AUTOMATION_OPERATIONS.len()
        );

        let gpui = gpui_control_manifest();
        assert!(gpui.groups.contains_key("metro"));
        assert!(gpui.groups.contains_key("devices"));
        assert!(gpui.groups.contains_key("simulator"));
        assert!(gpui.groups.contains_key("release"));
        assert!(gpui.groups.contains_key("testing"));
        assert_eq!(gpui.groups["metro"].len(), 4);
    }

    #[test]
    fn rpc_and_mcp_wire_frames_roundtrip_cleanly() {
        let req = XdevRpcRequest {
            protocol: Some(XDEV_RPC_PROTOCOL_VERSION),
            id: serde_json::json!(7),
            method: "metro.status".to_owned(),
            params: serde_json::json!({}),
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: XdevRpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, req);

        let resp = XdevRpcResponse::ok(serde_json::json!(7), serde_json::json!({"running": false}));
        assert!(resp.ok);
        assert!(resp.error.is_none());

        let mcp_ok = McpResponse::ok(serde_json::json!("a"), mcp_tools_list());
        assert_eq!(mcp_ok.jsonrpc, "2.0");
    }
}
