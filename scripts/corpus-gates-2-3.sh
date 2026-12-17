#!/usr/bin/env sh
# Run hermetic offline Stage 6 Gates 2-3 qualification checks in an isolated TempDir.
set -eu

exec python3 - "$@" <<'PY'
import argparse
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import tomllib

IPHONE_26_UDID = "11111111-1111-4111-8111-111111111111"
IPAD_26_UDID = "22222222-2222-4222-8222-222222222222"
IPHONE_27_UDID = "33333333-3333-4333-8333-333333333333"
TV_UDID = "44444444-4444-4444-8444-444444444444"
WATCH_UDID = "55555555-5555-4555-8555-555555555555"
VISION_UDID = "66666666-6666-4666-8666-666666666666"
PAIR_UDID = "77777777-7777-4777-8777-777777777777"

AMBIENT_CLEAR_VARS = (
    "XTOOLBOX_HOME",
    "XTOOLBOX_DATA_DIR",
    "XTOOLBOX_CACHE_DIR",
    "XTOOLBOX_XTOOL",
    "XTOOLBOX_SWIFT",
    "XTOOLBOX_DARWIN_SDK",
    "XTOOLBOX_SIMCTL",
    "XTOOLBOX_BIN",
    "XDEV_LLDB",
    "XDEV_LLVM_SYMBOLIZER",
    "XDEV_PRIVATE_PYTHON_HOME",
    "XDEV_TAILNET_PAIRING_DIR",
    "XDEV_NO_XCODE_STUBS_DIR",
    "XDEV_REMOTE_CACHE_URL",
    "XDEV_REMOTE_CACHE_TOKEN",
    "XDEV_BUILD_DIR",
    "XDEV_CACHE_DIR",
    "USBMUXD_SOCKET_ADDRESS",
)


def write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


def run_xdev_json(
    xdev_bin: Path,
    args: list[str],
    env: dict[str, str],
    expect_ok: bool = True,
    timeout_secs: int = 30,
) -> tuple[int, dict, str]:
    cmd = [str(xdev_bin), *args]
    proc = subprocess.run(
        cmd,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_secs,
        check=False,
    )
    if expect_ok and proc.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={proc.returncode}): {' '.join(cmd)}\nstdout={proc.stdout}\nstderr={proc.stderr}"
        )
    if not expect_ok and proc.returncode == 0:
        raise RuntimeError(f"expected non-zero exit for {' '.join(cmd)}, got 0: {proc.stdout}")
    if "--json" in args and proc.stderr != "":
        raise RuntimeError(f"expected empty stderr in --json mode for {' '.join(cmd)}, got: {proc.stderr!r}")

    raw = proc.stdout.strip()
    if not raw:
        raise RuntimeError(f"empty stdout from {' '.join(cmd)} (rc={proc.returncode})")
    try:
        payload = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"invalid JSON from {' '.join(cmd)}: {exc}\nstdout={raw[:400]}") from exc
    if not isinstance(payload, dict):
        raise RuntimeError(f"expected JSON object from {' '.join(cmd)}")
    return proc.returncode, payload, raw


def build_synthetic_macho_dylib(platform: int, dylibs: list[str], rpath: str | None) -> bytes:
    load_cmds = bytearray()
    ncmds = 0

    for dylib in dylibs:
        ncmds += 1
        str_bytes = dylib.encode("utf-8") + b"\x00"
        while (24 + len(str_bytes)) % 8 != 0:
            str_bytes += b"\x00"
        cmdsize = 24 + len(str_bytes)
        load_cmds += struct.pack("<III", 0x0000000C, cmdsize, 24)
        load_cmds += b"\x00" * 12
        load_cmds += str_bytes

    if rpath is not None:
        ncmds += 1
        str_bytes = rpath.encode("utf-8") + b"\x00"
        while (12 + len(str_bytes)) % 8 != 0:
            str_bytes += b"\x00"
        cmdsize = 12 + len(str_bytes)
        load_cmds += struct.pack("<III", 0x8000001C, cmdsize, 12)
        load_cmds += str_bytes

    ncmds += 1
    load_cmds += struct.pack("<III", 0x00000032, 24, platform)
    load_cmds += b"\x00" * 12

    header = struct.pack(
        "<IIIIIIII",
        0xFEEDFACF,
        0x0100000C,
        0,
        2,
        ncmds,
        len(load_cmds),
        0,
        0,
    )
    return bytes(header + load_cmds)


def build_synthetic_symtab_macho(uuid_bytes: bytes, text_vm_addr: int, syms: list[tuple[str, int]]) -> bytes:
    segname = b"__TEXT" + b"\x00" * 10
    sectname = b"__text" + b"\x00" * 10
    exe_flags = 0x80000000 | 0x00000400

    seg_cmd = bytearray()
    seg_cmd += struct.pack("<II", 0x00000019, 152)
    seg_cmd += segname
    seg_cmd += struct.pack("<QQQQ", text_vm_addr, 0x10000, 0, 0x1000)
    seg_cmd += struct.pack("<IIII", 5, 5, 1, 0)
    seg_cmd += sectname
    seg_cmd += segname
    seg_cmd += struct.pack("<QQIIIIIIII", text_vm_addr, 0x1000, 0, 2, 0, 0, exe_flags, 0, 0, 0)

    uuid_cmd = struct.pack("<II", 0x0000001B, 24) + uuid_bytes
    symtab_cmd_size = 24
    sizeofcmds = len(seg_cmd) + len(uuid_cmd) + symtab_cmd_size
    symoff = 32 + sizeofcmds

    strtab = bytearray(b"\x00")
    nlists = bytearray()
    for sym_name, rel_off in syms:
        strx = len(strtab)
        strtab += sym_name.encode("utf-8") + b"\x00"
        nlists += struct.pack("<IBBHQ", strx, 0x0F, 1, 0, text_vm_addr + rel_off)

    stroff = symoff + len(nlists)
    symtab_cmd = struct.pack("<IIIIII", 0x00000002, symtab_cmd_size, symoff, len(syms), stroff, len(strtab))
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, 3, sizeofcmds, 0, 0)
    return bytes(header + seg_cmd + uuid_cmd + symtab_cmd + nlists + strtab)


