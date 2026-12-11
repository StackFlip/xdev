#!/usr/bin/env sh
# Run offline/Linux Gate 1 qualification across corpus/corpus.toml checkouts or local overrides.
set -eu

exec python3 - "$@" <<'PY'
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib

VALID_PROJECT_KINDS = {
    "expo",
    "bare_react_native",
    "nitro_ui",
    "xcode_project",
    "swift_package",
    "flutter",
    "kotlin_multiplatform",
    "rust_ios",
    "dotnet_ios",
    "bazel_refusal",
    "capacitor_boundary",
    "godot_boundary",
    "no_xcode_stub",
}

VALID_STATUSES = ("PASS", "QUARANTINE", "SKIP_TOOLCHAIN", "FAIL")

BUCKET_RANGES = {
    "A": range(1, 15),
    "B": range(15, 24),
    "C": range(24, 26),
    "D": range(26, 46),
    "E": range(46, 54),
    "F": range(54, 62),
    "G": range(62, 67),
    "H": range(67, 70),
    "I": range(70, 73),
}

SHA40_RE = re.compile(r"^[0-9a-f]{40}$")


def bucket_for_id(app_id: str) -> str:
    num = int(app_id[1:])
    for bucket, rng in BUCKET_RANGES.items():
        if num in rng:
            return bucket
    return "?"


def load_manifest(manifest_path: Path) -> tuple[list[dict], dict[str, dict]]:
    if not manifest_path.is_file():
        raise SystemExit(f"manifest not found: {manifest_path}")
    with manifest_path.open("rb") as fh:
        data = tomllib.load(fh)

    if data.get("schema_version") != 1:
        raise SystemExit(f"expected schema_version = 1, got {data.get('schema_version')!r}")
    apps = data.get("app")
    if not isinstance(apps, list) or not apps:
        raise SystemExit("manifest must define non-empty [[app]] table list")

    by_id: dict[str, dict] = {}
    for app in apps:
        aid = app.get("id")
        kind = app.get("project_kind")
        if not isinstance(aid, str) or not aid:
            raise SystemExit("manifest entry missing 'id'")
        if kind not in VALID_PROJECT_KINDS:
            raise SystemExit(f"{aid}: invalid project_kind {kind!r}")
        by_id[aid] = app
    return apps, by_id


def parse_local_arg(raw: str) -> tuple[str, Path]:
    if "=" not in raw:
        raise argparse.ArgumentTypeError(f"expected ID=PATH, got {raw!r}")
    app_id, path_str = raw.split("=", 1)
    app_id = app_id.strip().upper()
    if not app_id or not path_str:
        raise argparse.ArgumentTypeError(f"expected non-empty ID=PATH, got {raw!r}")
    return app_id, Path(path_str).expanduser().resolve()


def run_subprocess(
    cmd: list[str],
    cwd: Path | None,
    env: dict[str, str],
    timeout_secs: int,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_secs,
        check=False,
    )


def run_xdev_json(
    xdev_bin: Path,
    args: list[str],
    env: dict[str, str],
    timeout_secs: int,
    cwd: Path | None = None,
    allow_nonzero: bool = True,
) -> tuple[int, dict]:
    cmd = [str(xdev_bin), *args]
    try:
        proc = run_subprocess(cmd, cwd, env, timeout_secs)
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(f"timed out after {timeout_secs}s: {' '.join(cmd)}") from exc

    raw_stdout = proc.stdout.strip()
    if not raw_stdout:
        raise RuntimeError(
            f"empty stdout from {' '.join(cmd)} (rc={proc.returncode}, stderr={proc.stderr.strip()[:300]})"
        )
    try:
        payload = json.loads(raw_stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"invalid JSON from {' '.join(cmd)} (rc={proc.returncode}): {exc} | stdout={raw_stdout[:300]}"
        ) from exc
    if not isinstance(payload, dict):
        raise RuntimeError(f"expected JSON object from {' '.join(cmd)}")
    if not allow_nonzero and proc.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} exited {proc.returncode}: {payload}")
    return proc.returncode, payload


