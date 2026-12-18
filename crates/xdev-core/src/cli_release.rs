//! Pure `CLI` parsers for Stage 5.3 commands (`build`, `cache`, `ci`, `schema`, `rpc`, `mcp`).

use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::cli_run_ios::require_value;
use crate::error::{ErrorCode, XdevError};
use crate::model::{BuildConfiguration, OutputFormat};
use crate::release::{CiWorkflowConfig, ExportMethod, ReleaseBuildOptions};

/// Subcommand action for `xdev cache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheAction {
    /// Print remote/local binary cache configuration status (never exposing tokens).
    Status,
    /// Prune older indexed native app bundles in the current project.
    Prune {
        /// Keep this many most recently modified apps.
        keep: u32,
        /// Report the selection without writing to disk.
        dry_run: bool,
    },
    /// Pull a verified `.tar.gz` archive from the remote binary cache.
    Pull {
        /// Output archive path to write atomically.
        output_path: PathBuf,
    },
    /// Push a local `.tar.gz` archive into the remote binary cache.
    Push {
        /// Source `.tar.gz` archive path to upload.
        input_path: PathBuf,
        /// Logical artifact label stored in manifest metadata.
        artifact_name: String,
    },
    /// Summarize disk usage of project build caches, shared XCFrameworks, and toolchains.
    Du {
        /// Optional project directory (`--project <dir>` or positional `[dir]`).
        project_dir: Option<PathBuf>,
    },
    /// Safely clean cached build artifacts while respecting active build/artifact locks.
    Clean {
        /// Optional specific project directory (`--project <dir>`).
        project_dir: Option<PathBuf>,
        /// Clean all project build directories and shared caches (`--all`).
        all: bool,
    },
}

/// Parsed options for `xdev cache <status|prune|pull|push|du|clean> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheCommandOptions {
    /// Subcommand action (`status`, `prune`, `pull`, `push`, `du`, `clean`).
    pub action: CacheAction,
    /// Target triple (`arm64-apple-ios`, etc.).
    pub triple: String,
    /// Swift toolchain version token.
    pub swift_version: String,
    /// Native Fingerprint or cache digest key.
    pub fingerprint: String,
    /// Optional `--url` override for `XDEV_REMOTE_CACHE_URL`.
    pub remote_url: Option<String>,
    /// Optional local cache root override (`--cache-dir`).
    pub cache_dir: Option<PathBuf>,
    /// Force `--offline` bypass (zero remote network requests).
    pub offline: bool,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Parsed options for `xdev ci init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiCommandOptions {
    /// Project root directory used to resolve default `.github/workflows/xdev-ios-ci.yml`.
    pub project_dir: PathBuf,
    /// Explicit output YAML path override (`--output`).
    pub output_path: Option<PathBuf>,
    /// Rendered workflow configuration.
    pub config: CiWorkflowConfig,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Format selector for `xdev schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaFormat {
    /// Complete unified `CLI` + `RPC` + `MCP` + `GPUI` schema document.
    Unified,
    /// `MCP` `tools/list` descriptor.
    Mcp,
    /// `xtoolbox` `GPUI` live control manifest.
    Gpui,
}

/// Parsed options for `xdev schema [--format unified|mcp|gpui] [--json]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaCommandOptions {
    /// Requested schema projection (`unified`, `mcp`, or `gpui`).
    pub format: SchemaFormat,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Parsed options for `xdev rpc serve [--socket <path>] [--max-requests <n>] [--json]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcCommandOptions {
    /// Project directory exposed via daemon `detect`/`plan`/`metro.start`.
    pub project_dir: PathBuf,
    /// Explicit UNIX domain socket path override.
    pub socket_path: Option<PathBuf>,
    /// Optional bounded request count before server exits cleanly.
    pub max_requests: Option<u64>,
    /// Output format (`Human` or `Json`).
    pub output_format: OutputFormat,
}

/// Parsed options for `xdev mcp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCommandOptions {
    /// Project directory exposed to `MCP` tool calls.
    pub project_dir: PathBuf,
}

/// Parses `xdev build ...` into [`Command::Build`].
pub(crate) fn parse_build_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut opts = ReleaseBuildOptions {
        project_dir: default_dir.to_path_buf(),
        configuration: BuildConfiguration::Debug,
        app_bundle: None,
        output: None,
        export_method: ExportMethod::Development,
        provisioning_profile: None,
        upload: false,
        no_verify: false,
        dry_run: false,
        output_format: OutputFormat::Human,
    };
    let mut state = BuildParseState::default();
    let mut idx = 0usize;

    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help);
        }
        let consumed = apply_build_token(token, args.get(idx + 1), &mut opts, &mut state)?;
        idx += consumed;
    }

    if state.saw_release && state.explicit_config == Some(BuildConfiguration::Debug) {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "conflicting flags: cannot combine --release with --configuration Debug",
        ));
    }
    if state.saw_release || state.explicit_config == Some(BuildConfiguration::Release) {
        opts.configuration = BuildConfiguration::Release;
        if !state.explicit_export_method {
            opts.export_method = ExportMethod::AppStore;
        }
    }
    Ok(Command::Build(opts))
}