def create_valid_app_bundle(root: Path, name: str, bundle_id: str) -> Path:
    app_dir = root / f"{name}.app"
    fw_dir = app_dir / "Frameworks" / "HermesKit.framework"
    fw_dir.mkdir(parents=True, exist_ok=True)
    exe_bytes = build_synthetic_macho_dylib(
        2,
        ["@rpath/HermesKit.framework/HermesKit"],
        "@executable_path/Frameworks",
    )
    exe_path = app_dir / name
    exe_path.write_bytes(exe_bytes)
    exe_path.chmod(0o755)
    (fw_dir / "HermesKit").write_bytes(build_synthetic_macho_dylib(2, [], None))
    plist = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<plist version="1.0"><dict>\n'
        f"  <key>CFBundleIdentifier</key><string>{bundle_id}</string>\n"
        "  <key>CFBundleVersion</key><string>101</string>\n"
        "  <key>CFBundleShortVersionString</key><string>2.0.0</string>\n"
        f"  <key>CFBundleExecutable</key><string>{name}</string>\n"
        "  <key>MinimumOSVersion</key><string>16.4</string>\n"
        "  <key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>\n"
        "</dict></plist>\n"
    )
    (app_dir / "Info.plist").write_text(plist, encoding="utf-8")
    return app_dir


def multi_os_inventory() -> dict:
    return {
        "devicetypes": [
            {
                "bundlePath": "/cs",
                "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
                "name": "iPhone 17e",
                "productFamily": "iPhone",
            },
            {
                "bundlePath": "/cs",
                "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3",
                "name": "iPad Air",
                "productFamily": "iPad",
            },
            {
                "bundlePath": "/cs",
                "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K",
                "name": "Apple TV 4K",
                "productFamily": "Apple TV",
            },
            {
                "bundlePath": "/cs",
                "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10",
                "name": "Apple Watch Series 10",
                "productFamily": "Apple Watch",
            },
            {
                "bundlePath": "/cs",
                "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro",
                "name": "Apple Vision Pro",
                "productFamily": "Apple Vision",
            },
        ],
        "runtimes": [
            {
                "bundlePath": "/rt/26.5",
                "buildversion": "23F77",
                "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
                "isAvailable": True,
                "name": "iOS 26.5",
                "platform": "iOS",
                "supportedArchitectures": ["arm64", "x86_64"],
                "supportedDeviceTypes": [],
                "version": "26.5",
            },
            {
                "bundlePath": "/rt/27.0",
                "buildversion": "24A1",
                "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-0",
                "isAvailable": True,
                "name": "iOS 27.0",
                "platform": "iOS",
                "supportedArchitectures": ["arm64"],
                "supportedDeviceTypes": [],
                "version": "27.0",
            },
            {
                "bundlePath": "/rt/tv",
                "buildversion": "22J1",
                "identifier": "com.apple.CoreSimulator.SimRuntime.tvOS-18-2",
                "isAvailable": True,
                "name": "tvOS 18.2",
                "platform": "tvOS",
                "supportedArchitectures": ["arm64", "x86_64"],
                "supportedDeviceTypes": [],
                "version": "18.2",
            },
            {
                "bundlePath": "/rt/watch",
                "buildversion": "22S1",
                "identifier": "com.apple.CoreSimulator.SimRuntime.watchOS-11-2",
                "isAvailable": True,
                "name": "watchOS 11.2",
                "platform": "watchOS",
                "supportedArchitectures": ["arm64", "x86_64"],
                "supportedDeviceTypes": [],
                "version": "11.2",
            },
            {
                "bundlePath": "/rt/vision",
                "buildversion": "22N1",
                "identifier": "com.apple.CoreSimulator.SimRuntime.xrOS-2-2",
                "isAvailable": True,
                "name": "visionOS 2.2",
                "platform": "xrOS",
                "supportedArchitectures": ["arm64"],
                "supportedDeviceTypes": [],
                "version": "2.2",
            },
        ],
        "devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
                {
                    "udid": IPHONE_26_UDID,
                    "name": "iPhone 17e",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
                },
                {
                    "udid": IPAD_26_UDID,
                    "name": "iPad Air",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3",
                },
            ],
            "com.apple.CoreSimulator.SimRuntime.iOS-27-0": [
                {
                    "udid": IPHONE_27_UDID,
                    "name": "iPhone 18",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
                }
            ],
            "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
                {
                    "udid": TV_UDID,
                    "name": "Apple TV 4K",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K",
                }
            ],
            "com.apple.CoreSimulator.SimRuntime.watchOS-11-2": [
                {
                    "udid": WATCH_UDID,
                    "name": "Apple Watch Series 10",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10",
                }
            ],
            "com.apple.CoreSimulator.SimRuntime.xrOS-2-2": [
                {
                    "udid": VISION_UDID,
                    "name": "Apple Vision Pro",
                    "state": "Shutdown",
                    "isAvailable": True,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro",
                }
            ],
        },
        "pairs": {
            PAIR_UDID: {
                "watch": {"name": "Apple Watch Series 10", "udid": WATCH_UDID, "state": "Shutdown"},
                "phone": {"name": "iPhone 17e", "udid": IPHONE_26_UDID, "state": "Shutdown"},
                "state": "(active, disconnected)",
            }
        },
    }


