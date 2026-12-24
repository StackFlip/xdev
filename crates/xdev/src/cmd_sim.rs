//! CLI handlers for `xdev sim`, `xdev test`, and simulator `--binary` / `--simulator` routing.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use crate::emit_error;
use xdev_core::cli::{EXIT_ERROR, EXIT_OK};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DeviceSelector, HostPlatform, InstallPolicy, OutputFormat, RunIosOptions};
use xdev_core::simctl::{
    ResolvedSimDevice, SimArch, SimCommand, SimFullInventory, SimListFilter, SimOsPlatform,
    TestOptions, resolve_creation, resolve_destructive_target, resolve_sim_device,
};
use xdev_runtime::build_common::{
    SimTargetLookupError, emit_selected_simulator, emit_selected_usb,
    format_unmatched_device_error, format_unmatched_device_simctl_failed_error,
    is_simulator_run_ios, probe_usb_devices_best_effort,
};
use xdev_runtime::simctl::{
    SIMCTL_LOG_LINES_MAX, SimctlBackend, XctestReport, read_sim_app_bundle_metadata,
};
use xdev_runtime::toolchain::EnvSnapshot;

pub(crate) fn simulator_command(err: &XdevError) -> Option<&'static str> {
    let message = err.message();
    if message.starts_with("`XTOOLBOX_SIMCTL` points to missing") {
        return Some("unset XTOOLBOX_SIMCTL && xdev sim list");
    }
    if message.starts_with("no `simctl` driver found")
        || message.starts_with("simctl executable not found")
        || (message.starts_with("`simctl ") && message.contains("xsim is not installed"))
    {
        return Some(if cfg!(target_os = "macos") {
            "sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer"
        } else {
            xdev_runtime::toolchain::remedy::SIMCTL
        });
    }
    if err.code() == ErrorCode::ProjectNotFound
        && (message.starts_with("simulator ")
            || message.starts_with("`simctl ")
            || (message.starts_with("no ") && message.contains("simulator")))
    {
        return Some("xdev sim list");
    }
    None
}

/// Executes `xdev sim <subcommand>`.
pub(crate) fn run_sim_command(
    cmd: &SimCommand,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let out_fmt = cmd.output_format();
    let backend = match SimctlBackend::discover(host, env) {
        Ok(b) => b,
        Err(err) => return emit_error(&err, out_fmt, stdout, stderr),
    };
    match dispatch_sim_command(&backend, cmd, stdout, stderr) {
        Ok(code) => code,
        Err(err) => emit_error(&err, out_fmt, stdout, stderr),
    }
}

fn dispatch_sim_command(
    backend: &SimctlBackend,
    cmd: &SimCommand,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    match cmd {
        SimCommand::List { .. }
        | SimCommand::Create { .. }
        | SimCommand::Delete { .. }
        | SimCommand::Erase { .. }
        | SimCommand::BootStatus { .. }
        | SimCommand::Boot { .. }
        | SimCommand::Shutdown { .. }
        | SimCommand::Clone { .. }
        | SimCommand::Pair { .. }
        | SimCommand::Unpair { .. } => dispatch_sim_lifecycle(backend, cmd, stdout),
        SimCommand::Install {
            device,
            app_path,
            os,
            arch,
            output_format,
        } => exec_sim_install(
            backend,
            device,
            app_path,
            *os,
            *arch,
            *output_format,
            stdout,
        ),
        SimCommand::Launch {
            device,
            bundle_id,
            launch_args,
            os,
            arch,
            output_format,
        } => exec_sim_launch(
            backend,
            device,
            bundle_id,
            launch_args,
            *os,
            *arch,
            *output_format,
            stdout,
        ),
        SimCommand::Logs { .. } => exec_sim_logs(backend, cmd, stdout, stderr),
    }
}

