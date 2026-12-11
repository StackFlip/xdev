#!/usr/bin/env sh
# Validate corpus/corpus.toml invariants and run offline Gate 0 checks on local checkouts.
set -eu

exec python3 - "$@" <<'PY'
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
import tomllib
from collections import Counter
from pathlib import Path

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

VALID_GATE0_MODES = {
    "pass",
    "no_xcode_direct",
    "expected_refusal",
    "pre_generate_not_found",
}

VALID_EXPECTED_GATES = {"gate_0", "gate_1", "gate_2", "gate_3"}

EXPECTED_TIER_COUNTS = {1: 12, 2: 36, 3: 24}


def validate_manifest(manifest_path: Path) -> dict[str, dict]:
    if not manifest_path.is_file():
        raise ValueError(f"manifest not found: {manifest_path}")
    with manifest_path.open("rb") as fh:
        data = tomllib.load(fh)

    if data.get("schema_version") != 1:
        raise ValueError(f"expected schema_version = 1, got {data.get('schema_version')!r}")

    apps = data.get("app")
    if not isinstance(apps, list):
        raise ValueError("manifest must define [[app]] array of tables")

    if len(apps) != 72:
        raise ValueError(f"expected exactly 72 corpus apps, found {len(apps)}")

    by_id: dict[str, dict] = {}
    seen_targets: set[tuple[str, str]] = set()
    tiers: Counter[int] = Counter()

    for idx, app in enumerate(apps, start=1):
        if not isinstance(app, dict):
            raise ValueError(f"app entry #{idx} is not a table")
        app_id = app.get("id")
        if not isinstance(app_id, str) or not app_id:
            raise ValueError(f"app entry #{idx} missing string 'id'")
        if app_id in by_id:
            raise ValueError(f"duplicate app id: {app_id}")

        for req_str in ("name", "repository", "license"):
            val = app.get(req_str)
            if not isinstance(val, str) or not val.strip():
                raise ValueError(f"{app_id}: missing non-empty '{req_str}'")

        subdir = app.get("subdir", "")
        if not isinstance(subdir, str):
            raise ValueError(f"{app_id}: 'subdir' must be a string")

        target_key = (app["repository"], subdir)
        if target_key in seen_targets:
            raise ValueError(f"{app_id}: duplicate (repository, subdir) pair {target_key}")
        seen_targets.add(target_key)

        kind = app.get("project_kind")
        if kind not in VALID_PROJECT_KINDS:
            raise ValueError(f"{app_id}: invalid project_kind {kind!r}")

        gate0 = app.get("expected_gate0")
        if gate0 not in VALID_GATE0_MODES:
            raise ValueError(f"{app_id}: invalid expected_gate0 {gate0!r}")

        exp_gate = app.get("expected_gate")
        if exp_gate not in VALID_EXPECTED_GATES:
            raise ValueError(f"{app_id}: invalid expected_gate {exp_gate!r}")

        tier = app.get("tier")
        if tier not in (1, 2, 3):
            raise ValueError(f"{app_id}: invalid tier {tier!r}")
        tiers[tier] += 1

        aux_tools = app.get("aux_tools")
        os_targets = app.get("os_targets")
        if not isinstance(aux_tools, list) or not all(isinstance(x, str) for x in aux_tools):
            raise ValueError(f"{app_id}: aux_tools must be a list of strings")
        if not isinstance(os_targets, list) or not os_targets or not all(isinstance(x, str) for x in os_targets):
            raise ValueError(f"{app_id}: os_targets must be a non-empty list of strings")

        by_id[app_id] = app

    expected_ids = {f"C{i:02d}" for i in range(1, 73)}
    if set(by_id.keys()) != expected_ids:
        missing = sorted(expected_ids - set(by_id.keys()))
        extra = sorted(set(by_id.keys()) - expected_ids)
        raise ValueError(f"ID mismatch (missing={missing}, extra={extra})")

    if dict(tiers) != EXPECTED_TIER_COUNTS:
        raise ValueError(f"expected tier counts {EXPECTED_TIER_COUNTS}, got {dict(tiers)}")

    return by_id


def run_xdev_json(xdev_bin: Path, args: list[str], timeout_secs: int) -> tuple[int, dict]:
    cmd = [str(xdev_bin), *args]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(f"command timed out after {timeout_secs}s: {' '.join(cmd)}") from exc

    raw_stdout = proc.stdout.strip()
    if not raw_stdout:
        raise RuntimeError(
            f"empty stdout from {' '.join(cmd)} (rc={proc.returncode}, stderr={proc.stderr.strip()})"
        )
    try:
        payload = json.loads(raw_stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"invalid JSON from {' '.join(cmd)} (rc={proc.returncode}): {exc}\nstdout={raw_stdout[:400]}"
        ) from exc
    if not isinstance(payload, dict):
        raise RuntimeError(f"expected JSON object from {' '.join(cmd)}")
    return proc.returncode, payload