def setup_hermetic_env(root: Path, manifest_path: Path) -> tuple[dict[str, str], dict]:
    bin_dir = root / "bin"
    home_dir = root / "home"
    state_dir = root / "sim-state"
    bin_dir.mkdir(parents=True, exist_ok=True)
    home_dir.mkdir(parents=True, exist_ok=True)
    state_dir.mkdir(parents=True, exist_ok=True)

    (state_dir / "inventory.json").write_text(json.dumps(multi_os_inventory()), encoding="utf-8")
    sim_calls_log = state_dir / "calls.log"
    mock_simctl = bin_dir / "xtoolbox-simctl"
    write_exec(
        mock_simctl,
        f"""#!/bin/sh
set -eu
STATE="{state_dir}"
printf '%s\\n' "$*" >> "{sim_calls_log}"
sub="${{1:-}}"
shift || true
case "$sub" in
  list)
    cat "$STATE/inventory.json"
    ;;
  boot)
    dev="$1"
    if [ -f "$STATE/booted-$dev" ]; then
      echo "Unable to boot device in current state: Booted ($dev)" >&2
      exit 149
    fi
    : > "$STATE/booted-$dev"
    ;;
  bootstatus)
    echo "Monitoring Device: $1"
    ;;
  shutdown)
    dev="$1"
    rm -f "$STATE/booted-$dev"
    ;;
  clone)
    echo "88888888-8888-4888-8888-888888888888"
    ;;
  pair)
    echo "99999999-9999-4999-8999-999999999999"
    ;;
  unpair)
    if [ "$1" = "missing-pair" ]; then
      echo "Invalid device pair: $1" >&2
      exit 164
    fi
    ;;
  install)
    [ -d "$2" ] || exit 64
    ;;
  launch)
    dev="$1"
    bid="$2"
    cnt_file="$STATE/launch-attempts"
    n=0
    if [ -f "$cnt_file" ]; then n=$(cat "$cnt_file"); fi
    n=$((n + 1))
    echo "$n" > "$cnt_file"
    if [ "$bid" = "dev.stackflip.Transient" ] && [ "$n" -le 2 ]; then
      echo "FBSOpenApplicationServiceErrorDomain code=4" >&2
      exit 1
    fi
    echo "$bid: 9012"
    ;;
  log)
    echo "2026-12-11 SpringBoard[100]: ready"
    echo "2026-12-11 DemoApp[9012]: booted"
    ;;
  xctest)
    [ "$1" = run ] && [ "$3" = --xctestrun ] && [ -d "$4" ] || exit 64
    if [ -n "${{SIMCTL_CHILD_LLVM_PROFILE_FILE:-}}" ]; then
      printf 'profraw-data' > "$SIMCTL_CHILD_LLVM_PROFILE_FILE"
    fi
    cat <<'SUMMARY'
{{"schema":"xsim.xcresult.v1","run_id":"c29","status":"passed","total_count":2,
 "passed_count":2,"failed_count":0,"skipped_count":0,"duration_ms":35,"cases":[
 {{"identifier":"CountriesTests/testLaunch","framework":"xctest","status":"passed","duration_ms":12}},
 {{"identifier":"CountriesTests/testRender","framework":"xctest","status":"passed","duration_ms":18}}]}}
SUMMARY
    ;;
  web_inspector)
    echo '{{"targets":[]}}'
    ;;
  debugserver)
    case "$1" in
      probe)
        echo '{{"udid":"'$2'","pid":4242,"attach_supported":true,"arch":"x86_64","ostype":"iossimulator","protocol":"gdb-rsp-v1","swift_demangle":true}}'
        ;;
      lldb-config)
        echo '{{"udid":"'$2'","port":2158,"arch":"x86_64","commands":["platform select remote-ios","gdb-remote 127.0.0.1:2158"]}}'
        ;;
      serve)
        echo '{{"listen":"127.0.0.1:2158","packets_served":0,"killed":false}}'
        ;;
      *)
        echo "unknown debugserver action: $1" >&2
        exit 64
        ;;
    esac
    ;;
  spawn)
    dev="$1"
    tool="$2"
    if [ "$tool" = "perf-profile" ]; then
      out_file=""
      while [ $# -gt 0 ]; do
        if [ "$1" = "--out" ]; then shift; out_file="$1"; fi
        shift
      done
      printf 'main;render<View>&1 25\\nmain;idle 5\\n' > "$out_file"
      exit 0
    fi
    if [ "$tool" = "web-inspector" ] || [ "$tool" = "network-hook" ]; then
      echo "$tool ok"
      exit 0
    fi
    if [ -n "${{SIMCTL_CHILD_LLVM_PROFILE_FILE:-}}" ]; then
      printf 'profraw-data' > "$SIMCTL_CHILD_LLVM_PROFILE_FILE"
    fi
    echo "Test Suite 'All tests' started."
    echo "Test Case '-[CountriesTests testLaunch]' passed (0.012 seconds)."
    echo "Test Case '-[CountriesTests testRender]' passed (0.018 seconds)."
    echo "Executed 2 tests, with 0 failures (0 unexpected) in 0.030 (0.035) seconds"
    echo "Test Suite 'All tests' passed."
    ;;
  *)
    echo "unknown simctl subcommand: $sub" >&2
    exit 64
    ;;
esac
""",
    )

    write_exec(
        bin_dir / "llvm-profdata",
        "#!/bin/sh\nset -eu\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then shift; printf 'profdata' > \"$1\"; exit 0; fi\n  shift\ndone\nexit 1\n",
    )
    write_exec(
        bin_dir / "llvm-cov",
        "#!/bin/sh\nset -eu\nprintf 'TN:\\nSF:Sources/CleanArch.swift\\nDA:1,1\\nDA:2,1\\nend_of_record\\n'\n",
    )

    upload_log = root / "xtoolbox-upload.log"
    mock_xtoolbox = bin_dir / "xtoolbox"
    write_exec(
        mock_xtoolbox,
        f"""#!/bin/sh
set -eu
case "${{1:-}}" in
  upload)
    printf '%s\\n' "$*" >> "{upload_log}"
    exit 0
    ;;
  which)
    exit 1
    ;;
  *)
    printf '%s\\n' "$*" >> "{upload_log}"
    exit 0
    ;;
esac
""",
    )

    mock_xtool = bin_dir / "xtool"
    write_exec(mock_xtool, "#!/bin/sh\necho 'xtool 1.24.0'\n")

    private_py = root / "private-python"
    (private_py / "lib").mkdir(parents=True, exist_ok=True)
    (private_py / "lib" / "libpython3.12.so.1.0").write_text("", encoding="utf-8")

    lldb_log = root / "lldb-invoked.log"
    mock_lldb = bin_dir / "mock-lldb"
    write_exec(
        mock_lldb,
        f"#!/bin/sh\nprintf 'PYTHONHOME=%s\\nLD_LIBRARY_PATH=%s\\nPYTHONNOUSERSITE=%s\\n' \"$PYTHONHOME\" \"$LD_LIBRARY_PATH\" \"$PYTHONNOUSERSITE\" > \"{lldb_log}\"\necho 'lldb attached ok'\n",
    )

    mock_symbolizer = bin_dir / "mock-llvm-symbolizer"
    write_exec(
        mock_symbolizer,
        "#!/bin/sh\nprintf 'DemoView.render()\\nDemoView.swift:42:5\\n\\n'\n",
    )

    pairing_dir = root / "pairings"
    pairing_dir.mkdir(parents=True, exist_ok=True)
    tbd_stubs_dir = root / "tbd-stubs"
    tbd_stubs_dir.mkdir(parents=True, exist_ok=True)

    env = dict(os.environ)
    for k in AMBIENT_CLEAR_VARS:
        env.pop(k, None)
    env.update(
        {
            "HOME": str(home_dir),
            "XDG_DATA_HOME": str(root / "xdg-data"),
            "XDG_CACHE_HOME": str(root / "xdg-cache"),
            "PATH": f"{bin_dir}:/usr/bin:/bin",
            "XTOOLBOX_SIMCTL": str(mock_simctl),
            "XTOOLBOX_BIN": str(mock_xtoolbox),
            "XDEV_LLDB": str(mock_lldb),
            "XDEV_LLVM_SYMBOLIZER": str(mock_symbolizer),
            "XDEV_PRIVATE_PYTHON_HOME": str(private_py),
            "XDEV_TAILNET_PAIRING_DIR": str(pairing_dir),
            "XDEV_NO_XCODE_STUBS_DIR": str(tbd_stubs_dir),
            "XDEV_OFFLINE": "1",
        }
    )

    ctx = {
        "root": root,
        "manifest_path": manifest_path,
        "bin_dir": bin_dir,
        "state_dir": state_dir,
        "sim_calls_log": sim_calls_log,
        "upload_log": upload_log,
        "lldb_log": lldb_log,
        "pairing_dir": pairing_dir,
        "tbd_stubs_dir": tbd_stubs_dir,
    }
    return env, ctx