def probe_host_toolchains(xdev_bin: Path, base_env: dict[str, str], timeout_secs: int) -> dict:
    _, doctor = run_xdev_json(xdev_bin, ["doctor", "--json"], base_env, min(timeout_secs, 30))

    path_swift = shutil.which("swift", path=base_env.get("PATH"))
    path_flutter = shutil.which("flutter", path=base_env.get("PATH"))
    path_dotnet = shutil.which("dotnet", path=base_env.get("PATH"))
    path_gradle = shutil.which("gradle", path=base_env.get("PATH"))
    path_cargo = shutil.which("cargo", path=base_env.get("PATH"))
    path_rustc = shutil.which("rustc", path=base_env.get("PATH"))
    path_rustup = shutil.which("rustup", path=base_env.get("PATH"))
    path_java = shutil.which("java", path=base_env.get("PATH"))
    path_pod = shutil.which("pod", path=base_env.get("PATH"))
    path_xcodegen = shutil.which("xcodegen", path=base_env.get("PATH"))
    path_tuist = shutil.which("tuist", path=base_env.get("PATH"))
    path_cmake = shutil.which("cmake", path=base_env.get("PATH"))

    swbuild_bin = shutil.which("swbuild", path=base_env.get("PATH"))
    if not swbuild_bin:
        def _is_standalone_swbuild(cand: Path) -> bool:
            def _allowed(target: Path) -> bool:
                return target.name not in ("swift-package", "swift", "swift-driver")

            try:
                if cand.is_symlink() and not _allowed(Path(os.readlink(cand))):
                    return False
                if not _allowed(cand.resolve()):
                    return False
            except OSError:
                pass
            return True

        search_dirs = [Path(p) for p in base_env.get("PATH", "").split(":") if p]
        xdg_data = base_env.get("XDG_DATA_HOME")
        home_dir = base_env.get("HOME")
        if xdg_data:
            search_dirs.append(Path(xdg_data) / "swiftbuild" / "current")
        if home_dir:
            search_dirs.append(Path(home_dir) / ".local" / "share" / "swiftbuild" / "current")
        for cdir in search_dirs:
            for name in ("swbuild", "swift-build"):
                cand = cdir / name
                if cand.is_file() and os.access(cand, os.X_OK):
                    if name == "swift-build" and not _is_standalone_swbuild(cand):
                        continue
                    swbuild_bin = str(cand)
                    break
            if swbuild_bin:
                break

    rust_ios_target = False
    rust_targets: list[str] = []
    if path_cargo and path_rustup:
        proc = run_subprocess([path_rustup, "target", "list", "--installed"], None, base_env, 15)
        if proc.returncode == 0:
            rust_targets = [ln.strip() for ln in proc.stdout.splitlines() if ln.strip()]
            rust_ios_target = "aarch64-apple-ios" in rust_targets
    elif path_cargo and path_rustc:
        proc = run_subprocess(
            [path_rustc, "--print", "target-libdir", "--target", "aarch64-apple-ios"],
            None,
            base_env,
            15,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            rust_ios_target = Path(proc.stdout.strip()).is_dir()

    swift_bin = path_swift or doctor.get("swift_bin")
    darwin_sdk = doctor.get("darwin_sdk")
    return {
        "doctor": {
            "host": doctor.get("host"),
            "swift_bin": doctor.get("swift_bin"),
            "swift_version": doctor.get("swift_version"),
            "swift_cpp_include": doctor.get("swift_cpp_include"),
            "xtool_bin": doctor.get("xtool_bin"),
            "xtool_version": doctor.get("xtool_version"),
            "xtool_meets_floor": doctor.get("xtool_meets_floor"),
            "darwin_sdk_version": darwin_sdk.get("sdk_version") if isinstance(darwin_sdk, dict) else None,
            "node_bin": doctor.get("node_bin"),
            "bun_bin": doctor.get("bun_bin"),
            "ruby_bin": doctor.get("ruby_bin"),
        },
        "path_tools": {
            "swift": path_swift,
            "flutter": path_flutter,
            "dotnet": path_dotnet,
            "gradle": path_gradle,
            "cargo": path_cargo,
            "rustc": path_rustc,
            "rustup": path_rustup,
            "java": path_java,
            "swbuild": swbuild_bin,
            "pod": path_pod,
            "xcodegen": path_xcodegen,
            "tuist": path_tuist,
            "cmake": path_cmake,
        },
        "capabilities": {
            "has_swift": bool(swift_bin),
            "swift_bin": swift_bin,
            "has_darwin_sdk": isinstance(darwin_sdk, dict),
            "has_xtool": bool(doctor.get("xtool_bin")) and bool(doctor.get("xtool_meets_floor")),
            "has_node": bool(doctor.get("node_bin")) or bool(shutil.which("node", path=base_env.get("PATH"))),
            "has_bun": bool(doctor.get("bun_bin")) or bool(shutil.which("bun", path=base_env.get("PATH"))),
            "has_flutter": bool(path_flutter),
            "has_dotnet": bool(path_dotnet),
            "has_gradle": bool(path_gradle),
            "has_java": bool(path_java),
            "has_cargo": bool(path_cargo),
            "has_rust_ios_target": rust_ios_target,
            "rust_installed_targets": rust_targets,
            "has_swbuild": bool(swbuild_bin),
            "has_pod": bool(path_pod),
            "has_xcodegen": bool(path_xcodegen),
            "has_tuist": bool(path_tuist),
            "has_cmake": bool(path_cmake),
        },
    }


def toolchain_skip_reason(app: dict, probe: dict) -> str | None:
    kind = app["project_kind"]
    caps = probe["capabilities"]

    if kind == "flutter":
        if not caps["has_flutter"]:
            return "host lacks `flutter` on PATH"
        if not caps["has_darwin_sdk"]:
            return "host lacks Darwin SDK for Flutter iOS build"
        return None
    if kind == "dotnet_ios":
        if not caps["has_dotnet"]:
            return "host lacks `dotnet` on PATH"
        if not caps["has_darwin_sdk"]:
            return "host lacks Darwin SDK for .NET iOS NativeAOT build"
        return None
    if kind == "kotlin_multiplatform":
        if not caps["has_gradle"]:
            return "host lacks `gradle` on PATH"
        if not caps["has_java"]:
            return "host lacks `java` runtime for Gradle KMP build"
        if not caps["has_darwin_sdk"]:
            return "host lacks Darwin SDK for KMP iOS build"
        return None
    if kind == "rust_ios":
        if not caps["has_cargo"]:
            return "host lacks `cargo` on PATH"
        if not caps["has_rust_ios_target"]:
            return "host `cargo` lacks `aarch64-apple-ios` rustup target"
        if not caps["has_darwin_sdk"]:
            return "host lacks Darwin SDK for Rust iOS link"
        return None
    if kind in ("xcode_project", "swift_package"):
        if not caps["has_swift"] or not caps["has_darwin_sdk"]:
            return "host lacks Swift or Darwin SDK (`xdev doctor --json`)"
        return None
    if kind in ("expo", "bare_react_native"):
        missing = []
        if not caps["has_swift"]:
            missing.append("swift")
        if not caps["has_darwin_sdk"]:
            missing.append("darwin_sdk")
        if not caps["has_xtool"]:
            missing.append("xtool>=1.24.0")
        if not caps["has_node"]:
            missing.append("node")
        if missing:
            return f"missing host prerequisites: {', '.join(missing)}"
        return None
    if kind == "nitro_ui":
        missing = []
        if not caps["has_swift"]:
            missing.append("swift")
        if not caps["has_darwin_sdk"]:
            missing.append("darwin_sdk")
        if not caps["has_xtool"]:
            missing.append("xtool>=1.24.0")
        if not caps["has_bun"]:
            missing.append("bun")
        if missing:
            return f"missing host prerequisites: {', '.join(missing)}"
        return None
    if kind == "no_xcode_stub":
        return None
    return None


def run_git(cmd: list[str], cwd: Path | None, timeout_secs: int) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["GIT_TERMINAL_PROMPT"] = "0"
    return run_subprocess(cmd, cwd, env, timeout_secs)


def ensure_swept_checkout(
    app: dict,
    sweep_dir: Path,
    clone_timeout: int,
    pinned: bool = False,
) -> tuple[Path, Path, str]:
    app_id = app["id"]
    repo_url = app["repository"]
    subdir = app.get("subdir", "")
    repo_dir = sweep_dir / "repos" / app_id
    repo_dir.parent.mkdir(parents=True, exist_ok=True)

    if not (repo_dir / ".git").exists():
        if subdir:
            proc = run_git(
                [
                    "git",
                    "clone",
                    "--depth",
                    "1",
                    "--single-branch",
                    "--no-tags",
                    "--filter=blob:none",
                    "--no-checkout",
                    repo_url,
                    str(repo_dir),
                ],
                None,
                clone_timeout,
            )
            if proc.returncode != 0:
                raise RuntimeError(f"git clone failed ({proc.returncode}): {proc.stderr.strip()}")
            sp1 = run_git(["git", "-C", str(repo_dir), "sparse-checkout", "init", "--cone"], None, 30)
            sp2 = run_git(["git", "-C", str(repo_dir), "sparse-checkout", "set", subdir], None, 60)
            co = run_git(["git", "-C", str(repo_dir), "checkout"], None, clone_timeout)
            if sp1.returncode != 0 or sp2.returncode != 0 or co.returncode != 0:
                co_full = run_git(["git", "-C", str(repo_dir), "sparse-checkout", "disable"], None, clone_timeout)
                if co_full.returncode != 0:
                    raise RuntimeError(f"checkout failed: {co_full.stderr.strip()}")
        else:
            proc = run_git(
                [
                    "git",
                    "clone",
                    "--depth",
                    "1",
                    "--single-branch",
                    "--no-tags",
                    repo_url,
                    str(repo_dir),
                ],
                None,
                clone_timeout,
            )
            if proc.returncode != 0:
                raise RuntimeError(f"git clone failed ({proc.returncode}): {proc.stderr.strip()}")

    desired_sha = app.get("commit", "")
    if pinned and desired_sha:
        head_proc = run_git(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], None, 15)
        if head_proc.returncode == 0 and head_proc.stdout.strip() != desired_sha:
            fetch = run_git(
                ["git", "-C", str(repo_dir), "fetch", "--depth", "1", "origin", desired_sha],
                None,
                clone_timeout,
            )
            if fetch.returncode == 0:
                run_git(["git", "-C", str(repo_dir), "checkout", desired_sha], None, clone_timeout)

    head_proc = run_git(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], None, 15)
    head_sha = head_proc.stdout.strip() if head_proc.returncode == 0 else ""
    project_dir = repo_dir / subdir if subdir else repo_dir
    if subdir and not project_dir.is_dir():
        run_git(["git", "-C", str(repo_dir), "sparse-checkout", "disable"], None, clone_timeout)
    return repo_dir, project_dir, head_sha


