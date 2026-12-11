#!/usr/bin/env sh
# Validate corpus/corpus.toml invariants and run offline Gate 0 checks across local or swept checkouts.
set -eu

exec python3 - "$@" <<'PY'
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import re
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

VALID_GATE0_MODES = {
    "pass",
    "no_xcode_direct",
    "expected_refusal",
    "pre_generate_not_found",
}

VALID_EXPECTED_GATES = {"gate_0", "gate_1", "gate_2", "gate_3"}

EXPECTED_TIER_COUNTS = {1: 12, 2: 36, 3: 24}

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


def validate_manifest(manifest_path: Path) -> tuple[list[dict], dict[str, dict]]:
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

        commit = app.get("commit", "")
        if not isinstance(commit, str) or (commit != "" and not SHA40_RE.match(commit)):
            raise ValueError(f"{app_id}: 'commit' must be empty or 40 lowercase hex chars, got {commit!r}")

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

    return apps, by_id


def run_git(cmd: list[str], cwd: Path | None, timeout_secs: int) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["GIT_TERMINAL_PROMPT"] = "0"
    return subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_secs,
        check=False,
    )


def ensure_swept_checkout(
    app: dict,
    sweep_dir: Path,
    clone_timeout: int,
    pinned: bool = False,
) -> tuple[Path, Path, str]:
    """Return (repo_root, project_dir, head_sha)."""
    app_id = app["id"]
    repo_url = app["repository"]
    subdir = app.get("subdir", "")
    repo_dir = sweep_dir / "repos" / app_id
    repo_dir.parent.mkdir(parents=True, exist_ok=True)

    if not (repo_dir / ".git").exists():
        clone_env_msg = ""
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
                clone_env_msg = f"sparse failed ({sp1.stderr.strip()} / {sp2.stderr.strip()} / {co.stderr.strip()})"
                co_full = run_git(["git", "-C", str(repo_dir), "sparse-checkout", "disable"], None, clone_timeout)
                if co_full.returncode != 0:
                    raise RuntimeError(f"{clone_env_msg}; full checkout failed: {co_full.stderr.strip()}")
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
            fetch = run_git(["git", "-C", str(repo_dir), "fetch", "--depth", "1", "origin", desired_sha], None, clone_timeout)
            if fetch.returncode == 0:
                run_git(["git", "-C", str(repo_dir), "checkout", desired_sha], None, clone_timeout)

    head_proc = run_git(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], None, 15)
    head_sha = head_proc.stdout.strip() if head_proc.returncode == 0 else ""

    project_dir = repo_dir / subdir if subdir else repo_dir
    if subdir and not project_dir.is_dir():
        run_git(["git", "-C", str(repo_dir), "sparse-checkout", "disable"], None, clone_timeout)
    return repo_dir, project_dir, head_sha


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


def run_aux_checks(app: dict, local_dir: Path, det: dict, xdev_bin: Path, timeout_secs: int) -> str:
    aux_tools = app.get("aux_tools", [])
    if not aux_tools:
        return "-"
    notes: list[str] = []
    eco = det.get("ecosystem") or {}
    for tool in aux_tools:
        if tool == "cocoapods" and (
            (local_dir / "Podfile").is_file()
            or (local_dir / "ios/Podfile").is_file()
            or (local_dir / "ios/App/Podfile").is_file()
        ):
            rc, rep = run_xdev_json(xdev_bin, ["pods", "plan", str(local_dir), "--json"], timeout_secs)
            if rc != 0 or rep.get("executed") is not False:
                raise RuntimeError(f"pods plan failed rc={rc}: {rep}")
            notes.append("pods:ok")
        elif tool == "carthage" and ((local_dir / "Cartfile").is_file() or (local_dir / "Cartfile.resolved").is_file()):
            rc, rep = run_xdev_json(xdev_bin, ["carthage", "plan", str(local_dir), "--json"], timeout_secs)
            if rc != 0 or rep.get("executed") is not False:
                raise RuntimeError(f"carthage plan failed rc={rc}: {rep}")
            notes.append("carthage:ok")
        elif tool == "fastlane":
            if eco.get("has_fastlane") is not True:
                raise RuntimeError(f"fastlane declared in aux_tools but detect.ecosystem.has_fastlane={eco.get('has_fastlane')!r}")
            notes.append("fastlane:det")
        else:
            notes.append(f"{tool}:det")
    return ",".join(notes) if notes else "-"


