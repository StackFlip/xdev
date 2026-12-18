//! CLI parsers for `xdev sim` and `xdev test` simulator workflows.

use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::cli_run_ios::require_value;
use crate::error::{ErrorCode, XdevError};
use crate::model::{DeviceSelector, OutputFormat};
use crate::simctl::{
    DEFAULT_LOG_STREAM_TIMEOUT_SECS, LOG_STREAM_TIMEOUT_SECS_MAX, SimArch, SimCommand,
    SimListFilter, SimOsPlatform, TestOptions,
};

const SIM_ACTIONS: &str = "expected one of: list, create, delete, erase, boot, bootstatus, shutdown, clone, pair, unpair, install, launch, logs";

/// Parses `xdev sim <subcommand> ...` tokens after `sim`.
pub(crate) fn parse_sim_command(args: &[String]) -> Result<Command, XdevError> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "missing subcommand after `xdev sim`",
        )
        .with_hint(SIM_ACTIONS));
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        return Ok(Command::Help);
    }
    if rest.iter().any(|tok| tok == "-h" || tok == "--help") {
        return Ok(Command::Help);
    }

    let sim_cmd = match sub.as_str() {
        "list" => parse_sim_list(rest)?,
        "boot" => parse_sim_boot(rest)?,
        "create" => parse_sim_create(rest)?,
        "delete" | "erase" | "bootstatus" | "shutdown" => parse_device_action(sub, rest)?,
        "clone" => parse_sim_clone(rest)?,
        "pair" => parse_sim_pair(rest)?,
        "unpair" => parse_sim_unpair(rest)?,
        "install" => parse_sim_install(rest)?,
        "launch" => parse_sim_launch(rest)?,
        "logs" => parse_sim_logs(rest)?,
        other => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unknown `xdev sim` subcommand `{other}`"),
            )
            .with_hint(SIM_ACTIONS));
        }
    };
    Ok(Command::Sim(sim_cmd))
}

fn parse_sim_list(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut filter = SimListFilter::All;
    let mut filter_set = false;
    let mut available_only = false;
    let mut os = None;
    let mut arch = None;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0_usize;

    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        match tok.as_str() {
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--available" | "available" => {
                available_only = true;
                idx += 1;
            }
            "--os" => {
                os = Some(SimOsPlatform::parse(require_value(
                    "--os",
                    args.get(idx + 1),
                )?)?);
                idx += 2;
            }
            "--arch" => {
                arch = Some(SimArch::parse(require_value("--arch", args.get(idx + 1))?)?);
                idx += 2;
            }
            "devices" | "devicetypes" | "runtimes" | "pairs" if !filter_set => {
                filter = match tok.as_str() {
                    "devices" => SimListFilter::Devices,
                    "devicetypes" => SimListFilter::DeviceTypes,
                    "runtimes" => SimListFilter::Runtimes,
                    "pairs" => SimListFilter::Pairs,
                    _ => SimListFilter::All,
                };
                filter_set = true;
                idx += 1;
            }
            other => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected argument for `xdev sim list`: `{other}`"),
                ));
            }
        }
    }

    Ok(SimCommand::List {
        filter,
        available_only,
        os,
        arch,
        output_format,
    })
}

fn parse_sim_boot(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut device: Option<String> = None;
    let mut os = None;
    let mut arch = None;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0_usize;

    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        match tok.as_str() {
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--os" => {
                os = Some(SimOsPlatform::parse(require_value(
                    "--os",
                    args.get(idx + 1),
                )?)?);
                idx += 2;
            }
            "--arch" => {
                arch = Some(SimArch::parse(require_value("--arch", args.get(idx + 1))?)?);
                idx += 2;
            }
            other if other.starts_with('-') => {
                return Err(unknown_sim_flag("boot", other));
            }
            pos => {
                assign_single_positional("boot", &mut device, pos)?;
                idx += 1;
            }
        }
    }

    let dev = require_positional("boot", "<device>", device)?;
    Ok(SimCommand::Boot {
        device: dev,
        os,
        arch,
        output_format,
    })
}

