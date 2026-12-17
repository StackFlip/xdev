//! Hermetic Stage 5.2 CLI integration tests using isolated `TempDir` fixtures and mock binaries.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

fn xdev_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xdev")
}

fn resolved_test_build_root(
    project_dir: &Path,
    home: Option<&Path>,
    xdg_cache: Option<&Path>,
) -> PathBuf {
    xdev_runtime::build_common::resolve_build_root(
        project_dir,
        &xdev_runtime::toolchain::EnvSnapshot {
            home: home.map(Path::to_path_buf),
            xdg_cache_home: xdg_cache.map(Path::to_path_buf),
            ..xdev_runtime::toolchain::EnvSnapshot::default()
        },
    )
}

fn write_exec(path: &Path, body: &str) -> io::Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

fn isolated_debug(root: &Path) -> Command {
    let mut cmd = Command::new(xdev_bin());
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("PATH", root.join("bin"))
        .env("USBMUXD_SOCKET_ADDRESS", root.join("absent.sock"))
        .env("XDEV_REMOTE_CACHE_TOKEN", "must-stay-local")
        .env("XDEV_OFFLINE", "1");
    cmd
}

fn build_text_segment_cmd(text_vm_addr: u64) -> Vec<u8> {
    const LC_SEGMENT_64: u32 = 0x0000_0019;
    const EXE_FLAGS: u32 = 0x8000_0000 | 0x0000_0400;

    let mut seg_cmd = Vec::new();
    seg_cmd.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
    seg_cmd.extend_from_slice(&152u32.to_le_bytes());
    let mut segname = [0u8; 16];
    if let Some(dst) = segname.get_mut(..6) {
        dst.copy_from_slice(b"__TEXT");
    }
    seg_cmd.extend_from_slice(&segname);
    seg_cmd.extend_from_slice(&text_vm_addr.to_le_bytes());
    seg_cmd.extend_from_slice(&0x10000u64.to_le_bytes());
    seg_cmd.extend_from_slice(&0u64.to_le_bytes());
    seg_cmd.extend_from_slice(&0x1000u64.to_le_bytes());
    seg_cmd.extend_from_slice(&5u32.to_le_bytes());
    seg_cmd.extend_from_slice(&5u32.to_le_bytes());
    seg_cmd.extend_from_slice(&1u32.to_le_bytes());
    seg_cmd.extend_from_slice(&0u32.to_le_bytes());

    let mut sect_name = [0u8; 16];
    if let Some(dst) = sect_name.get_mut(..6) {
        dst.copy_from_slice(b"__text");
    }
    seg_cmd.extend_from_slice(&sect_name);
    seg_cmd.extend_from_slice(&segname);
    seg_cmd.extend_from_slice(&text_vm_addr.to_le_bytes());
    seg_cmd.extend_from_slice(&0x1000u64.to_le_bytes());
    seg_cmd.extend_from_slice(&0u32.to_le_bytes());
    seg_cmd.extend_from_slice(&2u32.to_le_bytes());
    seg_cmd.extend_from_slice(&0u32.to_le_bytes());
    seg_cmd.extend_from_slice(&0u32.to_le_bytes());
    seg_cmd.extend_from_slice(&EXE_FLAGS.to_le_bytes());
    seg_cmd.extend_from_slice(&[0u8; 12]);
    seg_cmd
}

/// Builds a synthetic thin 64-bit arm64 Mach-O binary containing `LC_UUID`, `__TEXT` (`vmaddr`),
/// an executable `__text` section, and an `LC_SYMTAB` symbol table.
fn build_synthetic_arm64_macho(uuid: [u8; 16], text_vm_addr: u64, syms: &[(&str, u64)]) -> Vec<u8> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    const LC_SYMTAB: u32 = 0x0000_0002;
    const LC_UUID: u32 = 0x0000_001b;

    let seg_cmd = build_text_segment_cmd(text_vm_addr);
    let mut uuid_cmd = Vec::new();
    uuid_cmd.extend_from_slice(&LC_UUID.to_le_bytes());
    uuid_cmd.extend_from_slice(&24u32.to_le_bytes());
    uuid_cmd.extend_from_slice(&uuid);

    let symtab_cmd_size = 24u32;
    let sizeofcmds = u32::try_from(seg_cmd.len() + uuid_cmd.len()).unwrap_or(0) + symtab_cmd_size;
    let symoff = 32 + sizeofcmds;

    let mut strtab = vec![0u8];
    let mut nlists = Vec::new();
    for (name, rel_off) in syms {
        let strx = u32::try_from(strtab.len()).unwrap_or(0);
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
        nlists.extend_from_slice(&strx.to_le_bytes());
        nlists.push(0x0f);
        nlists.push(1);
        nlists.extend_from_slice(&0u16.to_le_bytes());
        nlists.extend_from_slice(&(text_vm_addr + rel_off).to_le_bytes());
    }
    let nsyms = u32::try_from(syms.len()).unwrap_or(0);
    let stroff = symoff + u32::try_from(nlists.len()).unwrap_or(0);
    let strsize = u32::try_from(strtab.len()).unwrap_or(0);

    let mut symtab_cmd = Vec::new();
    symtab_cmd.extend_from_slice(&LC_SYMTAB.to_le_bytes());
    symtab_cmd.extend_from_slice(&symtab_cmd_size.to_le_bytes());
    symtab_cmd.extend_from_slice(&symoff.to_le_bytes());
    symtab_cmd.extend_from_slice(&nsyms.to_le_bytes());
    symtab_cmd.extend_from_slice(&stroff.to_le_bytes());
    symtab_cmd.extend_from_slice(&strsize.to_le_bytes());

    let mut out = Vec::new();
    out.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    out.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&sizeofcmds.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&seg_cmd);
    out.extend_from_slice(&uuid_cmd);
    out.extend_from_slice(&symtab_cmd);
    out.extend_from_slice(&nlists);
    out.extend_from_slice(&strtab);
    out
}