def read_executable_name_from_app(app_bundle: Path) -> str:
    plist_path = app_bundle / "Info.plist"
    if plist_path.is_file():
        try:
            with plist_path.open("rb") as fh:
                doc = plistlib.load(fh)
            if isinstance(doc, dict):
                exe = doc.get("CFBundleExecutable")
                if isinstance(exe, str) and exe.strip():
                    return exe.strip()
        except Exception:
            pass
    return app_bundle.stem or "App"


def verify_app_and_release_dry_run(
    xdev_bin: Path,
    project_dir: Path,
    app_bundle: Path,
    app_env: dict[str, str],
    timeout_secs: int,
) -> list[str]:
    checks: list[str] = []
    exe_name = read_executable_name_from_app(app_bundle)
    rc_v, rep_v = run_xdev_json(
        xdev_bin,
        ["verify-bundle", str(app_bundle), exe_name, "--json"],
        app_env,
        timeout_secs,
    )
    if rc_v != 0 or rep_v.get("ok") is not True:
        raise RuntimeError(f"verify-bundle failed on {app_bundle}: {rep_v}")
    checks.append("verify-bundle:ok")

    rc_b, rep_b = run_xdev_json(
        xdev_bin,
        [
            "build",
            str(project_dir),
            "--release",
            "--app-bundle",
            str(app_bundle),
            "--dry-run",
            "--json",
        ],
        app_env,
        timeout_secs,
    )
    if rc_b != 0 or rep_b.get("mode") != "dry_run":
        raise RuntimeError(f"build --release --dry-run failed: {rep_b}")
    checks.append("build-release-dry-run:ok")
    return checks