fn dispatch_sim_lifecycle(
    backend: &SimctlBackend,
    cmd: &SimCommand,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    match cmd {
        SimCommand::List {
            filter,
            available_only,
            os,
            arch,
            output_format,
        } => exec_sim_list(
            backend,
            *filter,
            *available_only,
            *os,
            *arch,
            *output_format,
            stdout,
        ),
        SimCommand::Create {
            name,
            device_type,
            runtime,
            output_format,
        } => exec_sim_create(
            backend,
            name,
            device_type,
            runtime.as_deref(),
            *output_format,
            stdout,
        ),
        SimCommand::Delete { device, .. }
        | SimCommand::Erase { device, .. }
        | SimCommand::BootStatus { device, .. } => exec_device_action(backend, cmd, device, stdout),
        SimCommand::Boot {
            device,
            os,
            arch,
            output_format,
        } => exec_sim_boot(backend, device, *os, *arch, *output_format, stdout),
        SimCommand::Shutdown {
            device,
            output_format,
        } => exec_sim_shutdown(backend, device, *output_format, stdout),
        SimCommand::Clone {
            device,
            new_name,
            output_format,
        } => exec_sim_clone(backend, device, new_name, *output_format, stdout),
        SimCommand::Pair {
            watch_device,
            phone_device,
            output_format,
        } => exec_sim_pair(backend, watch_device, phone_device, *output_format, stdout),
        SimCommand::Unpair {
            pair_udid,
            output_format,
        } => exec_sim_unpair(backend, pair_udid, *output_format, stdout),
        SimCommand::Install { .. } | SimCommand::Launch { .. } | SimCommand::Logs { .. } => {
            Ok(EXIT_ERROR)
        }
    }
}