fn parse_sim_create(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut output_format = OutputFormat::Human;
    let mut pos = Vec::with_capacity(3);
    for tok in args {
        match tok.as_str() {
            "--json" => output_format = OutputFormat::Json,
            flag if flag.starts_with('-') => return Err(unknown_sim_flag("create", flag)),
            val if val.trim().is_empty() || pos.len() >= 3 => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid argument for `xdev sim create`: `{val}`"),
                )
                .with_hint("xdev sim create <name> <device-type> [runtime]"));
            }
            _ => pos.push(tok.clone()),
        }
    }
    let mut pos = pos.into_iter();
    Ok(SimCommand::Create {
        name: require_positional("create", "<name>", pos.next())?,
        device_type: require_positional("create", "<device-type>", pos.next())?,
        runtime: pos.next(),
        output_format,
    })
}

fn parse_device_action(sub: &str, args: &[String]) -> Result<SimCommand, XdevError> {
    let mut device = None;
    let mut boot_if_needed = false;
    let mut output_format = OutputFormat::Human;
    for tok in args {
        match tok.as_str() {
            "--json" => output_format = OutputFormat::Json,
            "-b" if sub == "bootstatus" && !boot_if_needed => boot_if_needed = true,
            flag if flag.starts_with('-') => return Err(unknown_sim_flag(sub, flag)),
            pos => assign_single_positional(sub, &mut device, pos)?,
        }
    }
    let device = require_positional(sub, "<device>", device.filter(|s| !s.trim().is_empty()))?;
    Ok(match sub {
        "bootstatus" => SimCommand::BootStatus {
            device,
            boot_if_needed,
            output_format,
        },
        "delete" => SimCommand::Delete {
            device,
            output_format,
        },
        "erase" => SimCommand::Erase {
            device,
            output_format,
        },
        _ => SimCommand::Shutdown {
            device,
            output_format,
        },
    })
}

fn parse_sim_clone(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut pos: Vec<String> = Vec::with_capacity(2);
    let mut output_format = OutputFormat::Human;

    for tok in args {
        match tok.as_str() {
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => return Err(unknown_sim_flag("clone", other)),
            val => {
                if pos.len() >= 2 {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected argument for `xdev sim clone`: `{val}`"),
                    ));
                }
                pos.push(val.to_owned());
            }
        }
    }

    let device = require_positional("clone", "<device>", pos.first().cloned())?;
    let new_name = require_positional("clone", "<new-name>", pos.get(1).cloned())?;
    if new_name.trim().is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "cloned simulator name cannot be empty",
        ));
    }
    Ok(SimCommand::Clone {
        device,
        new_name,
        output_format,
    })
}

fn parse_sim_pair(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut pos: Vec<String> = Vec::with_capacity(2);
    let mut output_format = OutputFormat::Human;

    for tok in args {
        match tok.as_str() {
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => return Err(unknown_sim_flag("pair", other)),
            val => {
                if pos.len() >= 2 {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected argument for `xdev sim pair`: `{val}`"),
                    ));
                }
                pos.push(val.to_owned());
            }
        }
    }

    let watch_device = require_positional("pair", "<watch-device>", pos.first().cloned())?;
    let phone_device = require_positional("pair", "<phone-device>", pos.get(1).cloned())?;
    Ok(SimCommand::Pair {
        watch_device,
        phone_device,
        output_format,
    })
}

fn parse_sim_unpair(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut pair_udid: Option<String> = None;
    let mut output_format = OutputFormat::Human;

    for tok in args {
        match tok.as_str() {
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => return Err(unknown_sim_flag("unpair", other)),
            pos => assign_single_positional("unpair", &mut pair_udid, pos)?,
        }
    }

    Ok(SimCommand::Unpair {
        pair_udid: require_positional("unpair", "<pair-udid>", pair_udid)?,
        output_format,
    })
}