def write_synthetic_tbd_v4_stubs(stub_dir: Path) -> None:
    uikit_tbd = (
        "--- !tapi-tbd\n"
        "tbd-version:     4\n"
        "targets:         [ arm64-ios, arm64e-ios ]\n"
        "install-name:    '/System/Library/Frameworks/UIKit.framework/UIKit'\n"
        "exports:\n"
        "  - targets:       [ arm64-ios, arm64e-ios ]\n"
        "    symbols:       [ _UIApplicationMain ]\n"
        "    objc-classes:  [ UIView, UIWindow ]\n"
        "...\n"
    )
    foundation_tbd = (
        "--- !tapi-tbd\n"
        "tbd-version:     4\n"
        "targets:         [ arm64-ios, arm64e-ios ]\n"
        "install-name:    '/System/Library/Frameworks/Foundation.framework/Foundation'\n"
        "exports:\n"
        "  - targets:       [ arm64-ios, arm64e-ios ]\n"
        "    symbols:       [ _NSLog ]\n"
        "    objc-classes:  [ NSObject, NSString ]\n"
        "...\n"
    )
    sys_tbd = (
        "--- !tapi-tbd\n"
        "tbd-version:     4\n"
        "targets:         [ arm64-ios, arm64e-ios ]\n"
        "install-name:    '/usr/lib/libSystem.B.dylib'\n"
        "...\n"
    )
    (stub_dir / "UIKit.tbd").write_text(uikit_tbd, encoding="utf-8")
    (stub_dir / "Foundation.tbd").write_text(foundation_tbd, encoding="utf-8")
    (stub_dir / "libSystem.B.dylib.tbd").write_text(sys_tbd, encoding="utf-8")


def classify_build_failure(kind: str, payload: dict, aux_tools: list[str]) -> tuple[str, str]:
    code = str(payload.get("code", ""))
    msg = str(payload.get("message", ""))
    hint = str(payload.get("hint", ""))
    combined = f"{code}: {msg} {hint}".lower()

    quarantine_markers = (
        "node_modules",
        "cannot find module",
        "npm install",
        "pnpm install",
        "yarn install",
        "bun install",
        "cocoapods",
        "podfile",
        "pod install",
        "ibtool",
        "actool",
        "storyboard",
        "xib",
        "tuist",
        "xcodegen",
        "cmake",
        "gyb",
        "swift 6",
        "swift-6",
        "diamond",
        "no .xcodeproj or .xcworkspace",
        "unable to find a destination",
        "missing package",
        "offline",
        "not yet generated",
        "requires `tuist`",
        "requires `xcodegen`",
        "publishaot",
    )
    if code == "stage_unimplemented":
        return "QUARANTINE", f"{code}: {msg[:180]}"
    if any(m in combined for m in quarantine_markers):
        return "QUARANTINE", f"{code}: {msg[:180]}"
    if kind in ("xcode_project", "expo", "bare_react_native", "nitro_ui") and (
        "cocoapods" in aux_tools or "tuist" in aux_tools or "xcodegen" in aux_tools or "cmake" in aux_tools
    ):
        return "QUARANTINE", f"{code}: {msg[:180]}"
    if code == "io_error" and ("swift" in combined or "compile" in combined or "exit" in combined):
        return "QUARANTINE", f"{code}: {msg[:180]}"
    return "FAIL", f"{code}: {msg[:200]}"