/// Executes `xdev test`.
pub(crate) fn run_test_command(
    options: &TestOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let backend = match SimctlBackend::discover(host, env) {
        Ok(b) => b,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    let report = match backend.run_xctest(options, env) {
        Ok(r) => r,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    let write_res = match options.output_format {
        OutputFormat::Json => write_json_result(serde_json::to_string_pretty(&report), stdout),
        OutputFormat::Human => {
            for warn in &report.warnings {
                if writeln!(stderr, "warning: {warn}").is_err() {
                    return EXIT_ERROR;
                }
            }
            write_human_xctest(&report, stdout)
        }
    };
    if write_res.is_err() {
        return EXIT_ERROR;
    }
    if report.passed { EXIT_OK } else { EXIT_ERROR }
}

/// Routes `xdev run:ios --binary <app>` to the simulator backend when explicit simulator flags are
/// set, `-d <name|UDID>` matches an available simulator (and not an attached USB UDID), or
/// `--device` is omitted (`Auto`) with no attached USB device and an available simulator.
///
/// Returns `None` when the invocation targets a physical USB device (`xtool` path).
pub(crate) fn try_install_prebuilt_to_simulator(
    binary_path: &Path,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Option<u8> {
    if is_simulator_run_ios(options) {
        return Some(run_prebuilt_sim_install(
            binary_path,
            options,
            host,
            env,
            None,
            stdout,
            stderr,
        ));
    }

    let pre_resolved = match &options.device {
        DeviceSelector::GenericBuildOnly => return None,
        DeviceSelector::Named(name) => {
            match resolve_prebuilt_named_target(name, options, host, env, stderr) {
                Ok(Some(found)) => found,
                Ok(None) => return None,
                Err(err) => return Some(emit_error(&err, options.output_format, stdout, stderr)),
            }
        }
        DeviceSelector::Auto | DeviceSelector::Ask => {
            resolve_prebuilt_auto_target(binary_path, options, host, env, stderr)?
        }
    };

    Some(run_prebuilt_sim_install(
        binary_path,
        options,
        host,
        env,
        Some(pre_resolved),
        stdout,
        stderr,
    ))
}

fn resolve_prebuilt_named_target(
    name: &str,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Result<Option<(SimctlBackend, ResolvedSimDevice)>, XdevError> {
    let usb_devices = probe_usb_devices_best_effort(env);
    if let Some(usb) = usb_devices
        .iter()
        .find(|dev| dev.udid.eq_ignore_ascii_case(name))
    {
        emit_selected_usb(options.output_format, &usb.udid, stderr);
        return Ok(None);
    }
    match try_discover_prebuilt_sim(options, host, env) {
        Ok(found) => Ok(Some(found)),
        Err(SimTargetLookupError::DeviceLookupFailed { inventory, err }) => Err(
            format_unmatched_device_error(name, &err, Some(inventory.as_ref()), &usb_devices),
        ),
        Err(SimTargetLookupError::SimctlFailed(err)) => Err(
            format_unmatched_device_simctl_failed_error(name, &err, &usb_devices),
        ),
    }
}

fn resolve_prebuilt_auto_target(
    binary_path: &Path,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    stderr: &mut dyn Write,
) -> Option<(SimctlBackend, ResolvedSimDevice)> {
    if binary_path.is_file() {
        return None;
    }
    let usb_devices = probe_usb_devices_best_effort(env);
    if let Some(usb) = usb_devices.first() {
        emit_selected_usb(options.output_format, &usb.udid, stderr);
        return None;
    }
    match try_discover_prebuilt_sim(options, host, env) {
        Ok(found) => Some(found),
        Err(SimTargetLookupError::SimctlFailed(err)) => {
            drop(writeln!(
                stderr,
                "warning: simulator lookup via simctl failed ({err}); falling back to USB device discovery"
            ));
            None
        }
        Err(SimTargetLookupError::DeviceLookupFailed { .. }) => None,
    }
}

fn try_discover_prebuilt_sim(
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
) -> Result<(SimctlBackend, ResolvedSimDevice), SimTargetLookupError> {
    let backend = SimctlBackend::discover(host, env).map_err(SimTargetLookupError::SimctlFailed)?;
    let inv = backend
        .list_inventory()
        .map_err(SimTargetLookupError::SimctlFailed)?;
    let resolved = resolve_sim_device(&inv, &options.device, options.sim_os, options.sim_arch)
        .map_err(|err| SimTargetLookupError::DeviceLookupFailed {
            inventory: Box::new(inv),
            err,
        })?;
    Ok((backend, resolved))
}

fn run_prebuilt_sim_install(
    binary_path: &Path,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    pre_resolved: Option<(SimctlBackend, ResolvedSimDevice)>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let (app_name, bundle_id) = match read_sim_app_bundle_metadata(binary_path) {
        Ok(meta) => meta,
        Err(err) => return emit_error(&err, options.output_format, stdout, stderr),
    };

    if options.install == InstallPolicy::SkipInstall
        || options.device == DeviceSelector::GenericBuildOnly
    {
        let payload = serde_json::json!({
            "app_name": app_name,
            "bundle_identifier": bundle_id,
            "binary_path": binary_path,
            "installed": false,
            "simulator": true,
        });
        return emit_json_str(
            serde_json::to_string_pretty(&payload),
            &format!("verified simulator bundle {app_name} ({bundle_id}) without installing"),
            options.output_format,
            stdout,
        );
    }

    let meta = PrebuiltSimBundle {
        binary_path,
        app_name: &app_name,
        bundle_id: &bundle_id,
    };
    match perform_prebuilt_sim_install(&meta, options, host, env, pre_resolved, stderr) {
        Ok((payload, line)) => emit_json_str(
            serde_json::to_string_pretty(&payload),
            &line,
            options.output_format,
            stdout,
        ),
        Err(err) => emit_error(&err, options.output_format, stdout, stderr),
    }
}

struct PrebuiltSimBundle<'a> {
    binary_path: &'a Path,
    app_name: &'a str,
    bundle_id: &'a str,
}

fn perform_prebuilt_sim_install(
    bundle: &PrebuiltSimBundle<'_>,
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    pre_resolved: Option<(SimctlBackend, ResolvedSimDevice)>,
    stderr: &mut dyn Write,
) -> Result<(serde_json::Value, String), XdevError> {
    let (backend, resolved) = if let Some(pair) = pre_resolved {
        pair
    } else {
        let backend = SimctlBackend::discover(host, env)?;
        let inventory = backend.list_inventory()?;
        let resolved = resolve_sim_device(
            &inventory,
            &options.device,
            options.sim_os,
            options.arch_or_none(),
        )
        .map_err(|err| {
            if let DeviceSelector::Named(name) = &options.device {
                format_unmatched_device_error(name, &err, Some(&inventory), &[])
            } else {
                err
            }
        })?;
        (backend, resolved)
    };
    emit_selected_simulator(options.output_format, &resolved, stderr);
    let boot = backend.boot_if_needed(&resolved.device.udid)?;
    backend.install_app(&resolved.device.udid, bundle.binary_path)?;
    let launch = backend.launch_app(
        &resolved.device.udid,
        bundle.bundle_id,
        &[],
        &BTreeMap::new(),
    )?;

    let payload = serde_json::json!({
        "app_name": bundle.app_name,
        "bundle_identifier": bundle.bundle_id,
        "binary_path": bundle.binary_path,
        "installed": true,
        "simulator": true,
        "simulator_udid": resolved.device.udid,
        "simulator_name": resolved.device.name,
        "os": resolved.os,
        "arch": resolved.effective_arch,
        "target_triple": resolved.target_triple,
        "already_booted": boot.already_booted,
        "pid": launch.pid,
    });
    let line = format!(
        "installed and launched {} ({}) on simulator {} ({}) [os: {}, arch: {}, pid: {:?}]",
        bundle.app_name,
        bundle.bundle_id,
        resolved.device.name,
        resolved.device.udid,
        resolved.os,
        resolved.effective_arch,
        launch.pid
    );
    Ok((payload, line))
}

trait RunIosSimExt {
    fn arch_or_none(&self) -> Option<SimArch>;
}

impl RunIosSimExt for RunIosOptions {
    fn arch_or_none(&self) -> Option<SimArch> {
        self.sim_arch
    }
}

fn exec_sim_list(
    backend: &SimctlBackend,
    filter: SimListFilter,
    available_only: bool,
    os: Option<SimOsPlatform>,
    arch: Option<SimArch>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let filtered = filter_inventory(inv, available_only, os, arch);

    let res = match output_format {
        OutputFormat::Json => match filter {
            SimListFilter::All => {
                write_json_result(serde_json::to_string_pretty(&filtered), stdout)
            }
            SimListFilter::Devices => write_json_result(
                serde_json::to_string_pretty(&serde_json::json!({ "devices": filtered.devices })),
                stdout,
            ),
            SimListFilter::Runtimes => write_json_result(
                serde_json::to_string_pretty(&serde_json::json!({ "runtimes": filtered.runtimes })),
                stdout,
            ),
            SimListFilter::DeviceTypes => write_json_result(
                serde_json::to_string_pretty(
                    &serde_json::json!({ "devicetypes": filtered.devicetypes }),
                ),
                stdout,
            ),
            SimListFilter::Pairs => write_json_result(
                serde_json::to_string_pretty(&serde_json::json!({ "pairs": filtered.pairs })),
                stdout,
            ),
        },
        OutputFormat::Human => write_human_inventory(&filtered, filter, stdout),
    };
    Ok(if res.is_ok() { EXIT_OK } else { EXIT_ERROR })
}

fn filter_inventory(
    mut inv: SimFullInventory,
    available_only: bool,
    os_filter: Option<SimOsPlatform>,
    arch_filter: Option<SimArch>,
) -> SimFullInventory {
    inv.filter_devices(available_only, os_filter, arch_filter);
    inv.runtimes.retain(|rt| {
        (!available_only || rt.is_available)
            && os_filter.is_none_or(|os| runtime_matches_os(&rt.identifier, &rt.platform, os))
            && arch_filter.is_none_or(|arch| {
                rt.supported_architectures.is_empty()
                    || rt
                        .supported_architectures
                        .iter()
                        .any(|tok| SimArch::parse(tok).is_ok_and(|a| a == arch))
            })
    });
    inv
}

fn runtime_matches_os(runtime_id: &str, platform: &str, os: SimOsPlatform) -> bool {
    match os {
        SimOsPlatform::Ios | SimOsPlatform::IpadOs => {
            platform.eq_ignore_ascii_case("iOS")
                || platform.eq_ignore_ascii_case("iPadOS")
                || runtime_id.contains(".iOS-")
                || runtime_id.contains(".iPadOS-")
        }
        SimOsPlatform::TvOs => {
            platform.eq_ignore_ascii_case("tvOS") || runtime_id.contains(".tvOS-")
        }
        SimOsPlatform::WatchOs => {
            platform.eq_ignore_ascii_case("watchOS") || runtime_id.contains(".watchOS-")
        }
        SimOsPlatform::VisionOs => {
            platform.eq_ignore_ascii_case("xrOS")
                || platform.eq_ignore_ascii_case("visionOS")
                || runtime_id.contains(".xrOS-")
                || runtime_id.contains(".visionOS-")
        }
    }
}

fn exec_sim_create(
    backend: &SimctlBackend,
    name: &str,
    device_type: &str,
    runtime: Option<&str>,
    format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let (profile, rt) = resolve_creation(&inv, device_type, runtime)?;
    let udid = backend.create_device(name, &profile.identifier, &rt.identifier)?;
    let payload = serde_json::json!({
        "udid": udid, "name": name, "device_type": profile.identifier, "runtime": rt.identifier,
    });
    let line = format!(
        "created simulator {name} ({udid}) [{} / {}]",
        profile.name, rt.name
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&payload),
        &line,
        format,
        stdout,
    ))
}

fn exec_device_action(
    backend: &SimctlBackend,
    cmd: &SimCommand,
    selector: &str,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let (payload, line) = match cmd {
        SimCommand::BootStatus { boot_if_needed, .. } => {
            let resolved = resolve_sim_device(
                &inv,
                &DeviceSelector::Named(selector.to_owned()),
                None,
                None,
            )?;
            let device = resolved.device;
            let status = backend.boot_status(&device.udid, *boot_if_needed)?;
            let payload = serde_json::json!({
                "udid":device.udid, "name":device.name, "bootstatus_output":status,
                "boot_if_needed":boot_if_needed,
            });
            (
                payload,
                format!("simulator ready: {} ({})", device.name, device.udid),
            )
        }
        SimCommand::Delete { .. } | SimCommand::Erase { .. } => {
            let device = resolve_destructive_target(&inv, selector)?;
            let action = if matches!(cmd, SimCommand::Delete { .. }) {
                backend.delete_device(&device.udid)?;
                "deleted"
            } else {
                backend.erase_device(&device.udid)?;
                "erased"
            };
            let payload =
                serde_json::json!({"udid":device.udid, "name":device.name, (action):true});
            (
                payload,
                format!("{action} simulator {} ({})", device.name, device.udid),
            )
        }
        _ => return Ok(EXIT_ERROR),
    };
    Ok(emit_json_str(
        serde_json::to_string_pretty(&payload),
        &line,
        cmd.output_format(),
        stdout,
    ))
}

fn exec_sim_boot(
    backend: &SimctlBackend,
    device: &str,
    os: Option<SimOsPlatform>,
    arch: Option<SimArch>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), os, arch)?;
    let report = backend.boot_if_needed(&resolved.device.udid)?;
    let payload = serde_json::json!({
        "udid": resolved.device.udid,
        "name": resolved.device.name,
        "os": resolved.os,
        "arch": resolved.effective_arch,
        "target_triple": resolved.target_triple,
        "already_booted": report.already_booted,
        "bootstatus_output": report.bootstatus_output,
    });
    let line = format!(
        "booted simulator {} ({}) [os: {}, arch: {}, already_booted: {}]",
        resolved.device.name,
        resolved.device.udid,
        resolved.os,
        resolved.effective_arch,
        report.already_booted
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&payload),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_shutdown(
    backend: &SimctlBackend,
    device: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), None, None)?;
    let report = backend.shutdown_device(&resolved.device.udid)?;
    let payload = serde_json::json!({
        "udid": resolved.device.udid,
        "name": resolved.device.name,
        "already_shutdown": report.already_shutdown,
    });
    let line = format!(
        "shutdown simulator {} ({}) [already_shutdown: {}]",
        resolved.device.name, resolved.device.udid, report.already_shutdown
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&payload),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_clone(
    backend: &SimctlBackend,
    device: &str,
    new_name: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), None, None)?;
    let report = backend.clone_device(&resolved.device.udid, new_name)?;
    let line = format!(
        "cloned {} ({}) -> {} ({})",
        resolved.device.name, resolved.device.udid, report.new_name, report.cloned_udid
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&report),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_pair(
    backend: &SimctlBackend,
    watch_device: &str,
    phone_device: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let watch = resolve_sim_device(
        &inv,
        &DeviceSelector::Named(watch_device.to_owned()),
        Some(SimOsPlatform::WatchOs),
        None,
    )?;
    let phone = resolve_sim_device(
        &inv,
        &DeviceSelector::Named(phone_device.to_owned()),
        Some(SimOsPlatform::Ios),
        None,
    )?;
    let report = backend.pair_devices(&watch.device.udid, &phone.device.udid)?;
    let line = format!(
        "paired watch {} ({}) with phone {} ({}) -> pair {}",
        watch.device.name,
        watch.device.udid,
        phone.device.name,
        phone.device.udid,
        report.pair_udid
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&report),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_unpair(
    backend: &SimctlBackend,
    pair_udid: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let report = backend.unpair_devices(pair_udid)?;
    let line = format!("unpaired simulator pair {pair_udid}");
    Ok(emit_json_str(
        serde_json::to_string_pretty(&report),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_install(
    backend: &SimctlBackend,
    device: &str,
    app_path: &Path,
    os: Option<SimOsPlatform>,
    arch: Option<SimArch>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), os, arch)?;
    let app_path = backend.install_product(&resolved.device.udid, app_path)?;
    let payload = serde_json::json!({
        "udid": resolved.device.udid,
        "name": resolved.device.name,
        "app_path": app_path,
        "installed": true,
    });
    let line = format!(
        "installed {} onto simulator {} ({})",
        app_path.display(),
        resolved.device.name,
        resolved.device.udid
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&payload),
        &line,
        output_format,
        stdout,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch mirrors explicit SimCommand::Launch fields without bundling"
)]
fn exec_sim_launch(
    backend: &SimctlBackend,
    device: &str,
    bundle_id: &str,
    launch_args: &[String],
    os: Option<SimOsPlatform>,
    arch: Option<SimArch>,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<u8, XdevError> {
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), os, arch)?;
    let report = backend.launch_app(
        &resolved.device.udid,
        bundle_id,
        launch_args,
        &BTreeMap::new(),
    )?;
    let line = format!(
        "launched {bundle_id} on {} ({}) [pid: {:?}, attempts: {}]",
        resolved.device.name, resolved.device.udid, report.pid, report.attempts
    );
    Ok(emit_json_str(
        serde_json::to_string_pretty(&report),
        &line,
        output_format,
        stdout,
    ))
}