fn parse_sim_install(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut pos: Vec<String> = Vec::with_capacity(2);
    let mut os = None;
    let mut arch = None;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0_usize;

    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        match tok.as_str() {
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--os" => {
                os = Some(SimOsPlatform::parse(require_value(
                    "--os",
                    args.get(idx + 1),
                )?)?);
                idx += 2;
            }
            "--arch" => {
                arch = Some(SimArch::parse(require_value("--arch", args.get(idx + 1))?)?);
                idx += 2;
            }
            other if other.starts_with('-') => return Err(unknown_sim_flag("install", other)),
            val => {
                if pos.len() >= 2 {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected argument for `xdev sim install`: `{val}`"),
                    ));
                }
                pos.push(val.to_owned());
                idx += 1;
            }
        }
    }

    let device = require_positional("install", "<device>", pos.first().cloned())?;
    let app_path = PathBuf::from(require_positional(
        "install",
        "<app-or-archive>",
        pos.get(1).cloned(),
    )?);
    Ok(SimCommand::Install {
        device,
        app_path,
        os,
        arch,
        output_format,
    })
}

fn parse_sim_launch(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut device: Option<String> = None;
    let mut bundle_id: Option<String> = None;
    let mut launch_args: Vec<String> = Vec::new();
    let mut os = None;
    let mut arch = None;
    let mut output_format = OutputFormat::Human;
    let mut passthrough_args = false;
    let mut idx = 0_usize;

    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        if passthrough_args {
            launch_args.push(tok.clone());
            idx += 1;
            continue;
        }
        match tok.as_str() {
            "--" => {
                passthrough_args = true;
                idx += 1;
            }
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--os" => {
                os = Some(SimOsPlatform::parse(require_value(
                    "--os",
                    args.get(idx + 1),
                )?)?);
                idx += 2;
            }
            "--arch" => {
                arch = Some(SimArch::parse(require_value("--arch", args.get(idx + 1))?)?);
                idx += 2;
            }
            other if other.starts_with('-') => return Err(unknown_sim_flag("launch", other)),
            val => {
                if device.is_none() {
                    device = Some(val.to_owned());
                } else if bundle_id.is_none() {
                    bundle_id = Some(val.to_owned());
                } else {
                    launch_args.push(val.to_owned());
                }
                idx += 1;
            }
        }
    }

    Ok(SimCommand::Launch {
        device: require_positional("launch", "<device>", device)?,
        bundle_id: require_positional("launch", "<bundle-id>", bundle_id)?,
        launch_args,
        os,
        arch,
        output_format,
    })
}

fn parse_sim_logs(args: &[String]) -> Result<SimCommand, XdevError> {
    let mut device: Option<String> = None;
    let mut predicate = None;
    let mut style = None;
    let mut timeout_secs = DEFAULT_LOG_STREAM_TIMEOUT_SECS;
    let mut output_format = OutputFormat::Human;
    let mut idx = 0_usize;

    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        match tok.as_str() {
            "--json" => {
                output_format = OutputFormat::Json;
                idx += 1;
            }
            "--predicate" => {
                predicate = Some(require_value("--predicate", args.get(idx + 1))?.to_owned());
                idx += 2;
            }
            "--style" => {
                style = Some(require_value("--style", args.get(idx + 1))?.to_owned());
                idx += 2;
            }
            "--timeout" => {
                let raw = require_value("--timeout", args.get(idx + 1))?;
                timeout_secs = parse_timeout_secs(raw)?;
                idx += 2;
            }
            other if other.starts_with('-') => return Err(unknown_sim_flag("logs", other)),
            pos => {
                assign_single_positional("logs", &mut device, pos)?;
                idx += 1;
            }
        }
    }

    Ok(SimCommand::Logs {
        device: require_positional("logs", "<device>", device)?,
        predicate,
        style,
        timeout_secs,
        output_format,
    })
}

fn parse_timeout_secs(raw: &str) -> Result<u64, XdevError> {
    let trimmed = raw.trim().trim_end_matches('s');
    let secs = trimmed.parse::<u64>().map_err(|_| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("invalid --timeout `{raw}` (expected 1..={LOG_STREAM_TIMEOUT_SECS_MAX})"),
        )
    })?;
    if secs == 0 || secs > LOG_STREAM_TIMEOUT_SECS_MAX {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("--timeout must be in 1..={LOG_STREAM_TIMEOUT_SECS_MAX} seconds"),
        ));
    }
    Ok(secs)
}