def run_check(results: list[dict], gate: str, name: str, fn) -> None:
    start = time.monotonic()
    entry = {"gate": gate, "name": name, "status": "FAIL", "detail": "", "elapsed_ms": 0}
    try:
        detail = fn()
        entry["status"] = "PASS"
        entry["detail"] = detail or "ok"
    except Exception as exc:  # noqa: BLE001
        entry["status"] = "FAIL"
        entry["detail"] = str(exc)
    entry["elapsed_ms"] = round((time.monotonic() - start) * 1000)
    results.append(entry)


def run_gate2(xdev_bin: Path, env: dict[str, str], ctx: dict, results: list[dict]) -> None:
    root: Path = ctx["root"]
    manifest_path: Path = ctx["manifest_path"]
    sim_calls_log: Path = ctx["sim_calls_log"]

    def check_manifest_os_targets() -> str:
        with manifest_path.open("rb") as fh:
            data = tomllib.load(fh)
        by_id = {app["id"]: app for app in data["app"]}
        for cid, req_os in [
            ("C04", {"ios", "ipados", "tvos"}),
            ("C41", {"ios", "ipados", "tvos"}),
            ("C11", {"ios", "watchos"}),
            ("C37", {"ios", "watchos"}),
            ("C26", {"ios", "visionos"}),
            ("C30", {"ios", "visionos"}),
            ("C31", {"ios", "ipados", "tvos", "watchos", "visionos"}),
            ("C29", {"ios"}),
        ]:
            got = set(by_id[cid]["os_targets"])
            if not req_os.issubset(got):
                raise AssertionError(f"{cid} missing os_targets {req_os - got}")
        if by_id["C29"]["tier"] != 1:
            raise AssertionError("C29 expected tier 1")
        return "verified corpus os_targets for C04,C11,C26,C29,C30,C31,C37,C41"

    def check_sim_list_multi_os() -> str:
        expected = [
            ("ios", IPHONE_26_UDID),
            ("ipados", IPAD_26_UDID),
            ("tvos", TV_UDID),
            ("watchos", WATCH_UDID),
            ("visionos", VISION_UDID),
        ]
        for os_flag, udid in expected:
            _, _, raw = run_xdev_json(xdev_bin, ["sim", "list", "--os", os_flag, "--json"], env)
            if udid not in raw:
                raise AssertionError(f"sim list --os {os_flag} missing {udid}")
        return "all 5 Apple OSes (ios, ipados, tvos, watchos, visionos) listed"

    def check_sim_arch_slices() -> str:
        _, _, x86_raw = run_xdev_json(xdev_bin, ["sim", "list", "--arch", "x86_64", "--json"], env)
        if IPHONE_26_UDID not in x86_raw or IPHONE_27_UDID in x86_raw:
            raise AssertionError("x86_64 filter did not isolate iOS 26.5 from arm64-only iOS 27.0")
        _, _, arm_raw = run_xdev_json(xdev_bin, ["sim", "list", "--arch", "arm64", "--json"], env)
        if IPHONE_27_UDID not in arm_raw:
            raise AssertionError("arm64 filter missing iOS 27.0 iPhone 18")
        _, bad_boot, _ = run_xdev_json(
            xdev_bin,
            ["sim", "boot", "iPhone 18", "--arch", "x86_64", "--json"],
            env,
            expect_ok=False,
        )
        if bad_boot.get("code") != "invalid_argument":
            raise AssertionError(f"expected invalid_argument on iOS 27 x86_64 boot, got {bad_boot}")
        return "x86_64 (iOS 26.5) vs arm64-only (iOS 27.0) slice validation verified"

    def check_sim_pairs_clone_lifecycle() -> str:
        _, pairs, _ = run_xdev_json(xdev_bin, ["sim", "list", "pairs", "--json"], env)
        pair_entry = pairs.get("pairs", {}).get(PAIR_UDID, {})
        if pair_entry.get("watch", {}).get("udid") != WATCH_UDID:
            raise AssertionError(f"unexpected pair listing: {pairs}")

        _, boot1, _ = run_xdev_json(xdev_bin, ["sim", "boot", "iPhone 17e", "--json"], env)
        if boot1.get("already_booted") is not False:
            raise AssertionError(f"expected fresh boot already_booted=false, got {boot1}")
        _, boot2, _ = run_xdev_json(xdev_bin, ["sim", "boot", IPHONE_26_UDID, "--json"], env)
        if boot2.get("already_booted") is not True:
            raise AssertionError(f"expected exit 149 idempotent already_booted=true, got {boot2}")

        _, cloned, _ = run_xdev_json(
            xdev_bin, ["sim", "clone", IPHONE_26_UDID, "iPhone 17e Clone", "--json"], env
        )
        if cloned.get("cloned_udid") != "88888888-8888-4888-8888-888888888888":
            raise AssertionError(f"unexpected clone output: {cloned}")

        _, paired, _ = run_xdev_json(
            xdev_bin, ["sim", "pair", "Apple Watch Series 10", "iPhone 17e", "--json"], env
        )
        if paired.get("pair_udid") != "99999999-9999-4999-8999-999999999999":
            raise AssertionError(f"unexpected pair output: {paired}")

        _, unpaired, _ = run_xdev_json(xdev_bin, ["sim", "unpair", PAIR_UDID, "--json"], env)
        if unpaired.get("unpaired") is not True:
            raise AssertionError(f"unexpected unpair output: {unpaired}")

        calls = sim_calls_log.read_text(encoding="utf-8")
        if f"bootstatus {IPHONE_26_UDID} -b" not in calls:
            raise AssertionError("bootstatus -b was not invoked")
        return "boot idempotency (149), clone, pair, and unpair verified"

    app_bundle = create_valid_app_bundle(root / "apps-gate2", "DemoApp", "dev.stackflip.Transient")

    def check_sim_install_launch_logs_shutdown() -> str:
        _, inst, _ = run_xdev_json(
            xdev_bin, ["sim", "install", IPHONE_26_UDID, str(app_bundle), "--json"], env
        )
        if not inst.get("installed", True):
            raise AssertionError(f"unexpected install report: {inst}")

        _, launched, _ = run_xdev_json(
            xdev_bin, ["sim", "launch", IPHONE_26_UDID, "dev.stackflip.Transient", "--json"], env
        )
        if launched.get("attempts") != 3 or launched.get("pid") != 9012:
            raise AssertionError(f"expected transient retry attempts=3 pid=9012, got {launched}")

        _, logs, _ = run_xdev_json(
            xdev_bin,
            ["sim", "logs", IPHONE_26_UDID, "--predicate", "SpringBoard", "--timeout", "1", "--json"],
            env,
        )
        if len(logs.get("lines", [])) < 2:
            raise AssertionError(f"expected streamed logs, got {logs}")

        run_xdev_json(xdev_bin, ["sim", "shutdown", IPHONE_26_UDID, "--json"], env)
        return "install, transient launch retry (3 attempts), log stream, shutdown verified"

    def check_run_ios_simulator_routing() -> str:
        cases = [
            ("ios", "x86_64", "x86_64-apple-ios-simulator"),
            ("ios", "arm64", "arm64-apple-ios-simulator"),
            ("ipados", "arm64", "arm64-apple-ios-simulator"),
            ("tvos", "arm64", "arm64-apple-tvos-simulator"),
            ("watchos", "arm64", "arm64-apple-watchos-simulator"),
            ("visionos", "arm64", "arm64-apple-xros-simulator"),
        ]
        for os_name, arch, expected_triple in cases:
            _, rep, _ = run_xdev_json(
                xdev_bin,
                [
                    "run:ios",
                    "--binary",
                    str(app_bundle),
                    "--simulator",
                    "--os",
                    os_name,
                    "--arch",
                    arch,
                    "--json",
                ],
                env,
            )
            if rep.get("simulator") is not True or rep.get("target_triple") != expected_triple:
                raise AssertionError(
                    f"run:ios --simulator --os {os_name} --arch {arch} returned {rep}"
                )
        return "run:ios --simulator verified across ios/ipados/tvos/watchos/visionos & x86_64/arm64"

    def check_xctest_coverage_c29() -> str:
        proj = root / "c29-xctest-proj"
        xctest = proj / "CleanArchTests.xctest"
        xctest.mkdir(parents=True, exist_ok=True)
        (xctest / "CleanArchTests").write_bytes(b"bin")
        out_dir = root / "c29-coverage-out"
        profdata_out = out_dir / "coverage.profdata"
        lcov_out = out_dir / "coverage.lcov"
        junit_out = out_dir / "junit.xml"

        _, rep, _ = run_xdev_json(
            xdev_bin,
            [
                "test",
                str(proj),
                "--device",
                "iPhone 17e",
                "--os",
                "ios",
                "--arch",
                "arm64",
                "--xctest-bundle",
                str(xctest),
                "--coverage",
                "--profdata-out",
                str(profdata_out),
                "--lcov-out",
                str(lcov_out),
                "--junit-out",
                str(junit_out),
                "--json",
            ],
            env,
        )
        if rep.get("passed") is not True or rep.get("summary", {}).get("passed") != 2:
            raise AssertionError(f"unexpected xdev test report: {rep}")
        if not profdata_out.is_file():
            raise AssertionError("profdata output missing")
        lcov_txt = lcov_out.read_text(encoding="utf-8")
        if "SF:Sources/CleanArch.swift" not in lcov_txt:
            raise AssertionError(f"unexpected LCOV output: {lcov_txt}")
        junit_txt = junit_out.read_text(encoding="utf-8")
        if '<testsuites tests="2" failures="0"' not in junit_txt:
            raise AssertionError(f"unexpected JUnit output: {junit_txt}")
        return "C29 XCTest + SIMCTL_CHILD_LLVM_PROFILE_FILE + profdata/LCOV/JUnit verified"

    def check_schema_parity() -> str:
        _, unified, _ = run_xdev_json(xdev_bin, ["schema", "--format", "unified", "--json"], env)
        _, mcp, _ = run_xdev_json(xdev_bin, ["schema", "--format", "mcp", "--json"], env)
        _, gpui, _ = run_xdev_json(xdev_bin, ["schema", "--format", "gpui", "--json"], env)

        ops = unified.get("operations", [])
        tools = mcp.get("tools", [])
        groups = gpui.get("groups", {})
        if not ops or len(ops) != len(tools):
            raise AssertionError(f"schema mismatch: operations={len(ops)} tools={len(tools)}")
        for req_group in ("metro", "devices", "simulator", "release", "testing"):
            if req_group not in groups:
                raise AssertionError(f"GPUI schema missing group {req_group}")
        return f"unified/mcp/gpui schemas verified ({len(ops)} operations, {len(groups)} GPUI groups)"

    run_check(results, "gate_2", "manifest_targets", check_manifest_os_targets)
    run_check(results, "gate_2", "sim_list_multi_os", check_sim_list_multi_os)
    run_check(results, "gate_2", "sim_arch_slices", check_sim_arch_slices)
    run_check(results, "gate_2", "sim_pairs_clone_boot", check_sim_pairs_clone_lifecycle)
    run_check(results, "gate_2", "sim_install_launch_logs_shutdown", check_sim_install_launch_logs_shutdown)
    run_check(results, "gate_2", "run_ios_simulator_targets", check_run_ios_simulator_routing)
    run_check(results, "gate_2", "xctest_coverage_c29", check_xctest_coverage_c29)
    run_check(results, "gate_2", "schema_parity", check_schema_parity)