fn exec_sim_logs(
    backend: &SimctlBackend,
    cmd: &SimCommand,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    let SimCommand::Logs {
        device,
        predicate,
        style,
        timeout_secs,
        output_format,
    } = cmd
    else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "expected `sim logs` subcommand",
        ));
    };
    let inv = backend.list_inventory()?;
    let resolved = resolve_sim_device(&inv, &DeviceSelector::Named(device.to_owned()), None, None)?;
    let warn_sink = if *output_format == OutputFormat::Human {
        Some(stderr)
    } else {
        None
    };
    let report = backend.stream_logs_with_stderr(
        &resolved.device.udid,
        predicate.as_deref(),
        style.as_deref(),
        *timeout_secs,
        SIMCTL_LOG_LINES_MAX,
        warn_sink,
    )?;
    let res = match output_format {
        OutputFormat::Json => write_json_result(serde_json::to_string_pretty(&report), stdout),
        OutputFormat::Human => write_human_logs(&report.lines, stdout),
    };
    Ok(if res.is_ok() { EXIT_OK } else { EXIT_ERROR })
}

fn write_human_logs(lines: &[String], stdout: &mut dyn Write) -> io::Result<()> {
    for line in lines {
        writeln!(stdout, "{line}")?;
    }
    Ok(())
}

