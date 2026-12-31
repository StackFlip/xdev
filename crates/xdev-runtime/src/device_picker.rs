//! The list that `xdev run:ios --device` shows when no device is named.

use std::io::{BufRead, Write};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DeviceSelector, HostPlatform, InstallPolicy, OutputFormat, RunIosOptions};
use xdev_core::simctl::{ResolvedSimDevice, SimFullInventory, SimOsPlatform};

use crate::build_common::{
    is_simulator_run_ios, probe_usb_devices_best_effort, resolve_sim_device_for_host,
};
use crate::simctl::SimctlBackend;
use crate::toolchain::EnvSnapshot;
use crate::usbmux::UsbDevice;

/// Unusable answers accepted before giving up.
const ANSWERS_MAX: usize = 3;

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceChoice {
    /// Text shown to the user.
    pub label: String,
    /// UDID that selects this device.
    pub udid: String,
}

/// Replaces [`DeviceSelector::Ask`] with the user's choice and returns any other selector as it is.
///
/// Scripts keep working: without a terminal (`input` is `None`), with `--json`, or when nothing is
/// installed, the answer is [`DeviceSelector::Auto`]. A single device is not worth a question.
///
/// # Errors
///
/// Returns [`XdevError`] when the user gives no usable answer.
pub fn choose_device(
    options: &RunIosOptions,
    host: HostPlatform,
    env: &EnvSnapshot,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> Result<DeviceSelector, XdevError> {
    if options.device != DeviceSelector::Ask {
        return Ok(options.device.clone());
    }
    let Some(input) = input else {
        return Ok(DeviceSelector::Auto);
    };
    if options.output_format == OutputFormat::Json || options.install == InstallPolicy::SkipInstall
    {
        return Ok(DeviceSelector::Auto);
    }
    // A failed lookup leaves the list empty, and the automatic choice then explains the problem.
    let inventory = SimctlBackend::discover(host, env)
        .and_then(|backend| backend.list_inventory())
        .ok();
    let usb_devices = probe_usb_devices_best_effort(env);
    let choices = device_choices(options, inventory.as_ref(), &usb_devices);
    match choices.as_slice() {
        [] => Ok(DeviceSelector::Auto),
        [only] => Ok(DeviceSelector::Named(only.udid.clone())),
        _ => ask(&choices, input, out).map(|choice| DeviceSelector::Named(choice.udid.clone())),
    }
}

/// Lists every device this build can run on: connected USB devices first (unless `--simulator`
/// was requested), then the simulator that is picked automatically, booted simulators, and
/// other simulators with iOS first.
#[must_use]
pub fn device_choices(
    options: &RunIosOptions,
    inventory: Option<&SimFullInventory>,
    usb_devices: &[UsbDevice],
) -> Vec<DeviceChoice> {
    let resolve = |inventory: &SimFullInventory, device: DeviceSelector| {
        let request = RunIosOptions {
            device,
            ..options.clone()
        };
        resolve_sim_device_for_host(inventory, &request).ok()
    };
    let mut choices = Vec::new();
    if !is_simulator_run_ios(options) {
        choices.extend(usb_devices.iter().map(|device| DeviceChoice {
            label: format!("Connected device ({})", device.connection_type),
            udid: device.udid.clone(),
        }));
    }
    if let Some(inventory) = inventory {
        let mut simulators: Vec<ResolvedSimDevice> = inventory
            .devices
            .values()
            .flatten()
            .filter(|device| device.is_available)
            .filter_map(|device| resolve(inventory, DeviceSelector::Named(device.udid.clone())))
            .collect();
        let preferred = resolve(inventory, DeviceSelector::Auto).map(|found| found.device.udid);
        simulators.sort_by_key(|found| {
            (
                Some(&found.device.udid) != preferred.as_ref(),
                !is_booted(found),
                found.os != SimOsPlatform::Ios,
            )
        });
        choices.extend(simulators.iter().map(|found| DeviceChoice {
            label: simulator_label(found),
            udid: found.device.udid.clone(),
        }));
    }
    choices
}

fn is_booted(found: &ResolvedSimDevice) -> bool {
    found.device.state.eq_ignore_ascii_case("Booted")
}

fn simulator_label(found: &ResolvedSimDevice) -> String {
    let state = if is_booted(found) { ", booted" } else { "" };
    format!("{} ({}{state})", found.device.name, found.runtime_name)
}

/// Shows the numbered list and reads an answer. An empty line takes the first entry.
fn ask<'a>(
    choices: &'a [DeviceChoice],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<&'a DeviceChoice, XdevError> {
    let failed = |err: &std::io::Error| {
        XdevError::new(
            ErrorCode::IoError,
            format!("cannot ask for a device: {err}"),
        )
    };
    let mut list = String::from("Select a device:\n");
    for (index, choice) in choices.iter().enumerate() {
        let number = index + 1;
        // Several simulators can share a name, so the UDID tells them apart.
        let line = format!("{number:>4}) {}  {}\n", choice.label, choice.udid);
        list.push_str(&line);
    }
    out.write_all(list.as_bytes()).map_err(|err| failed(&err))?;
    for _ in 0..ANSWERS_MAX {
        write!(out, "Number [1]: ")
            .and_then(|()| out.flush())
            .map_err(|err| failed(&err))?;
        let mut answer = String::new();
        if input.read_line(&mut answer).map_err(|err| failed(&err))? == 0 {
            break;
        }
        let answer = answer.trim();
        if answer.is_empty() {
            return choices.first().ok_or_else(no_choice);
        }
        if let Some(choice) = answer
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .and_then(|index| choices.get(index))
        {
            return Ok(choice);
        }
        writeln!(out, "Enter a number from 1 to {}.", choices.len()).map_err(|err| failed(&err))?;
    }
    Err(no_choice())
}

fn no_choice() -> XdevError {
    XdevError::new(ErrorCode::InvalidArgument, "no device was selected")
        .with_hint("name one with `--device <name|udid>`, or omit `--device` to pick automatically")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use xdev_core::cli::{Command, parse_command};

    use super::*;

    const INVENTORY: &str = r#"{
      "devicetypes": [], "pairs": {},
      "runtimes": [
        {"identifier": "rt.iOS-26-5", "name": "iOS 26.5", "version": "26.5", "platform": "iOS",
         "isAvailable": true, "supportedArchitectures": ["x86_64", "arm64"]},
        {"identifier": "rt.tvOS-26-5", "name": "tvOS 26.5", "version": "26.5", "platform": "tvOS",
         "isAvailable": true, "supportedArchitectures": ["x86_64", "arm64"]}
      ],
      "devices": {
        "rt.iOS-26-5": [
          {"udid": "PHONE-OFF", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true},
          {"udid": "BROKEN", "name": "iPhone 16", "state": "Shutdown", "isAvailable": false},
          {"udid": "PAD-ON", "name": "iPad Pro", "state": "Booted", "isAvailable": true}
        ],
        "rt.tvOS-26-5": [
          {"udid": "TV-OFF", "name": "Apple TV", "state": "Shutdown", "isAvailable": true}
        ]
      }
    }"#;

    fn options(args: &[&str]) -> RunIosOptions {
        let args: Vec<String> = std::iter::once("run:ios")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        match parse_command(&args, Path::new("/project")).unwrap() {
            Command::RunIos(options) => options,
            other => panic!("unexpected command {other:?}"),
        }
    }

    fn usb() -> Vec<UsbDevice> {
        vec![UsbDevice {
            device_id: 1,
            udid: "USB-1".to_owned(),
            connection_type: "USB".to_owned(),
            product_id: None,
        }]
    }

    fn udids(args: &[&str]) -> Vec<String> {
        let inventory: SimFullInventory = serde_json::from_str(INVENTORY).unwrap();
        device_choices(&options(args), Some(&inventory), &usb())
            .into_iter()
            .map(|choice| choice.udid)
            .collect()
    }

    #[test]
    fn physical_devices_come_first_then_simulators_and_usable_devices_only() {
        let inventory: SimFullInventory = serde_json::from_str(INVENTORY).unwrap();
        assert_eq!(udids(&["-d"]), ["USB-1", "PAD-ON", "PHONE-OFF", "TV-OFF"]);
        assert_eq!(
            udids(&["-d", "--simulator"]),
            ["PAD-ON", "PHONE-OFF", "TV-OFF"]
        );
        assert_eq!(udids(&["-d", "--simulator", "--os", "tvos"]), ["TV-OFF"]);
        let sim_only: Vec<String> = device_choices(&options(&["-d"]), Some(&inventory), &[])
            .into_iter()
            .map(|choice| choice.udid)
            .collect();
        assert_eq!(sim_only, ["PAD-ON", "PHONE-OFF", "TV-OFF"]);
        assert_eq!(
            device_choices(&options(&["-d"]), None, &usb())[0].label,
            "Connected device (USB)"
        );
    }

    fn answer(text: &str) -> (Result<String, XdevError>, String) {
        let inventory: SimFullInventory = serde_json::from_str(INVENTORY).unwrap();
        let choices = device_choices(&options(&["-d"]), Some(&inventory), &usb());
        let mut out = Vec::new();
        let result = ask(&choices, &mut text.as_bytes(), &mut out).map(|found| found.udid.clone());
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn an_empty_answer_takes_the_first_entry_and_a_number_any_other() {
        let (first, shown) = answer("\n");
        assert_eq!(first.unwrap(), "USB-1");
        assert!(
            shown.contains("   1) Connected device (USB)  USB-1\n"),
            "{shown}"
        );
        assert!(
            shown.contains("   2) iPad Pro (iOS 26.5, booted)  PAD-ON\n"),
            "{shown}"
        );
        assert_eq!(answer("2\n").0.unwrap(), "PAD-ON");
        assert_eq!(answer("x\n0\n 4 \n").0.unwrap(), "TV-OFF");
    }

    #[test]
    fn no_usable_answer_is_an_error() {
        for text in ["", "5\n", "x\n-1\n9\n1\n"] {
            let (result, _) = answer(text);
            assert!(result.unwrap_err().message().contains("no device"));
        }
    }

    #[test]
    fn nobody_is_asked_without_a_terminal_or_for_a_named_device() {
        let env = EnvSnapshot::default();
        let mut out = Vec::new();
        let mut choose = |args: &[&str], text: Option<&str>| {
            let mut bytes = text.unwrap_or_default().as_bytes();
            let input = text.is_some().then_some(&mut bytes as &mut dyn BufRead);
            choose_device(&options(args), HostPlatform::Linux, &env, input, &mut out).unwrap()
        };
        assert_eq!(choose(&["-d"], None), DeviceSelector::Auto);
        assert_eq!(choose(&["-d", "--json"], Some("2\n")), DeviceSelector::Auto);
        assert_eq!(
            choose(&["-d", "--no-install"], Some("2\n")),
            DeviceSelector::Auto
        );
        assert_eq!(choose(&[], Some("2\n")), DeviceSelector::Auto);
        assert_eq!(
            choose(&["-d", "Mine"], Some("2\n")),
            DeviceSelector::Named("Mine".to_owned())
        );
        assert_eq!(out, b"");
    }
}