def check_local_app(
    app: dict,
    local_dir: Path,
    head_sha: str,
    xdev_bin: Path,
    timeout_secs: int,
    aux_checks: bool,
) -> dict:
    start = time.monotonic()
    app_id = app["id"]
    name = app["name"]
    expected_kind = app["project_kind"]
    mode = app["expected_gate0"]

    result = {
        "id": app_id,
        "bucket": bucket_for_id(app_id),
        "tier": app["tier"],
        "name": name,
        "path": str(local_dir),
        "head_sha": head_sha,
        "expected_kind": expected_kind,
        "expected_gate0": mode,
        "detected_kind": "-",
        "files_hashed": "-",
        "fingerprint": "-",
        "plan": "-",
        "aux": "-",
        "status": "FAIL",
        "elapsed_ms": 0,
        "error": None,
    }

    try:
        if not local_dir.is_dir():
            raise RuntimeError(f"project directory does not exist: {local_dir}")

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
                raise RuntimeError(f"fingerprint failed rc=({rc1}, {rc2}) fp1={fp1} fp2={fp2}")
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
            if aux_checks:
                result["aux"] = run_aux_checks(app, local_dir, det, xdev_bin, timeout_secs)
            result["status"] = "PASS"

        elif mode == "expected_refusal":
            rc, det = run_xdev_json(xdev_bin, ["detect", str(local_dir), "--json"], timeout_secs)
            code = det.get("code")
            result["detected_kind"] = f"refusal:{code}"
            if rc == 0 or code != "stage_unimplemented":
                raise RuntimeError(f"expected non-zero stage_unimplemented, got rc={rc} payload={det}")
            rc_plan, plan = run_xdev_json(xdev_bin, ["plan", str(local_dir), "--json"], timeout_secs)
            if rc_plan == 0 or plan.get("code") != "stage_unimplemented":
                raise RuntimeError(f"expected plan stage_unimplemented, got rc={rc_plan} payload={plan}")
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