fn write_human_inventory(
    inv: &SimFullInventory,
    filter: SimListFilter,
    stdout: &mut dyn Write,
) -> io::Result<()> {
    if matches!(filter, SimListFilter::All | SimListFilter::Runtimes) {
        writeln!(stdout, "== Runtimes ({}) ==", inv.runtimes.len())?;
        for rt in &inv.runtimes {
            writeln!(
                stdout,
                "  {} ({}) [archs: {}]",
                rt.name,
                rt.identifier,
                if rt.supported_architectures.is_empty() {
                    "default".to_owned()
                } else {
                    rt.supported_architectures.join(",")
                }
            )?;
        }
    }
    if matches!(filter, SimListFilter::All | SimListFilter::Devices) {
        writeln!(stdout, "== Devices ==")?;
        for (rt_id, devs) in &inv.devices {
            writeln!(stdout, "-- {rt_id} --")?;
            for dev in devs {
                writeln!(stdout, "  {} ({}) [{}]", dev.name, dev.udid, dev.state)?;
            }
        }
    }
    if matches!(filter, SimListFilter::All | SimListFilter::Pairs) {
        writeln!(stdout, "== Pairs ({}) ==", inv.pairs.len())?;
        for (pair_id, pair) in &inv.pairs {
            writeln!(
                stdout,
                "  {pair_id}: watch={} <-> phone={} {}",
                pair.watch.name, pair.phone.name, pair.state
            )?;
        }
    }
    if matches!(filter, SimListFilter::DeviceTypes) {
        writeln!(stdout, "== Device Types ({}) ==", inv.devicetypes.len())?;
        for dt in &inv.devicetypes {
            writeln!(stdout, "  {} ({})", dt.name, dt.identifier)?;
        }
    }
    Ok(())
}