fn run_mock_lldb_usb_attach(
    home: &Path,
    proj: &Path,
    xdg_cache: &Path,
    mock_lldb: &Path,
    py_home: &Path,
) -> io::Result<std::process::Output> {
    let mut cmd = Command::new(xdev_bin());
    for var in [
        "XDEV_BUILD_DIR",
        "XDEV_CACHE_DIR",
        "XTOOLBOX_HOME",
        "XTOOLBOX_CACHE_DIR",
    ] {
        cmd.env_remove(var);
    }
    let exe = proj.join("Demo.app/Demo");
    cmd.args(["debug", "lldb"])
        .arg(proj)
        .args([
            "--target",
            "usb",
            "--bundle-id",
            "com.stackflip.demo",
            "--executable",
        ])
        .arg(exe)
        .args(["--pid", "777", "--cmd", "bt", "--batch", "--json"])
        .env("XDEV_LLDB", mock_lldb)
        .env("XDEV_PRIVATE_PYTHON_HOME", py_home)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", xdg_cache)
        .output()
}

#[test]
fn lldb_attach_injects_isolated_private_libpython() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join("node_modules")).unwrap();
    let py_home = dir.path().join("private-python");
    fs::create_dir_all(py_home.join("lib")).unwrap();
    fs::write(py_home.join("lib/libpython3.12.so.1.0"), "").unwrap();

    let log_file = dir.path().join("lldb-invoked.txt");
    let mock_lldb = dir.path().join("mock-lldb");
    write_exec(
        &mock_lldb,
        &format!(
            "#!/bin/sh\n\
printf 'PYTHONHOME=%s\\nLD_LIBRARY_PATH=%s\\nPYTHONNOUSERSITE=%s\\n' \
\"$PYTHONHOME\" \"$LD_LIBRARY_PATH\" \"$PYTHONNOUSERSITE\" > \"{}\"\n\
echo 'lldb attached ok'\n",
            log_file.display()
        ),
    )
    .unwrap();

    let xdg_cache = dir.path().join("xdg-cache");
    let out =
        run_mock_lldb_usb_attach(dir.path(), &proj, &xdg_cache, &mock_lldb, &py_home).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["executed"], true);
    let script_path = PathBuf::from(parsed["plan"]["init_script_path"].as_str().unwrap());
    let expected_root = fs::canonicalize(resolved_test_build_root(
        &proj,
        Some(dir.path()),
        Some(&xdg_cache),
    ))
    .unwrap();
    assert!(script_path.starts_with(&expected_root));
    assert!(!proj.join(".xdev").exists());
    assert!(
        fs::read_to_string(&script_path)
            .unwrap()
            .contains("process attach --pid 777")
    );

    let expected_lib = py_home.join("lib");
    assert_eq!(
        parsed["plan"]["isolated_env"]["LD_LIBRARY_PATH"].as_str(),
        Some(expected_lib.to_string_lossy().as_ref())
    );
    let invoked = fs::read_to_string(&log_file).unwrap();
    assert!(invoked.contains(&format!("PYTHONHOME={}", py_home.display())));
    #[cfg(target_os = "linux")]
    assert!(invoked.contains(&format!("LD_LIBRARY_PATH={}", expected_lib.display())));
    assert!(invoked.contains("PYTHONNOUSERSITE=1"));
}

#[test]
fn lldb_simulator_gdb_stub_accepts_loopback_and_rejects_remote_host() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let ok_sim = isolated_debug(dir.path())
        .args([
            "debug",
            "lldb",
            proj.to_str().unwrap(),
            "--target",
            "simulator",
            "-d",
            "SIM-UDID",
            "--gdb-host",
            "127.0.0.1",
            "--gdb-port",
            "2345",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(ok_sim.status.success());
    assert_eq!(ok_sim.stderr, [] as [u8; 0]);
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_sim.stdout).unwrap();
    assert_eq!(ok_json["executed"], false);
    assert_eq!(ok_json["plan"]["target"]["gdb_port"], 2345);
    #[cfg(target_os = "linux")]
    {
        let server = &ok_json["plan"]["simctl_debugserver"];
        assert_eq!(server["probe_argv"][1], "probe");
        assert_eq!(server["lldb_config_argv"][4], "2345");
        assert_eq!(server["serve_argv"][3], "--listen");
        assert_eq!(server["serve_argv"][4], "127.0.0.1:2345");
    }
    assert!(!proj.join(".xdev").exists());

    let bad_sim = isolated_debug(dir.path())
        .args([
            "debug",
            "lldb",
            proj.to_str().unwrap(),
            "--target",
            "simulator",
            "-d",
            "SIM-UDID",
            "--gdb-host",
            "192.168.1.50",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_sim.status.success());
    assert_eq!(bad_sim.stderr, [] as [u8; 0]);
    let err_json: serde_json::Value = serde_json::from_slice(&bad_sim.stdout).unwrap();
    assert_eq!(err_json["code"], "invalid_argument");
}

#[test]
fn tailnet_rejects_ios26_and_insecure_0644_pairing_record_without_leaking_secret() {
    let dir = TempDir::new().unwrap();
    let pair_dir = dir.path().join("pairings");
    fs::create_dir_all(&pair_dir).unwrap();
    let rec = pair_dir.join("remote_00008130-TAIL.plist");
    let secret_marker = "PAIRING_SECRET_TOKEN_XYZ_987654";
    fs::write(
        &rec,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<plist version=\"1.0\"><dict><key>PrivateKey</key><string>{secret_marker}</string></dict></plist>"
        ),
    )
    .unwrap();
    fs::set_permissions(&rec, fs::Permissions::from_mode(0o644)).unwrap();

    let ios26 = Command::new(xdev_bin())
        .args([
            "debug",
            "tailnet",
            "--host",
            "100.64.0.99",
            "--ios-version",
            "26.5",
            "--udid",
            "00008130-TAIL",
            "--dry-run",
            "--json",
        ])
        .env("XDEV_TAILNET_PAIRING_DIR", &pair_dir)
        .output()
        .unwrap();
    assert!(!ios26.status.success());
    assert_eq!(ios26.stderr, [] as [u8; 0]);
    let j26: serde_json::Value = serde_json::from_slice(&ios26.stdout).unwrap();
    assert_eq!(j26["code"], "invalid_argument");
    assert!(j26["hint"].as_str().unwrap().contains("USB"));

    let bad_perm = Command::new(xdev_bin())
        .args([
            "debug",
            "tailnet",
            "--host",
            "100.64.0.99",
            "--ios-version",
            "27.0.1",
            "--udid",
            "00008130-TAIL",
            "--dry-run",
            "--json",
        ])
        .env("XDEV_TAILNET_PAIRING_DIR", &pair_dir)
        .output()
        .unwrap();
    assert!(!bad_perm.status.success());
    assert_eq!(bad_perm.stderr, [] as [u8; 0]);
    let bad_str = String::from_utf8(bad_perm.stdout).unwrap();
    assert!(!bad_str.contains(secret_marker));
    assert!(bad_str.contains("0600"));
}