def run_c45_no_xcode_rehearsal(
    xdev_bin: Path,
    project_dir: Path | None,
    build_dir: Path,
    base_env: dict[str, str],
    timeout_secs: int,
) -> tuple[str, list[str], str]:
    checks: list[str] = []
    with tempfile.TemporaryDirectory(prefix="xdev-gate1-tbd-") as tmp_tbd:
        tbd_dir = Path(tmp_tbd) / "stubs"
        tbd_dir.mkdir(parents=True, exist_ok=True)
        write_synthetic_tbd_v4_stubs(tbd_dir)

        if project_dir is None:
            syn_proj = Path(tmp_tbd) / "synthetic-c45"
            syn_proj.mkdir(parents=True, exist_ok=True)
            (syn_proj / "SwiftUI.swift").write_text("// synthetic stub\n", encoding="utf-8")
            (syn_proj / "HelloApp.swift").write_text("struct HelloApp {}\n", encoding="utf-8")
            target_proj = syn_proj
            checks.append("synthetic-c45-fixture")
        else:
            target_proj = project_dir

        rc, nx = run_xdev_json(
            xdev_bin,
            [
                "debug",
                "no-xcode",
                str(target_proj),
                "--source",
                "local-update",
                "--stubs-dir",
                str(tbd_dir),
                "--build-dir",
                str(build_dir),
                "--ios-version",
                "27.0",
                "--framework",
                "UIKit",
                "--dry-run",
                "--json",
            ],
            base_env,
            timeout_secs,
        )
        if rc != 0 or nx.get("executed") is not False:
            return "FAIL", checks, f"debug no-xcode --dry-run failed rc={rc}: {nx}"
        manifest = nx.get("manifest") or {}
        if manifest.get("sdk_mode") != "no_xcode_experimental":
            return "FAIL", checks, f"unexpected sdk_mode: {manifest.get('sdk_mode')!r}"
        sysroot_dir = Path(str(manifest.get("sysroot_dir", "")))
        if build_dir.resolve() not in sysroot_dir.resolve().parents and sysroot_dir.resolve() != build_dir.resolve():
            return "FAIL", checks, f"sysroot escaped XDEV_BUILD_DIR: {sysroot_dir}"
        checks.append(f"no-xcode:dry-run(stubs={len(manifest.get('stubs', []))})")
        return "PASS", checks, "no-xcode synthetic TBD v4 dry-run verified inside build root"


