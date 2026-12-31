//! `xdev run:ios` on macOS for project kinds without a command line tool that runs the app.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use xdev_core::cli::EXIT_OK;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{
    DeviceSelector, HostPlatform, InstallPolicy, OutputFormat, ProjectKind, RunIosOptions,
};
use xdev_core::simctl::SimctlDriverFlavor;
use xdev_runtime::build_common::SimInstallTarget;
use xdev_runtime::macos_sim::{
    MacRunTarget, MacSimBuild, build_mac_simulator_app, resolve_mac_run_target,
};
use xdev_runtime::passthrough::plan_run_ios_passthrough;
use xdev_runtime::toolchain::EnvSnapshot;

use crate::{cmd_sim, emit_error, run_passthrough};

/// Whether [`run_ios`] handles `kind`. The tools of the other kinds install and start the app.
pub(crate) const fn handles(kind: ProjectKind) -> bool {
    matches!(kind, ProjectKind::XcodeProject | ProjectKind::SwiftPackage)
}

/// Builds with Apple's tools, then installs and starts the app through `simctl`.
pub(crate) fn run_ios(
    kind: ProjectKind,
    options: &RunIosOptions,
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    let target = match resolve_mac_run_target(options, env)? {
        MacRunTarget::Device => return run_on_device(kind, options, stderr),
        MacRunTarget::Simulator(target) => target,
    };
    let human = options.output_format == OutputFormat::Human;
    if human && let Some(found) = &target {
        drop(writeln!(
            stderr,
            "Building for simulator \"{}\"",
            found.device.device.name
        ));
    }
    let device = target.as_ref().map(|found| &found.device);
    let app = match build_mac_simulator_app(kind, options, device, env)? {
        MacSimBuild::App(app) => app,
        MacSimBuild::Failed(code) => {
            if !human {
                let err = XdevError::new(
                    ErrorCode::IoError,
                    format!("`xcodebuild` ended with exit code {code}"),
                );
                emit_error(&err, options.output_format, stdout, stderr);
            }
            return Ok(code);
        }
    };
    let show = target
        .as_deref()
        .filter(|_| human && options.install == InstallPolicy::Install)
        .cloned();
    let code = cmd_sim::run_prebuilt_sim_install(
        &app,
        options,
        HostPlatform::MacOs,
        env,
        target.map(|found| (found.backend, found.device)),
        stdout,
        stderr,
    );
    if code == EXIT_OK
        && let Some(found) = show
    {
        show_simulator(&found);
    }
    Ok(code)
}

fn run_on_device(
    kind: ProjectKind,
    options: &RunIosOptions,
    stderr: &mut dyn Write,
) -> Result<u8, XdevError> {
    let code = run_passthrough(&plan_run_ios_passthrough(kind, options))?;
    if code == EXIT_OK
        && kind == ProjectKind::XcodeProject
        && options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly
    {
        drop(writeln!(
            stderr,
            "note: `xcodebuild` built the app but does not install it on a device; run it from Xcode"
        ));
    }
    Ok(code)
}