def run_gate3(xdev_bin: Path, env: dict[str, str], ctx: dict, results: list[dict]) -> None:
    root: Path = ctx["root"]
    pairing_dir: Path = ctx["pairing_dir"]
    tbd_stubs_dir: Path = ctx["tbd_stubs_dir"]
    upload_log: Path = ctx["upload_log"]
    lldb_log: Path = ctx["lldb_log"]

    def check_tier1_fingerprint_invariance_and_invalidation() -> str:
        ws = root / "tier1-ws"
        expo_app = ws / "apps" / "mobile"
        (expo_app / "modules" / "local-mod" / "ios").mkdir(parents=True, exist_ok=True)
        (expo_app / "modules" / "local-mod" / "android").mkdir(parents=True, exist_ok=True)
        (expo_app / "plugins").mkdir(parents=True, exist_ok=True)
        (expo_app / "deps").mkdir(parents=True, exist_ok=True)
        (expo_app / "src").mkdir(parents=True, exist_ok=True)

        ws_yaml = ws / "pnpm-workspace.yaml"
        ws_yaml.write_text("catalog:\n  react: 19.3.0\n", encoding="utf-8")
        pkg_json = expo_app / "package.json"
        pkg_json.write_text(
            '{"name":"tier1-mobile","scripts":{"start":"expo start"},"dependencies":{"expo":"~58.0.26"}}',
            encoding="utf-8",
        )
        mod_swift = expo_app / "modules" / "local-mod" / "ios" / "Mod.swift"
        mod_swift.write_text("// mod v1\n", encoding="utf-8")
        mod_kt = expo_app / "modules" / "local-mod" / "android" / "Mod.kt"
        mod_kt.write_text("// kt v1\n", encoding="utf-8")
        plugin_js = expo_app / "plugins" / "withExt.js"
        plugin_js.write_text("module.exports = c => c;\n", encoding="utf-8")
        dep_tgz = expo_app / "deps" / "fork.tgz"
        dep_tgz.write_bytes(b"tar-v1")
        screen_tsx = expo_app / "src" / "App.tsx"
        screen_tsx.write_text("export default () => 1;\n", encoding="utf-8")

        _, det_e, _ = run_xdev_json(xdev_bin, ["detect", str(expo_app), "--json"], env)
        if det_e.get("kind") != "expo":
            raise AssertionError(f"expected expo kind, got {det_e}")

        _, fp0, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        sha0 = fp0["sha256"]

        # Pure JS + package.json scripts + Android-only edits must NOT invalidate fingerprint.
        screen_tsx.write_text("export default () => 2;\n", encoding="utf-8")
        pkg_json.write_text(
            '{"name":"tier1-mobile","scripts":{"start":"expo start --localhost"},"dependencies":{"expo":"~58.0.26"}}',
            encoding="utf-8",
        )
        mod_kt.write_text("// kt v2\n", encoding="utf-8")
        _, fp_js, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        if fp_js["sha256"] != sha0:
            raise AssertionError("JS/scripts/android edit unexpectedly invalidated Expo fingerprint")

        # modules/, plugins/, deps/, pnpm-workspace.yaml MUST invalidate fingerprint.
        mod_swift.write_text("// mod v2\n", encoding="utf-8")
        _, fp_mod, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        if fp_mod["sha256"] == sha0:
            raise AssertionError("modules/ edit did not invalidate fingerprint")

        plugin_js.write_text("module.exports = c => ({ ...c, v: 2 });\n", encoding="utf-8")
        _, fp_plug, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        if fp_plug["sha256"] == fp_mod["sha256"]:
            raise AssertionError("plugins/ edit did not invalidate fingerprint")

        dep_tgz.write_bytes(b"tar-v2")
        _, fp_dep, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        if fp_dep["sha256"] == fp_plug["sha256"]:
            raise AssertionError("deps/ edit did not invalidate fingerprint")

        ws_yaml.write_text("catalog:\n  react: 19.3.1\n", encoding="utf-8")
        _, fp_ws, _ = run_xdev_json(xdev_bin, ["fingerprint", str(expo_app), "--json"], env)
        if fp_ws["sha256"] == fp_dep["sha256"]:
            raise AssertionError("pnpm-workspace.yaml edit did not invalidate fingerprint")

        # NitroUI Modules/ invalidation vs JS invariance.
        nitro_app = ws / "apps" / "mobile-nitro"
        (nitro_app / "Modules" / "T3Markdown").mkdir(parents=True, exist_ok=True)
        (nitro_app / "src").mkdir(parents=True, exist_ok=True)
        (nitro_app / "package.json").write_text(
            '{"name":"tier1-nitro","dependencies":{"nitro-ui-cli":"0.4.0"}}',
            encoding="utf-8",
        )
        nitro_pkg = nitro_app / "Modules" / "T3Markdown" / "Package.swift"
        nitro_pkg.write_text("// swift-tools-version: 6.0\n", encoding="utf-8")
        nitro_js = nitro_app / "src" / "index.tsx"
        nitro_js.write_text("export const v = 1;\n", encoding="utf-8")

        _, nfp0, _ = run_xdev_json(xdev_bin, ["fingerprint", str(nitro_app), "--json"], env)
        nitro_js.write_text("export const v = 2;\n", encoding="utf-8")
        _, nfp_js, _ = run_xdev_json(xdev_bin, ["fingerprint", str(nitro_app), "--json"], env)
        if nfp_js["sha256"] != nfp0["sha256"]:
            raise AssertionError("JS edit invalidated NitroUI fingerprint")

        nitro_pkg.write_text("// swift-tools-version: 6.1\n", encoding="utf-8")
        _, nfp_mod, _ = run_xdev_json(xdev_bin, ["fingerprint", str(nitro_app), "--json"], env)
        if nfp_mod["sha256"] == nfp0["sha256"]:
            raise AssertionError("Modules/ edit did not invalidate NitroUI fingerprint")

        return "JS-edit invariance + modules/Modules/plugins/deps/pnpm-workspace.yaml invalidation verified"

    def check_release_ipa_and_get_task_allow() -> str:
        rel_proj = root / "release-proj"
        rel_proj.mkdir(parents=True, exist_ok=True)
        app_bundle = create_valid_app_bundle(rel_proj, "MedMate", "dev.stackflip.MedMate")

        _, vb, _ = run_xdev_json(xdev_bin, ["verify-bundle", str(app_bundle), "MedMate", "--json"], env)
        if vb.get("ok") is not True:
            raise AssertionError(f"verify-bundle failed: {vb}")

        good_profile = rel_proj / "dist.mobileprovision"
        good_profile.write_text(
            'CMS<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><false/></dict></dict></plist>',
            encoding="utf-8",
        )
        out_ipa = rel_proj / "dist" / "MedMate-Release.ipa"
        _, build_rep, _ = run_xdev_json(
            xdev_bin,
            [
                "build",
                str(rel_proj),
                "--release",
                "--app-bundle",
                str(app_bundle),
                "--profile",
                str(good_profile),
                "--export-method",
                "app-store",
                "--output",
                str(out_ipa),
                "--upload",
                "--json",
            ],
            env,
        )
        if (
            build_rep.get("mode") != "packaged"
            or build_rep.get("validated") is not True
            or build_rep.get("uploaded") is not True
            or not out_ipa.is_file()
        ):
            raise AssertionError(f"unexpected release build report: {build_rep}")
        uploaded_cmd = upload_log.read_text(encoding="utf-8").strip()
        if uploaded_cmd != f"upload {out_ipa}":
            raise AssertionError(f"expected xtoolbox upload {out_ipa}, got {uploaded_cmd!r}")

        bad_profile = rel_proj / "dev.mobileprovision"
        bad_profile.write_text(
            '<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><true/></dict></dict></plist>',
            encoding="utf-8",
        )
        bad_ipa = rel_proj / "dist" / "MedMate-Rejected.ipa"
        _, bad_rep, _ = run_xdev_json(
            xdev_bin,
            [
                "build",
                str(rel_proj),
                "--release",
                "--app-bundle",
                str(app_bundle),
                "--profile",
                str(bad_profile),
                "--export-method",
                "app-store",
                "--output",
                str(bad_ipa),
                "--json",
            ],
            env,
            expect_ok=False,
        )
        if bad_rep.get("code") != "invalid_manifest" or "get-task-allow" not in str(bad_rep.get("message", "")):
            raise AssertionError(f"expected get-task-allow rejection, got {bad_rep}")

        return "release .ipa packaging, App Store get-task-allow rejection, and xtoolbox upload verified"

    def check_debug_lldb() -> str:
        dbg_proj = root / "debug-lldb-proj"
        (dbg_proj / "node_modules").mkdir(parents=True, exist_ok=True)
        _, rep, _ = run_xdev_json(
            xdev_bin,
            [
                "debug",
                "lldb",
                str(dbg_proj),
                "--target",
                "usb",
                "--bundle-id",
                "dev.stackflip.Demo",
                "--executable",
                str(dbg_proj / "Demo.app" / "Demo"),
                "--pid",
                "777",
                "--cmd",
                "bt",
                "--batch",
                "--json",
            ],
            env,
        )
        if rep.get("executed") is not True:
            raise AssertionError(f"lldb did not execute: {rep}")
        recorded = lldb_log.read_text(encoding="utf-8")
        if "PYTHONHOME=" not in recorded or "PYTHONNOUSERSITE=1" not in recorded:
            raise AssertionError(f"private libpython env missing: {recorded}")
        return "debug lldb isolated private libpython env verified"

    def check_debug_tailnet() -> str:
        secret_marker = "PAIRING_SECRET_TOKEN_XYZ_987654"
        rec_path = pairing_dir / "remote_00008130-TAIL.plist"
        rec_path.write_text(
            f'<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>PrivateKey</key><string>{secret_marker}</string></dict></plist>',
            encoding="utf-8",
        )
        rec_path.chmod(0o644)

        _, err_26, raw_26 = run_xdev_json(
            xdev_bin,
            [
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
            ],
            env,
            expect_ok=False,
        )
        if err_26.get("code") != "invalid_argument" or secret_marker in raw_26:
            raise AssertionError(f"unexpected iOS 26 tailnet error: {err_26}")

        _, err_perm, raw_perm = run_xdev_json(
            xdev_bin,
            [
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
            ],
            env,
            expect_ok=False,
        )
        if "0600" not in str(err_perm.get("message", "")) or secret_marker in raw_perm:
            raise AssertionError(f"0644 check failed or leaked secret: {err_perm}")

        rec_path.chmod(0o600)
        demo_app = root / "tailnet-app" / "Demo.app"
        demo_app.mkdir(parents=True, exist_ok=True)
        _, ok_rep, ok_raw = run_xdev_json(
            xdev_bin,
            [
                "debug",
                "tailnet",
                str(demo_app),
                "--host",
                "100.64.0.99",
                "--ios-version",
                "27.0.1",
                "--udid",
                "00008130-TAIL",
                "--bundle-id",
                "dev.stackflip.demo",
                "--json",
            ],
            env,
        )
        if secret_marker in ok_raw:
            raise AssertionError("tailnet output leaked pairing secret")
        dev = ok_rep.get("device", {})
        if (
            ok_rep.get("executed") is not True
            or dev.get("pairing_credentials") != "[REDACTED]"
            or dev.get("pairing_record_mode_octal") != "0600"
        ):
            raise AssertionError(f"unexpected tailnet report: {ok_rep}")
        return "tailnet iOS 26 rejection, 0644 permission gate, and 0600 secret redaction verified"

    def check_debug_symbolicate() -> str:
        sym_dir = root / "sym-test"
        sym_dir.mkdir(parents=True, exist_ok=True)
        uuid_bytes = bytes([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF])
        macho_path = sym_dir / "Demo"
        macho_path.write_bytes(build_synthetic_symtab_macho(uuid_bytes, 0x100000000, [("_fallback_fn", 0x100)]))
        ips_path = sym_dir / "crash.ips"
        ips_path.write_text(
            '{"app_name":"Demo","app_version":"1.0","bundleID":"dev.demo","os_version":"iOS 27.0"}\n'
            '{"faultingThread":0,"usedImages":[{"name":"Demo","uuid":"11223344-5566-7788-9900-AABBCCDDEEFF","base":4362076160,"size":65536}],"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":288}]}]}\n',
            encoding="utf-8",
        )
        _, rep, _ = run_xdev_json(
            xdev_bin,
            ["debug", "symbolicate", str(ips_path), "--binary", str(macho_path), "--json"],
            env,
        )
        frame0 = (rep.get("faulting_frames") or [{}])[0]
        if frame0.get("symbol") != "DemoView.render()" or frame0.get("source") != "llvm_symbolizer":
            raise AssertionError(f"unexpected symbolication frame: {frame0}")
        return "symbolicate .ips UUID match + llvm-symbolizer verified"

    def check_debug_inspector_profile_network() -> str:
        _, insp, _ = run_xdev_json(
            xdev_bin,
            ["debug", "inspector", "--target", "wkwebview", "-d", "SIM-UDID-7", "-p", "9333", "--json"],
            env,
        )
        if insp.get("executed") is not True or insp.get("plan", {}).get("devtools_ws_url") != "ws://127.0.0.1:9333/devtools/page/wkwebview":
            raise AssertionError(f"unexpected inspector report: {insp}")

        hook_proj = root / "hook-proj"
        (hook_proj / "node_modules").mkdir(parents=True, exist_ok=True)
        _, prof, _ = run_xdev_json(
            xdev_bin,
            ["debug", "profile", str(hook_proj), "-d", "SIM-UDID-7", "--svg-out", "debug/cpu.svg", "--json"],
            env,
        )
        svg_path = Path(prof["plan"]["svg_output_path"])
        xdg_projects = (root / "xdg-cache" / "xdev" / "projects").resolve()
        if not svg_path.is_file() or xdg_projects not in svg_path.resolve().parents:
            raise AssertionError(f"unexpected profile svg_path: {svg_path}")
        if (hook_proj / ".xdev").exists():
            raise AssertionError(f"isolation violation: .xdev created inside {hook_proj}")
        svg_txt = svg_path.read_text(encoding="utf-8")
        if "<svg" not in svg_txt or "render&lt;View&gt;&amp;1" not in svg_txt or "<script" in svg_txt:
            raise AssertionError("flamegraph SVG missing escaped content or contains script")

        run_xdev_json(
            xdev_bin,
            ["debug", "profile", str(hook_proj), "-d", "SIM-UDID-7", "--svg-out", "../../node_modules/escape.svg", "--json"],
            env,
            expect_ok=False,
        )

        _, net, _ = run_xdev_json(
            xdev_bin,
            [
                "debug",
                "network",
                str(hook_proj),
                "-d",
                "SIM-UDID-7",
                "--rule",
                "id=delay-api,url=https://api.example/*,method=GET,fault=delay:120,status=200",
                "--capture-out",
                "debug/net.jsonl",
                "--json",
            ],
            env,
        )
        if net.get("executed") is not True or net.get("config", {}).get("listen_host") != "127.0.0.1":
            raise AssertionError(f"unexpected network hook report: {net}")

        run_xdev_json(
            xdev_bin,
            [
                "debug",
                "network",
                str(hook_proj),
                "-d",
                "SIM-UDID-7",
                "--capture-out",
                "../../node_modules/escape.jsonl",
                "--rule",
                "id=ok,url=*,fault=timeout",
                "--json",
            ],
            env,
            expect_ok=False,
        )
        if (hook_proj / "node_modules" / "escape.svg").exists() or (hook_proj / "node_modules" / "escape.jsonl").exists():
            raise AssertionError("SafeOutputRoot containment failed into node_modules")
        return "inspector loopback WS, SVG flamegraph escaping, and network rules verified"

    def check_debug_no_xcode() -> str:
        nx_proj = root / "no-xcode-proj"
        (nx_proj / "node_modules").mkdir(parents=True, exist_ok=True)
        (tbd_stubs_dir / "UIKit.tbd").write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            "targets:         [ arm64-ios, arm64e-ios ]\n"
            "install-name:    '/System/Library/Frameworks/UIKit.framework/UIKit'\n"
            "exports:\n"
            "  - targets:       [ arm64-ios, arm64e-ios ]\n"
            "    symbols:       [ _UIApplicationMain ]\n"
            "    objc-classes:  [ UIView, UIWindow ]\n"
            "...\n",
            encoding="utf-8",
        )
        (tbd_stubs_dir / "libSystem.B.dylib.tbd").write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            "targets:         [ arm64-ios, arm64e-ios ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "...\n",
            encoding="utf-8",
        )
        _, nx_rep, _ = run_xdev_json(
            xdev_bin,
            [
                "debug",
                "no-xcode",
                str(nx_proj),
                "--source",
                "local-update",
                "--ios-version",
                "27.0",
                "--build-id",
                "24A446",
                "--framework",
                "UIKit",
                "--json",
            ],
            env,
        )
        manifest = nx_rep.get("manifest", {})
        sysroot = Path(str(manifest.get("sysroot_dir", "")))
        xdg_projects = (root / "xdg-cache" / "xdev" / "projects").resolve()
        if (
            nx_rep.get("executed") is not True
            or manifest.get("sdk_mode") != "no_xcode_experimental"
            or xdg_projects not in sysroot.resolve().parents
            or (nx_proj / ".xdev").exists()
            or not (sysroot / "System" / "Library" / "Frameworks" / "UIKit.framework" / "UIKit.tbd").exists()
        ):
            raise AssertionError(f"unexpected no-xcode report: {nx_rep}")

        _, widget_err, _ = run_xdev_json(
            xdev_bin,
            ["debug", "no-xcode", str(nx_proj), "--feature", "widgets", "--json"],
            env,
            expect_ok=False,
        )
        if widget_err.get("code") != "stage_unimplemented":
            raise AssertionError(f"expected stage_unimplemented on widgets, got {widget_err}")
        return "no-xcode TBD v4 SafeOutputRoot linking + boundary enforcement verified"

    run_check(results, "gate_3", "tier1_fingerprint_invariance", check_tier1_fingerprint_invariance_and_invalidation)
    run_check(results, "gate_3", "release_ipa_and_get_task_allow", check_release_ipa_and_get_task_allow)
    run_check(results, "gate_3", "debug_lldb", check_debug_lldb)
    run_check(results, "gate_3", "debug_tailnet", check_debug_tailnet)
    run_check(results, "gate_3", "debug_symbolicate", check_debug_symbolicate)
    run_check(results, "gate_3", "debug_inspector_profile_network", check_debug_inspector_profile_network)
    run_check(results, "gate_3", "debug_no_xcode", check_debug_no_xcode)