fn assign_single_positional(
    subcmd: &str,
    slot: &mut Option<String>,
    val: &str,
) -> Result<(), XdevError> {
    if slot.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unexpected positional argument for `xdev sim {subcmd}`: `{val}`"),
        ));
    }
    *slot = Some(val.to_owned());
    Ok(())
}

fn require_positional(subcmd: &str, name: &str, val: Option<String>) -> Result<String, XdevError> {
    val.ok_or_else(|| {
        XdevError::new(
            ErrorCode::InvalidArgument,
            format!("missing required {name} for `xdev sim {subcmd}`"),
        )
    })
}

fn unknown_sim_flag(subcmd: &str, flag: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidArgument,
        format!("unknown flag for `xdev sim {subcmd}`: `{flag}`"),
    )
}

/// Parses `xdev test` arguments into [`TestOptions`].
pub(crate) fn parse_test_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut options = TestOptions {
        project_dir: default_dir.to_path_buf(),
        device: DeviceSelector::Auto,
        os: None,
        arch: None,
        xctest_bundle: None,
        xctestrun: None,
        only_testing: Vec::new(),
        skip_testing: Vec::new(),
        result_bundle: None,
        coverage: false,
        profdata_out: None,
        lcov_out: None,
        junit_out: None,
        output_format: OutputFormat::Human,
    };

    let mut positional_set = false;
    let mut idx = 0_usize;
    while idx < args.len() {
        let Some(tok) = args.get(idx) else {
            break;
        };
        if matches!(tok.as_str(), "-h" | "--help") {
            return Ok(Command::Help);
        }
        if !tok.starts_with('-') {
            if positional_set {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unexpected positional argument for `xdev test`: `{tok}`"),
                ));
            }
            options.project_dir = PathBuf::from(tok);
            positional_set = true;
            idx += 1;
            continue;
        }
        let consumed = apply_test_flag(tok, args.get(idx + 1), &mut options)?;
        idx += consumed;
    }

    if options.xctestrun.is_some() && options.xctest_bundle.is_some() {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "choose either --xctestrun or --xctest-bundle",
        ));
    }
    Ok(Command::Test(options))
}