/// Brings the simulator's window to the front. `simctl boot` starts it without one.
fn show_simulator(found: &SimInstallTarget) {
    let open = Path::new("/usr/bin/open");
    if !cfg!(target_os = "macos") || found.backend.driver == SimctlDriverFlavor::Direct {
        return;
    }
    // The app runs already, so a computer without a desktop session is no reason to fail.
    drop(
        Command::new(open)
            .args(["-a", "Simulator", "--args", "-CurrentDeviceUDID"])
            .arg(&found.device.device.udid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;
    use xdev_core::cli::{Command as Parsed, parse_command};

    use super::*;
    use crate::cmd_sim::executable::make_executable;

    const UDID: &str = "0A3AF1D8-8CF8-4B6F-9E0B-3E2C5C1B9D10";

    /// A project directory and stand-ins for Apple's tools that write down their arguments.
    struct Mac {
        root: TempDir,
        env: EnvSnapshot,
    }

    struct Answer {
        code: u8,
        stdout: String,
        stderr: String,
        calls: String,
    }

    impl Mac {
        fn new() -> Self {
            let root = TempDir::new().unwrap();
            let bin = root.path().join("bin");
            fs::create_dir_all(&bin).unwrap();
            let env = EnvSnapshot {
                path: format!("{}:/usr/bin:/bin", bin.display()),
                home: Some(root.path().join("home")),
                xtoolbox_simctl: Some(bin.join("simctl")),
                usbmuxd_socket_address: Some(root.path().join("none").display().to_string()),
                ..EnvSnapshot::default()
            };
            let mac = Self { root, env };
            let runtime = "com.apple.CoreSimulator.SimRuntime.iOS-26-5";
            let inventory = format!(
                r#"{{"runtimes":[{{"identifier":"{runtime}","name":"iOS 26.5","version":"26.5","isAvailable":true,"supportedArchitectures":["x86_64","arm64"]}}],"devices":{{"{runtime}":[{{"udid":"{UDID}","name":"iPhone 17e","state":"Booted","isAvailable":true}}]}}}}"#
            );
            mac.tool(
                "simctl",
                &format!(
                    "case $1 in list) echo '{inventory}';; launch) echo 'dev.example.wave: 42';; esac"
                ),
            );
            mac
        }

        fn project(&self) -> PathBuf {
            self.root.path().join("app")
        }

        fn tool(&self, name: &str, script: &str) {
            let path = self.root.path().join("bin").join(name);
            let calls = self.root.path().join("calls");
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho \"{name} $*\" >> '{}'\n{script}\n",
                    calls.display()
                ),
            )
            .unwrap();
            make_executable(&path).unwrap();
        }

        /// Shell commands that leave an app bundle at `path`.
        fn make_app(path: &Path) -> String {
            format!(
                "mkdir -p '{0}'; echo '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.example.wave</string><key>CFBundleExecutable</key><string>Wave</string></dict></plist>' > '{0}/Info.plist'",
                path.display()
            )
        }

        fn with_xcode_project(self, build: &str) -> Self {
            let schemes = self.project().join("Wave.xcodeproj/xcshareddata/xcschemes");
            fs::create_dir_all(&schemes).unwrap();
            fs::write(schemes.join("Wave.xcscheme"), "<Scheme/>").unwrap();
            fs::write(self.project().join("Wave.xcodeproj/project.pbxproj"), "{}").unwrap();
            let products = self.root.path().join("products");
            let settings = format!(
                r#"[{{"action":"build","target":"Wave","buildSettings":{{"PRODUCT_TYPE":"com.apple.product-type.application","TARGET_BUILD_DIR":"{}","FULL_PRODUCT_NAME":"Wave.app"}}}}]"#,
                products.display()
            );
            self.tool(
                "xcodebuild",
                &format!(
                    "case \"$*\" in *-showBuildSettings*) echo '{settings}';; *) {build};; esac"
                ),
            );
            self
        }

        fn building_xcode_project() -> Self {
            let mac = Self::new();
            let app = mac.root.path().join("products/Wave.app");
            mac.with_xcode_project(&Self::make_app(&app))
        }

        fn run(&self, args: &[&str]) -> Answer {
            let args: Vec<String> = ["run:ios"]
                .iter()
                .chain(args)
                .map(|arg| (*arg).to_owned())
                .collect();
            let Parsed::RunIos(options) = parse_command(&args, &self.project()).unwrap() else {
                panic!("expected RunIos");
            };
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let code = crate::run_ios_command(
                &options,
                HostPlatform::MacOs,
                &self.env,
                None,
                &mut stdout,
                &mut stderr,
            );
            let calls = self.root.path().join("calls");
            let answer = Answer {
                code,
                stdout: String::from_utf8(stdout).unwrap(),
                stderr: String::from_utf8(stderr).unwrap(),
                calls: fs::read_to_string(&calls).unwrap_or_default(),
            };
            drop(fs::remove_file(calls));
            answer
        }
    }

    #[test]
    fn an_xcode_project_is_built_installed_and_started_in_a_simulator() {
        let mac = Mac::building_xcode_project();
        for args in [
            &["--simulator"][..],
            &[],
            &["-d"],
            &["-d", UDID],
            &["-d", "iPhone 17e"],
            &["-d", "booted"],
        ] {
            let answer = mac.run(args);
            assert_eq!(answer.code, EXIT_OK, "{args:?}: {}", answer.stderr);
            let calls = answer.calls;
            let build = format!(
                "Wave.xcodeproj -scheme Wave -configuration Debug -destination id={UDID} build\n"
            );
            assert!(calls.contains(&build), "{args:?}: {calls}");
            let app = mac.root.path().join("products/Wave.app");
            let install = format!("simctl install {UDID} {}\n", app.display());
            let launch = format!("simctl launch {UDID} dev.example.wave");
            let at = |text: &str| {
                calls
                    .find(text)
                    .unwrap_or_else(|| panic!("{text}: {calls}"))
            };
            assert!(at(&build) < at(&install) && at(&install) < at(&launch));
            assert!(answer.stdout.contains("launched Wave"), "{}", answer.stdout);
        }
    }

    #[test]
    fn json_reports_the_app_or_the_failed_build() {
        let mac = Mac::building_xcode_project();
        let answer = mac.run(&["--simulator", "--json"]);
        let report: serde_json::Value = serde_json::from_str(&answer.stdout).unwrap();
        assert_eq!(report["installed"], true);
        assert_eq!(report["pid"], 42);
        assert_eq!(report["simulator_udid"], UDID);

        let broken = Mac::new().with_xcode_project("exit 65");
        let answer = broken.run(&["--simulator", "--json"]);
        assert_eq!(answer.code, 65);
        assert!(serde_json::from_str::<serde_json::Value>(&answer.stdout).is_ok());
        assert!(!answer.calls.contains("install"), "{}", answer.calls);
        let answer = broken.run(&["--simulator"]);
        assert_eq!((answer.code, answer.stdout.as_str()), (65, ""));
    }

    #[test]
    fn no_install_stops_after_the_build() {
        let mac = Mac::building_xcode_project();
        for args in [
            &["--simulator", "--no-install"][..],
            &["--simulator", "-d", "generic"],
        ] {
            let answer = mac.run(args);
            assert_eq!(answer.code, EXIT_OK, "{}", answer.stderr);
            assert!(
                answer
                    .calls
                    .contains("generic/platform=iOS Simulator build")
            );
            assert!(!answer.calls.contains("simctl"), "{}", answer.calls);
        }
    }

    #[test]
    fn a_build_without_an_app_is_an_error() {
        let mac = Mac::new().with_xcode_project("true");
        let answer = mac.run(&["--simulator"]);
        assert_ne!(answer.code, EXIT_OK);
        assert!(
            answer.stderr.contains("produced no app"),
            "{}",
            answer.stderr
        );
    }

    #[test]
    fn an_unknown_simulator_is_refused_before_the_build() {
        let mac = Mac::building_xcode_project();
        let answer = mac.run(&["--simulator", "-d", "iPhone 1"]);
        assert_ne!(answer.code, EXIT_OK);
        assert!(answer.stderr.contains(UDID), "{}", answer.stderr);
        assert!(!answer.calls.contains("xcodebuild"), "{}", answer.calls);
    }

    #[test]
    fn a_swift_package_is_built_by_xtool_and_started_in_the_simulator() {
        let mac = Mac::new();
        let project = mac.project();
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("Package.swift"),
            "let p = Package(name: \"Wave\")",
        )
        .unwrap();
        fs::write(project.join("xtool.yml"), "bundleID: dev.example.wave\n").unwrap();
        let answer = mac.run(&["--simulator", "-d", UDID]);
        assert_ne!(answer.code, EXIT_OK);
        assert!(answer.stderr.contains("needs `xtool`"), "{}", answer.stderr);

        mac.tool(
            "xtool",
            &format!(
                "case $2 in build) {};; esac",
                Mac::make_app(&project.join("xtool/Wave.app"))
            ),
        );
        let answer = mac.run(&["--simulator", "-d", UDID, "--json"]);
        assert_eq!(answer.code, EXIT_OK, "{}{}", answer.stdout, answer.stderr);
        let arch = if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else {
            "arm64"
        };
        let build =
            format!("xtool dev build --configuration debug --triple {arch}-apple-ios-simulator\n");
        assert!(answer.calls.contains(&build), "{}", answer.calls);
        assert!(
            answer
                .calls
                .contains(&format!("simctl launch {UDID} dev.example.wave"))
        );
        let report: serde_json::Value = serde_json::from_str(&answer.stdout).unwrap();
        assert_eq!(report["installed"], true);
    }
}