def write_commit_pins(manifest_path: Path, head_shas: dict[str, str]) -> int:
    text = manifest_path.read_text(encoding="utf-8")
    blocks = re.split(r"(?=^\[\[app\]\]\s*$)", text, flags=re.MULTILINE)
    updated = 0
    out_blocks: list[str] = []
    for block in blocks:
        m = re.search(r'^id\s*=\s*"(C\d{2})"', block, re.MULTILINE)
        if m and m.group(1) in head_shas and SHA40_RE.match(head_shas[m.group(1)]):
            sha = head_shas[m.group(1)]
            if re.search(r'^commit\s*=', block, re.MULTILINE):
                block = re.sub(r'^commit\s*=\s*"[^"]*"', f'commit = "{sha}"', block, count=1, flags=re.MULTILINE)
            elif re.search(r'^subdir\s*=.*$', block, re.MULTILINE):
                block = re.sub(
                    r'(^subdir\s*=\s*"[^"]*"\s*$)',
                    rf'\1\ncommit = "{sha}"',
                    block,
                    count=1,
                    flags=re.MULTILINE,
                )
            updated += 1
        out_blocks.append(block)
    manifest_path.write_text("".join(out_blocks), encoding="utf-8")
    return updated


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
        description="Validate corpus/corpus.toml and run offline xdev Gate 0 checks on local or swept checkouts."
    )
    parser.add_argument("--manifest", default="corpus/corpus.toml", help="Path to corpus.toml")
    parser.add_argument("--xdev-bin", default="./target/debug/xdev", help="Path to xdev binary")
    parser.add_argument("--timeout", type=int, default=20, help="Per-command timeout in seconds")
    parser.add_argument("--clone-timeout", type=int, default=180, help="Per-repo git clone timeout in seconds")
    parser.add_argument("--jobs", type=int, default=6, help="Concurrent shallow clones during --sweep-dir")
    parser.add_argument("--validate-only", action="store_true", help="Only validate corpus manifest schema")
    parser.add_argument("--sweep-dir", help="Ephemeral checkout directory outside xdev for unmapped corpus entries")
    parser.add_argument("--pinned", action="store_true", help="Checkout pinned commit SHAs when present in corpus.toml")
    parser.add_argument("--write-pins", action="store_true", help="Write observed 40-char HEAD SHAs back to corpus.toml")
    parser.add_argument("--aux-checks", action="store_true", help="Run read-only auxiliary tool checks when declared")
    parser.add_argument("--bucket", default="", help="Comma-separated bucket letters A..I to run")
    parser.add_argument("--ids", default="", help="Comma-separated corpus IDs (e.g. C01,C02) to run")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary to stdout")
    parser.add_argument("--report-json", help="Write full JSON summary report to this path")
    parser.add_argument("--report-md", help="Write Markdown table report to this path")
    parser.add_argument(
        "--local",
        action="append",
        default=[],
        help="Run Gate 0 on a local checkout mapped as ID=PATH (repeatable)",
    )
    args = parser.parse_args()

    manifest_path = Path(args.manifest)
    apps, by_id = validate_manifest(manifest_path)

    local_map: dict[str, Path] = {}
    for item in args.local:
        app_id, local_dir = parse_local_arg(item)
        if app_id not in by_id:
            raise SystemExit(f"unknown corpus ID passed to --local: {app_id}")
        local_map[app_id] = local_dir

    selected_ids: list[str] = []
    if not args.validate_only:
        bucket_filter = {b.strip().upper() for b in args.bucket.split(",") if b.strip()}
        id_filter = {i.strip().upper() for i in args.ids.split(",") if i.strip()}
        for bad in sorted(id_filter - set(by_id.keys())):
            raise SystemExit(f"unknown corpus ID in --ids: {bad}")

        if args.sweep_dir:
            for app in apps:
                aid = app["id"]
                if bucket_filter and bucket_for_id(aid) not in bucket_filter:
                    continue
                if id_filter and aid not in id_filter:
                    continue
                selected_ids.append(aid)
        else:
            for aid in local_map:
                if bucket_filter and bucket_for_id(aid) not in bucket_filter:
                    continue
                if id_filter and aid not in id_filter:
                    continue
                selected_ids.append(aid)

    results: list[dict] = []
    head_shas: dict[str, str] = {}
    if selected_ids:
        xdev_bin = Path(args.xdev_bin)
        if not xdev_bin.is_file():
            raise SystemExit(f"xdev binary not found at {xdev_bin} (build it first or pass --xdev-bin)")

        target_dirs: dict[str, Path] = {}
        clone_errors: dict[str, str] = {}

        for aid in selected_ids:
            if aid in local_map:
                local_dir = local_map[aid]
                target_dirs[aid] = local_dir
                proc = run_git(["git", "-C", str(local_dir), "rev-parse", "HEAD"], None, 10)
                if proc.returncode == 0:
                    head_shas[aid] = proc.stdout.strip()

        if args.sweep_dir:
            sweep_dir = Path(args.sweep_dir).expanduser().resolve()
            to_sweep = [aid for aid in selected_ids if aid not in local_map]
            with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
                futs = {
                    pool.submit(ensure_swept_checkout, by_id[aid], sweep_dir, args.clone_timeout, args.pinned): aid
                    for aid in to_sweep
                }
                for fut in as_completed(futs):
                    aid = futs[fut]
                    try:
                        _, proj_dir, sha = fut.result()
                        target_dirs[aid] = proj_dir
                        if sha:
                            head_shas[aid] = sha
                    except Exception as exc:  # noqa: BLE001
                        clone_errors[aid] = str(exc)

        for aid in selected_ids:
            app = by_id[aid]
            if aid in clone_errors:
                results.append(
                    {
                        "id": aid,
                        "bucket": bucket_for_id(aid),
                        "tier": app["tier"],
                        "name": app["name"],
                        "path": "-",
                        "head_sha": "",
                        "expected_kind": app["project_kind"],
                        "expected_gate0": app["expected_gate0"],
                        "detected_kind": "clone_error",
                        "files_hashed": "-",
                        "fingerprint": "-",
                        "plan": "-",
                        "aux": "-",
                        "status": "FAIL",
                        "elapsed_ms": 0,
                        "error": clone_errors[aid],
                    }
                )
            else:
                results.append(
                    check_local_app(
                        app,
                        target_dirs[aid],
                        head_shas.get(aid, ""),
                        xdev_bin,
                        args.timeout,
                        args.aux_checks,
                    )
                )

    pins_written = 0
    if args.write_pins and head_shas:
        pins_written = write_commit_pins(manifest_path, head_shas)

    failed = [r for r in results if r["status"] != "PASS"]
    summary = {
        "ok": len(failed) == 0,
        "manifest": str(manifest_path),
        "total_apps": len(by_id),
        "tier_counts": EXPECTED_TIER_COUNTS,
        "local_checked": len(results),
        "local_passed": len(results) - len(failed),
        "local_failed": len(failed),
        "pins_written": pins_written,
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
            "| ID | Name | SHA | Kind | Files | Fingerprint | Plan | Aux | Status | Elapsed ms |",
            "| :--- | :--- | :--- | :--- | ---: | :--- | :--- | :--- | :---: | ---: |",
        ]
        for r in results:
            sha_short = r["head_sha"][:10] if r["head_sha"] else "-"
            lines.append(
                f"| `{r['id']}` | {r['name']} | `{sha_short}` | `{r['detected_kind']}` | "
                f"{r['files_hashed']} | `{r['fingerprint']}` | {r['plan']} | {r['aux']} | "
                f"**{r['status']}** | {r['elapsed_ms']} |"
            )
        mp.write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"corpus manifest OK: {len(by_id)} apps (Tier 1={EXPECTED_TIER_COUNTS[1]}, "
            f"Tier 2={EXPECTED_TIER_COUNTS[2]}, Tier 3={EXPECTED_TIER_COUNTS[3]})"
        )
        if results:
            print("")
            print(
                f"{'ID':<4} {'Name':<24} {'Kind':<18} {'Files':>6} {'Fingerprint':<12} {'Plan':<14} {'Aux':<14} {'Status':<6} {'Elapsed':>8}"
            )
            print("-" * 116)
            for row in results:
                print(
                    f"{row['id']:<4} {row['name'][:24]:<24} {row['detected_kind'][:18]:<18} "
                    f"{str(row['files_hashed']):>6} {str(row['fingerprint']):<12} "
                    f"{str(row['plan'])[:14]:<14} {str(row['aux'])[:14]:<14} {row['status']:<6} {row['elapsed_ms']:>6}ms"
                )
            print(f"\nSummary: {summary['local_passed']}/{summary['local_checked']} passed, {summary['local_failed']} failed")
            for row in failed:
                print(f"FAIL {row['id']} ({row['name']}): {row['error']}", file=sys.stderr)

    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
PY