#[derive(Default)]
struct BuildParseState {
    positional_set: bool,
    saw_release: bool,
    explicit_config: Option<BuildConfiguration>,
    explicit_export_method: bool,
}

fn apply_build_token(
    token: &str,
    next: Option<&String>,
    opts: &mut ReleaseBuildOptions,
    state: &mut BuildParseState,
) -> Result<usize, XdevError> {
    if !token.starts_with('-') {
        if state.positional_set {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unexpected positional argument for build: '{token}'"),
            ));
        }
        opts.project_dir = PathBuf::from(token);
        state.positional_set = true;
        return Ok(1);
    }
    match token {
        "--release" => {
            state.saw_release = true;
            Ok(1)
        }
        "--upload" => {
            opts.upload = true;
            Ok(1)
        }
        "--no-verify" => {
            opts.no_verify = true;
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
        _ => apply_build_value_flag(token, next, opts, state),
    }
}

fn apply_build_value_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut ReleaseBuildOptions,
    state: &mut BuildParseState,
) -> Result<usize, XdevError> {
    match flag {
        "--configuration" => {
            let raw = require_value(flag, next)?;
            let cfg = parse_config_value(raw)?;
            state.explicit_config = Some(cfg);
            opts.configuration = cfg;
            Ok(2)
        }
        "--app-bundle" => {
            opts.app_bundle = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "-o" | "--output" => {
            opts.output = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--export-method" => {
            opts.export_method = ExportMethod::parse(require_value(flag, next)?)?;
            state.explicit_export_method = true;
            Ok(2)
        }
        "--profile" => {
            opts.provisioning_profile = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for build: '{flag}'"),
        )),
    }
}

fn parse_config_value(raw: &str) -> Result<BuildConfiguration, XdevError> {
    if raw.eq_ignore_ascii_case("debug") {
        Ok(BuildConfiguration::Debug)
    } else if raw.eq_ignore_ascii_case("release") {
        Ok(BuildConfiguration::Release)
    } else {
        Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid --configuration '{raw}' (expected Debug or Release)"),
        ))
    }
}

/// Parses `xdev cache <status|prune|pull|push|du|clean> ...` into [`Command::Cache`].
pub(crate) fn parse_cache_args(args: &[String]) -> Result<Command, XdevError> {
    let Some(sub) = args.first() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "missing subcommand after `cache` (expected status, prune, pull, push, du, or clean)",
        ));
    };
    if matches!(sub.as_str(), "-h" | "--help") {
        return Ok(Command::Help);
    }
    let rest = args.get(1..).unwrap_or(&[]);
    let mut parsed = CacheRawFlags::default();
    let mut idx = 0usize;
    while idx < rest.len() {
        let Some(token) = rest.get(idx) else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help);
        }
        let next = rest.get(idx + 1);
        idx += if sub == "prune" {
            apply_prune_flag(token, next, &mut parsed)?
        } else {
            apply_cache_flag(token, next, &mut parsed)?
        };
    }
    build_cache_command(sub, parsed)
}

fn apply_prune_flag(
    flag: &str,
    next: Option<&String>,
    out: &mut CacheRawFlags,
) -> Result<usize, XdevError> {
    match flag {
        "--json" => apply_cache_flag(flag, next, out),
        "--dry-run" => {
            out.dry_run = true;
            Ok(1)
        }
        "--keep" if out.keep.is_none() => {
            out.keep = Some(require_value(flag, next)?.parse::<u32>().map_err(|_| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    "--keep requires a nonnegative integer",
                )
            })?);
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid or repeated cache prune option: {flag}"),
        )),
    }
}

struct CacheRawFlags {
    keep: Option<u32>,
    dry_run: bool,
    triple: Option<String>,
    swift: Option<String>,
    fingerprint: Option<String>,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    artifact: Option<String>,
    url: Option<String>,
    cache_dir: Option<PathBuf>,
    project_dir: Option<PathBuf>,
    all: bool,
    offline: bool,
    output_format: OutputFormat,
}

impl Default for CacheRawFlags {
    fn default() -> Self {
        Self {
            keep: None,
            dry_run: false,
            triple: None,
            swift: None,
            fingerprint: None,
            input: None,
            output: None,
            artifact: None,
            url: None,
            cache_dir: None,
            project_dir: None,
            all: false,
            offline: false,
            output_format: OutputFormat::Human,
        }
    }
}