#[test]
fn tailnet_deploys_ios27_with_0600_record_and_redacts_json_and_human_output() {
    let dir = TempDir::new().unwrap();
    let pair_dir = dir.path().join("pairings");
    fs::create_dir_all(&pair_dir).unwrap();
    let rec = pair_dir.join("remote_00008130-TAIL.plist");
    let secret_marker = "PAIRING_SECRET_TOKEN_XYZ_987654";
    fs::write(
        &rec,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<plist version=\"1.0\"><dict><key>PrivateKey</key><string>{secret_marker}</string></dict></plist>"
        ),
    )
    .unwrap();
    fs::set_permissions(&rec, fs::Permissions::from_mode(0o600)).unwrap();

    let app_dir = dir.path().join("Demo.app");
    fs::create_dir_all(&app_dir).unwrap();
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_exec(&bin_dir.join("xtool"), "#!/bin/sh\necho 'installed'\n").unwrap();

    let ok_out = Command::new(xdev_bin())
        .args([
            "debug",
            "tailnet",
            app_dir.to_str().unwrap(),
            "--host",
            "100.64.0.99",
            "--ios-version",
            "27.0.1",
            "--udid",
            "00008130-TAIL",
            "--bundle-id",
            "com.stackflip.demo",
            "--json",
        ])
        .env("PATH", &bin_dir)
        .env("XDEV_TAILNET_PAIRING_DIR", &pair_dir)
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(ok_out.stderr, [] as [u8; 0]);
    let ok_str = String::from_utf8(ok_out.stdout.clone()).unwrap();
    assert!(!ok_str.contains(secret_marker));
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_json["executed"], true);
    assert_eq!(ok_json["device"]["pairing_credentials"], "[REDACTED]");
    assert_eq!(ok_json["device"]["pairing_record_mode_octal"], "0600");
}

#[test]
fn symbolicate_resolves_ips_with_mock_llvm_symbolizer() {
    let dir = TempDir::new().unwrap();
    let uuid = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    let macho_path = dir.path().join("Demo");
    fs::write(
        &macho_path,
        build_synthetic_arm64_macho(uuid, 0x1_0000_0000, &[("_fallback_fn", 0x100)]),
    )
    .unwrap();

    let ips_path = dir.path().join("crash.ips");
    fs::write(
        &ips_path,
        concat!(
            r#"{"app_name":"Demo","app_version":"1.0","bundleID":"dev.demo","os_version":"iOS 27.0"}"#,
            "\n",
            r#"{"faultingThread":0,"usedImages":[{"name":"Demo","uuid":"11223344-5566-7788-9900-AABBCCDDEEFF","base":4362076160,"size":65536}],"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":288}]}]}"#
        ),
    )
    .unwrap();

    let mock_sym = dir.path().join("mock-llvm-symbolizer");
    write_exec(
        &mock_sym,
        "#!/bin/sh\nprintf 'DemoView.render()\\nDemoView.swift:42:5\\n\\n'\n",
    )
    .unwrap();

    let out = Command::new(xdev_bin())
        .args([
            "debug",
            "symbolicate",
            ips_path.to_str().unwrap(),
            "--binary",
            macho_path.to_str().unwrap(),
            "--json",
        ])
        .env("XDEV_LLVM_SYMBOLIZER", &mock_sym)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["faulting_frames"][0]["symbol"], "DemoView.render()");
    assert_eq!(parsed["faulting_frames"][0]["line"], 42);
    assert_eq!(parsed["faulting_frames"][0]["source"], "llvm_symbolizer");
}

#[test]
fn symbolicate_resolves_legacy_crash_via_local_symtab_fallback() {
    let dir = TempDir::new().unwrap();
    let uuid = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    let macho_path = dir.path().join("Demo");
    fs::write(
        &macho_path,
        build_synthetic_arm64_macho(uuid, 0x1_0000_0000, &[("_fallback_fn", 0x100)]),
    )
    .unwrap();

    let crash_path = dir.path().join("legacy.crash");
    fs::write(
        &crash_path,
        "Process: Demo [100]\nIdentifier: dev.demo\nVersion: 1.0\nOS Version: iPhone OS 27.0\nTriggered by Thread: 0\n\nThread 0 Crashed:\n0   Demo   0x0000000104a00120 0x104a00000 + 288\n\nBinary Images:\n0x104a00000 - 0x104a0ffff Demo arm64 <11223344556677889900AABBCCDDEEFF> /var/Demo\n",
    )
    .unwrap();
    let legacy_out = Command::new(xdev_bin())
        .args([
            "debug",
            "symbolicate",
            crash_path.to_str().unwrap(),
            "--binary",
            macho_path.to_str().unwrap(),
            "--json",
        ])
        .env("HOME", dir.path())
        .env("PATH", "")
        .env_remove("XDEV_LLVM_SYMBOLIZER")
        .env_remove("XTOOLBOX_SWIFT")
        .output()
        .unwrap();
    assert!(
        legacy_out.status.success(),
        "stderr={}, stdout={}",
        String::from_utf8_lossy(&legacy_out.stderr),
        String::from_utf8_lossy(&legacy_out.stdout)
    );
    assert_eq!(legacy_out.stderr, [] as [u8; 0]);
    let legacy_json: serde_json::Value = serde_json::from_slice(&legacy_out.stdout).unwrap();
    assert_eq!(legacy_json["format"], "legacy_crash");
    assert_eq!(legacy_json["faulting_frames"][0]["symbol"], "fallback_fn");
    assert_eq!(legacy_json["faulting_frames"][0]["source"], "local_symtab");
}

