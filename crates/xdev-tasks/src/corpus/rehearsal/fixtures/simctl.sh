#!/bin/sh
set -eu
STATE="${0%/*}/../sim-state"
printf '%s\n' "$*" >> "$STATE/calls.log"
sub="${1:-}"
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
    echo "Monitoring boot status for $1."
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
      exit 148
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
    if [ -n "${SIMCTL_CHILD_LLVM_PROFILE_FILE:-}" ]; then
      printf 'profraw-data' > "$SIMCTL_CHILD_LLVM_PROFILE_FILE"
    fi
    cat <<'SUMMARY'
{"schema":"xsim.xcresult.v1","run_id":"c29","status":"passed","total_count":2,
 "passed_count":2,"failed_count":0,"skipped_count":0,"duration_ms":35,"cases":[
 {"identifier":"CountriesTests/testLaunch","framework":"xctest","status":"passed","duration_ms":12},
 {"identifier":"CountriesTests/testRender","framework":"xctest","status":"passed","duration_ms":18}]}
SUMMARY
    ;;
  web_inspector)
    echo '{"targets":[]}'
    ;;
  debugserver)
    case "$1" in
      probe)
        echo '{"udid":"'$2'","pid":4242,"attach_supported":true,"arch":"x86_64","ostype":"iossimulator","protocol":"gdb-rsp-v1","swift_demangle":true}'
        ;;
      lldb-config)
        echo '{"udid":"'$2'","port":2158,"arch":"x86_64","commands":["platform select remote-ios","gdb-remote 127.0.0.1:2158"]}'
        ;;
      serve)
        echo '{"listen":"127.0.0.1:2158","packets_served":0,"killed":false}'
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
      printf 'main;render<View>&1 25\nmain;idle 5\n' > "$out_file"
      exit 0
    fi
    if [ "$tool" = "web-inspector" ] || [ "$tool" = "network-hook" ]; then
      echo "$tool ok"
      exit 0
    fi
    if [ -n "${SIMCTL_CHILD_LLVM_PROFILE_FILE:-}" ]; then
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