fn apply_cache_flag(
    flag: &str,
    next: Option<&String>,
    out: &mut CacheRawFlags,
) -> Result<usize, XdevError> {
    match flag {
        "--offline" => {
            out.offline = true;
            Ok(1)
        }
        "--all" => {
            out.all = true;
            Ok(1)
        }
        "--json" => {
            out.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--triple" => {
            out.triple = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--swift" => {
            out.swift = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--fingerprint" => {
            out.fingerprint = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--input" => {
            out.input = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "-o" | "--output" => {
            out.output = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--artifact" => {
            out.artifact = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--url" => {
            out.url = Some(require_value(flag, next)?.to_owned());
            Ok(2)
        }
        "--cache-dir" => {
            out.cache_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--project" => {
            out.project_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        _ if !flag.starts_with('-') && out.project_dir.is_none() => {
            out.project_dir = Some(PathBuf::from(flag));
            Ok(1)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag or extra argument for cache: '{flag}'"),
        )),
    }
}

fn build_cache_action(sub: &str, flags: &mut CacheRawFlags) -> Result<CacheAction, XdevError> {
    match sub {
        "prune" => Ok(CacheAction::Prune {
            keep: flags.keep.unwrap_or(1),
            dry_run: flags.dry_run,
        }),
        "status" if flags.project_dir.is_none() && !flags.all => Ok(CacheAction::Status),
        "pull" if flags.project_dir.is_none() && !flags.all => Ok(CacheAction::Pull {
            output_path: flags.output.take().ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    "`xdev cache pull` requires --output <path>",
                )
            })?,
        }),
        "push" if flags.project_dir.is_none() && !flags.all => Ok(CacheAction::Push {
            input_path: flags.input.take().ok_or_else(|| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    "`xdev cache push` requires --input <archive.tar.gz>",
                )
            })?,
            artifact_name: flags
                .artifact
                .take()
                .unwrap_or_else(|| "xcframework-bundle".to_owned()),
        }),
        "du" if !flags.all => Ok(CacheAction::Du {
            project_dir: flags.project_dir.take(),
        }),
        "du" => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`xdev cache du` already inspects all caches; remove `--all`",
        )),
        "clean" if flags.all && flags.project_dir.is_some() => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`--project` and `--all` are mutually exclusive in `xdev cache clean`",
        )),
        "clean" => Ok(CacheAction::Clean {
            project_dir: flags.project_dir.take(),
            all: flags.all,
        }),
        "status" | "pull" | "push" => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "`--project` and `--all` apply only to `xdev cache du|clean`",
        )),
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!(
                "unknown cache subcommand '{other}' (expected status, prune, pull, push, du, or clean)"
            ),
        )),
    }
}

fn build_cache_command(sub: &str, mut flags: CacheRawFlags) -> Result<Command, XdevError> {
    let triple = flags
        .triple
        .take()
        .unwrap_or_else(|| "arm64-apple-ios".to_owned());
    let swift_version = flags.swift.take().unwrap_or_else(|| "6.2.0".to_owned());
    let action = build_cache_action(sub, &mut flags)?;

    let fingerprint = match (&action, flags.fingerprint) {
        (_, Some(fp)) => fp,
        (CacheAction::Prune { .. }, None) => "prune".to_owned(),
        (CacheAction::Status, None) => "status".to_owned(),
        (CacheAction::Du { .. }, None) => "du".to_owned(),
        (CacheAction::Clean { .. }, None) => "clean".to_owned(),
        (_, None) => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                "`xdev cache pull|push` requires --fingerprint <digest>",
            ));
        }
    };

    Ok(Command::Cache(CacheCommandOptions {
        action,
        triple,
        swift_version,
        fingerprint,
        remote_url: flags.url,
        cache_dir: flags.cache_dir,
        offline: flags.offline,
        output_format: flags.output_format,
    }))
}

/// Parses `xdev ci init ...` into [`Command::Ci`].
pub(crate) fn parse_ci_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let Some(sub) = args.first() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "missing subcommand after `ci` (expected `xdev ci init`)",
        ));
    };
    if matches!(sub.as_str(), "-h" | "--help") {
        return Ok(Command::Help);
    }
    if sub != "init" {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown ci subcommand '{sub}' (expected `init`)"),
        ));
    }

    let mut opts = CiCommandOptions {
        project_dir: default_dir.to_path_buf(),
        output_path: None,
        config: CiWorkflowConfig::default(),
        output_format: OutputFormat::Human,
    };
    let rest = args.get(1..).unwrap_or(&[]);
    let mut idx = 0usize;
    while idx < rest.len() {
        let Some(token) = rest.get(idx) else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help);
        }
        idx += apply_ci_flag(token, rest.get(idx + 1), &mut opts)?;
    }
    Ok(Command::Ci(opts))
}