fn write_human_xctest(report: &XctestReport, stdout: &mut dyn Write) -> io::Result<()> {
    writeln!(
        stdout,
        "xctest {}: {} passed, {} failed, {} skipped (total: {}) on {} ({}, {})",
        if report.passed { "PASSED" } else { "FAILED" },
        report.summary.passed,
        report.summary.failed,
        report.summary.skipped,
        report.summary.total,
        report.simulator.device.name,
        report.simulator.os,
        report.simulator.effective_arch
    )?;
    if !report.profraw_files.is_empty() {
        writeln!(stdout, "profraw_files: {}", report.profraw_files.len())?;
    }
    if let Some(profdata) = &report.profdata_path {
        writeln!(stdout, "profdata: {}", profdata.display())?;
    }
    if let Some(lcov) = &report.lcov_path {
        writeln!(stdout, "lcov: {}", lcov.display())?;
    }
    if let Some(bundle) = &report.result_bundle {
        writeln!(stdout, "result bundle: {}", bundle.display())?;
    }
    if let Some(junit) = &report.junit_path {
        writeln!(stdout, "junit: {}", junit.display())?;
    }
    Ok(())
}

fn write_json_result(
    json_res: Result<String, serde_json::Error>,
    stdout: &mut dyn Write,
) -> io::Result<()> {
    let json = json_res.map_err(|_| io::Error::other("json error"))?;
    writeln!(stdout, "{json}")
}