#[test]
fn symbolicate_falls_back_when_symbolizer_returns_unknown_and_rejects_malformed_ips() {
    let dir = TempDir::new().unwrap();
    let uuid = [0xaa; 16];
    let macho_path = dir.path().join("Demo");
    fs::write(
        &macho_path,
        build_synthetic_arm64_macho(uuid, 0x1_0000_0000, &[("_sym_fallback", 0x80)]),
    )
    .unwrap();

    let ips_path = dir.path().join("crash.ips");
    fs::write(
        &ips_path,
        concat!(
            r#"{"app_name":"Demo","app_version":"1.0","bundleID":"dev.demo","os_version":"iOS 27.0"}"#,
            "\n",
            r#"{"faultingThread":0,"usedImages":[{"name":"Demo","uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","base":4362076160,"size":65536}],"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":160}]}]}"#
        ),
    )
    .unwrap();

    let mock_sym = dir.path().join("mock-sym-unknown");
    write_exec(&mock_sym, "#!/bin/sh\nprintf '??\\n??:0:0\\n\\n'\n").unwrap();

    let out = Command::new(xdev_bin())
        .args([
            "debug",
            "symbolicate",
            ips_path.to_str().unwrap(),
            "--binary",
            macho_path.to_str().unwrap(),
            "--llvm-symbolizer",
            mock_sym.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["faulting_frames"][0]["symbol"], "sym_fallback");
    assert_eq!(parsed["faulting_frames"][0]["symbol_offset"], 32);
    assert_eq!(parsed["faulting_frames"][0]["source"], "local_symtab");

    let bad_ips = dir.path().join("bad.ips");
    fs::write(&bad_ips, "not valid json or legacy crash").unwrap();
    let bad_out = Command::new(xdev_bin())
        .args(["debug", "symbolicate", bad_ips.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    assert_eq!(bad_out.stderr, [] as [u8; 0]);
    let err_json: serde_json::Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(err_json["code"], "invalid_manifest");
}

#[test]
fn xsim_cpu_flamegraph_hook_emits_escaped_svg() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(proj.join("node_modules")).unwrap();
    let mock_simctl = dir.path().join("mock-simctl");
    write_exec(
        &mock_simctl,
        "#!/bin/sh\n\
if [ \"$3\" = \"perf-profile\" ]; then\n\
  out_file=\"\"\n\
  while [ $# -gt 0 ]; do\n\
    if [ \"$1\" = \"--out\" ]; then shift; out_file=\"$1\"; fi\n\
    shift\n\
  done\n\
  printf 'main;render<View>&1 25\\nmain;idle 5\\n' > \"$out_file\"\n\
fi\n",
    )
    .unwrap();

    let prof_out = isolated_debug(dir.path())
        .args([
            "debug",
            "profile",
            proj.to_str().unwrap(),
            "-d",
            "SIM-UDID-7",
            "--svg-out",
            "debug/cpu.svg",
            "--json",
        ])
        .env("XTOOLBOX_SIMCTL", &mock_simctl)
        .output()
        .unwrap();
    assert!(prof_out.status.success());
    assert_eq!(prof_out.stderr, [] as [u8; 0]);
    let prof_json: serde_json::Value = serde_json::from_slice(&prof_out.stdout).unwrap();
    let svg_path = PathBuf::from(prof_json["plan"]["svg_output_path"].as_str().unwrap());
    let expected_root =
        fs::canonicalize(resolved_test_build_root(&proj, Some(dir.path()), None)).unwrap();
    assert!(svg_path.starts_with(&expected_root));
    assert!(!proj.join(".xdev").exists());
    let svg = fs::read_to_string(&svg_path).unwrap();
    assert!(svg.contains("<svg"));
    assert!(svg.contains("render&lt;View&gt;&amp;1"));
    assert!(!svg.contains("<script"));
}

#[test]
fn xsim_network_hook_validates_rules_and_rejects_escape_and_invalid_faults() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(proj.join("node_modules")).unwrap();
    let mock_simctl = dir.path().join("mock-simctl");
    write_exec(&mock_simctl, "#!/bin/sh\necho 'network hook ok'\n").unwrap();

    let net = Command::new(xdev_bin())
        .args([
            "debug",
            "network",
            proj.to_str().unwrap(),
            "-d",
            "SIM-UDID-7",
            "--rule",
            "id=abort-ads,url=https://ads.example/*,fault=abort",
            "--rule",
            "id=delay-api,url=https://api.example/*,method=GET,fault=delay:120,status=200",
            "--capture-out",
            "debug/net.jsonl",
            "--json",
        ])
        .env("XTOOLBOX_SIMCTL", &mock_simctl)
        .output()
        .unwrap();
    assert!(net.status.success());
    assert_eq!(net.stderr, [] as [u8; 0]);
    let net_json: serde_json::Value = serde_json::from_slice(&net.stdout).unwrap();
    assert_eq!(net_json["config"]["listen_host"], "127.0.0.1");

    let bad_fault = Command::new(xdev_bin())
        .args([
            "debug",
            "network",
            proj.to_str().unwrap(),
            "-d",
            "SIM-UDID-7",
            "--rule",
            "id=bad,url=*,fault=abort,status=500",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_fault.status.success());
    assert_eq!(bad_fault.stderr, [] as [u8; 0]);

    let bad_escape = Command::new(xdev_bin())
        .args([
            "debug",
            "network",
            proj.to_str().unwrap(),
            "-d",
            "SIM-UDID-7",
            "--capture-out",
            "../../node_modules/leak.jsonl",
            "--rule",
            "id=ok,url=*,fault=timeout",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_escape.status.success());
    assert!(!proj.join("node_modules/leak.jsonl").exists());
}

#[test]
fn no_xcode_links_tbd_v4_stubs_inside_safe_root_without_modifying_sources() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(proj.join("node_modules")).unwrap();

    let stubs_dir = dir.path().join("user-tbd-stubs");
    fs::create_dir_all(&stubs_dir).unwrap();
    let uikit_tbd = "\
--- !tapi-tbd
tbd-version:     4
targets:         [ arm64-ios, arm64e-ios ]
install-name:    '/System/Library/Frameworks/UIKit.framework/UIKit'
exports:
  - targets:       [ arm64-ios, arm64e-ios ]
    symbols:       [ _UIApplicationMain ]
    objc-classes:  [ UIView, UIWindow ]
...
";
    let sys_tbd = "\
--- !tapi-tbd
tbd-version:     4
targets:         [ arm64-ios, arm64e-ios ]
install-name:    '/usr/lib/libSystem.B.dylib'
...
";
    let uikit_src = stubs_dir.join("UIKit.tbd");
    fs::write(&uikit_src, uikit_tbd).unwrap();
    fs::write(stubs_dir.join("libSystem.B.dylib.tbd"), sys_tbd).unwrap();

    let ok = Command::new(xdev_bin())
        .args([
            "debug",
            "no-xcode",
            proj.to_str().unwrap(),
            "--source",
            "local-update",
            "--ios-version",
            "27.0",
            "--build-id",
            "24A446",
            "--framework",
            "UIKit",
            "--json",
        ])
        .env("XDEV_NO_XCODE_STUBS_DIR", &stubs_dir)
        .env("HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path().join("xdg-cache"))
        .env_remove("XDEV_BUILD_DIR")
        .env_remove("XDEV_CACHE_DIR")
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_CACHE_DIR")
        .output()
        .unwrap();
    assert!(ok.status.success());
    assert_eq!(ok.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(parsed["executed"], true);
    assert_eq!(parsed["manifest"]["sdk_mode"], "no_xcode_experimental");
    let sysroot = PathBuf::from(parsed["manifest"]["sysroot_dir"].as_str().unwrap());
    let expected_root = fs::canonicalize(resolved_test_build_root(
        &proj,
        Some(dir.path()),
        Some(&dir.path().join("xdg-cache")),
    ))
    .unwrap();
    assert!(sysroot.starts_with(&expected_root));
    assert!(!proj.join(".xdev").exists());
    assert!(
        sysroot
            .join("System/Library/Frameworks/UIKit.framework/UIKit.tbd")
            .exists()
    );
    assert_eq!(fs::read_to_string(&uikit_src).unwrap(), uikit_tbd);
}

#[test]
fn no_xcode_rejects_unsupported_boundaries_and_non_v4_tbd() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(&proj).unwrap();

    let stubs_dir = dir.path().join("user-tbd-stubs");
    fs::create_dir_all(&stubs_dir).unwrap();
    fs::write(
        stubs_dir.join("UIKit.tbd"),
        "--- !tapi-tbd\ntbd-version: 4\ntargets: [ arm64-ios ]\ninstall-name: '/System/Library/Frameworks/UIKit.framework/UIKit'\n...\n",
    )
    .unwrap();

    let bad_widget = Command::new(xdev_bin())
        .args([
            "debug",
            "no-xcode",
            proj.to_str().unwrap(),
            "--feature",
            "widgets",
            "--json",
        ])
        .env("XDEV_NO_XCODE_STUBS_DIR", &stubs_dir)
        .output()
        .unwrap();
    assert!(!bad_widget.status.success());
    assert_eq!(bad_widget.stderr, [] as [u8; 0]);
    let w_json: serde_json::Value = serde_json::from_slice(&bad_widget.stdout).unwrap();
    assert_eq!(w_json["code"], "stage_unimplemented");

    let bad_stubs = dir.path().join("bad-tbd");
    fs::create_dir_all(&bad_stubs).unwrap();
    fs::write(
        bad_stubs.join("Bad.tbd"),
        "--- !tapi-tbd\ntbd-version: 3\ntargets: [ arm64-ios ]\ninstall-name: '/usr/lib/libBad.dylib'\n...\n",
    )
    .unwrap();
    let bad_tbd = Command::new(xdev_bin())
        .args([
            "debug",
            "no-xcode",
            proj.to_str().unwrap(),
            "--stubs-dir",
            bad_stubs.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_tbd.status.success());
    assert_eq!(bad_tbd.stderr, [] as [u8; 0]);
    let tbd_err: serde_json::Value = serde_json::from_slice(&bad_tbd.stdout).unwrap();
    assert_eq!(tbd_err["code"], "invalid_manifest");
}

#[test]
fn lldb_tailnet_target_enforces_ios27_gate_and_dry_run_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(&proj).unwrap();

    let bad_26 = Command::new(xdev_bin())
        .args([
            "debug",
            "lldb",
            proj.to_str().unwrap(),
            "--target",
            "tailnet",
            "--tailnet-host",
            "100.64.0.12",
            "--ios-version",
            "26.4",
            "--bundle-id",
            "com.demo.app",
            "--dry-run",
            "--json",
        ])
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(!bad_26.status.success());
    assert_eq!(bad_26.stderr, [] as [u8; 0]);
    let err_json: serde_json::Value = serde_json::from_slice(&bad_26.stdout).unwrap();
    assert_eq!(err_json["code"], "invalid_argument");
    assert!(!proj.join(".xdev").exists());

    let ok_27 = Command::new(xdev_bin())
        .args([
            "debug",
            "lldb",
            proj.to_str().unwrap(),
            "--target",
            "tailnet",
            "--tailnet-host",
            "100.64.0.12",
            "--ios-version",
            "27.0",
            "--bundle-id",
            "com.demo.app",
            "--dry-run",
            "--json",
        ])
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(ok_27.status.success());
    assert_eq!(ok_27.stderr, [] as [u8; 0]);
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_27.stdout).unwrap();
    assert_eq!(ok_json["executed"], false);
    assert_eq!(ok_json["plan"]["target"]["kind"], "tailnet_wireless");
    assert!(!proj.join(".xdev").exists());
}

#[test]
fn profile_input_folded_and_network_rules_file_work_offline() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("app");
    fs::create_dir_all(&proj).unwrap();

    let folded = dir.path().join("in.folded");
    fs::write(&folded, "root;work 10\n").unwrap();
    let profile_out = Command::new(xdev_bin())
        .args([
            "debug",
            "profile",
            proj.to_str().unwrap(),
            "--input-folded",
            folded.to_str().unwrap(),
            "--svg-out",
            "debug/from-folded.svg",
        ])
        .env("HOME", dir.path())
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDEV_BUILD_DIR")
        .env_remove("XDEV_CACHE_DIR")
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_CACHE_DIR")
        .output()
        .unwrap();
    assert!(profile_out.status.success());
    assert!(
        String::from_utf8(profile_out.stdout)
            .unwrap()
            .contains("samples: 10")
    );
    let expected_profile_root = resolved_test_build_root(&proj, Some(dir.path()), None);
    assert!(
        expected_profile_root
            .join("debug/from-folded.svg")
            .is_file()
    );
    assert!(!proj.join(".xdev").exists());

    let rules_file = dir.path().join("rules.json");
    fs::write(
        &rules_file,
        r#"[{"id":"r1","url_pattern":"https://api.local/*","method":"POST","fault":{"kind":"reset"},"response_headers":{"Authorization":"Basic opaque-auth-value"}}]"#,
    )
    .unwrap();
    let net_dry = Command::new(xdev_bin())
        .args([
            "debug",
            "network",
            proj.to_str().unwrap(),
            "-d",
            "SIM-1",
            "--rules-file",
            rules_file.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(net_dry.status.success());
    assert!(!String::from_utf8_lossy(&net_dry.stdout).contains("opaque-auth-value"));
    assert_eq!(net_dry.stderr, [] as [u8; 0]);
    let net_json: serde_json::Value = serde_json::from_slice(&net_dry.stdout).unwrap();
    assert_eq!(net_json["config"]["mock_rules"][0]["id"], "r1");
}

#[cfg(target_os = "linux")]
mod simulator_debug {
    use super::*;
    use serde_json::{Value, json};

    fn invoke(
        binary: &str,
        args: &[&str],
        expected: &[&str],
        reply: &Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let tool = dir.path().join(binary);
        write_exec(
            &tool,
            r#"#!/bin/sh
[ -z "$XDEV_REMOTE_CACHE_TOKEN" ] || exit 1
printf '%s\n' "$@" > invocation
printf '%s\n' "$REPLY"
"#,
        )?;
        let output = isolated_debug(dir.path())
            .env("XTOOLBOX_SIMCTL", &tool)
            .env("REPLY", reply.to_string())
            .arg("debug")
            .args(args)
            .arg("--json")
            .output()?;
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report.get("executed"), Some(&Value::Bool(true)));
        assert_eq!(report.get("result"), Some(reply));
        let actual = fs::read_to_string(dir.path().join("invocation"))?;
        assert_eq!(actual.lines().collect::<Vec<_>>(), expected);
        assert!(!dir.path().join(".xdev").exists());
        Ok(report)
    }

    #[test]
    fn inspector_defaults_to_targets_and_retains_legacy_loopback_urls() {
        let report = invoke(
            "simctl",
            &[
                "inspector",
                "--target",
                "wkwebview",
                "-d",
                "SIM-UDID-7",
                "-p",
                "9333",
            ],
            &[
                "web_inspector",
                "SIM-UDID-7",
                "targets",
                "--addr",
                "127.0.0.1:9333",
                "--json",
            ],
            &json!([{"id":"page-1","title":"Demo"}]),
        )
        .unwrap();
        assert_eq!(
            report["plan"]["devtools_ws_url"],
            "ws://127.0.0.1:9333/devtools/page/wkwebview"
        );
        assert_eq!(
            report["plan"]["inspector_http_url"],
            "http://127.0.0.1:9333/json"
        );
        assert_eq!(report["plan"]["action"], "targets");
        assert_eq!(report["plan"]["simctl_argv"][0], "web_inspector");
    }

    #[test]
    fn inspector_preserves_expression_boundaries_with_and_without_target_id() {
        invoke(
            "xtoolbox",
            &[
                "inspector",
                "-d",
                "S",
                "--action",
                "eval",
                "--target-id",
                "tab",
                "--expr",
                "document.title + ' !'",
                "--socket",
                "page socket",
            ],
            &[
                "simctl",
                "web_inspector",
                "S",
                "eval",
                "tab",
                "document.title + ' !'",
                "--socket",
                "page socket",
                "--json",
            ],
            &json!({"result":{"type":"string","value":"Demo !"}}),
        )
        .unwrap();
        invoke(
            "simctl",
            &["inspector", "eval", "-d", "S", "--expression", "1 + 2"],
            &["web_inspector", "S", "eval", "1 + 2", "--json"],
            &json!(3),
        )
        .unwrap();
    }

    #[test]
    fn inspector_dom_uses_positive_depth_and_bracketed_ipv6() {
        let report = invoke(
            "simctl",
            &[
                "inspector",
                "dom",
                "-d",
                "S",
                "--target-id",
                "tab",
                "--depth",
                "7",
                "--addr",
                "[::1]:9200",
            ],
            &[
                "web_inspector",
                "S",
                "dom",
                "tab",
                "--depth",
                "7",
                "--addr",
                "[::1]:9200",
                "--json",
            ],
            &json!({"root":{"children":[]}}),
        )
        .unwrap();
        assert_eq!(report["plan"]["listen_port"], 9200);
        assert_eq!(report["plan"]["listen_host"], "[::1]");
        invoke(
            "simctl",
            &["inspector", "--dom", "-d", "S"],
            &["web_inspector", "S", "dom", "--depth", "4", "--json"],
            &json!({}),
        )
        .unwrap();
    }

    #[test]
    fn inspector_navigate_and_console_use_device_first() {
        invoke(
            "simctl",
            &[
                "inspector",
                "-d",
                "S",
                "--navigate",
                "--target",
                "safari",
                "--target-id",
                "t",
                "--url",
                "https://example.invalid/",
                "--addr",
                "localhost:3000",
            ],
            &[
                "web_inspector",
                "S",
                "navigate",
                "t",
                "https://example.invalid/",
                "--addr",
                "localhost:3000",
                "--json",
            ],
            &json!({"frameId":"t"}),
        )
        .unwrap();
        invoke(
            "xtoolbox",
            &[
                "inspector",
                "--console",
                "-d",
                "S",
                "--target",
                "react-native",
                "--target-id",
                "t",
            ],
            &["simctl", "web_inspector", "S", "console", "t", "--json"],
            &json!([{"text":"hello"}]),
        )
        .unwrap();
    }

    #[test]
    fn debugserver_probe_reports_attach_capabilities_via_xtoolbox() {
        let report = invoke(
            "xtoolbox",
            &[
                "lldb",
                "--target",
                "simulator",
                "-d",
                "S",
                "--action",
                "probe",
                "--bundle-id",
                "dev.demo",
                "--arch",
                "arm64",
            ],
            &[
                "simctl",
                "debugserver",
                "probe",
                "S",
                "--bundle-id",
                "dev.demo",
                "--arch",
                "arm64",
                "--json",
            ],
            &json!({"udid":"S", "pid":21, "attached_pid":78, "threads":[78,79],
                "attach_supported":true, "arch":"arm64", "ostype":"iossimulator",
                "protocol":"gdb-rsp-v1", "swift_demangle":true}),
        )
        .unwrap();
        let plan = &report["plan"]["simctl_debugserver"];
        assert_eq!(plan["action"], "probe");
        assert_eq!(plan["arch"], "arm64");
        assert_eq!(report["exit_code"], 0);
    }

    #[test]
    fn debugserver_config_uses_port_and_serve_uses_loopback_listen() {
        invoke(
            "simctl",
            &["lldb", "--target", "simulator", "-d", "S", "--action", "lldb-config",
              "--binary", "Demo App/Demo"],
            &["debugserver", "lldb-config", "S", "--port", "2158", "--binary", "Demo App/Demo",
              "--arch", "x86_64", "--json"],
            &json!({"udid":"S", "port":2158, "arch":"x86_64", "commands":["gdb-remote 127.0.0.1:2158"]}),
        ).unwrap();
        invoke(
            "xtoolbox",
            &[
                "lldb",
                "--target",
                "simulator",
                "-d",
                "S",
                "--action",
                "serve",
                "-p",
                "3131",
                "--pid",
                "42",
                "--arch",
                "arm64",
                "--max-packets",
                "10",
            ],
            &[
                "simctl",
                "debugserver",
                "serve",
                "S",
                "--pid",
                "42",
                "--listen",
                "127.0.0.1:3131",
                "--arch",
                "arm64",
                "--max-packets",
                "10",
                "--json",
            ],
            &json!({"listen":"127.0.0.1:3131", "packets_served":10, "killed":false}),
        )
        .unwrap();
    }

    #[test]
    fn local_simulator_attach_keeps_private_python_and_never_starts_the_stub() {
        let dir = TempDir::new().unwrap();
        let py = dir.path().join("python");
        fs::create_dir_all(py.join("lib")).unwrap();
        fs::write(py.join("lib/libpython3.12.so"), "").unwrap();
        let debugger = dir.path().join("lldb");
        write_exec(
            &debugger,
            r#"#!/bin/sh
[ "$PYTHONHOME" = "$PWD/python" ] || exit 1
[ "$PYTHONNOUSERSITE" = 1 ] || exit 2
[ "$1" = "-s" ] && [ -s "$2" ] || exit 3
echo attached
"#,
        )
        .unwrap();
        let simctl = dir.path().join("simctl");
        write_exec(&simctl, "#!/bin/sh\n: > unexpected\nexit 1\n").unwrap();
        let output = isolated_debug(dir.path())
            .env("XTOOLBOX_SIMCTL", simctl)
            .args([
                "debug",
                "lldb",
                "--target",
                "simulator",
                "-d",
                "S",
                "--arch",
                "arm64",
                "-p",
                "2380",
                "--json",
                "--python-home",
            ])
            .arg(py)
            .arg("--lldb")
            .arg(debugger)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["plan"]["simctl_debugserver"]["action"], "attach");
        assert_eq!(report["output_lines"], json!(["attached"]));
        let expected_root = resolved_test_build_root(dir.path(), Some(dir.path()), None);
        let script = fs::read_to_string(expected_root.join("debug/lldb-init.lldb")).unwrap();
        assert!(script.contains("settings set target.default-arch arm64"));
        assert!(script.contains("gdb-remote 127.0.0.1:2380"));
        assert!(!dir.path().join(".xdev").exists());
        assert!(!dir.path().join("unexpected").exists());
    }

    #[test]
    fn config_script_stays_inside_build_root_and_dry_run_is_read_only() {
        let dir = TempDir::new().unwrap();
        let root = resolved_test_build_root(dir.path(), Some(dir.path()), None);
        let simctl = dir.path().join("simctl");
        write_exec(
            &simctl,
            r#"#!/bin/sh
[ "$8" = "--out" ] && [ "${10}" = "--json" ] || exit 1
printf 'script\n' > "$9" || exit 2
echo '{"commands":["script"]}'
"#,
        )
        .unwrap();
        let mut cmd = isolated_debug(dir.path());
        cmd.env("XTOOLBOX_SIMCTL", simctl).args([
            "debug",
            "lldb",
            "-d",
            "S",
            "--target",
            "simulator",
            "--action",
            "lldb-config",
            "--json",
            "-o",
            "debug/launch.lldb",
        ]);
        let dry = cmd.arg("--dry-run").output().unwrap();
        assert!(dry.status.success());
        assert!(!root.exists());
        let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
        assert_eq!(report["executed"], false);
        assert_eq!(
            report["plan"]["simctl_debugserver"]["lldb_config_argv"][8],
            root.join("debug/launch.lldb").to_str().unwrap()
        );
        let mut run = isolated_debug(dir.path());
        run.env("XTOOLBOX_SIMCTL", dir.path().join("simctl")).args([
            "debug",
            "lldb",
            "-d",
            "S",
            "--target",
            "simulator",
            "--action",
            "lldb-config",
            "--json",
            "--out",
            "debug/launch.lldb",
        ]);
        assert!(run.output().unwrap().status.success());
        let script = root.join("debug/launch.lldb");
        assert_eq!(fs::read_to_string(&script).unwrap(), "script\n");
        fs::remove_file(&script).unwrap();
        let outside = dir.path().join("outside");
        std::os::unix::fs::symlink(&outside, &script).unwrap();
        let denied = run.output().unwrap();
        assert!(!denied.status.success());
        let err: Value = serde_json::from_slice(&denied.stdout).unwrap();
        assert_eq!(err["code"], "invalid_argument");
        assert!(!outside.exists());
    }

    #[test]
    fn inspector_redacts_sensitive_values_and_rejects_invalid_json() {
        let dir = TempDir::new().unwrap();
        let simctl = dir.path().join("simctl");
        write_exec(&simctl, "#!/bin/sh\nprintf '%s' \"$REPLY\"\n").unwrap();
        let mut cmd = isolated_debug(dir.path());
        cmd.env("XTOOLBOX_SIMCTL", simctl).args([
            "debug",
            "inspector",
            "-d",
            "S",
            "eval",
            "--expr",
            "document.cookie",
            "--json",
        ]);
        let output = cmd
            .env("REPLY", r#"{"pages":[{"token":"do-not-log","id":3}]}"#)
            .output()
            .unwrap();
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["result"]["pages"][0]["id"], 3);
        assert!(!report.to_string().contains("do-not-log"));
        assert!(!report.to_string().contains("document.cookie"));
        let malformed = cmd.env("REPLY", "{").output().unwrap();
        assert!(!malformed.status.success());
        assert_eq!(malformed.stderr, [] as [u8; 0]);
        let error: Value = serde_json::from_slice(&malformed.stdout).unwrap();
        assert_eq!(error["code"], "invalid_manifest");
    }

    #[test]
    fn default_xdg_cache_writes_outside_project_and_marks_cachedir_tag() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let xdg_cache = dir.path().join("xdg-cache");
        fs::create_dir_all(&proj).unwrap();

        let folded = dir.path().join("in.folded");
        fs::write(&folded, "root;work 10\n").unwrap();

        let out = isolated_debug(dir.path())
            .env("XDG_CACHE_HOME", &xdg_cache)
            .args([
                "debug",
                "profile",
                proj.to_str().unwrap(),
                "--input-folded",
                folded.to_str().unwrap(),
                "--svg-out",
                "debug/out.svg",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let svg_path = PathBuf::from(report["plan"]["svg_output_path"].as_str().unwrap());
        let expected_root = fs::canonicalize(resolved_test_build_root(
            &proj,
            Some(dir.path()),
            Some(&xdg_cache),
        ))
        .unwrap();
        assert!(svg_path.starts_with(&expected_root));
        assert!(svg_path.is_file());
        assert!(!proj.join(".xdev").exists());

        let base_tag = fs::read_to_string(xdg_cache.join("xdev/CACHEDIR.TAG")).unwrap();
        assert!(base_tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
        let proj_cache = expected_root.parent().unwrap();
        let proj_tag = fs::read_to_string(proj_cache.join("CACHEDIR.TAG")).unwrap();
        assert!(proj_tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
    }

    #[test]
    fn explicit_in_repo_build_dir_writes_gitignore_and_keeps_git_status_clean() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git_init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(git_init.status.success());

        let folded = dir.path().join("in.folded");
        fs::write(&folded, "root;work 10\n").unwrap();

        let in_repo_build = repo.join(".xdev/build");
        let out = isolated_debug(dir.path())
            .env("XDEV_BUILD_DIR", &in_repo_build)
            .args([
                "debug",
                "profile",
                repo.to_str().unwrap(),
                "--input-folded",
                folded.to_str().unwrap(),
                "--svg-out",
                "debug/out.svg",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(repo.join(".xdev/.gitignore").is_file());
        assert!(repo.join(".xdev/CACHEDIR.TAG").is_file());
        assert!(repo.join(".xdev/build/debug/out.svg").is_file());

        let status = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "status", "--porcelain"])
            .output()
            .unwrap();
        assert!(status.status.success());
        assert_eq!(String::from_utf8_lossy(&status.stdout), "");
    }
}