fn apply_ci_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut CiCommandOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--remote-cache" => {
            opts.config.remote_cache = true;
            Ok(1)
        }
        "--release-ipa" => {
            opts.config.include_release_ipa = true;
            Ok(1)
        }
        "--upload" => {
            opts.config.include_release_ipa = true;
            opts.config.upload_testflight = true;
            Ok(1)
        }
        "--json" => {
            opts.output_format = OutputFormat::Json;
            Ok(1)
        }
        "-o" | "--output" => {
            opts.output_path = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--shards" => {
            let raw = require_value(flag, next)?;
            let shards = raw.parse::<u16>().map_err(|_| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid --shards '{raw}' (expected 1..=32)"),
                )
            })?;
            if shards == 0 || shards > 32 {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("--shards must be within 1..=32, got {shards}"),
                ));
            }
            opts.config.shards = shards;
            Ok(2)
        }
        "--min-coverage" => {
            let raw = require_value(flag, next)?;
            let pct = raw.parse::<u8>().map_err(|_| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid --min-coverage '{raw}' (expected 0..=100)"),
                )
            })?;
            if pct > 100 {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("--min-coverage must be within 0..=100, got {pct}"),
                ));
            }
            opts.config.min_coverage_pct = Some(pct);
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for ci init: '{flag}'"),
        )),
    }
}

/// Parses `xdev schema [--format unified|mcp|gpui] [--json]` into [`Command::Schema`].
pub(crate) fn parse_schema_args(args: &[String]) -> Result<Command, XdevError> {
    let mut format = SchemaFormat::Unified;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--format" => {
                let raw = require_value("--format", args.get(idx + 1))?;
                format = match raw {
                    "unified" => SchemaFormat::Unified,
                    "mcp" => SchemaFormat::Mcp,
                    "gpui" => SchemaFormat::Gpui,
                    _ => {
                        return Err(XdevError::new(
                            ErrorCode::InvalidArgument,
                            format!("invalid --format '{raw}' (expected unified, mcp, or gpui)"),
                        ));
                    }
                };
                idx += 2;
            }
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for schema: '{other}'"),
                ));
            }
        }
    }
    Ok(Command::Schema(SchemaCommandOptions {
        format,
        output_format,
    }))
}

/// Parses `xdev rpc serve [--socket <path>] [--max-requests <n>] [--json]` into [`Command::Rpc`].
pub(crate) fn parse_rpc_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let Some(sub) = args.first() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "missing subcommand after `rpc` (expected `xdev rpc serve`)",
        ));
    };
    if matches!(sub.as_str(), "-h" | "--help") {
        return Ok(Command::Help);
    }
    if sub != "serve" {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown rpc subcommand '{sub}' (expected `serve`)"),
        ));
    }

    let mut opts = RpcCommandOptions {
        project_dir: default_dir.to_path_buf(),
        socket_path: None,
        max_requests: None,
        output_format: OutputFormat::Human,
    };
    let rest = args.get(1..).unwrap_or(&[]);
    let mut idx = 0usize;
    while idx < rest.len() {
        let Some(token) = rest.get(idx) else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help);
        }
        idx += apply_rpc_flag(token, rest.get(idx + 1), &mut opts)?;
    }
    Ok(Command::Rpc(opts))
}

fn apply_rpc_flag(
    flag: &str,
    next: Option<&String>,
    opts: &mut RpcCommandOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--json" => {
            opts.output_format = OutputFormat::Json;
            Ok(1)
        }
        "--socket" => {
            opts.socket_path = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--project" => {
            opts.project_dir = PathBuf::from(require_value(flag, next)?);
            Ok(2)
        }
        "--max-requests" => {
            let raw = require_value(flag, next)?;
            let cap = raw.parse::<u64>().map_err(|_| {
                XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid --max-requests '{raw}' (expected positive integer)"),
                )
            })?;
            if cap == 0 {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "--max-requests must be at least 1",
                ));
            }
            opts.max_requests = Some(cap);
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for rpc serve: '{flag}'"),
        )),
    }
}

/// Parses `xdev mcp [--project <dir>]` into [`Command::Mcp`].
pub(crate) fn parse_mcp_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut project_dir = default_dir.to_path_buf();
    let mut idx = 0usize;
    while idx < args.len() {
        let Some(token) = args.get(idx) else {
            break;
        };
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--project" => {
                project_dir = PathBuf::from(require_value("--project", args.get(idx + 1))?);
                idx += 2;
            }
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for mcp: '{other}'"),
                ));
            }
        }
    }
    Ok(Command::Mcp(McpCommandOptions { project_dir }))
}