fn apply_test_flag(
    flag: &str,
    next: Option<&String>,
    options: &mut TestOptions,
) -> Result<usize, XdevError> {
    let value = || require_value(flag, next);
    let path = || value().map(PathBuf::from).map(Some);
    match flag {
        "--coverage" => {
            options.coverage = true;
            return Ok(1);
        }
        "--json" => {
            options.output_format = OutputFormat::Json;
            return Ok(1);
        }
        "-d" | "--device" => {
            let val = value()?;
            if val.eq_ignore_ascii_case("generic") {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "`xdev test` requires a concrete simulator target, not `--device generic`",
                ));
            }
            options.device = DeviceSelector::Named(val.to_owned());
        }
        "--os" => options.os = Some(SimOsPlatform::parse(value()?)?),
        "--arch" => {
            let parsed = SimArch::parse(value()?)?;
            if parsed == SimArch::Universal {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    "`xdev test` requires a concrete simulator architecture (`x86_64` or `arm64`), not `universal`",
                ));
            }
            options.arch = Some(parsed);
        }
        "--only-testing" => options.only_testing.push(value()?.to_owned()),
        "--skip-testing" => options.skip_testing.push(value()?.to_owned()),
        "--xctest-bundle" => options.xctest_bundle = path()?,
        "--xctestrun" => options.xctestrun = path()?,
        "--result-bundle" => options.result_bundle = path()?,
        "--profdata-out" => options.profdata_out = path()?,
        "--lcov-out" => options.lcov_out = path()?,
        "--junit-out" => options.junit_out = path()?,
        _ => {
            return Err(XdevError::new(
                ErrorCode::InvalidArgument,
                format!("unknown flag for `xdev test`: `{flag}`"),
            ));
        }
    }
    Ok(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_sim_subcommands() {
        let Command::Sim(SimCommand::List {
            filter,
            available_only,
            os,
            arch,
            output_format,
        }) = parse_sim_command(&vecs(&[
            "list",
            "devices",
            "--available",
            "--os",
            "tvos",
            "--arch",
            "arm64",
            "--json",
        ]))
        .unwrap()
        else {
            panic!("expected Sim::List");
        };
        assert_eq!(filter, SimListFilter::Devices);
        assert!(available_only);
        assert_eq!(os, Some(SimOsPlatform::TvOs));
        assert_eq!(arch, Some(SimArch::Arm64));
        assert_eq!(output_format, OutputFormat::Json);

        assert!(matches!(
            parse_sim_command(&vecs(&["pair", "watch-1", "phone-1", "--json"])).unwrap(),
            Command::Sim(SimCommand::Pair { .. })
        ));
        assert!(matches!(
            parse_sim_command(&vecs(&["unpair", "pair-1"])).unwrap(),
            Command::Sim(SimCommand::Unpair { .. })
        ));
        let Command::Sim(SimCommand::Launch {
            device,
            bundle_id,
            launch_args,
            ..
        }) = parse_sim_command(&vecs(&[
            "launch",
            "booted",
            "dev.app.Test",
            "--",
            "--flag",
            "val",
        ]))
        .unwrap()
        else {
            panic!("expected Sim::Launch");
        };
        assert_eq!(device, "booted");
        assert_eq!(bundle_id, "dev.app.Test");
        assert_eq!(launch_args, vec!["--flag", "val"]);
    }

    #[test]
    fn lifecycle_rejects_extra_missing_and_blank_arguments() {
        for args in [
            &["create", "", "Phone"][..],
            &["create", "Name", " "],
            &["create", "Name", "Phone", ""],
            &["create", "Name", "Phone", "OS", "extra"],
            &["delete"],
            &["erase", "-b", "Phone"],
            &["delete", "Phone", "Other"],
            &["bootstatus", "-b"],
            &["bootstatus", "Phone", "--boot"],
        ] {
            assert!(parse_sim_command(&vecs(args)).is_err(), "{args:?}");
        }
    }

    #[test]
    fn rejects_missing_values_and_conflicting_test_inputs() {
        for flag in [
            "--only-testing",
            "--skip-testing",
            "--xctestrun",
            "--result-bundle",
        ] {
            assert!(parse_test_args(&vecs(&[flag, "--json"]), Path::new(".")).is_err());
        }
        let args = vecs(&["--xctestrun", "a.xctestrun", "--xctest-bundle", "b.xctest"]);
        assert!(parse_test_args(&args, Path::new(".")).is_err());
    }

    #[test]
    fn parses_test_flags_and_rejects_invalid_inputs() {
        let Command::Test(opts) = parse_test_args(
            &vecs(&[
                "apps/demo",
                "--device",
                "iPhone 17e",
                "--os",
                "ios",
                "--arch",
                "x86_64",
                "--xctest-bundle",
                "DemoTests.xctest",
                "--coverage",
                "--profdata-out",
                "out.profdata",
                "--lcov-out",
                "out.lcov",
                "--junit-out",
                "out.xml",
                "--json",
            ]),
            Path::new("/work"),
        )
        .unwrap() else {
            panic!("expected Command::Test");
        };
        assert_eq!(opts.project_dir, PathBuf::from("apps/demo"));
        assert_eq!(opts.device, DeviceSelector::Named("iPhone 17e".to_owned()));
        assert_eq!(opts.os, Some(SimOsPlatform::Ios));
        assert_eq!(opts.arch, Some(SimArch::X86_64));
        assert!(opts.coverage);
        assert_eq!(opts.output_format, OutputFormat::Json);

        assert_eq!(
            parse_test_args(&vecs(&["--device", "generic"]), Path::new("/w"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_test_args(&vecs(&["--arch", "universal"]), Path::new("/w"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            parse_sim_command(&vecs(&["logs", "booted", "--timeout", "0"]))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }
}
