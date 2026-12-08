//! Parser for `xdev start` flags matching upstream `@expo/cli` (`expo start`).

use std::path::{Path, PathBuf};

use crate::cli_run_ios::{optional_value, parse_port, require_value};
use crate::error::{ErrorCode, XdevError};
use crate::model::{
    BundleMode, CacheResetPolicy, DEFAULT_METRO_PORT, MetroHostMode, MinifyPolicy, NetworkMode,
    OutputFormat, StartOptions, StartPlatforms, StartRuntimeTarget, TransportScheme,
};

/// Parses `start` arguments into [`StartOptions`].
pub(crate) fn parse_start_args(
    args: &[String],
    default_dir: &Path,
) -> Result<StartOptions, XdevError> {
    let mut options = StartOptions {
        project_dir: default_dir.to_path_buf(),
        platforms: StartPlatforms::default(),
        runtime_target: StartRuntimeTarget::Default,
        cache_reset: CacheResetPolicy::Keep,
        max_workers: None,
        bundle_mode: BundleMode::Development,
        minify: MinifyPolicy::Default,
        host_mode: MetroHostMode::Lan,
        tunnel_provider: None,
        network_mode: NetworkMode::Online,
        transport: TransportScheme::Http,
        scheme: None,
        port: DEFAULT_METRO_PORT,
        private_key_path: None,
        output_format: OutputFormat::Human,
    };

    let mut host_mode_explicit = false;
    let mut positional_set = false;
    let mut index: usize = 0;

    while index < args.len() {
        let Some(token) = args.get(index) else {
            break;
        };
        if !token.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for start: '{token}'"),
                ));
            }
            options.project_dir = PathBuf::from(token);
            positional_set = true;
            index += 1;
            continue;
        }
        let consumed = apply_start_flag(
            token,
            args.get(index + 1),
            &mut options,
            &mut host_mode_explicit,
        )?;
        index += consumed;
    }

    Ok(options)
}

fn apply_start_flag(
    flag: &str,
    next: Option<&String>,
    options: &mut StartOptions,
    host_mode_explicit: &mut bool,
) -> Result<usize, XdevError> {
    match flag {
        "-a" | "--android" => {
            options.platforms.android = true;
            Ok(1)
        }
        "-i" | "--ios" => {
            options.platforms.ios = true;
            Ok(1)
        }
        "-w" | "--web" => {
            options.platforms.web = true;
            Ok(1)
        }
        "-d" | "--dev-client" => set_runtime_target(options, StartRuntimeTarget::DevClient),
        "-g" | "--go" => set_runtime_target(options, StartRuntimeTarget::ExpoGo),
        "-c" | "--clear" | "--reset-cache" => {
            options.cache_reset = CacheResetPolicy::Clear;
            Ok(1)
        }
        "--no-dev" => {
            options.bundle_mode = BundleMode::Production;
            Ok(1)
        }
        "--minify" => {
            options.minify = MinifyPolicy::Minify;
            Ok(1)
        }
        "--offline" => {
            options.network_mode = NetworkMode::Offline;
            Ok(1)
        }
        "--https" => {
            options.transport = TransportScheme::Https;
            Ok(1)
        }
        "--json" => {
            options.output_format = OutputFormat::Json;
            Ok(1)
        }
        _ => apply_start_value_or_host_flag(flag, next, options, host_mode_explicit),
    }
}

fn apply_start_value_or_host_flag(
    flag: &str,
    next: Option<&String>,
    options: &mut StartOptions,
    host_mode_explicit: &mut bool,
) -> Result<usize, XdevError> {
    match flag {
        "--lan" => set_host_mode(options, host_mode_explicit, MetroHostMode::Lan).map(|()| 1),
        "--localhost" => {
            set_host_mode(options, host_mode_explicit, MetroHostMode::Localhost).map(|()| 1)
        }
        "--tunnel" => {
            set_host_mode(options, host_mode_explicit, MetroHostMode::Tunnel)?;
            if let Some(provider) = optional_value(next) {
                options.tunnel_provider = Some(provider.to_owned());
                Ok(2)
            } else {
                Ok(1)
            }
        }
        "-m" | "--host" => {
            let value = require_value(flag, next)?;
            let mode = parse_host_mode(value)?;
            set_host_mode(options, host_mode_explicit, mode)?;
            Ok(2)
        }
        "-p" | "--port" => {
            let value = require_value(flag, next)?;
            options.port = parse_port(flag, value)?;
            Ok(2)
        }
        "--max-workers" => {
            let value = require_value(flag, next)?;
            let workers = parse_max_workers(value)?;
            options.max_workers = Some(workers);
            Ok(2)
        }
        "--scheme" => {
            let value = require_value(flag, next)?;
            options.scheme = Some(value.to_owned());
            Ok(2)
        }
        "--private-key-path" => {
            let value = require_value(flag, next)?;
            options.private_key_path = Some(PathBuf::from(value));
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for start: '{flag}'"),
        )
        .with_hint("run `xdev --help` to inspect supported flags")),
    }
}

fn set_runtime_target(
    options: &mut StartOptions,
    target: StartRuntimeTarget,
) -> Result<usize, XdevError> {
    if options.runtime_target != StartRuntimeTarget::Default && options.runtime_target != target {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "cannot specify both --dev-client and --go",
        ));
    }
    options.runtime_target = target;
    Ok(1)
}

fn set_host_mode(
    options: &mut StartOptions,
    explicit: &mut bool,
    mode: MetroHostMode,
) -> Result<(), XdevError> {
    if *explicit && options.host_mode != mode {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "conflicting host mode flags (choose one of --lan, --localhost, --tunnel, or --host)",
        ));
    }
    options.host_mode = mode;
    *explicit = true;
    Ok(())
}

fn parse_host_mode(raw: &str) -> Result<MetroHostMode, XdevError> {
    match raw {
        "lan" => Ok(MetroHostMode::Lan),
        "tunnel" => Ok(MetroHostMode::Tunnel),
        "localhost" => Ok(MetroHostMode::Localhost),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid --host value '{raw}' (expected lan, tunnel, or localhost)"),
        )),
    }
}

fn parse_max_workers(raw: &str) -> Result<u32, XdevError> {
    let workers = raw.parse::<u32>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid --max-workers value '{raw}' (expected positive integer)"),
        )
    })?;
    if workers == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "--max-workers must be at least 1",
        ));
    }
    Ok(workers)
}