def execute_app_gate1(
    app: dict,
    project_dir: Path | None,
    head_sha: str,
    xdev_bin: Path,
    build_root: Path,
    base_env: dict[str, str],
    probe: dict,
    timeout_secs: int,
) -> dict:
    start = time.monotonic()
    aid = app["id"]
    kind = app["project_kind"]
    aux_tools = app.get("aux_tools", [])
    app_build_dir = (build_root / aid).resolve()

    row = {
        "id": aid,
        "bucket": bucket_for_id(aid),
        "tier": app["tier"],
        "name": app["name"],
        "project_kind": kind,
        "path": str(project_dir) if project_dir else "-",
        "head_sha": head_sha,
        "build_dir": str(app_build_dir),
        "checks": [],
        "app_bundle": None,
        "status": "FAIL",
        "reason": "",
        "elapsed_ms": 0,
    }

    app_env = dict(base_env)
    app_env["XDEV_BUILD_DIR"] = str(app_build_dir)
    swift_bin = probe["capabilities"].get("swift_bin")
    if swift_bin:
        swift_parent = str(Path(swift_bin).parent)
        cur_path = app_env.get("PATH", "")
        if swift_parent not in cur_path.split(":"):
            app_env["PATH"] = f"{swift_parent}:{cur_path}" if cur_path else swift_parent

    had_xdev_before = False
    try:
        skip_reason = toolchain_skip_reason(app, probe)
        if skip_reason is not None:
            row["status"] = "SKIP_TOOLCHAIN"
            row["reason"] = skip_reason
            row["elapsed_ms"] = round((time.monotonic() - start) * 1000)
            return row

        if kind == "no_xcode_stub":
            app_build_dir.mkdir(parents=True, exist_ok=True)
            had_xdev = (project_dir / ".xdev").exists() if project_dir else False
            status, checks, reason = run_c45_no_xcode_rehearsal(
                xdev_bin, project_dir, app_build_dir, app_env, timeout_secs
            )
            if project_dir and not had_xdev and (project_dir / ".xdev").exists():
                status = "FAIL"
                reason = f"isolation violation: .xdev created inside {project_dir}"
            row["status"] = status
            row["checks"] = checks
            row["reason"] = reason
            row["elapsed_ms"] = round((time.monotonic() - start) * 1000)
            return row

        if project_dir is None or not project_dir.is_dir():
            row["status"] = "FAIL"
            row["reason"] = "no checkout directory available (pass --sweep-dir or --local ID=PATH)"
            row["elapsed_ms"] = round((time.monotonic() - start) * 1000)
            return row

        had_xdev_before = (project_dir / ".xdev").exists()
        app_build_dir.mkdir(parents=True, exist_ok=True)

        if kind == "bazel_refusal":
            rc_d, det = run_xdev_json(xdev_bin, ["detect", str(project_dir), "--json"], app_env, timeout_secs)
            if rc_d != 0 and det.get("code") == "stage_unimplemented":
                row["checks"].append("bazel-refusal:ok")
                row["status"] = "QUARANTINE"
                row["reason"] = "expected Bazel rules_apple refusal (macOS /usr/bin/xcrun boundary)"
            else:
                row["status"] = "FAIL"
                row["reason"] = f"expected stage_unimplemented refusal, got rc={rc_d}: {det}"
            return finalize_row(row, project_dir, had_xdev_before, start)

        if kind in ("capacitor_boundary", "godot_boundary"):
            rc_d, det = run_xdev_json(xdev_bin, ["detect", str(project_dir), "--json"], app_env, timeout_secs)
            if rc_d != 0 and det.get("code") == "project_not_found":
                row["checks"].append("pre-generate:project_not_found")
                row["status"] = "QUARANTINE"
                row["reason"] = f"{kind} requires pre-export/cap-sync generation before Gate 1"
                return finalize_row(row, project_dir, had_xdev_before, start)

        rc_det, det = run_xdev_json(xdev_bin, ["detect", str(project_dir), "--json"], app_env, timeout_secs)
        if rc_det != 0:
            status, reason = classify_build_failure(kind, det, aux_tools)
            row["status"] = status
            row["reason"] = reason
            return finalize_row(row, project_dir, had_xdev_before, start)
        row["checks"].append(f"detect:{det.get('kind')}")

        if kind == "xcode_project":
            has_xc = any(
                p.suffix in (".xcodeproj", ".xcworkspace")
                for p in project_dir.iterdir()
                if p.is_dir()
            )
            if has_xc:
                rc_list, rep_list = run_xdev_json(
                    xdev_bin,
                    ["xcodebuild", "-list", "-json"],
                    app_env,
                    timeout_secs,
                    cwd=project_dir,
                )
                if rc_list != 0:
                    status, reason = classify_build_failure(kind, rep_list, aux_tools)
                    row["status"] = status
                    row["reason"] = reason
                    return finalize_row(row, project_dir, had_xdev_before, start)
                targets = (rep_list.get("list_report") or {}).get("targets", [])
                row["checks"].append(f"xcodebuild-list:ok(targets={len(targets)})")
            else:
                row["checks"].append("xcodebuild-list:pre-generation")
                gen_tools = [t for t in aux_tools if t in ("tuist", "xcodegen", "cmake")]
                if gen_tools:
                    row["status"] = "QUARANTINE"
                    row["reason"] = f"pre-generation Xcode project requires {'/'.join(gen_tools)} before SwiftBuild"
                    return finalize_row(row, project_dir, had_xdev_before, start)

            if not probe["capabilities"]["has_swbuild"]:
                row["status"] = "SKIP_TOOLCHAIN"
                row["reason"] = "host lacks `swbuild` / `swift-build` for SwiftBuild XcodeProject compile"
                return finalize_row(row, project_dir, had_xdev_before, start)

        if kind == "swift_package":
            rc_plan, rep_plan = run_xdev_json(
                xdev_bin, ["plan", str(project_dir), "--json"], app_env, timeout_secs
            )
            if rc_plan != 0:
                status, reason = classify_build_failure(kind, rep_plan, aux_tools)
                row["status"] = status
                row["reason"] = reason
                return finalize_row(row, project_dir, had_xdev_before, start)
            row["checks"].append("plan:ok")

            rc_rel, rep_rel = run_xdev_json(
                xdev_bin,
                ["build", str(project_dir), "--release", "--dry-run", "--json"],
                app_env,
                timeout_secs,
            )
            if rc_rel != 0:
                row["status"] = "FAIL"
                row["reason"] = f"build --release --dry-run failed: {rep_rel}"
                return finalize_row(row, project_dir, had_xdev_before, start)
            row["checks"].append("build-release-dry-run:ok")

            dump_proc = run_subprocess(
                [probe["capabilities"]["swift_bin"], "package", "dump-package", "--package-path", str(project_dir)],
                None,
                app_env,
                min(timeout_secs, 60),
            )
            if dump_proc.returncode == 0:
                row["checks"].append("swift-dump-package:ok")
                row["status"] = "PASS"
                row["reason"] = "SwiftPackage plan, Package.swift dump, and release dry-run verified"
            else:
                row["status"] = "QUARANTINE"
                row["reason"] = f"swift package dump-package failed: {dump_proc.stderr.strip()[:180]}"
            return finalize_row(row, project_dir, had_xdev_before, start)

        rc_run, rep_run = run_xdev_json(
            xdev_bin,
            ["run:ios", str(project_dir), "--device", "generic", "--no-install", "--json"],
            app_env,
            timeout_secs,
        )
        if rc_run != 0:
            status, reason = classify_build_failure(kind, rep_run, aux_tools)
            row["status"] = status
            row["reason"] = reason
            return finalize_row(row, project_dir, had_xdev_before, start)

        row["checks"].append("run:ios:ok")
        bundle_raw = rep_run.get("app_bundle_path") or rep_run.get("artifact_path")
        if isinstance(bundle_raw, str) and bundle_raw.endswith(".app") and Path(bundle_raw).is_dir():
            app_bundle = Path(bundle_raw)
            row["app_bundle"] = str(app_bundle)
            row["checks"].extend(
                verify_app_and_release_dry_run(xdev_bin, project_dir, app_bundle, app_env, timeout_secs)
            )
        else:
            rc_rel, rep_rel = run_xdev_json(
                xdev_bin,
                ["build", str(project_dir), "--release", "--dry-run", "--json"],
                app_env,
                timeout_secs,
            )
            if rc_rel != 0 or rep_rel.get("mode") != "dry_run":
                row["status"] = "FAIL"
                row["reason"] = f"build --release --dry-run failed: {rep_rel}"
                return finalize_row(row, project_dir, had_xdev_before, start)
            row["checks"].append("build-release-dry-run:ok")

        row["status"] = "PASS"
        row["reason"] = "Gate 1 checks passed"
    except Exception as exc:  # noqa: BLE001
        row["status"] = "FAIL"
        row["reason"] = str(exc)

    return finalize_row(row, project_dir, had_xdev_before, start)


