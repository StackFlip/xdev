//! Parser for `xdev run:ios` flags matching upstream `@expo/cli` (`expo run:ios`).

use std::path::{Path, PathBuf};

use crate::error::{ErrorCode, XdevError};
use crate::model::{
    BuildCachePolicy, BuildConfiguration, BundlerPolicy, DEFAULT_METRO_PORT, DeviceSelector,
    InstallPolicy, OutputFormat, RebundlePolicy, RunIosOptions,
};
use crate::simctl::{SimArch, SimOsPlatform};

/// Parses a validated TCP port in `1..=65535`.
pub(crate) fn parse_port(flag: &str, raw: &str) -> Result<u16, XdevError> {
    let port = raw.parse::<u16>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid value for {flag}: '{raw}' (expected integer 1..=65535)"),
        )
    })?;
    if port == 0 {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid value for {flag}: port 0 is not allowed"),
        ));
    }
    Ok(port)
}

/// Parses `run:ios` arguments into [`RunIosOptions`].
pub(crate) fn parse_run_ios_args(
    args: &[String],
    default_dir: &Path,
) -> Result<RunIosOptions, XdevError> {
    let mut options = RunIosOptions {
        project_dir: default_dir.to_path_buf(),
        configuration: BuildConfiguration::Debug,
        device: DeviceSelector::Auto,
        port: DEFAULT_METRO_PORT,
        scheme: None,
        binary: None,
        output: None,
        build_dir: None,
        dev_client_ipa: None,
        build_cache: BuildCachePolicy::Reuse,
        install: InstallPolicy::Install,
        bundler: BundlerPolicy::Start,
        rebundle: RebundlePolicy::Default,
        simulator: false,
        sim_os: None,
        sim_arch: None,
        output_format: OutputFormat::Human,
    };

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
                    format!("unexpected positional argument for run:ios: '{token}'"),
                ));
            }
            options.project_dir = PathBuf::from(token);
            positional_set = true;
            index += 1;
            continue;
        }
        let consumed = apply_run_ios_flag(token, args.get(index + 1), &mut options)?;
        index += consumed;
    }

    Ok(options)
}

fn apply_run_ios_flag(
    flag: &str,
    next: Option<&String>,
    options: &mut RunIosOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--no-build-cache" => {
            options.build_cache = BuildCachePolicy::Bypass;
            Ok(1)
        }
        "--no-install" => {
            options.install = InstallPolicy::SkipInstall;
            Ok(1)
        }
        "--no-bundler" => {
            options.bundler = BundlerPolicy::Skip;
            Ok(1)
        }
        "--unstable-rebundle" => {
            options.rebundle = RebundlePolicy::UnstableRebundle;
            Ok(1)
        }
        "--simulator" => {
            options.simulator = true;
            Ok(1)
        }
        "--json" => {
            options.output_format = OutputFormat::Json;
            Ok(1)
        }
        _ => apply_run_ios_value_flag(flag, next, options),
    }
}

fn apply_run_ios_value_flag(
    flag: &str,
    next: Option<&String>,
    options: &mut RunIosOptions,
) -> Result<usize, XdevError> {
    match flag {
        "--configuration" => {
            let value = require_value(flag, next)?;
            options.configuration = parse_configuration(value)?;
            Ok(2)
        }
        "-p" | "--port" => {
            let value = require_value(flag, next)?;
            options.port = parse_port(flag, value)?;
            Ok(2)
        }
        "-d" | "--device" => {
            if let Some(value) = optional_value(next) {
                options.device = if value.eq_ignore_ascii_case("generic") {
                    DeviceSelector::GenericBuildOnly
                } else {
                    DeviceSelector::Named(value.to_owned())
                };
                Ok(2)
            } else {
                options.device = DeviceSelector::Auto;
                Ok(1)
            }
        }
        "--scheme" => {
            if let Some(value) = optional_value(next) {
                options.scheme = Some(value.to_owned());
                Ok(2)
            } else {
                options.scheme = None;
                Ok(1)
            }
        }
        "--build-dir" => {
            options.build_dir = Some(PathBuf::from(require_value(flag, next)?));
            Ok(2)
        }
        "--binary" => {
            let value = require_value(flag, next)?;
            options.binary = Some(PathBuf::from(value));
            Ok(2)
        }
        "-o" | "--output" => {
            let value = require_value(flag, next)?;
            options.output = Some(PathBuf::from(value));
            Ok(2)
        }
        "--dev-client" => {
            let value = require_value(flag, next)?;
            options.dev_client_ipa = Some(PathBuf::from(value));
            Ok(2)
        }
        "--os" => {
            let value = require_value(flag, next)?;
            options.sim_os = Some(SimOsPlatform::parse(value)?);
            Ok(2)
        }
        "--arch" => {
            let value = require_value(flag, next)?;
            options.sim_arch = Some(SimArch::parse(value)?);
            Ok(2)
        }
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unknown flag for run:ios: '{flag}'"),
        )
        .with_hint("run `xdev --help` to inspect supported flags")),
    }
}

fn parse_configuration(raw: &str) -> Result<BuildConfiguration, XdevError> {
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

pub(crate) fn require_value<'a>(
    flag: &str,
    next: Option<&'a String>,
) -> Result<&'a str, XdevError> {
    match next {
        Some(value) if !value.is_empty() && !value.starts_with('-') => Ok(value.as_str()),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("missing value for {flag}"),
        )),
    }
}

pub(crate) fn optional_value(next: Option<&String>) -> Option<&str> {
    next.filter(|value| !value.is_empty() && !value.starts_with('-'))
        .map(String::as_str)
}