fn emit_json_str(
    json_res: Result<String, serde_json::Error>,
    human_line: &str,
    output_format: OutputFormat,
    stdout: &mut dyn Write,
) -> u8 {
    let res = match output_format {
        OutputFormat::Json => write_json_result(json_res, stdout),
        OutputFormat::Human => writeln!(stdout, "{human_line}"),
    };
    if res.is_ok() { EXIT_OK } else { EXIT_ERROR }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;
    use xdev_core::model::{
        BuildCachePolicy, BuildConfiguration, BundlerPolicy, DEFAULT_METRO_PORT, RebundlePolicy,
    };

    #[cfg(unix)]
    #[test]
    fn prebuilt_named_unmatched_device_fails_fast_and_auto_warns_when_simctl_missing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        fs::create_dir_all(&app).unwrap();
        let simctl = dir.path().join("simctl");
        let inv_json = r#"{"runtimes":[{"identifier":"com.apple.CoreSimulator.SimRuntime.iOS-26-2","name":"iOS 26.2","version":"26.2","isAvailable":true,"supportedArchitectures":["x86_64","arm64"]}],"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26-2":[{"udid":"SIM-PREBUILT-1","name":"iPhone 17e","state":"Booted","isAvailable":true}]}}"#;
        fs::write(&simctl, format!("#!/bin/sh\nprintf '%s\\n' '{inv_json}'\n")).unwrap();
        let mut perms = fs::metadata(&simctl).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&simctl, perms).unwrap();

        let missing_usbmux = dir
            .path()
            .join("missing-usbmuxd.sock")
            .display()
            .to_string();
        let env = EnvSnapshot {
            xtoolbox_simctl: Some(simctl),
            usbmuxd_socket_address: Some(missing_usbmux.clone()),
            ..EnvSnapshot::default()
        };
        let mut opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Named("DoesNotExist".to_owned()),
            port: DEFAULT_METRO_PORT,
            scheme: None,
            binary: Some(app.clone()),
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
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = try_install_prebuilt_to_simulator(
            &app,
            &opts,
            HostPlatform::Linux,
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(EXIT_ERROR));
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.contains("DoesNotExist"), "{err_s}");
        assert!(err_s.contains("SIM-PREBUILT-1"), "{err_s}");

        opts.device = DeviceSelector::Auto;
        let broken_env = EnvSnapshot {
            usbmuxd_socket_address: Some(missing_usbmux),
            ..EnvSnapshot::default()
        };
        let mut warn_err = Vec::new();
        let res = try_install_prebuilt_to_simulator(
            &app,
            &opts,
            HostPlatform::Linux,
            &broken_env,
            &mut Vec::new(),
            &mut warn_err,
        );
        assert!(res.is_none());
        let warn_s = String::from_utf8(warn_err).unwrap();
        assert!(warn_s.contains("warning:"), "{warn_s}");
        assert!(warn_s.contains("simctl"), "{warn_s}");
    }
}