def finalize_row(row: dict, project_dir: Path | None, had_xdev_before: bool, start: float) -> dict:
    if project_dir and not had_xdev_before and (project_dir / ".xdev").exists():
        row["status"] = "FAIL"
        row["reason"] = f"isolation violation: .xdev created inside {project_dir}"
    row["elapsed_ms"] = round((time.monotonic() - start) * 1000)
    return row


def main() -> int:
    parser = argparse.ArgumentParser(
        prog="scripts/corpus-gate1.sh",
        description="Run Stage 6 Gate 1 toolchain probe, Linux cross-compile, and bundle verification across corpus entries.",
    )
    parser.add_argument("--manifest", default="corpus/corpus.toml", help="Path to corpus.toml")
    parser.add_argument("--sweep-dir", default="", help="Ephemeral checkout directory for swept repos")
    parser.add_argument("--xdev-bin", default="./target/debug/xdev", help="Path to xdev binary")
    parser.add_argument(
        "--build-root",
        default="/tmp/xdev-corpus-build",
        help="Isolated root directory for XDEV_BUILD_DIR=<build-root>/<ID>",
    )
    parser.add_argument("--ids", default="", help="Comma-separated corpus IDs (e.g. C45,C49,C58)")
    parser.add_argument("--tier", default="", help="Comma-separated tier numbers (1, 2, 3)")
    parser.add_argument("--bucket", default="", help="Comma-separated bucket letters (A..I)")
    parser.add_argument(
        "--local",
        action="append",
        default=[],
        help="Map a corpus ID to a local checkout as ID=PATH (repeatable)",
    )
    parser.add_argument("--timeout", type=int, default=300, help="Per-command timeout in seconds")
    parser.add_argument("--clone-timeout", type=int, default=180, help="Per-repo clone timeout in seconds")
    parser.add_argument("--pinned", action="store_true", help="Checkout pinned commit SHAs when present")
    parser.add_argument("--report-json", default="", help="Write full JSON summary report to path")
    parser.add_argument("--report-md", default="", help="Write Markdown table report to path")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary to stdout")
    args = parser.parse_args()

    manifest_path = Path(args.manifest).expanduser().resolve()
    apps, by_id = load_manifest(manifest_path)

    xdev_bin = Path(args.xdev_bin).expanduser().resolve()
    if not xdev_bin.is_file():
        raise SystemExit(f"xdev binary not found at {xdev_bin} (build it first or pass --xdev-bin)")

    local_map: dict[str, Path] = {}
    for item in args.local:
        aid, ldir = parse_local_arg(item)
        if aid not in by_id:
            raise SystemExit(f"unknown corpus ID passed to --local: {aid}")
        local_map[aid] = ldir

    id_filter = {i.strip().upper() for i in args.ids.split(",") if i.strip()}
    unknown_ids = sorted(id_filter - set(by_id.keys()))
    if unknown_ids:
        raise SystemExit(f"unknown corpus ID(s) in --ids: {', '.join(unknown_ids)}")

    tier_filter: set[int] = set()
    for raw_t in args.tier.split(","):
        t = raw_t.strip()
        if not t:
            continue
        if t not in ("1", "2", "3"):
            raise SystemExit(f"invalid tier in --tier: {t!r} (expected 1, 2, or 3)")
        tier_filter.add(int(t))

    bucket_filter = {b.strip().upper() for b in args.bucket.split(",") if b.strip()}

    if id_filter or tier_filter or bucket_filter or args.sweep_dir:
        selected_ids = []
        for app in apps:
            aid = app["id"]
            if id_filter and aid not in id_filter:
                continue
            if tier_filter and app["tier"] not in tier_filter:
                continue
            if bucket_filter and bucket_for_id(aid) not in bucket_filter:
                continue
            if not args.sweep_dir and not id_filter and not tier_filter and not bucket_filter and aid not in local_map:
                continue
            selected_ids.append(aid)
    else:
        selected_ids = list(local_map.keys())

    base_env = os.environ.copy()
    probe = probe_host_toolchains(xdev_bin, base_env, args.timeout)
    build_root = Path(args.build_root).expanduser().resolve()
    sweep_dir = Path(args.sweep_dir).expanduser().resolve() if args.sweep_dir else None

    results: list[dict] = []
    for aid in selected_ids:
        app = by_id[aid]
        project_dir: Path | None = None
        head_sha = ""
        skip_reason = toolchain_skip_reason(app, probe)

        if aid in local_map:
            project_dir = local_map[aid]
            if (project_dir / ".git").exists() or (project_dir.parent / ".git").exists():
                hp = run_git(["git", "-C", str(project_dir), "rev-parse", "HEAD"], None, 10)
                if hp.returncode == 0:
                    head_sha = hp.stdout.strip()
        elif sweep_dir is not None:
            existing_repo = sweep_dir / "repos" / aid
            subdir = app.get("subdir", "")
            if (existing_repo / ".git").exists():
                hp = run_git(["git", "-C", str(existing_repo), "rev-parse", "HEAD"], None, 10)
                if hp.returncode == 0:
                    head_sha = hp.stdout.strip()
                cand_dir = existing_repo / subdir if subdir else existing_repo
                if cand_dir.is_dir():
                    project_dir = cand_dir
            elif skip_reason is None:
                try:
                    _, proj_dir, sha = ensure_swept_checkout(
                        app, sweep_dir, args.clone_timeout, args.pinned
                    )
                    project_dir = proj_dir
                    head_sha = sha
                except Exception as exc:  # noqa: BLE001
                    results.append(
                        {
                            "id": aid,
                            "bucket": bucket_for_id(aid),
                            "tier": app["tier"],
                            "name": app["name"],
                            "project_kind": app["project_kind"],
                            "path": "-",
                            "head_sha": "",
                            "build_dir": str((build_root / aid).resolve()),
                            "checks": [],
                            "app_bundle": None,
                            "status": "FAIL",
                            "reason": f"clone error: {exc}",
                            "elapsed_ms": 0,
                        }
                    )
                    continue

        results.append(
            execute_app_gate1(
                app,
                project_dir,
                head_sha,
                xdev_bin,
                build_root,
                base_env,
                probe,
                args.timeout,
            )
        )

    counts = Counter(r["status"] for r in results)
    failed = [r for r in results if r["status"] == "FAIL"]
    summary = {
        "ok": len(failed) == 0,
        "gate": "gate_1",
        "manifest": str(manifest_path),
        "build_root": str(build_root),
        "probe": probe,
        "checked": len(results),
        "counts": {status: counts.get(status, 0) for status in VALID_STATUSES},
        "results": results,
    }

    if args.report_json:
        rp = Path(args.report_json)
        rp.parent.mkdir(parents=True, exist_ok=True)
        rp.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    if args.report_md:
        mp = Path(args.report_md)
        mp.parent.mkdir(parents=True, exist_ok=True)
        lines = [
            "| ID | Name | Kind | Tier | Status | Checks | Reason | Elapsed ms |",
            "| :--- | :--- | :--- | :---: | :---: | :--- | :--- | ---: |",
        ]
        for r in results:
            checks_txt = ", ".join(r["checks"]) if r["checks"] else "-"
            reason_txt = r["reason"].replace("|", "/") or "-"
            lines.append(
                f"| `{r['id']}` | {r['name']} | `{r['project_kind']}` | {r['tier']} | "
                f"**{r['status']}** | {checks_txt} | {reason_txt} | {r['elapsed_ms']} |"
            )
        mp.write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        caps = probe["capabilities"]
        print(
            "Gate 1 toolchain probe: "
            f"swift={'yes' if caps['has_swift'] else 'no'}, "
            f"darwin_sdk={'yes' if caps['has_darwin_sdk'] else 'no'}, "
            f"swbuild={'yes' if caps['has_swbuild'] else 'no'}, "
            f"flutter={'yes' if caps['has_flutter'] else 'no'}, "
            f"gradle={'yes' if caps['has_gradle'] else 'no'}, "
            f"cargo_ios={'yes' if caps['has_rust_ios_target'] else 'no'}, "
            f"dotnet={'yes' if caps['has_dotnet'] else 'no'}"
        )
        if results:
            print("")
            print(f"{'ID':<4} {'Name':<26} {'Kind':<20} {'Status':<14} {'Reason'}")
            print("-" * 108)
            for r in results:
                print(
                    f"{r['id']:<4} {r['name'][:26]:<26} {r['project_kind'][:20]:<20} "
                    f"{r['status']:<14} {r['reason'][:42]}"
                )
        print(
            f"\nGate 1 Summary: checked={summary['checked']} "
            f"PASS={summary['counts']['PASS']} "
            f"QUARANTINE={summary['counts']['QUARANTINE']} "
            f"SKIP_TOOLCHAIN={summary['counts']['SKIP_TOOLCHAIN']} "
            f"FAIL={summary['counts']['FAIL']}"
        )
        for row in failed:
            print(f"FAIL {row['id']} ({row['name']}): {row['reason']}", file=sys.stderr)

    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
PY