def check_local_app(
    app: dict,
    local_dir: Path,
    xdev_bin: Path,
    timeout_secs: int,
) -> dict:
    start = time.monotonic()
    app_id = app["id"]
    name = app["name"]
    expected_kind = app["project_kind"]
    mode = app["expected_gate0"]

    result = {
        "id": app_id,
        "name": name,
        "path": str(local_dir),
        "expected_kind": expected_kind,
        "expected_gate0": mode,
        "detected_kind": "-",
        "files_hashed": "-",
        "fingerprint": "-",
        "plan": "-",
        "status": "FAIL",
        "elapsed_ms": 0,
        "error": None,
    }

    try:
        if not local_dir.is_dir():
            raise RuntimeError(f"local directory does not exist: {local_dir}")

        had_xdev_before = (local_dir / ".xdev").exists()

        if mode == "pass":
            rc, det = run_xdev_json(xdev_bin, ["detect", str(local_dir), "--json"], timeout_secs)
            if rc != 0:
                raise RuntimeError(f"detect failed rc={rc}: {det}")
            det_kind = det.get("kind")
            result["detected_kind"] = str(det_kind)
            if det_kind != expected_kind:
                raise RuntimeError(f"expected kind {expected_kind!r}, got {det_kind!r}")

            rc1, fp1 = run_xdev_json(xdev_bin, ["fingerprint", str(local_dir), "--json"], timeout_secs)
            rc2, fp2 = run_xdev_json(xdev_bin, ["fingerprint", str(local_dir), "--json"], timeout_secs)
            if rc1 != 0 or rc2 != 0:
                raise RuntimeError(f"fingerprint failed rc=({rc1}, {rc2})")
            files_hashed = fp1.get("files_hashed")
            sha1 = fp1.get("sha256")
            sha2 = fp2.get("sha256")
            if not isinstance(files_hashed, int) or files_hashed <= 0:
                raise RuntimeError(f"expected files_hashed > 0, got {files_hashed!r}")
            if not isinstance(sha1, str) or len(sha1) != 64 or sha1 != sha2:
                raise RuntimeError(f"fingerprint non-deterministic or invalid: {sha1!r} vs {sha2!r}")
            result["files_hashed"] = files_hashed
            result["fingerprint"] = sha1[:12]

            rc_plan, plan = run_xdev_json(xdev_bin, ["plan", str(local_dir), "--json"], timeout_secs)
            if rc_plan != 0:
                raise RuntimeError(f"plan failed rc={rc_plan}: {plan}")
            plan_kind = plan.get("project", {}).get("kind")
            plan_sha = plan.get("fingerprint", {}).get("sha256")
            if plan_kind != expected_kind:
                raise RuntimeError(f"plan project.kind mismatch: expected {expected_kind!r}, got {plan_kind!r}")
            if plan_sha != sha1:
                raise RuntimeError(f"plan fingerprint.sha256 {plan_sha!r} != {sha1!r}")
            result["plan"] = "ok"
            result["status"] = "PASS"

        elif mode == "expected_refusal":
            rc, det = run_xdev_json(xdev_bin, ["detect", str(local_dir), "--json"], timeout_secs)
            code = det.get("code")
            result["detected_kind"] = f"refusal:{code}"
            if rc == 0 or code != "stage_unimplemented":
                raise RuntimeError(f"expected non-zero stage_unimplemented, got rc={rc} payload={det}")
            result["plan"] = "refusal-ok"
            result["status"] = "PASS"

        elif mode == "pre_generate_not_found":
            rc, det = run_xdev_json(xdev_bin, ["detect", str(local_dir), "--json"], timeout_secs)
            code = det.get("code")
            result["detected_kind"] = f"pre-gen:{code}"
            if rc == 0 or code != "project_not_found":
                raise RuntimeError(f"expected non-zero project_not_found, got rc={rc} payload={det}")
            result["plan"] = "pre-gen-ok"
            result["status"] = "PASS"

        elif mode == "no_xcode_direct":
            for req in ("SwiftUI.swift", "HelloApp.swift"):
                if not (local_dir / req).is_file():
                    raise RuntimeError(f"missing expected stub source {req} in {local_dir}")
            rc, det = run_xdev_json(xdev_bin, ["detect", str(local_dir), "--json"], timeout_secs)
            det_code = det.get("code")
            if rc == 0 or det_code != "project_not_found":
                raise RuntimeError(f"expected detect project_not_found for no-xcode stub, got rc={rc} {det}")
            result["detected_kind"] = "no_xcode_stub"

            with tempfile.TemporaryDirectory(prefix="xdev-gate0-nox-") as tmp_build:
                nx_rc, nx = run_xdev_json(
                    xdev_bin,
                    [
                        "debug",
                        "no-xcode",
                        str(local_dir),
                        "--dry-run",
                        "--build-dir",
                        tmp_build,
                        "--json",
                    ],
                    timeout_secs,
                )
            if nx_rc == 0:
                if nx.get("executed") is not False:
                    raise RuntimeError(f"expected dry-run executed=false, got {nx}")
                result["plan"] = "dry-run-ok"
            else:
                nx_code = nx.get("code")
                nx_msg = str(nx.get("message", ""))
                if nx_code != "project_not_found" or "no-xcode stubs directory" not in nx_msg:
                    raise RuntimeError(f"unexpected no-xcode dry-run failure: {nx}")
                result["plan"] = "stubs-unconfigured"
            result["status"] = "PASS"

        if not had_xdev_before and (local_dir / ".xdev").exists():
            raise RuntimeError(f"read-only Gate 0 violation: .xdev created inside {local_dir}")

    except Exception as exc:  # noqa: BLE001
        result["error"] = str(exc)

    result["elapsed_ms"] = round((time.monotonic() - start) * 1000)
    return result


