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

fn write_exec(path: &Path, body: &str) -> io::Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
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

    let out = Command::new(xdev_bin())
        .args([
            "debug",
            "lldb",
            proj.to_str().unwrap(),
            "--target",
            "usb",
            "--bundle-id",
            "com.stackflip.demo",
            "--executable",
            proj.join("Demo.app/Demo").to_str().unwrap(),
            "--pid",
            "777",
            "--cmd",
            "bt",
            "--batch",
            "--json",
        ])
        .env("XDEV_LLDB", &mock_lldb)
        .env("XDEV_PRIVATE_PYTHON_HOME", &py_home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["executed"], true);
    let script_path = PathBuf::from(parsed["plan"]["init_script_path"].as_str().unwrap());
    let expected_root = fs::canonicalize(proj.join(".xdev/build")).unwrap();
    assert!(script_path.starts_with(&expected_root));
    assert!(
        fs::read_to_string(&script_path)
            .unwrap()
            .contains("process attach --pid 777")
    );

    assert_eq!(
        parsed["plan"]["isolated_env"]["LD_LIBRARY_PATH"].as_str(),
        Some(py_home.join("lib").to_string_lossy().as_ref())
    );
    let invoked = fs::read_to_string(&log_file).unwrap();
    assert!(invoked.contains(&format!("PYTHONHOME={}", py_home.display())));
    #[cfg(target_os = "linux")]
    assert!(invoked.contains(&format!(
        "LD_LIBRARY_PATH={}",
        py_home.join("lib").display()
    )));
    assert!(invoked.contains("PYTHONNOUSERSITE=1"));
}

#[test]
fn lldb_simulator_gdb_stub_accepts_loopback_and_rejects_remote_host() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let ok_sim = Command::new(xdev_bin())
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

    let bad_sim = Command::new(xdev_bin())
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
fn xsim_inspector_and_cpu_flamegraph_hooks_emit_loopback_and_escaped_svg() {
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

    let insp = Command::new(xdev_bin())
        .args([
            "debug",
            "inspector",
            "--target",
            "wkwebview",
            "-d",
            "SIM-UDID-7",
            "-p",
            "9333",
            "--json",
        ])
        .env("XTOOLBOX_SIMCTL", &mock_simctl)
        .output()
        .unwrap();
    assert!(insp.status.success());
    assert_eq!(insp.stderr, [] as [u8; 0]);
    let insp_json: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert_eq!(
        insp_json["plan"]["devtools_ws_url"],
        "ws://127.0.0.1:9333/devtools/page/wkwebview"
    );

    let prof_out = Command::new(xdev_bin())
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
    let expected_root = fs::canonicalize(proj.join(".xdev/build")).unwrap();
    assert!(svg_path.starts_with(&expected_root));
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
        .output()
        .unwrap();
    assert!(ok.status.success());
    assert_eq!(ok.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(parsed["executed"], true);
    assert_eq!(parsed["manifest"]["sdk_mode"], "no_xcode_experimental");
    let sysroot = PathBuf::from(parsed["manifest"]["sysroot_dir"].as_str().unwrap());
    let expected_root = fs::canonicalize(proj.join(".xdev/build")).unwrap();
    assert!(sysroot.starts_with(&expected_root));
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
        .output()
        .unwrap();
    assert!(profile_out.status.success());
    assert!(
        String::from_utf8(profile_out.stdout)
            .unwrap()
            .contains("samples: 10")
    );
    assert!(proj.join(".xdev/build/debug/from-folded.svg").is_file());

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
