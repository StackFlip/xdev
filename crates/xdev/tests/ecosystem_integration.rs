#![forbid(unsafe_code)]
//! Hermetic integration tests for Stage 5.1 multi-framework builders, `xcodebuild` stand-in,
//! `Fastlane` / `Carthage` / `CocoaPods` isolated shims, `macOS` passthrough plans, and
//! negative-space security / manifest rejections.

#[cfg(target_os = "linux")]
#[path = "../../../test_support/executable.rs"]
mod executable;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use serde_json::Value;
    use tempfile::TempDir;
    use xdev_core::cli_ecosystem::PodsAction;
    use xdev_core::ecosystem::CarthageAction;
    use xdev_core::model::{
        BuildCachePolicy, BuildConfiguration, BundlerPolicy, DeviceSelector, HostPlatform,
        InstallPolicy, OutputFormat, ProjectKind, RebundlePolicy, RunIosOptions,
    };
    #[cfg(target_os = "linux")]
    use xdev_runtime::build_common::resolve_build_root;
    use xdev_runtime::ecosystem::{
        plan_carthage_macos_passthrough, plan_cocoapods_macos_passthrough,
        plan_fastlane_macos_passthrough, plan_xcodebuild_macos_passthrough,
    };
    use xdev_runtime::passthrough::plan_run_ios_passthrough;
    use xdev_runtime::toolchain::{EnvSnapshot, probe_toolchain};

    fn xdev_bin() -> &'static str {
        env!("CARGO_BIN_EXE_xdev")
    }

    struct HermeticEnv {
        root: TempDir,
        bin_dir: PathBuf,
        sdk_bundle: PathBuf,
        macho_fixture: PathBuf,
    }

    impl HermeticEnv {
        fn new() -> Self {
            let root = TempDir::new_in(tempfile::env::temp_dir().canonicalize().unwrap()).unwrap();
            let bin_dir = root.path().join("bin");
            let sdk_bundle = root.path().join("darwin.artifactbundle");
            let macho_fixture = root.path().join("minimal-arm64.macho");
            fs::create_dir_all(&bin_dir).unwrap();
            fs::create_dir_all(root.path().join("home")).unwrap();
            create_synthetic_darwin_sdk(&sdk_bundle);
            fs::write(&macho_fixture, minimal_arm64_macho()).unwrap();
            Self {
                root,
                bin_dir,
                sdk_bundle,
                macho_fixture,
            }
        }

        fn cmd(&self, args: &[&str]) -> Output {
            self.cmd_in(None, args)
        }

        fn cmd_in(&self, dir: Option<&Path>, args: &[&str]) -> Output {
            let path_val = format!("{}:/usr/bin:/bin", self.bin_dir.display());
            let mut cmd = Command::new(xdev_bin());
            if let Some(cwd) = dir {
                cmd.current_dir(cwd);
            }
            cmd.args(args)
                .env_clear()
                .env("HOME", self.root.path().join("home"))
                .env("XDG_DATA_HOME", self.root.path().join("xdg-data"))
                .env("XDG_CACHE_HOME", self.root.path().join("xdg-cache"))
                .env("XTOOLBOX_DARWIN_SDK", &self.sdk_bundle)
                .env("XDEV_OFFLINE", "1")
                .env("FIXTURE_MACHO", &self.macho_fixture)
                .env("PATH", path_val);
            cmd.output().unwrap()
        }

        #[cfg(target_os = "linux")]
        fn write_tool(&self, name: &str, body: &str) {
            write_exec(&self.bin_dir, name, body);
        }

        #[cfg(target_os = "linux")]
        fn cmd_with_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
            let path_val = format!("{}:/usr/bin:/bin", self.bin_dir.display());
            let mut cmd = Command::new(xdev_bin());
            cmd.args(args)
                .env_clear()
                .env("HOME", self.root.path().join("home"))
                .env("XDG_DATA_HOME", self.root.path().join("xdg-data"))
                .env("XDG_CACHE_HOME", self.root.path().join("xdg-cache"))
                .env("XTOOLBOX_DARWIN_SDK", &self.sdk_bundle)
                .env("XDEV_OFFLINE", "1")
                .env("FIXTURE_MACHO", &self.macho_fixture)
                .env("PATH", path_val)
                .env(
                    "USBMUXD_SOCKET_ADDRESS",
                    self.root.path().join("missing-usbmuxd.sock"),
                );
            for (k, v) in extra {
                cmd.env(k, v);
            }
            cmd.output().unwrap()
        }
    }

    #[cfg(target_os = "linux")]
    fn hermetic_build_root(env: &HermeticEnv, project_dir: &Path) -> PathBuf {
        resolve_build_root(
            project_dir,
            &EnvSnapshot {
                home: Some(env.root.path().join("home")),
                xdg_cache_home: Some(env.root.path().join("xdg-cache")),
                ..EnvSnapshot::default()
            },
        )
    }

    #[cfg(target_os = "linux")]
    fn x86_64_macho_with_platform(platform: u32) -> Vec<u8> {
        let mut cmds = Vec::new();
        cmds.extend_from_slice(&0x19_u32.to_le_bytes()); // LC_SEGMENT_64 __TEXT
        cmds.extend_from_slice(&(72u32 + 80).to_le_bytes());
        cmds.extend_from_slice(b"__TEXT\0\0\0\0\0\0\0\0\0\0");
        cmds.extend_from_slice(&0x0001_0000_0000_u64.to_le_bytes());
        cmds.extend_from_slice(&4096_u64.to_le_bytes());
        cmds.extend_from_slice(&0_u64.to_le_bytes());
        cmds.extend_from_slice(&4096_u64.to_le_bytes());
        cmds.extend_from_slice(&5_u32.to_le_bytes());
        cmds.extend_from_slice(&5_u32.to_le_bytes());
        cmds.extend_from_slice(&1_u32.to_le_bytes());
        cmds.extend_from_slice(&0_u32.to_le_bytes());
        let mut sect = [0u8; 80];
        if let Some(slot) = sect.get_mut(48..52) {
            slot.copy_from_slice(&4096_u32.to_le_bytes());
        }
        cmds.extend_from_slice(&sect);

        cmds.extend_from_slice(&0x19_u32.to_le_bytes()); // LC_SEGMENT_64 __LINKEDIT
        cmds.extend_from_slice(&72_u32.to_le_bytes());
        cmds.extend_from_slice(b"__LINKEDIT\0\0\0\0\0\0");
        cmds.extend_from_slice(&0x0001_0000_1000_u64.to_le_bytes());
        cmds.extend_from_slice(&4096_u64.to_le_bytes());
        cmds.extend_from_slice(&4096_u64.to_le_bytes());
        cmds.extend_from_slice(&64_u64.to_le_bytes());
        cmds.extend_from_slice(&[0u8; 16]);

        cmds.extend_from_slice(&0x32_u32.to_le_bytes()); // LC_BUILD_VERSION
        cmds.extend_from_slice(&24_u32.to_le_bytes());
        cmds.extend_from_slice(&platform.to_le_bytes());
        cmds.extend_from_slice(&(15_u32 << 16).to_le_bytes()); // minos 15.0
        cmds.extend_from_slice(&(27_u32 << 16).to_le_bytes()); // sdk 27.0
        cmds.extend_from_slice(&0_u32.to_le_bytes()); // ntools

        let mut out = Vec::with_capacity(4096 + 64);
        out.extend_from_slice(&0xfeed_facf_u32.to_le_bytes());
        out.extend_from_slice(&0x0100_0007_u32.to_le_bytes()); // CPU_TYPE_X86_64
        out.extend_from_slice(&3_u32.to_le_bytes());
        out.extend_from_slice(&2_u32.to_le_bytes()); // MH_EXECUTE
        out.extend_from_slice(&3_u32.to_le_bytes()); // ncmds
        out.extend_from_slice(&u32::try_from(cmds.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(&cmds);
        out.resize(4096 + 64, 0);
        out
    }

    #[cfg(target_os = "linux")]
    fn install_simctl_recorder(root: &Path) -> (PathBuf, PathBuf) {
        let state_dir = root.join("sim_state");
        fs::create_dir_all(&state_dir).unwrap();
        let log_path = state_dir.join("simctl.log");
        let inv_path = state_dir.join("inventory.json");
        fs::write(
            &inv_path,
            r#"{
  "runtimes": [
    {"identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5", "isAvailable": true, "name": "iOS 26.5", "platform": "iOS", "supportedArchitectures": ["arm64", "x86_64"], "version": "26.5"}
  ],
  "devices": {
    "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
      {"udid": "11111111-1111-4111-8111-111111111111", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true}
    ]
  }
}"#,
        )
        .unwrap();
        let simctl = state_dir.join("simctl");
        write_exec(
            &state_dir,
            "simctl",
            &format!(
                "#!/bin/sh\nset -eu\nPATH=\"$PATH:/usr/bin:/bin\"\nprintf '%s\\n' \"$*\" >> \"{}\"\ncase \"${{1:-}}\" in\n  list) exec cat \"{}\" ;;\n  launch) printf '%s: 4242\\n' \"${{3:-}}\" ;;\nesac\nexit 0\n",
                log_path.display(),
                inv_path.display()
            ),
        );
        (simctl, log_path)
    }

    #[cfg(target_os = "linux")]
    fn run_sim_json_ok(
        env: &HermeticEnv,
        simctl: &Path,
        extra: &[(&str, &str)],
        args: &[&str],
    ) -> Value {
        let mut all_extra = vec![("XTOOLBOX_SIMCTL", simctl.to_str().unwrap())];
        all_extra.extend_from_slice(extra);
        let out = env.cmd_with_env(args, &all_extra);
        assert!(
            out.status.success(),
            "xdev {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.stderr,
            Vec::<u8>::new(),
            "unexpected stderr for {args:?}"
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn write_exec(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        crate::executable::make_executable(&path).unwrap();
    }

    const fn minimal_arm64_macho() -> [u8; 32] {
        [
            0xcf, 0xfa, 0xed, 0xfe, // MH_MAGIC_64
            0x0c, 0x00, 0x00, 0x01, // CPU_TYPE_ARM64
            0x00, 0x00, 0x00, 0x00, // CPU_SUBTYPE_ARM64_ALL
            0x02, 0x00, 0x00, 0x00, // MH_EXECUTE
            0x00, 0x00, 0x00, 0x00, // ncmds = 0
            0x00, 0x00, 0x00, 0x00, // sizeofcmds = 0
            0x00, 0x00, 0x00, 0x00, // flags = 0
            0x00, 0x00, 0x00, 0x00, // reserved = 0
        ]
    }

    fn create_synthetic_darwin_sdk(bundle: &Path) {
        fs::create_dir_all(bundle.join("toolset/bin")).unwrap();
        fs::write(bundle.join("toolset-swb.json"), "{}").unwrap();
        fs::write(bundle.join("toolset/bin/ld64.lld"), "").unwrap();
        let sdk = bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("SDKSettings.json"), r#"{"Version": "27.0"}"#).unwrap();
        let crt = bundle.join("usr/lib/clang/17/lib/darwin/libclang_rt.ios.a");
        fs::create_dir_all(crt.parent().unwrap()).unwrap();
        fs::create_dir_all(bundle.join("usr/lib/swift/iphoneos")).unwrap();
        fs::write(crt, b"!<arch>\n").unwrap();
        fs::write(
            bundle.join("swift-sdk.json"),
            r#"{"targetTriples":{"arm64-apple-ios":{"sdkRootPath":"Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk","swiftResourcesPath":"usr/lib/swift","librarySearchPaths":["usr/lib/swift/iphoneos"]}}}"#,
        )
        .unwrap();
    }

    fn run_json_ok(env: &HermeticEnv, args: &[&str]) -> Value {
        let out = env.cmd(args);
        assert!(
            out.status.success(),
            "xdev {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.stderr,
            Vec::<u8>::new(),
            "unexpected stderr for {args:?}"
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn create_xcode_project_fixture(dir: &Path, name: &str) {
        let pbx = dir.join(format!("{name}.xcodeproj"));
        fs::create_dir_all(&pbx).unwrap();
        fs::write(
            pbx.join("project.pbxproj"),
            format!(
                r#"// !$*UTF8*$!
{{
  rootObject = ROOT1;
  objects = {{
    ROOT1 = {{ isa = PBXProject; buildConfigurationList = CFGLIST; targets = (TGT1); }};
    TGT1 = {{ isa = PBXNativeTarget; name = "{name}"; productType = "com.apple.product-type.application"; buildConfigurationList = TGTCFG; }};
    CFGLIST = {{ isa = XCConfigurationList; buildConfigurations = (DBG1, REL1); }};
    TGTCFG = {{ isa = XCConfigurationList; buildConfigurations = (DBG1, REL1); }};
    DBG1 = {{ isa = XCBuildConfiguration; name = Debug; buildSettings = {{ PRODUCT_BUNDLE_IDENTIFIER = "dev.stackflip.{name}"; IPHONEOS_DEPLOYMENT_TARGET = "16.0"; }}; }};
    REL1 = {{ isa = XCBuildConfiguration; name = Release; buildSettings = {{ PRODUCT_BUNDLE_IDENTIFIER = "dev.stackflip.{name}"; IPHONEOS_DEPLOYMENT_TARGET = "16.0"; }}; }};
  }};
}}"#
            ),
        )
        .unwrap();
    }

    fn create_flutter_fixture(dir: &Path) {
        fs::create_dir_all(dir.join("ios/Runner.xcodeproj")).unwrap();
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(
            dir.join("pubspec.yaml"),
            "name: shop_app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(dir.join("lib/main.dart"), "void main() {}\n").unwrap();
        fs::write(
            dir.join("ios/Runner.xcodeproj/project.pbxproj"),
            r#"PRODUCT_BUNDLE_IDENTIFIER = "dev.stackflip.shopapp";"#,
        )
        .unwrap();
    }

    fn create_kmp_fixture(dir: &Path) {
        fs::create_dir_all(dir.join("shared/src/iosMain/kotlin")).unwrap();
        fs::write(
            dir.join("settings.gradle.kts"),
            "rootProject.name = \"KmpDemo\"\ninclude(\":shared\")\n",
        )
        .unwrap();
        fs::write(
            dir.join("shared/build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\"); id(\"org.jetbrains.compose\") }\nkotlin { iosArm64(); iosSimulatorArm64() }\n",
        )
        .unwrap();
        fs::write(
            dir.join("shared/src/iosMain/kotlin/App.kt"),
            "fun hello() = \"hi\"\n",
        )
        .unwrap();
    }

    fn create_rust_ios_fixture(dir: &Path, framework: &str) {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        match framework {
            "tauri" => {
                fs::write(dir.join("package.json"), "{\"name\":\"tauri-web\"}\n").unwrap();
                fs::create_dir_all(dir.join("src-tauri/src")).unwrap();
                fs::write(
                    dir.join("src-tauri/Cargo.toml"),
                    "[package]\nname = \"tauri_app\"\nversion = \"0.2.0\"\n",
                )
                .unwrap();
                fs::write(dir.join("src-tauri/src/main.rs"), "fn main() {}\n").unwrap();
                fs::write(
                    dir.join("src-tauri/tauri.conf.json"),
                    "{\"productName\":\"TauriApp\",\"identifier\":\"dev.stackflip.tauriapp\",\"version\":\"0.2.0\"}\n",
                )
                .unwrap();
            }
            "dioxus" => {
                fs::write(
                    dir.join("Cargo.toml"),
                    "[package]\nname = \"dx_app\"\nversion = \"0.3.0\"\n[dependencies]\ndioxus = \"0.6\"\n",
                )
                .unwrap();
                fs::write(
                    dir.join("Dioxus.toml"),
                    "[application]\nname = \"DioxusApp\"\n[bundle]\nidentifier = \"dev.stackflip.dxapp\"\n",
                )
                .unwrap();
            }
            _ => {
                fs::write(
                    dir.join("Cargo.toml"),
                    "[package]\nname = \"bevy_game\"\nversion = \"0.4.0\"\n[dependencies]\nbevy = \"0.15\"\n",
                )
                .unwrap();
            }
        }
    }

    fn create_dotnet_fixture(dir: &Path, publish_aot: bool) {
        let aot_line = if publish_aot {
            "    <PublishAot>true</PublishAot>\n"
        } else {
            ""
        };
        fs::write(
            dir.join("SampleApp.csproj"),
            format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net9.0-ios</TargetFramework>\n    <ApplicationId>dev.stackflip.dotnet</ApplicationId>\n    <ApplicationTitle>DotnetApp</ApplicationTitle>\n    <SupportedOSPlatformVersion>16.0</SupportedOSPlatformVersion>\n{aot_line}  </PropertyGroup>\n</Project>\n"
            ),
        )
        .unwrap();
        fs::write(dir.join("Program.cs"), "Console.WriteLine(\"hi\");\n").unwrap();
    }

    fn make_run_ios_opts(project_dir: &Path, configuration: BuildConfiguration) -> RunIosOptions {
        RunIosOptions {
            project_dir: project_dir.to_path_buf(),
            configuration,
            device: DeviceSelector::GenericBuildOnly,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: BuildCachePolicy::Reuse,
            install: InstallPolicy::SkipInstall,
            bundler: BundlerPolicy::Skip,
            rebundle: RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        }
    }

    #[test]
    fn detect_and_plan_xcode_flutter_and_kmp() {
        let env = HermeticEnv::new();

        let xc = env.root.path().join("xc");
        create_xcode_project_fixture(&xc, "Wave");
        let ws = xc.join("Wave.xcworkspace");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("contents.xcworkspacedata"),
            "<Workspace version=\"1.0\"><FileRef location=\"group:Wave.xcodeproj\"/></Workspace>",
        )
        .unwrap();
        fs::write(xc.join("Podfile"), "platform :ios, '16.0'\n").unwrap();
        fs::write(
            xc.join("Cartfile"),
            "github \"Alamofire/Alamofire\" ~> 5.9\n",
        )
        .unwrap();
        fs::create_dir_all(xc.join("fastlane")).unwrap();
        fs::write(xc.join("fastlane/Fastfile"), "lane :beta do\n  gym\nend\n").unwrap();

        let det_xc = run_json_ok(&env, &["detect", xc.to_str().unwrap(), "--json"]);
        assert_eq!(det_xc["kind"], "xcode_project");
        assert_eq!(det_xc["ecosystem"]["has_cocoapods"], true);
        assert_eq!(det_xc["ecosystem"]["has_carthage"], true);
        assert_eq!(det_xc["ecosystem"]["has_fastlane"], true);
        assert_eq!(
            run_json_ok(&env, &["plan", xc.to_str().unwrap(), "--json"])["project"]["kind"],
            "xcode_project"
        );

        let fl = env.root.path().join("flutter_proj");
        create_flutter_fixture(&fl);
        assert_eq!(
            run_json_ok(&env, &["detect", fl.to_str().unwrap(), "--json"])["kind"],
            "flutter"
        );
        assert_eq!(
            run_json_ok(&env, &["plan", fl.to_str().unwrap(), "--json"])["flutter"]["app_name"],
            "shop_app"
        );

        let kmp = env.root.path().join("kmp_proj");
        create_kmp_fixture(&kmp);
        assert_eq!(
            run_json_ok(&env, &["detect", kmp.to_str().unwrap(), "--json"])["kind"],
            "kotlin_multiplatform"
        );
        assert_eq!(
            run_json_ok(&env, &["plan", kmp.to_str().unwrap(), "--json"])["kmp"]["requires_cadisable_min_frame_duration"],
            true
        );
    }

    #[test]
    fn detect_and_plan_rust_and_dotnet() {
        let env = HermeticEnv::new();

        for (sub, fw) in [("tauri_p", "tauri"), ("dx_p", "dioxus"), ("bevy_p", "bevy")] {
            let p = env.root.path().join(sub);
            create_rust_ios_fixture(&p, fw);
            let det = run_json_ok(&env, &["detect", p.to_str().unwrap(), "--json"]);
            assert_eq!(det["kind"], "rust_ios");
            assert_eq!(det["ecosystem"]["rust_framework"], fw);
            assert_eq!(
                run_json_ok(&env, &["plan", p.to_str().unwrap(), "--json"])["project"]["kind"],
                "rust_ios"
            );
        }

        let dn = env.root.path().join("dn_proj");
        fs::create_dir_all(&dn).unwrap();
        create_dotnet_fixture(&dn, true);
        assert_eq!(
            run_json_ok(&env, &["detect", dn.to_str().unwrap(), "--json"])["kind"],
            "dotnet_ios"
        );
        assert_eq!(
            run_json_ok(&env, &["plan", dn.to_str().unwrap(), "--json"])["dotnet_ios"]["publish_aot"],
            true
        );
    }

    #[test]
    fn fingerprint_covers_ecosystem_source_roots() {
        let env = HermeticEnv::new();
        let fl = env.root.path().join("fl_fp");
        create_flutter_fixture(&fl);
        let fp1 = run_json_ok(&env, &["fingerprint", fl.to_str().unwrap(), "--json"]);
        let fp2 = run_json_ok(&env, &["fingerprint", fl.to_str().unwrap(), "--json"]);
        assert_eq!(fp1["sha256"], fp2["sha256"]);

        fs::write(fl.join("lib/main.dart"), "void main() { print(42); }\n").unwrap();
        let fp3 = run_json_ok(&env, &["fingerprint", fl.to_str().unwrap(), "--json"]);
        assert_ne!(fp1["sha256"], fp3["sha256"]);

        let rs = env.root.path().join("rs_fp");
        create_rust_ios_fixture(&rs, "dioxus");
        let rfp1 = run_json_ok(&env, &["fingerprint", rs.to_str().unwrap(), "--json"]);
        fs::write(rs.join("src/main.rs"), "fn main() { let _ = 1; }\n").unwrap();
        let rfp2 = run_json_ok(&env, &["fingerprint", rs.to_str().unwrap(), "--json"]);
        assert_ne!(rfp1["sha256"], rfp2["sha256"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xcodebuild_standin_queries_and_swbuild_execution() {
        let env = HermeticEnv::new();
        let proj = env.root.path().join("xc_app");
        create_xcode_project_fixture(&proj, "Wave");
        let pbx_str = proj.join("Wave.xcodeproj");

        let ver = env.cmd(&["xcodebuild", "-version"]);
        assert!(ver.status.success());
        assert!(String::from_utf8_lossy(&ver.stdout).contains("Xcode 27.0"));

        let sdks = run_json_ok(&env, &["xcodebuild", "-showsdks", "-json"]);
        assert_eq!(sdks["mode"], "show_sdks");
        assert_eq!(sdks["sdks"][0]["canonicalName"], "iphoneos27.0");

        let list = run_json_ok(
            &env,
            &[
                "xcodebuild",
                "-project",
                pbx_str.to_str().unwrap(),
                "-list",
                "-json",
            ],
        );
        assert_eq!(list["list_report"]["targets"][0], "Wave");

        let settings = run_json_ok(
            &env,
            &[
                "xcodebuild",
                "-project",
                pbx_str.to_str().unwrap(),
                "-showBuildSettings",
                "-json",
            ],
        );
        assert_eq!(
            settings["build_settings"][0]["buildSettings"]["PRODUCT_BUNDLE_IDENTIFIER"],
            "dev.stackflip.Wave"
        );

        let swb_log = env.root.path().join("swb.log");
        env.write_tool(
            "swbuild",
            &format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$DARWIN_SDK_BUNDLE\" \"$PATH\" > \"{}\"\n",
                swb_log.display()
            ),
        );
        let build_res = run_json_ok(
            &env,
            &[
                "xcodebuild",
                "-project",
                pbx_str.to_str().unwrap(),
                "-scheme",
                "Wave",
                "build",
                "-json",
            ],
        );
        assert_eq!(build_res["executed_swbuild"], true);
        let build_root = hermetic_build_root(&env, &proj);
        let logged = fs::read_to_string(&swb_log).unwrap();
        assert!(logged.contains("darwin.artifactbundle"));
        assert!(
            logged.contains(
                &build_root
                    .join("shims/swiftbuild")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert!(!proj.join(".xdev").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fastlane_carthage_and_cocoapods_inject_isolated_shims() {
        let env = HermeticEnv::new();
        let proj = env.root.path().join("aux_app");
        create_xcode_project_fixture(&proj, "AuxApp");
        fs::create_dir_all(proj.join("fastlane")).unwrap();
        fs::write(
            proj.join("fastlane/Fastfile"),
            "lane :beta do\n  gym\nend\n",
        )
        .unwrap();
        fs::write(proj.join("Cartfile"), "github \"SnapKit/SnapKit\" ~> 5.7\n").unwrap();
        fs::write(
            proj.join("Podfile"),
            "platform :ios, '16.0'\ntarget 'AuxApp' do\nend\n",
        )
        .unwrap();

        assert_eq!(
            run_json_ok(
                &env,
                &["carthage", "plan", proj.to_str().unwrap(), "--json"]
            )["executed"],
            false
        );
        assert_eq!(
            run_json_ok(&env, &["pods", "plan", proj.to_str().unwrap(), "--json"])["executed"],
            false
        );

        let log = env.root.path().join("aux.log");
        let script = |label: &str| {
            format!(
                "#!/bin/sh\nxb=$(command -v xcodebuild)\nxc=$(command -v xcrun)\npl=$(command -v plutil)\nprintf '{label}|%s|%s|%s|%s|%s\\n' \"$XDEV_BIN\" \"$FL_SKIP_UPDATE_CHECK\" \"$xb\" \"$xc\" \"$pl\" >> \"{}\"\n",
                log.display()
            )
        };
        env.write_tool("fastlane", &script("fastlane"));
        env.write_tool("carthage", &script("carthage"));
        env.write_tool("pod", &script("pod"));

        assert_eq!(
            run_json_ok(
                &env,
                &["fastlane", "beta", proj.to_str().unwrap(), "--json"]
            )["executed"],
            true
        );
        assert_eq!(
            run_json_ok(
                &env,
                &["carthage", "bootstrap", proj.to_str().unwrap(), "--json"]
            )["executed"],
            true
        );
        assert_eq!(
            run_json_ok(&env, &["pods", "install", proj.to_str().unwrap(), "--json"])["executed"],
            true
        );

        let build_root = hermetic_build_root(&env, &proj);
        let recorded = fs::read_to_string(&log).unwrap();
        for rel in [
            "shims/fastlane/xcodebuild",
            "shims/carthage/xcrun",
            "shims/cocoapods/plutil",
        ] {
            assert!(recorded.contains(&build_root.join(rel).to_string_lossy().into_owned()));
        }
        assert!(!proj.join(".xdev").exists());
        assert!(!proj.join("node_modules").exists());
    }

    #[cfg(target_os = "linux")]
    fn swift_package_fixture(env: &HermeticEnv) -> PathBuf {
        let dir = env.root.path().join("Sample");
        let mut device = minimal_arm64_macho().to_vec();
        device
            .get_mut(16..20)
            .unwrap()
            .copy_from_slice(&1_u32.to_le_bytes());
        device
            .get_mut(20..24)
            .unwrap()
            .copy_from_slice(&24_u32.to_le_bytes());
        for word in [0x32_u32, 24, 2, 15 << 16, 27 << 16, 0] {
            // LC_BUILD_VERSION for iOS (minos 15.0, sdk 27.0)
            device.extend_from_slice(&word.to_le_bytes());
        }
        fs::write(&env.macho_fixture, device).unwrap();
        fs::create_dir_all(dir.join("Sources")).unwrap();
        fs::write(dir.join("Sources/main.swift"), "print(42)").unwrap();
        fs::write(
            dir.join("Package.swift"),
            r#"let package = Package(name: "Wave")"#,
        )
        .unwrap();
        fs::write(
            dir.join("xtool.yml"),
            "product: 'Tide' # target\nbundleID: \"dev.example.tide\"\n",
        )
        .unwrap();
        env.write_tool(
            "xtool",
            r#"#!/bin/sh
set -eu
case "$*" in
  "dev build "*) ;;
  *) exit 0 ;;
esac
test -f Package.swift
echo "$*" >> builds.log
app=xtool/Tide.app
mkdir -p "$app"
cp "$FIXTURE_MACHO" "$app/Tide"
cat > "$app/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.example.tide</string>
<key>CFBundleExecutable</key><string>Tide</string>
<key>CFBundleName</key><string>Tide</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>MinimumOSVersion</key><string>15.0</string>
<key>UIDeviceFamily</key><array><integer>1</integer></array>
</dict></plist>
PLIST
"#,
        );
        dir
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dev_client_resolves_archive_before_usb_or_simulator_install() {
        let env = HermeticEnv::new();
        let project = env.root.path();
        fs::write(
            project.join("package.json"),
            r#"{"dependencies":{"expo":"58"}}"#,
        )
        .unwrap();
        let archive = project.join("Dev Client.xcarchive");
        let app = archive.join("Products/Applications/Client.app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("Info.plist"), r#"<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>dev.ios.client</string><key>CFBundleExecutable</key><string>Client</string></dict></plist>"#).unwrap();
        let args = [
            "run:ios",
            project.to_str().unwrap(),
            "--dev-client",
            archive.to_str().unwrap(),
            "--no-bundler",
            "--json",
        ];
        let (simctl, log) = install_simctl_recorder(project);
        let usb = project.join("usb");
        env.write_tool(
            "xtool",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = install ]; then echo \"$*\" >> '{}'; fi\n",
                usb.display()
            ),
        );
        let inspect = run_json_ok(&env, &[&args[..], &["--no-install"]].concat());
        assert_eq!(inspect["bundle_identifier"], "dev.ios.client");
        assert!(!usb.exists());
        assert!(!log.exists());
        let usb_result = run_json_ok(&env, &args);
        assert_eq!(usb_result["app_bundle_name"], "Client.app");
        assert_eq!(
            fs::read_to_string(&usb).unwrap(),
            format!("install {}\n", app.display())
        );
        let sim_args = [&args[..], &["--simulator", "--arch", "x86_64"]].concat();
        run_sim_json_ok(&env, &simctl, &[], &sim_args);
        let calls = fs::read_to_string(log).unwrap();
        assert!(calls.contains(&format!(
            "install 11111111-1111-4111-8111-111111111111 {}",
            app.display()
        )));
        assert!(calls.contains("launch 11111111-1111-4111-8111-111111111111 dev.ios.client"));
        let direct = run_json_ok(
            &env,
            &[
                "run:ios",
                project.to_str().unwrap(),
                "--dev-client",
                app.to_str().unwrap(),
                "--no-install",
                "--json",
            ],
        );
        assert_eq!(direct, inspect);
        fs::remove_file(&usb).unwrap();
        let second = app.with_file_name("Other.app");
        fs::create_dir(&second).unwrap();
        assert!(!env.cmd(&args).status.success());
        fs::remove_dir(second).unwrap();
        std::os::unix::fs::symlink(project, app.join("escape")).unwrap();
        assert!(!env.cmd(&args).status.success());
        assert!(!usb.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_dir_rejects_redirects_before_generation() {
        let env = HermeticEnv::new();
        let project = swift_package_fixture(&env);
        let alias = env.root.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        for dir in [alias.join("build"), project.join("node_modules/build")] {
            let out = env.cmd(&[
                "run:ios",
                project.to_str().unwrap(),
                "--no-install",
                "--build-dir",
                dir.to_str().unwrap(),
                "--json",
            ]);
            assert!(!out.status.success());
            assert!(!dir.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn simulator_rust_no_install_stamps_both_sdk_slices() {
        for (arch, triple, cpu) in [
            ("x86_64", "x86_64-apple-ios", 0x0100_0007u32),
            ("arm64", "aarch64-apple-ios-sim", 0x0100_000c),
        ] {
            let env = HermeticEnv::new();
            let project = env.root.path().join("Sample");
            fs::create_dir_all(project.join("src")).unwrap();
            fs::write(project.join("src/main.rs"), "fn main() {}").unwrap();
            fs::write(project.join("Cargo.toml"),format!("[package]\nname = \"wave\"\nversion = \"1.0.0\"\n[target.{triple}.dependencies]\n")).unwrap();
            let mut macho = x86_64_macho_with_platform(7);
            macho
                .get_mut(4..8)
                .unwrap()
                .copy_from_slice(&cpu.to_le_bytes());
            fs::write(&env.macho_fixture, macho).unwrap();
            env.write_tool("cargo",&format!("#!/bin/sh\nset -e\nmkdir -p target/{triple}/debug\ncp \"$FIXTURE_MACHO\" target/{triple}/debug/wave\n"));
            let report = run_json_ok(
                &env,
                &[
                    "run:ios",
                    project.to_str().unwrap(),
                    "--simulator",
                    "--arch",
                    arch,
                    "--no-install",
                    "--json",
                ],
            );
            assert_eq!(report["installed"], false);
            assert_eq!(report["rpath_audit"]["platform"], "ios_simulator");
            assert_simulator_sdk(Path::new(report["artifact_path"].as_str().unwrap()));
        }
    }

    #[cfg(target_os = "linux")]
    fn assert_simulator_sdk(app: &Path) {
        let plist = plist::Value::from_file(app.join("Info.plist")).unwrap();
        let dict = plist.as_dictionary().unwrap();
        assert_eq!(
            dict.get("DTPlatformVersion")
                .and_then(plist::Value::as_string),
            Some("27.0")
        );
        assert_eq!(
            dict.get("DTSDKName").and_then(plist::Value::as_string),
            Some("iphonesimulator27.0")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_install_honors_isolated_build_dir() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let output = env.root.path().join("isolated build");
        let args = [
            "run:ios",
            dir.to_str().unwrap(),
            "--device",
            "generic",
            "--build-dir",
            output.to_str().unwrap(),
            "--no-install",
            "--json",
        ];
        let report = run_json_ok(&env, &args);
        assert!(Path::new(report["artifact_path"].as_str().unwrap()).starts_with(output));
        assert!(!hermetic_build_root(&env, &dir).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_device_stages_named_app_and_caches_per_manifest() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        fs::create_dir_all(dir.join("xtool/Other.app")).unwrap();
        let args = [
            "run:ios",
            dir.to_str().unwrap(),
            "--device",
            "generic",
            "--json",
        ];
        let first = run_json_ok(&env, &args);
        assert_eq!(first["kind"], "swift_package");
        assert_eq!(first["target_triple"], "arm64-apple-ios");
        assert_eq!(first["installed"], false);
        assert_eq!(first["app_name"], "Tide");
        assert_eq!(first["bundle_identifier"], "dev.example.tide");
        assert_eq!(first["rpath_audit"]["binaries_checked"], 1);
        let app = Path::new(first["artifact_path"].as_str().unwrap());
        let build_root = hermetic_build_root(&env, &dir);
        assert!(app.starts_with(&build_root));
        assert!(!dir.join(".xdev").exists());
        assert!(app.join("Tide").is_file());
        assert_eq!(run_json_ok(&env, &args)["cache_hit"], true);
        let fp = run_json_ok(&env, &["fingerprint", dir.to_str().unwrap(), "--json"]);
        assert_eq!(fp["sha256"], first["fingerprint"]);
        assert_eq!(fp["cache_hit"], true);
        assert_eq!(
            fs::read_to_string(dir.join("builds.log")).unwrap(),
            "dev build --configuration debug\n"
        );
        fs::write(
            dir.join("xtool.yml"),
            "product: Tide\nbundleID: dev.example.new\n",
        )
        .unwrap();
        let changed = run_json_ok(&env, &args);
        assert_eq!(changed["cache_hit"], false);
        assert_eq!(changed["bundle_identifier"], "dev.example.new");
    }

    /// Serves one attached USB device to every `usbmuxd` client until the test process exits.
    #[cfg(target_os = "linux")]
    fn spawn_usb_device(sock_path: &Path, udid: &str) {
        use std::io::{Read as _, Write as _};

        let listener = std::os::unix::net::UnixListener::bind(sock_path).unwrap();
        let xml = format!(
            "<plist version=\"1.0\"><dict><key>DeviceList</key><array><dict>\
             <key>DeviceID</key><integer>1</integer><key>Properties</key><dict>\
             <key>ConnectionType</key><string>USB</string>\
             <key>SerialNumber</key><string>{udid}</string>\
             </dict></dict></array></dict></plist>"
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut len_buf = [0u8; 4];
                stream.read_exact(&mut len_buf).unwrap();
                let mut request = vec![0u8; u32::from_le_bytes(len_buf) as usize - 4];
                stream.read_exact(&mut request).unwrap();
                let frame_len = u32::try_from(16 + xml.len()).unwrap();
                let mut frame = Vec::new();
                for word in [frame_len, 1, 8, 1] {
                    frame.extend_from_slice(&word.to_le_bytes());
                }
                frame.extend_from_slice(xml.as_bytes());
                stream.write_all(&frame).unwrap();
            }
        });
    }

    /// Sets the version and extra `case` arms of the `xtool` written by [`swift_package_fixture`].
    /// Every arm must exit, or it falls through to the mock build.
    #[cfg(target_os = "linux")]
    fn set_xtool_behavior(env: &HermeticEnv, version: &str, extra_cases: &str) {
        let xtool = env.bin_dir.join("xtool");
        let script = fs::read_to_string(&xtool).unwrap();
        let build = script.split("  \"dev build \"*)").nth(1).unwrap();
        env.write_tool(
            "xtool",
            &format!(
                "#!/bin/sh\nset -eu\necho \"$*\" >> '{}'\ncase \"$*\" in\n  --version) echo 'xtool {version}'; exit 0 ;;\n{extra_cases}\n  \"dev build \"*){build}",
                env.root.path().join("xtool-calls.log").display()
            ),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn anisette_failover_is_scoped_to_install_and_respects_a_pinned_default() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let sock = env.root.path().join("usbmuxd.sock");
        spawn_usb_device(&sock, "USB-1");
        set_xtool_behavior(
            &env,
            "1.26.0",
            r#"  "install "*)
    case "${XTL_OMNISETTE_URL-unset}" in
      unset) echo 'Error: DeveloperAPIXcodeAuthMiddleware: POST https://ani.sidestore.io/v3/get_headers failed: HTTP 502' >&2; exit 1 ;;
      https://ani.sidestore.app) echo 'POST https://ani.sidestore.app/v3/get_headers failed: HTTP 504' >&2; exit 1 ;;
      https://ani.sidestore.zip) exit 0 ;;
      https://ani.sidestore.io)
        if [ -f "$0.pinned" ]; then exit 0; fi
        touch "$0.pinned"
        echo 'POST https://ani.sidestore.io/v3/get_headers failed: HTTP 503' >&2; exit 1 ;;
      *) exit 1 ;;
    esac ;;"#,
        );
        for pinned in [false, true] {
            let mut extra = vec![("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap())];
            if pinned {
                extra.push(("XTL_OMNISETTE_URL", "https://ani.sidestore.io"));
            }
            let run = env.cmd_with_env(
                &["run:ios", dir.to_str().unwrap(), "-d", "USB-1", "--json"],
                &extra,
            );
            let stderr = String::from_utf8_lossy(&run.stderr);
            let report: Value = serde_json::from_slice(&run.stdout).unwrap();
            assert!(run.status.success(), "{report} {stderr}");
            assert_eq!(report["installed"], true);
            for host in ["ani.sidestore.app", "ani.sidestore.zip"] {
                assert_eq!(stderr.contains(host), !pinned, "{stderr}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_device_install_keeps_the_verified_build_for_the_next_run() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let sock = env.root.path().join("usbmuxd.sock");
        spawn_usb_device(&sock, "USB-1");
        let run = || {
            env.cmd_with_env(
                &["run:ios", dir.to_str().unwrap(), "-d", "USB-1", "--json"],
                &[("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap())],
            )
        };
        set_xtool_behavior(
            &env,
            "1.26.0",
            "  \"install \"*) echo 'Error: the device is locked' >&2; exit 1 ;;",
        );
        let failed = run();
        assert!(!failed.status.success());
        let error: Value = serde_json::from_slice(&failed.stdout).unwrap();
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("unlock the device"), "{hint}");
        assert!(
            hint.contains("Re-running `xdev run:ios -d` will skip the build."),
            "{hint}"
        );

        set_xtool_behavior(&env, "1.26.0", "  \"install \"*) exit 0 ;;");
        let retried = run();
        assert!(
            retried.status.success(),
            "{}",
            String::from_utf8_lossy(&retried.stdout)
        );
        let report: Value = serde_json::from_slice(&retried.stdout).unwrap();
        assert_eq!(report["cache_hit"], true);
        assert_eq!(report["installed"], true);
        let short_fp = report["fingerprint"].as_str().unwrap().get(..8).unwrap();
        assert!(
            hint.contains(&format!("Build is cached (fingerprint {short_fp}).")),
            "{hint}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("builds.log")).unwrap(),
            "dev build --configuration debug\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn updating_xtool_after_a_failed_install_still_skips_the_build() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let sock = env.root.path().join("usbmuxd.sock");
        spawn_usb_device(&sock, "USB-1");
        let run = || {
            env.cmd_with_env(
                &["run:ios", dir.to_str().unwrap(), "-d", "USB-1", "--json"],
                &[("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap())],
            )
        };
        set_xtool_behavior(
            &env,
            "1.24.0",
            "  \"install \"*) echo 'missing X-Apple-I-MD-RINFO' >&2; exit 1 ;;",
        );
        assert!(!run().status.success());

        set_xtool_behavior(&env, "1.26.0", "  \"install \"*) exit 0 ;;");
        let updated: Value = serde_json::from_slice(&run().stdout).unwrap();
        assert_eq!(updated["cache_hit"], true);
        assert_eq!(updated["installed"], true);

        let source = dir.join("Sources/New.swift");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(source, "let added = 1\n").unwrap();
        let changed: Value = serde_json::from_slice(&run().stdout).unwrap();
        assert_eq!(changed["cache_hit"], false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broken_apple_sign_in_stops_a_device_run_before_building() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let sock = env.root.path().join("usbmuxd.sock");
        spawn_usb_device(&sock, "USB-1");
        set_xtool_behavior(
            &env,
            "1.24.0",
            "  \"auth status\") echo 'Logged in.'; echo '- Team ID: ABCDE12345'; exit 0 ;;\n  \"ds anisette\") echo 'missing X-Apple-I-MD-RINFO' >&2; exit 1 ;;\n  \"install \"*) exit 0 ;;",
        );
        let run = |extra: &[&str]| {
            let mut args = vec!["run:ios", dir.to_str().unwrap(), "-d", "USB-1", "--json"];
            args.extend(extra);
            env.cmd_with_env(&args, &[("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap())])
        };
        let stopped = run(&[]);
        assert!(
            !stopped.status.success(),
            "{}",
            String::from_utf8_lossy(&stopped.stderr)
        );
        let error: Value = serde_json::from_slice(&stopped.stdout).unwrap();
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("`xtoolbox update xtool`"), "{error}");
        assert!(hint.contains("--skip-preflight"), "{error}");
        assert!(!dir.join("builds.log").exists());

        let skipped = run(&["--skip-preflight"]);
        assert!(
            skipped.status.success(),
            "{}",
            String::from_utf8_lossy(&skipped.stdout)
        );
        assert!(dir.join("builds.log").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn simulator_link_failure_preserves_child_diagnostics_and_json() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let diagnostics = concat!(
            "ld64.lld: warning: This version of lld does not support linking for platform iOS Simulator. Proceed at your own risk.\n",
            "ld64.lld: warning: object built for a newer iOS Simulator version\n",
            "ld64.lld: error: undefined symbol: _missing"
        );
        env.write_tool("xtool", &format!(
            "#!/bin/sh\ncase \"$*\" in 'dev build '*) printf '%s' '{diagnostics}' >&2; exit 1;; esac\n"
        ));
        let mut args = vec![
            "run:ios",
            dir.to_str().unwrap(),
            "--simulator",
            "--arch",
            "x86_64",
            "--no-install",
        ];
        let human = env.cmd(&args);
        assert!(!human.status.success());
        let stderr = String::from_utf8(human.stderr).unwrap();
        assert!(stderr.contains(diagnostics), "{stderr}");
        assert_eq!(stderr.matches("non-fatal").count(), 1, "{stderr}");
        args.push("--json");
        let json = env.cmd(&args);
        assert!(!json.status.success());
        assert_eq!(json.stderr, diagnostics.as_bytes());
        assert!(serde_json::from_slice::<Value>(&json.stdout).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_simulator_installs_staged_copy_and_launches() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let (simctl, log) = install_simctl_recorder(env.root.path());
        let original = x86_64_macho_with_platform(7);
        fs::write(&env.macho_fixture, &original).unwrap();
        fs::write(dir.join("xtool.yml"), "version: 1\n").unwrap();
        let result = run_sim_json_ok(
            &env,
            &simctl,
            &[],
            &[
                "run:ios",
                dir.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(result["target_triple"], "x86_64-apple-ios-simulator");
        assert_eq!(result["simulator_pid"], 4242);
        assert_eq!(result["installed"], true);
        assert_eq!(result["app_name"], "Tide");
        assert_eq!(result["rpath_audit"]["platform"], "ios_simulator");
        assert_eq!(
            fs::read_to_string(dir.join("builds.log")).unwrap(),
            "dev build --configuration debug --triple x86_64-apple-ios-simulator\n"
        );
        let log = fs::read_to_string(log).unwrap();
        let app = result["artifact_path"].as_str().unwrap();
        let udid = "11111111-1111-4111-8111-111111111111";
        assert!(log.contains(&format!("install {udid} {app}")));
        assert!(log.contains(&format!("launch {udid} dev.example.tide")));
        assert_eq!(fs::read(dir.join("xtool/Tide.app/Tide")).unwrap(), original);
        assert_simulator_sdk(Path::new(app));
        assert_ne!(fs::read(Path::new(app).join("Tide")).unwrap(), original);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_release_packages_profile_without_changing_source() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let profile = dir.join("test.mobileprovision");
        fs::write(&profile, b"synthetic profile").unwrap();
        let report = run_json_ok(
            &env,
            &[
                "build",
                dir.to_str().unwrap(),
                "--release",
                "--profile",
                profile.to_str().unwrap(),
                "--json",
            ],
        );
        assert_eq!(report["mode"], "packaged");
        assert_eq!(report["validated"], true);
        assert_eq!(report["uploaded"], false);
        assert_eq!(report["bundle_identifier"], "dev.example.tide");
        assert_eq!(
            fs::read_to_string(dir.join("builds.log")).unwrap(),
            "dev build --configuration release\n"
        );
        let ipa = Path::new(report["ipa_path"].as_str().unwrap());
        assert!(ipa.ends_with("Tide.ipa"));
        assert!(ipa.is_file());
        let profile_entry = b"Payload/Tide.app/embedded.mobileprovision";
        assert!(
            fs::read(ipa)
                .unwrap()
                .windows(profile_entry.len())
                .any(|entry| entry == profile_entry)
        );
        let app = Path::new(report["app_bundle_path"].as_str().unwrap());
        assert!(!app.join("embedded.mobileprovision").exists());
        assert!(!dir.join("xtool/Tide.app/embedded.mobileprovision").exists());
        // The placeholder executable has no UUID, so its symbols stay and the report says why.
        let symbols = &report["debug_symbols"];
        assert_eq!(symbols["bundles"], serde_json::json!([]));
        assert_eq!(symbols["unstripped"][0]["binary"], "Tide");
        assert!(symbols["unstripped"][0]["reason"].is_string());
        assert!(!ipa.with_extension("dSYMs").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_rejects_missing_symlink_and_invalid_manifests_before_build() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let manifest = dir.join("xtool.yml");
        let run = [
            "run:ios",
            dir.to_str().unwrap(),
            "--device",
            "generic",
            "--json",
        ];
        let release = ["build", dir.to_str().unwrap(), "--release", "--json"];
        let fail = |args: &[&str]| -> Value {
            let out = env.cmd(args);
            assert!(!out.status.success());
            assert_eq!(out.stderr, [] as [u8; 0]);
            serde_json::from_slice(&out.stdout).unwrap()
        };
        fs::rename(&manifest, dir.join("original")).unwrap();
        let missing = fail(&run);
        assert_eq!(missing["code"], "invalid_manifest");
        let hint = missing["hint"].as_str().unwrap();
        assert!(hint.contains("xtool.yml"));
        assert!(hint.contains("swift build"));
        assert!(
            fail(&release)["message"]
                .as_str()
                .unwrap()
                .contains("--app-bundle")
        );
        std::os::unix::fs::symlink("original", &manifest).unwrap();
        assert_eq!(fail(&run)["code"], "invalid_manifest");
        assert_eq!(fail(&release)["code"], "invalid_manifest");
        fs::remove_file(&manifest).unwrap();
        for bytes in [
            vec![0xff],
            vec![b'a'; 1024 * 1024 + 1],
            b"product: ../Escape".to_vec(),
        ] {
            fs::write(&manifest, bytes).unwrap();
            assert_eq!(fail(&run)["code"], "invalid_manifest");
        }
        assert!(!dir.join("builds.log").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_output_cannot_replace_xtool_app_even_on_cache_hit() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        let export = dir.join("Export.app");
        let source = dir.join("xtool/Tide.app");
        let build = |output: &Path| {
            env.cmd(&[
                "run:ios",
                dir.to_str().unwrap(),
                "--device",
                "generic",
                "--output",
                output.to_str().unwrap(),
                "--json",
            ])
        };
        let first = build(&export);
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stdout)
        );
        assert!(export.join("Tide").is_file());
        fs::write(source.join("marker"), b"original").unwrap();
        let denied = build(&source);
        assert!(!denied.status.success());
        assert!(source.join("marker").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swift_package_missing_xtool_provides_install_command() {
        let env = HermeticEnv::new();
        let dir = swift_package_fixture(&env);
        fs::remove_file(env.bin_dir.join("xtool")).unwrap();
        let out = first_run(&env, &dir)
            .args(["run:ios", "--device", "generic", "--json"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(err["code"], "project_not_found");
        assert_eq!(err["hint"], xdev_runtime::toolchain::remedy::XTOOL);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_xcode_project_with_cache_hit() {
        let env = HermeticEnv::new();
        let xc = env.root.path().join("run_xc");
        create_xcode_project_fixture(&xc, "Wave");
        env.write_tool(
            "swbuild",
            "#!/bin/sh\ndd=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--derived-data-path\" ]; then dd=\"$2\"; shift 2; else shift; fi\ndone\napp=\"$dd/Build/Products/Debug-iphoneos/Wave.app\"\nmkdir -p \"$app\"\ncp \"$FIXTURE_MACHO\" \"$app/Wave\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.Wave</string></dict></plist>' > \"$app/Info.plist\"\n",
        );
        let r1 = run_json_ok(
            &env,
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(r1["kind"], "xcode_project");
        assert_eq!(r1["cache_hit"], false);
        assert_eq!(r1["rpath_audit"]["binaries_checked"], 1);
        let r2 = run_json_ok(
            &env,
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(r2["cache_hit"], true);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_flutter_with_cache_hit() {
        let env = HermeticEnv::new();
        let fl = env.root.path().join("run_fl");
        create_flutter_fixture(&fl);
        env.write_tool(
            "flutter",
            &format!(
                "#!/bin/sh\napp=\"{}/build/ios/iphoneos/Runner.app\"\nmkdir -p \"$app\"\ncp \"$FIXTURE_MACHO\" \"$app/shop_app\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.shopapp</string></dict></plist>' > \"$app/Info.plist\"\n",
                fl.display()
            ),
        );
        let fr1 = run_json_ok(
            &env,
            &[
                "run:ios",
                fl.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(fr1["kind"], "flutter");
        assert_eq!(fr1["rpath_audit"]["binaries_checked"], 1);
        assert_ne!(fr1["notes"].as_array().unwrap().len(), 0);
        let fr2 = run_json_ok(
            &env,
            &[
                "run:ios",
                fl.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(fr2["cache_hit"], true);

        let runner = fl.join("build/ios/iphoneos/Runner.app");
        assert!(runner.is_dir());
        let status_out = env.cmd_in(Some(&fl), &["cache", "status", "--json"]);
        assert!(
            status_out.status.success(),
            "cache status failed: {}",
            String::from_utf8_lossy(&status_out.stdout)
        );
        let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
        assert_eq!(status_json["native"]["entry_count"], 1);
        let prune_out = env.cmd_in(Some(&fl), &["cache", "prune", "--keep", "0", "--json"]);
        assert!(
            prune_out.status.success(),
            "cache prune failed: {}",
            String::from_utf8_lossy(&prune_out.stdout)
        );
        let prune_json: Value = serde_json::from_slice(&prune_out.stdout).unwrap();
        assert!(prune_json["reclaimed_bytes"].as_u64().unwrap() > 0);
        assert!(runner.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_kmp_and_rust_with_mock_tools() {
        let env = HermeticEnv::new();

        let kmp = env.root.path().join("run_kmp");
        create_kmp_fixture(&kmp);
        write_exec(
            &kmp,
            "gradlew",
            "#!/bin/sh\n[ \"$KONAN_USE_INTERNAL_SERVER\" = \"true\" ] || exit 2\nmkdir -p build/bin/iosArm64\n",
        );
        let kr = run_json_ok(
            &env,
            &[
                "run:ios",
                kmp.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(kr["kind"], "kotlin_multiplatform");
        assert_ne!(kr["notes"].as_array().unwrap().len(), 0);

        let rs = env.root.path().join("run_rs");
        create_rust_ios_fixture(&rs, "bevy");
        env.write_tool(
            "cargo",
            "#!/bin/sh\nmkdir -p target/aarch64-apple-ios/debug\ncp \"$FIXTURE_MACHO\" target/aarch64-apple-ios/debug/bevy_game\n",
        );
        let rr = run_json_ok(
            &env,
            &[
                "run:ios",
                rs.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(rr["kind"], "rust_ios");
        assert_eq!(rr["rpath_audit"]["binaries_checked"], 1);
        let plist_text =
            fs::read_to_string(Path::new(rr["artifact_path"].as_str().unwrap()).join("Info.plist"))
                .unwrap();
        assert!(plist_text.contains("RustSceneAdapter"));
    }

    #[cfg(target_os = "linux")]
    fn run_rust_fixture(env: &HermeticEnv, project: &Path, extra: &[(&str, &str)]) -> PathBuf {
        let out = env.cmd_with_env(
            &[
                "run:ios",
                project.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
            extra,
        );
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        PathBuf::from(report["artifact_path"].as_str().unwrap())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rust_cargo_preserves_explicit_deployment_target_and_ignores_empty_values() {
        for (caller, expected) in [("18.1", "18.1"), ("", "17.2")] {
            let env = HermeticEnv::new();
            let project = env.root.path().join("mobile");
            create_rust_ios_fixture(&project, "tauri");
            fs::write(
                project.join("src-tauri/tauri.conf.json"),
                r#"{"bundle":{"iOS":{"minimumSystemVersion":"17.2"}}}"#,
            )
            .unwrap();
            env.write_tool(
                "cargo",
                "#!/bin/sh\nprintf '%s' \"$IPHONEOS_DEPLOYMENT_TARGET\" > deployment\n",
            );
            let app = run_rust_fixture(&env, &project, &[("IPHONEOS_DEPLOYMENT_TARGET", caller)]);
            let plist = fs::read_to_string(app.join("Info.plist")).unwrap();
            assert!(plist.contains(&format!("<string>{expected}</string>")));
            assert_eq!(
                fs::read_to_string(project.join("src-tauri/deployment")).unwrap(),
                expected
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rust_cargo_uses_swift_sibling_llvm_ar_and_clang_off_path() {
        let env = HermeticEnv::new();
        let project = env.root.path().join("mobile");
        create_rust_ios_fixture(&project, "bevy");
        let swift = env.root.path().join("managed swift/bin");
        for tool in ["swift", "clang", "llvm-ar"] {
            write_exec(&swift, tool, "#!/bin/sh\nexit 0\n");
        }
        env.write_tool("ar", "#!/bin/sh\nexit 1\n");
        env.write_tool(
            "cargo",
            r#"#!/bin/sh
set -eu
[ "$AR_aarch64_apple_ios" = "$(command -v llvm-ar)" ]
"$AR_aarch64_apple_ios"
"$CC_aarch64_apple_ios"
"#,
        );
        let snapshot = EnvSnapshot {
            path: env.bin_dir.display().to_string(),
            xtoolbox_darwin_sdk: Some(env.sdk_bundle),
            ..EnvSnapshot::default()
        };
        let mut probe = probe_toolchain(HostPlatform::Linux, &snapshot);
        probe.swift_bin = Some(swift.join("swift"));
        xdev_runtime::ecosystem::run_linux_rust_ios_build(
            &make_run_ios_opts(&project, BuildConfiguration::Debug),
            &probe,
            &snapshot,
            None,
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rust_workspace_stages_binary_from_cargo_target_or_nearest_default() {
        for (target, expected) in [
            ("", "workspace"),
            ("custom", "custom"),
            ("absent", "crate"),
            ("absolute", "custom"),
        ] {
            let env = HermeticEnv::new();
            let project = env.root.path().join("workspace");
            let member = project.join("apps/mobile");
            fs::create_dir_all(member.join("src")).unwrap();
            fs::write(
                project.join("Cargo.toml"),
                "[workspace]\nmembers = [\"apps/mobile\"]\n",
            )
            .unwrap();
            fs::write(member.join("src/main.rs"), "fn main() {}").unwrap();
            fs::write(
                member.join("Cargo.toml"),
                "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\n[package.metadata.ios]\n",
            )
            .unwrap();
            let absolute = env.root.path().join("artifacts");
            let target_dir = if target == "absolute" {
                absolute.to_str().unwrap()
            } else {
                target
            };
            env.write_tool(
                "cargo",
                r#"#!/bin/sh
set -eu
[ "$IPHONEOS_DEPLOYMENT_TARGET" = 16.0 ]
slice=aarch64-apple-ios/debug
mkdir -p "../../target/$slice"
printf workspace > "../../target/$slice/my_app"
if [ -n "$CARGO_TARGET_DIR" ]; then
    mkdir -p "target/$slice"
    printf crate > "target/$slice/my-app"
fi
if [ -n "$CARGO_TARGET_DIR" ] && [ "$CARGO_TARGET_DIR" != absent ]; then
    mkdir -p "$CARGO_TARGET_DIR/$slice"
    printf custom > "$CARGO_TARGET_DIR/$slice/my_app"
fi
"#,
            );
            let app = run_rust_fixture(&env, &project, &[("CARGO_TARGET_DIR", target_dir)]);
            assert_eq!(fs::read_to_string(app.join("my-app")).unwrap(), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rust_staging_does_not_search_above_the_project() {
        let env = HermeticEnv::new();
        let project = env.root.path().join("app");
        create_rust_ios_fixture(&project, "bevy");
        fs::write(env.root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let outside = env.root.path().join("target/aarch64-apple-ios/debug");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("bevy_game"), "outside").unwrap();
        env.write_tool("cargo", "#!/bin/sh\nexit 0\n");
        let app = run_rust_fixture(&env, &project, &[]);
        assert!(!app.join("bevy_game").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_dotnet_with_mock_tool() {
        let env = HermeticEnv::new();
        let dn = env.root.path().join("run_dn");
        fs::create_dir_all(&dn).unwrap();
        create_dotnet_fixture(&dn, true);
        env.write_tool(
            "dotnet",
            &format!(
                "#!/bin/sh\napp=\"{}/bin/Release/net9.0-ios/ios-arm64/DotnetApp.app\"\nmkdir -p \"$app\"\ncp \"$FIXTURE_MACHO\" \"$app/DotnetApp\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.dotnet</string></dict></plist>' > \"$app/Info.plist\"\n",
                dn.display()
            ),
        );
        let dr = run_json_ok(
            &env,
            &[
                "run:ios",
                dn.to_str().unwrap(),
                "--no-install",
                "--device",
                "generic",
                "--json",
            ],
        );
        assert_eq!(dr["kind"], "dotnet_ios");
        assert_eq!(dr["rpath_audit"]["binaries_checked"], 1);
        let build_root = hermetic_build_root(&env, &dn);
        assert!(
            build_root
                .join("shims/dotnet/Xcode.app/Contents/Info.plist")
                .is_file()
        );
        assert!(!dn.join(".xdev").exists());
    }

    #[test]
    fn macos_passthrough_and_readiness_cover_all_five_frameworks() {
        let dir = TempDir::new().unwrap();
        create_xcode_project_fixture(dir.path(), "Wave");
        create_flutter_fixture(dir.path());
        create_kmp_fixture(dir.path());
        create_rust_ios_fixture(dir.path(), "tauri");
        create_dotnet_fixture(dir.path(), true);

        assert_eq!(
            plan_run_ios_passthrough(
                ProjectKind::XcodeProject,
                &make_run_ios_opts(dir.path(), BuildConfiguration::Debug)
            )
            .unwrap()
            .program,
            "xcodebuild"
        );
        assert_eq!(
            plan_run_ios_passthrough(
                ProjectKind::Flutter,
                &make_run_ios_opts(dir.path(), BuildConfiguration::Release)
            )
            .unwrap()
            .program,
            "flutter"
        );
        assert_eq!(
            plan_run_ios_passthrough(
                ProjectKind::KotlinMultiplatform,
                &make_run_ios_opts(dir.path(), BuildConfiguration::Debug)
            )
            .unwrap()
            .program,
            "gradle"
        );
        let tauri_inv = plan_run_ios_passthrough(
            ProjectKind::RustIos,
            &make_run_ios_opts(dir.path(), BuildConfiguration::Debug),
        )
        .unwrap();
        assert_eq!(tauri_inv.program, "cargo");
        assert_eq!(tauri_inv.args.first().map(String::as_str), Some("tauri"));
        assert_eq!(
            plan_run_ios_passthrough(
                ProjectKind::DotnetIos,
                &make_run_ios_opts(dir.path(), BuildConfiguration::Release)
            )
            .unwrap()
            .program,
            "dotnet"
        );

        let xb_mac = plan_xcodebuild_macos_passthrough(dir.path(), &["-list".to_owned()]);
        assert_eq!(xb_mac.program, "/usr/bin/xcodebuild");

        let hermetic = HermeticEnv::new();
        let sdk_snap = EnvSnapshot {
            xtoolbox_darwin_sdk: Some(hermetic.sdk_bundle),
            ..EnvSnapshot::default()
        };
        let mut probe = probe_toolchain(HostPlatform::Linux, &sdk_snap);
        probe.swift_bin = Some(PathBuf::from("/usr/local/bin/swift"));
        probe.swift_cpp_include = Some(dir.path().to_path_buf());
        probe.xtool_bin = Some(PathBuf::from("/usr/local/bin/xtool"));
        probe.xtool_meets_floor = true;
        assert!(probe.ready_for_project_linux_build(ProjectKind::XcodeProject, false));
        assert!(probe.ready_for_project_linux_build(ProjectKind::DotnetIos, false));
    }

    #[test]
    fn macos_passthrough_plans_cover_auxiliary_tools_without_creating_shims() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path();
        fs::create_dir_all(proj.join("fastlane")).unwrap();
        fs::write(
            proj.join("fastlane/Fastfile"),
            "lane :beta do\n  gym\nend\n",
        )
        .unwrap();
        fs::write(proj.join("Cartfile"), "github \"SnapKit/SnapKit\" ~> 5.7\n").unwrap();
        fs::create_dir_all(proj.join("ios")).unwrap();
        fs::write(proj.join("ios/Podfile"), "platform :ios, '16.0'\n").unwrap();

        let fl_direct = plan_fastlane_macos_passthrough(proj, "beta").unwrap();
        assert_eq!(fl_direct.program, "fastlane");
        assert_eq!(fl_direct.args, vec!["beta"]);
        fs::write(proj.join("Gemfile"), "source \"https://rubygems.org\"\n").unwrap();
        let fl_bundle = plan_fastlane_macos_passthrough(proj, "beta").unwrap();
        assert_eq!(fl_bundle.program, "bundle");
        assert_eq!(fl_bundle.args, vec!["exec", "fastlane", "beta"]);

        let cg_boot = plan_carthage_macos_passthrough(proj, CarthageAction::Bootstrap).unwrap();
        assert_eq!(cg_boot.program, "carthage");
        assert!(cg_boot.args.contains(&"--use-xcframeworks".to_owned()));
        assert!(plan_carthage_macos_passthrough(proj, CarthageAction::Plan).is_err());

        let pod_inst = plan_cocoapods_macos_passthrough(proj, PodsAction::Install).unwrap();
        assert_eq!(pod_inst.program, "pod");
        assert_eq!(pod_inst.args, vec!["install"]);
        assert_eq!(pod_inst.cwd, proj.join("ios"));
        assert!(plan_cocoapods_macos_passthrough(proj, PodsAction::Plan).is_err());

        assert!(!proj.join(".xdev").exists());
    }

    #[test]
    fn negative_space_rejects_traversal_oversized_bazel_and_missing_publish_aot() {
        let env = HermeticEnv::new();

        let trav = env.root.path().join("trav");
        create_xcode_project_fixture(&trav, "Bad");
        fs::create_dir_all(trav.join("Bad.xcworkspace")).unwrap();
        fs::write(
            trav.join("Bad.xcworkspace/contents.xcworkspacedata"),
            "<Workspace><FileRef location=\"group:../escape.xcodeproj\"/></Workspace>",
        )
        .unwrap();
        let trav_err = env.cmd(&["plan", trav.to_str().unwrap(), "--json"]);
        assert!(!trav_err.status.success());
        assert!(String::from_utf8_lossy(&trav_err.stdout).contains("traversal"));

        let big_fl = env.root.path().join("big_fl");
        create_flutter_fixture(&big_fl);
        fs::write(big_fl.join("pubspec.yaml"), " ".repeat(2_200_000)).unwrap();
        let big_err = env.cmd(&["detect", big_fl.to_str().unwrap(), "--json"]);
        assert!(!big_err.status.success());
        assert!(String::from_utf8_lossy(&big_err.stdout).contains("manifest_too_large"));

        let bazel = env.root.path().join("bazel");
        fs::create_dir_all(&bazel).unwrap();
        fs::write(bazel.join("WORKSPACE"), "workspace(name = \"ios\")\n").unwrap();
        fs::write(
            bazel.join("BUILD.bazel"),
            "load(\"@build_bazel_rules_apple//apple:ios.bzl\", \"ios_application\")\n",
        )
        .unwrap();
        let bzl_err = env.cmd(&["detect", bazel.to_str().unwrap(), "--json"]);
        assert!(!bzl_err.status.success());
        assert!(String::from_utf8_lossy(&bzl_err.stdout).contains("/usr/bin/xcrun"));

        let no_aot = env.root.path().join("no_aot");
        fs::create_dir_all(&no_aot).unwrap();
        create_dotnet_fixture(&no_aot, false);
        assert_eq!(
            run_json_ok(&env, &["detect", no_aot.to_str().unwrap(), "--json"])["kind"],
            "dotnet_ios"
        );
        let aot_plan = run_json_ok(&env, &["plan", no_aot.to_str().unwrap(), "--json"]);
        assert_eq!(aot_plan["dotnet_ios"]["publish_aot"], false);
        assert!(
            aot_plan["pending_packages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("dotnet:PublishAot=true"))
        );
        #[cfg(target_os = "linux")]
        {
            let aot_err = env.cmd(&[
                "run:ios",
                no_aot.to_str().unwrap(),
                "--device",
                "generic",
                "--no-install",
                "--json",
            ]);
            assert!(!aot_err.status.success());
            assert!(String::from_utf8_lossy(&aot_err.stdout).contains("PublishAot"));
        }
    }

    #[test]
    fn pre_generation_tuist_and_xcodegen_detect_fingerprint_and_plan_hermetic() {
        let env = HermeticEnv::new();

        let tuist = env.root.path().join("MensaDemo");
        fs::create_dir_all(tuist.join("fastlane")).unwrap();
        fs::write(tuist.join("Project.swift"), "import ProjectDescription\n").unwrap();
        fs::write(tuist.join("fastlane/Fastfile"), "lane :beta do\nend\n").unwrap();

        let det = run_json_ok(&env, &["detect", tuist.to_str().unwrap(), "--json"]);
        assert_eq!(det["kind"], "xcode_project");
        assert_eq!(det["ecosystem"]["tuist_manifest"], "Project.swift");
        assert_eq!(det["ecosystem"]["has_fastlane"], true);

        let fp = run_json_ok(&env, &["fingerprint", tuist.to_str().unwrap(), "--json"]);
        assert!(fp["files_hashed"].as_u64().unwrap_or(0) >= 2);

        let plan = run_json_ok(&env, &["plan", tuist.to_str().unwrap(), "--json"]);
        assert_eq!(plan["project"]["kind"], "xcode_project");
        assert_eq!(plan["swift_build"]["container_kind"], "tuist_manifest");
        assert!(!tuist.join(".xdev").exists());

        let xg = env.root.path().join("BitwardenDemo");
        fs::create_dir_all(&xg).unwrap();
        fs::write(xg.join("project-ios.yml"), "name: BitwardenDemo\n").unwrap();
        fs::write(xg.join("Package.swift"), "// swift-tools-version: 6.0\n").unwrap();
        let xg_plan = run_json_ok(&env, &["plan", xg.to_str().unwrap(), "--json"]);
        assert_eq!(xg_plan["project"]["kind"], "xcode_project");
        assert_eq!(xg_plan["swift_build"]["container_kind"], "xcode_gen_spec");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_xcode_simulator_x86_64() {
        let env = HermeticEnv::new();
        let (simctl, sim_log) = install_simctl_recorder(env.root.path());
        let sim_macho = env.root.path().join("sim-x86_64.macho");
        fs::write(&sim_macho, x86_64_macho_with_platform(7)).unwrap();
        let extra = [("SIM_MACHO", sim_macho.to_str().unwrap())];

        let xc = env.root.path().join("sim_xc");
        create_xcode_project_fixture(&xc, "Wave");
        let sw_log = env.root.path().join("swbuild.args");
        env.write_tool(
            "swbuild",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\ndd=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--derived-data-path\" ]; then dd=\"$2\"; shift 2; else shift; fi\ndone\napp=\"$dd/Build/Products/Debug-iphonesimulator/Wave.app\"\nmkdir -p \"$app\"\ncp \"$SIM_MACHO\" \"$app/Wave\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.Wave</string></dict></plist>' > \"$app/Info.plist\"\n",
                sw_log.display()
            ),
        );
        let x1 = run_sim_json_ok(
            &env,
            &simctl,
            &extra,
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(x1["kind"], "xcode_project");
        assert_eq!(x1["simulator"], true);
        assert_eq!(x1["target_triple"], "x86_64-apple-ios-simulator");
        assert_eq!(x1["installed"], true);
        assert_eq!(x1["simulator_pid"], 4242);
        assert_eq!(x1["rpath_audit"]["platform"], "ios_simulator");
        assert!(
            fs::read_to_string(&sw_log)
                .unwrap()
                .contains("ARCHS=x86_64")
        );
        let x2 = run_sim_json_ok(
            &env,
            &simctl,
            &extra,
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(x2["cache_hit"], true);
        assert!(
            fs::read_to_string(&sim_log)
                .unwrap()
                .contains("launch 11111111-1111-4111-8111-111111111111 dev.stackflip.Wave")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_flutter_simulator_x86_64() {
        let env = HermeticEnv::new();
        let (simctl, sim_log) = install_simctl_recorder(env.root.path());
        let sim_macho = env.root.path().join("sim-x86_64.macho");
        fs::write(&sim_macho, x86_64_macho_with_platform(7)).unwrap();
        let extra = [("SIM_MACHO", sim_macho.to_str().unwrap())];

        let fl = env.root.path().join("sim_fl");
        create_flutter_fixture(&fl);
        let fl_log = env.root.path().join("flutter.args");
        env.write_tool(
            "flutter",
            &format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$FLUTTER_BUILD_MODE\" \"$*\" >> \"{}\"\napp=\"{}/build/ios/Debug-iphonesimulator/Runner.app\"\nmkdir -p \"$app\"\ncp \"$SIM_MACHO\" \"$app/shop_app\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.shopapp</string></dict></plist>' > \"$app/Info.plist\"\n",
                fl_log.display(),
                fl.display()
            ),
        );
        let fr = run_sim_json_ok(
            &env,
            &simctl,
            &extra,
            &[
                "run:ios",
                fl.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(fr["kind"], "flutter");
        assert_eq!(fr["simulator"], true);
        assert_eq!(fr["target_triple"], "x86_64-apple-ios-simulator");
        assert_eq!(fr["installed"], true);
        let fl_recorded = fs::read_to_string(&fl_log).unwrap();
        assert!(fl_recorded.contains("-dSdkRoot=iphonesimulator"));
        assert!(fl_recorded.contains("-dIosArchs=x86_64"));
        assert!(
            fs::read_to_string(&sim_log)
                .unwrap()
                .contains("launch 11111111-1111-4111-8111-111111111111 dev.stackflip.shopapp")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_rust_simulator_x86_64() {
        let env = HermeticEnv::new();
        let (simctl, sim_log) = install_simctl_recorder(env.root.path());
        let sim_macho = env.root.path().join("sim-x86_64.macho");
        fs::write(&sim_macho, x86_64_macho_with_platform(7)).unwrap();
        let extra = [("SIM_MACHO", sim_macho.to_str().unwrap())];

        let rs = env.root.path().join("sim_rs");
        create_rust_ios_fixture(&rs, "bevy");
        let cargo_log = env.root.path().join("cargo.args");
        env.write_tool(
            "cargo",
            &format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{CARGO_TARGET_X86_64_APPLE_IOS_LINKER:-}}\" \"$*\" >> \"{}\"\nmkdir -p target/x86_64-apple-ios/debug\ncp \"$SIM_MACHO\" target/x86_64-apple-ios/debug/bevy_game\n",
                cargo_log.display()
            ),
        );
        let rr = run_sim_json_ok(
            &env,
            &simctl,
            &extra,
            &[
                "run:ios",
                rs.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(rr["kind"], "rust_ios");
        assert_eq!(rr["simulator"], true);
        assert_eq!(rr["target_triple"], "x86_64-apple-ios-simulator");
        assert_eq!(rr["installed"], true);
        let cg_recorded = fs::read_to_string(&cargo_log).unwrap();
        assert!(cg_recorded.contains("x86_64-apple-ios-cc|"));
        assert!(cg_recorded.contains("--target x86_64-apple-ios"));
        assert!(
            fs::read_to_string(&sim_log)
                .unwrap()
                .contains("launch 11111111-1111-4111-8111-111111111111 com.example.bevy-game")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_dotnet_simulator_x86_64() {
        let env = HermeticEnv::new();
        let (simctl, sim_log) = install_simctl_recorder(env.root.path());
        let sim_macho = env.root.path().join("sim-x86_64.macho");
        fs::write(&sim_macho, x86_64_macho_with_platform(7)).unwrap();
        let extra = [("SIM_MACHO", sim_macho.to_str().unwrap())];

        let dn = env.root.path().join("sim_dn");
        fs::create_dir_all(&dn).unwrap();
        create_dotnet_fixture(&dn, true);
        let dn_log = env.root.path().join("dotnet.args");
        env.write_tool(
            "dotnet",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\napp=\"{}/bin/Debug/net9.0-ios/iossimulator-x64/DotnetApp.app\"\nmkdir -p \"$app\"\ncp \"$SIM_MACHO\" \"$app/DotnetApp\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.dotnet</string></dict></plist>' > \"$app/Info.plist\"\n",
                dn_log.display(),
                dn.display()
            ),
        );
        let dr = run_sim_json_ok(
            &env,
            &simctl,
            &extra,
            &[
                "run:ios",
                dn.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
        );
        assert_eq!(dr["kind"], "dotnet_ios");
        assert_eq!(dr["simulator"], true);
        assert_eq!(dr["target_triple"], "x86_64-apple-ios-simulator");
        assert_eq!(dr["installed"], true);
        assert!(
            fs::read_to_string(&dn_log)
                .unwrap()
                .contains("-r iossimulator-x64")
        );
        assert!(
            fs::read_to_string(&sim_log)
                .unwrap()
                .contains("launch 11111111-1111-4111-8111-111111111111 dev.stackflip.dotnet")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_ios_linux_kmp_simulator_plans_and_rejects_missing_arch() {
        let env = HermeticEnv::new();
        let (simctl, _sim_log) = install_simctl_recorder(env.root.path());

        let kmp_ok = env.root.path().join("kmp_sim_ok");
        fs::create_dir_all(kmp_ok.join("shared/src/iosMain/kotlin")).unwrap();
        fs::write(kmp_ok.join("settings.gradle.kts"), "include(\":shared\")\n").unwrap();
        fs::write(
            kmp_ok.join("shared/build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\") }\nkotlin { iosArm64(); iosX64(); iosSimulatorArm64() }\n",
        )
        .unwrap();
        let gw_log = kmp_ok.join("gradlew.log");
        write_exec(
            &kmp_ok,
            "gradlew",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nmkdir -p build/bin/iosX64\n",
                gw_log.display()
            ),
        );
        let ok_res = run_sim_json_ok(
            &env,
            &simctl,
            &[],
            &[
                "run:ios",
                kmp_ok.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--no-install",
                "--json",
            ],
        );
        assert_eq!(ok_res["kind"], "kotlin_multiplatform");
        assert_eq!(ok_res["simulator"], true);
        assert_eq!(ok_res["target_triple"], "x86_64-apple-ios-simulator");
        assert!(
            ok_res["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str().unwrap_or("").contains("iosApp/"))
        );
        let gw_args = fs::read_to_string(&gw_log).unwrap();
        assert!(gw_args.contains(":shared:compileKotlinIosX64"));
        assert!(gw_args.contains(":shared:linkDebugFrameworkIosX64"));

        let kmp_no_x64 = env.root.path().join("kmp_no_x64");
        create_kmp_fixture(&kmp_no_x64);
        let err_out = env.cmd_with_env(
            &[
                "run:ios",
                kmp_no_x64.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--no-install",
                "--json",
            ],
            &[],
        );
        assert!(!err_out.status.success());
        let err_json: Value = serde_json::from_slice(&err_out.stdout).unwrap();
        assert_eq!(err_json["code"], "invalid_manifest");
        assert!(err_json["message"].as_str().unwrap().contains("iosX64"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn simulator_negative_space_rejects_universal_missing_simctl_and_wrong_macho_platform() {
        let env = HermeticEnv::new();
        let xc = env.root.path().join("neg_xc");
        create_xcode_project_fixture(&xc, "Wave");

        let uni_out = env.cmd_with_env(
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--simulator",
                "--arch",
                "universal",
                "--no-install",
                "--json",
            ],
            &[],
        );
        assert!(!uni_out.status.success());
        let uni_json: Value = serde_json::from_slice(&uni_out.stdout).unwrap();
        assert_eq!(uni_json["code"], "invalid_argument");

        let no_simctl_out = env.cmd_with_env(
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--json",
            ],
            &[],
        );
        assert!(!no_simctl_out.status.success());
        let no_simctl_json: Value = serde_json::from_slice(&no_simctl_out.stdout).unwrap();
        assert_eq!(no_simctl_json["code"], "project_not_found");

        let dev_macho = env.root.path().join("device-x86_64.macho");
        fs::write(&dev_macho, x86_64_macho_with_platform(2)).unwrap();
        env.write_tool(
            "swbuild",
            "#!/bin/sh\ndd=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--derived-data-path\" ]; then dd=\"$2\"; shift 2; else shift; fi\ndone\napp=\"$dd/Build/Products/Debug-iphonesimulator/Wave.app\"\nmkdir -p \"$app\"\ncp \"$DEV_MACHO\" \"$app/Wave\"\nprintf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.Wave</string></dict></plist>' > \"$app/Info.plist\"\n",
        );
        let plat_out = env.cmd_with_env(
            &[
                "run:ios",
                xc.to_str().unwrap(),
                "--simulator",
                "--arch",
                "x86_64",
                "--no-install",
                "--json",
            ],
            &[("DEV_MACHO", dev_macho.to_str().unwrap())],
        );
        assert!(!plat_out.status.success());
        let plat_json: Value = serde_json::from_slice(&plat_out.stdout).unwrap();
        assert_eq!(plat_json["code"], "invalid_manifest");
        assert!(
            plat_json["message"]
                .as_str()
                .unwrap()
                .contains("ios_simulator")
        );
    }

    #[cfg(target_os = "linux")]
    fn first_run(env: &HermeticEnv, project: &Path) -> Command {
        let mut cmd = Command::new(xdev_bin());
        cmd.env_clear()
            .current_dir(project)
            .env("PATH", &env.bin_dir)
            .env("HOME", env.root.path().join("home"))
            .env("XDEV_OFFLINE", "1")
            .env(
                "USBMUXD_SOCKET_ADDRESS",
                env.root.path().join("absent.sock"),
            )
            .env("XTOOLBOX_DARWIN_SDK", &env.sdk_bundle);
        cmd
    }

    #[cfg(target_os = "linux")]
    fn check_build_error(
        mut cmd: Command,
        args: &[&str],
        expected: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let human = cmd.args(args).output()?;
        assert_eq!(human.stdout, [] as [u8; 0]);
        assert!(!human.status.success());
        let json = cmd.arg("--json").output()?;
        assert_eq!(json.stderr, [] as [u8; 0]);
        assert!(!json.status.success());
        let report: Value = serde_json::from_slice(&json.stdout)?;
        let hint = report.get("hint").and_then(Value::as_str).ok_or_else(|| {
            std::io::Error::other(format!("missing hint for {args:?} in {report}"))
        })?;
        assert!(hint.contains(expected), "{args:?}: {report}");
        assert!(String::from_utf8(human.stderr)?.contains(&format!("hint: {hint}")));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn first_run_ecosystem_doctor_and_run_release_commands_agree() {
        let env = HermeticEnv::new();
        for (kind, tool, fix) in [
            ("xcode_project", "swbuild", "swbuild"),
            ("flutter", "flutter", "flutter@stable"),
            ("kotlin_multiplatform", "gradle", "gradle@8"),
            ("rust_ios", "cargo", "rustup.rs"),
            ("dotnet_ios", "dotnet", "dotnet workload install ios"),
        ] {
            let root = env.root.path().join(kind);
            fs::create_dir_all(&root).unwrap();
            match kind {
                "xcode_project" => create_xcode_project_fixture(&root, "Demo"),
                "flutter" => create_flutter_fixture(&root),
                "kotlin_multiplatform" => create_kmp_fixture(&root),
                "rust_ios" => create_rust_ios_fixture(&root, "bevy"),
                _ => create_dotnet_fixture(&root, true),
            }
            let human = first_run(&env, &root).arg("doctor").output().unwrap();
            let json = first_run(&env, &root)
                .args(["doctor", ".", "--json"])
                .output()
                .unwrap();
            assert!(!json.status.success());
            assert_eq!(json.stderr, [] as [u8; 0]);
            let report: Value = serde_json::from_slice(&json.stdout).unwrap();
            assert_eq!(report["project_kind"], kind);
            assert_eq!(report["checks"][tool], false);
            assert!(report["checks"].get("node").is_none());
            let text = String::from_utf8(human.stdout).unwrap();
            let actions = report["remediations"].as_array().unwrap();
            for action in actions {
                assert!(
                    text.contains(action["command"].as_str().unwrap()),
                    "{action}"
                );
            }
            assert!(text.contains(fix), "{text}");
            let plan = first_run(&env, &root)
                .args(["plan", "--json"])
                .output()
                .unwrap();
            assert!(
                plan.status.success(),
                "{}",
                String::from_utf8_lossy(&plan.stdout)
            );
            assert!(!root.join(".xdev").exists());
            for args in [
                &["run:ios", "--device", "generic"][..],
                &["run:ios", "--simulator", "--no-install", "--arch", "arm64"],
                &["build", "--release"],
            ] {
                check_build_error(first_run(&env, &root), args, fix).unwrap();
            }
            check_build_error(
                first_run(&env, &root),
                &["run:ios", "--simulator"],
                "xtoolbox install xsim",
            )
            .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rust_doctor_matches_exact_installed_targets_and_build_hints_select_slice() {
        let env = HermeticEnv::new();
        let root = env.root.path().join("rust");
        create_rust_ios_fixture(&root, "bevy");
        let mut doctor = first_run(&env, &root);
        doctor.args(["doctor", "--json"]);
        let missing: Value = serde_json::from_slice(&doctor.output().unwrap().stdout).unwrap();
        for tool in [
            "cargo",
            "rustc",
            "rustup",
            "aarch64-apple-ios",
            "x86_64-apple-ios",
            "aarch64-apple-ios-sim",
        ] {
            assert_eq!(missing["checks"][tool], false);
        }
        env.write_tool("rustup", "#!/bin/sh\n[ \"$*\" = 'target list --installed' ] || exit 2\necho aarch64-apple-ios-sim\n");
        env.write_tool("cargo", "#!/bin/sh\nexit 1\n");
        env.write_tool("rustc", "#!/bin/sh\nexit 0\n");
        let report: Value = serde_json::from_slice(&doctor.output().unwrap().stdout).unwrap();
        assert_eq!(report["checks"]["aarch64-apple-ios-sim"], true);
        assert_eq!(report["checks"]["aarch64-apple-ios"], false);
        assert_eq!(report["checks"]["x86_64-apple-ios"], false);
        env.write_tool("rustup", "#!/bin/sh\nexit 0\n");
        for (arch, triple) in [
            ("arm64", "aarch64-apple-ios-sim"),
            ("x86_64", "x86_64-apple-ios"),
        ] {
            check_build_error(
                first_run(&env, &root),
                &["run:ios", "--simulator", "--no-install", "--arch", arch],
                &format!("rustup target add {triple}"),
            )
            .unwrap();
        }
        check_build_error(
            first_run(&env, &root),
            &["build", "--release"],
            "rustup target add aarch64-apple-ios",
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kmp_accepts_java_home_and_executable_wrapper_and_dotnet_checks_project_aot() {
        let env = HermeticEnv::new();
        let kmp = env.root.path().join("kmp");
        create_kmp_fixture(&kmp);
        fs::write(kmp.join("gradlew"), "#!/bin/sh\nexit 1\n").unwrap();
        check_build_error(
            first_run(&env, &kmp),
            &["build", "--release"],
            "chmod +x ./gradlew",
        )
        .unwrap();
        write_exec(&kmp, "gradlew", "#!/bin/sh\nexit 1\n");
        check_build_error(
            first_run(&env, &kmp),
            &["build", "--release"],
            "java@temurin-17",
        )
        .unwrap();
        let jdk = env.root.path().join("jdk");
        fs::create_dir_all(jdk.join("bin")).unwrap();
        let mut cmd = first_run(&env, &kmp);
        cmd.env("JAVA_HOME", &jdk).args(["doctor", "--json"]);
        write_exec(&jdk.join("bin"), "java", "#!/bin/sh\nexit 0\n");
        let jre: Value = serde_json::from_slice(&cmd.output().unwrap().stdout).unwrap();
        assert_eq!(jre["checks"]["jdk"], false);
        write_exec(&jdk.join("bin"), "javac", "#!/bin/sh\nexit 0\n");
        let full: Value = serde_json::from_slice(&cmd.output().unwrap().stdout).unwrap();
        assert_eq!(full["checks"]["jdk"], true);
        assert_eq!(full["checks"]["gradlew"], true);
        assert!(full["checks"].get("gradle").is_none());

        let root = env.root.path().join("dotnet");
        fs::create_dir_all(&root).unwrap();
        create_dotnet_fixture(&root, false);
        env.write_tool("dotnet", "#!/bin/sh\nexit 0\n");
        let mut cmd = first_run(&env, &root);
        cmd.args(["doctor", "--json"]);
        let report: Value = serde_json::from_slice(&cmd.output().unwrap().stdout).unwrap();
        assert_eq!(report["checks"]["dotnet"], true);
        assert_eq!(report["checks"]["native_aot"], false);
        check_build_error(
            first_run(&env, &root),
            &["build", "--release"],
            "<PublishAot>true</PublishAot>",
        )
        .unwrap();
        create_dotnet_fixture(&root, true);
        let enabled: Value = serde_json::from_slice(&cmd.output().unwrap().stdout).unwrap();
        assert_eq!(enabled["checks"]["native_aot"], true);
    }
}