def parse_local_arg(raw: str) -> tuple[str, Path]:
    if "=" not in raw:
        raise argparse.ArgumentTypeError(f"expected ID=PATH, got {raw!r}")
    app_id, path_str = raw.split("=", 1)
    app_id = app_id.strip()
    if not app_id or not path_str:
        raise argparse.ArgumentTypeError(f"expected non-empty ID=PATH, got {raw!r}")
    return app_id, Path(path_str).expanduser().resolve()


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Validate corpus/corpus.toml and run offline xdev Gate 0 checks on local checkouts."
    )
    parser.add_argument("--manifest", default="corpus/corpus.toml", help="Path to corpus.toml")
    parser.add_argument("--xdev-bin", default="./target/debug/xdev", help="Path to xdev binary")
    parser.add_argument("--timeout", type=int, default=15, help="Per-command timeout in seconds")
    parser.add_argument("--validate-only", action="store_true", help="Only validate corpus manifest schema")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary to stdout")
    parser.add_argument(
        "--local",
        action="append",
        default=[],
        help="Run Gate 0 on a local checkout mapped as ID=PATH (repeatable)",
    )
    args = parser.parse_args()

    manifest_path = Path(args.manifest)
    by_id = validate_manifest(manifest_path)

    local_pairs = [parse_local_arg(item) for item in args.local]
    for app_id, _ in local_pairs:
        if app_id not in by_id:
            raise SystemExit(f"unknown corpus ID passed to --local: {app_id}")

    results: list[dict] = []
    if not args.validate_only and local_pairs:
        xdev_bin = Path(args.xdev_bin)
        if not xdev_bin.is_file():
            raise SystemExit(f"xdev binary not found at {xdev_bin} (build it first or pass --xdev-bin)")
        for app_id, local_dir in local_pairs:
            results.append(check_local_app(by_id[app_id], local_dir, xdev_bin, args.timeout))

    failed = [r for r in results if r["status"] != "PASS"]

    if args.json:
        summary = {
            "ok": len(failed) == 0,
            "manifest": str(manifest_path),
            "total_apps": len(by_id),
            "tier_counts": EXPECTED_TIER_COUNTS,
            "local_checked": len(results),
            "local_failed": len(failed),
            "results": results,
        }
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"corpus manifest OK: {len(by_id)} apps (Tier 1={EXPECTED_TIER_COUNTS[1]}, "
            f"Tier 2={EXPECTED_TIER_COUNTS[2]}, Tier 3={EXPECTED_TIER_COUNTS[3]})"
        )
        if results:
            print("")
            print(
                f"{'ID':<4} {'Name':<24} {'Kind':<16} {'Files':>6} {'Fingerprint':<12} {'Plan':<18} {'Status':<6} {'Elapsed':>8}"
            )
            print("-" * 100)
            for row in results:
                print(
                    f"{row['id']:<4} {row['name'][:24]:<24} {row['detected_kind'][:16]:<16} "
                    f"{str(row['files_hashed']):>6} {str(row['fingerprint']):<12} "
                    f"{str(row['plan'])[:18]:<18} {row['status']:<6} {row['elapsed_ms']:>6}ms"
                )
            for row in failed:
                print(f"\nFAIL {row['id']} ({row['name']}): {row['error']}", file=sys.stderr)

    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
PY