def main() -> int:
    parser = argparse.ArgumentParser(
        prog="scripts/corpus-gates-2-3.sh",
        description="Run 100% hermetic offline Stage 6 Gates 2-3 qualification harness in an isolated TempDir.",
    )
    parser.add_argument("--xdev-bin", default="./target/debug/xdev", help="Path to xdev binary")
    parser.add_argument("--manifest", default="corpus/corpus.toml", help="Path to corpus.toml")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary to stdout")
    parser.add_argument("--report-json", default="", help="Write JSON summary report to this path")
    args = parser.parse_args()

    xdev_bin = Path(args.xdev_bin).expanduser().resolve()
    if not xdev_bin.is_file():
        raise SystemExit(f"xdev binary not found at {xdev_bin} (build it first or pass --xdev-bin)")
    manifest_path = Path(args.manifest).expanduser().resolve()
    if not manifest_path.is_file():
        raise SystemExit(f"corpus manifest not found at {manifest_path}")

    results: list[dict] = []
    start_all = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="xdev-gates-2-3-") as tmp_dir:
        tmp_root = Path(tmp_dir).resolve()
        env, ctx = setup_hermetic_env(tmp_root, manifest_path)
        run_gate2(xdev_bin, env, ctx, results)
        run_gate3(xdev_bin, env, ctx, results)

    failed = [r for r in results if r["status"] != "PASS"]
    passed = [r for r in results if r["status"] == "PASS"]
    summary = {
        "ok": len(failed) == 0,
        "harness": "gates_2_3_hermetic",
        "xdev_bin": str(xdev_bin),
        "manifest": str(manifest_path),
        "total_checks": len(results),
        "passed": len(passed),
        "failed": len(failed),
        "elapsed_ms": round((time.monotonic() - start_all) * 1000),
        "results": results,
    }

    if args.report_json:
        rp = Path(args.report_json)
        rp.parent.mkdir(parents=True, exist_ok=True)
        rp.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(f"{'Gate':<8} {'Check':<34} {'Status':<6} {'Elapsed':>8}  Detail")
        print("-" * 110)
        for r in results:
            print(
                f"{r['gate']:<8} {r['name'][:34]:<34} {r['status']:<6} {r['elapsed_ms']:>6}ms  {r['detail']}"
            )
        print(
            f"\nGates 2-3 Summary: {summary['passed']}/{summary['total_checks']} passed, "
            f"{summary['failed']} failed ({summary['elapsed_ms']}ms)"
        )
        for r in failed:
            print(f"FAIL {r['gate']}.{r['name']}: {r['detail']}", file=sys.stderr)

    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
PY
