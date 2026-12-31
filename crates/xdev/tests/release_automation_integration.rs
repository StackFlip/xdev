//! Hermetic offline integration tests for Stage 5.3:
//! release `.ipa` packaging & App Store validation, mock `xtoolbox upload` handoff,
//! `LCOV` merging & multi-device sharding, loopback `127.0.0.1` remote binary cache,
//! `0600` UNIX socket `xdev rpc serve`, `xdev mcp` stdio, `xdev schema`, and `xdev ci init`.

#![forbid(unsafe_code)]

#[cfg(unix)]
#[path = "../../../test_support/executable.rs"]
mod executable;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use xdev_core::automation::{XDEV_RPC_PROTOCOL_VERSION, XdevRpcRequest};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::release::{
    ExportMethod, ShardStrategy, TestCaseSpec, TestShard, package_app_to_ipa,
    sha256_file_streaming, validate_release_ipa,
};
use xdev_runtime::automation::send_xdev_rpc_request;
use xdev_runtime::dev_client::inspect_dev_client_ipa;
use xdev_runtime::release::{
    ShardCommandRunner, ShardRunOutput, ShardedTestRequest, run_sharded_tests,
};

fn xdev_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xdev")
}

/// Runs `xdev` with no inherited environment, keeping home, cache, and config paths inside `root`.
fn isolated(root: &Path) -> Command {
    let mut cmd = Command::new(xdev_bin());
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("PATH", root.join("bin"));
    cmd
}

fn build_synthetic_macho(platform: u32, dylibs: &[&str], rpath: Option<&str>) -> Vec<u8> {
    let mut load_cmds = Vec::new();
    let mut ncmds: u32 = 0;

    for dylib in dylibs {
        ncmds += 1;
        let mut str_bytes = dylib.as_bytes().to_vec();
        str_bytes.push(0);
        while !(24 + str_bytes.len()).is_multiple_of(8) {
            str_bytes.push(0);
        }
        let cmdsize = u32::try_from(24 + str_bytes.len()).unwrap_or(0);
        load_cmds.extend_from_slice(&0x0000_000cu32.to_le_bytes());
        load_cmds.extend_from_slice(&cmdsize.to_le_bytes());
        load_cmds.extend_from_slice(&24u32.to_le_bytes());
        load_cmds.extend_from_slice(&[0u8; 12]);
        load_cmds.extend_from_slice(&str_bytes);
    }

    if let Some(rp) = rpath {
        ncmds += 1;
        let mut str_bytes = rp.as_bytes().to_vec();
        str_bytes.push(0);
        while !(12 + str_bytes.len()).is_multiple_of(8) {
            str_bytes.push(0);
        }
        let cmdsize = u32::try_from(12 + str_bytes.len()).unwrap_or(0);
        load_cmds.extend_from_slice(&0x8000_001cu32.to_le_bytes());
        load_cmds.extend_from_slice(&cmdsize.to_le_bytes());
        load_cmds.extend_from_slice(&12u32.to_le_bytes());
        load_cmds.extend_from_slice(&str_bytes);
    }

    ncmds += 1;
    load_cmds.extend_from_slice(&0x0000_0032u32.to_le_bytes());
    load_cmds.extend_from_slice(&24u32.to_le_bytes());
    load_cmds.extend_from_slice(&platform.to_le_bytes());
    load_cmds.extend_from_slice(&[0u8; 12]);

    let sizeofcmds = u32::try_from(load_cmds.len()).unwrap_or(0);
    let mut out = Vec::new();
    out.extend_from_slice(&0xfeed_facfu32.to_le_bytes());
    out.extend_from_slice(&0x0100_000cu32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&ncmds.to_le_bytes());
    out.extend_from_slice(&sizeofcmds.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&load_cmds);
    out
}

fn create_valid_app_bundle(root: &Path, name: &str) -> io::Result<PathBuf> {
    let app_dir = root.join(format!("{name}.app"));
    let fw_dir = app_dir.join("Frameworks/HermesKit.framework");
    fs::create_dir_all(&fw_dir)?;
    let exe_bytes = build_synthetic_macho(
        2,
        &["@rpath/HermesKit.framework/HermesKit"],
        Some("@executable_path/Frameworks"),
    );
    fs::write(app_dir.join(name), exe_bytes)?;
    fs::set_permissions(app_dir.join(name), fs::Permissions::from_mode(0o755))?;
    fs::write(
        fw_dir.join("HermesKit"),
        build_synthetic_macho(2, &[], None),
    )?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<plist version=\"1.0\"><dict>\n\
  <key>CFBundleIdentifier</key><string>dev.stackflip.{name}</string>\n\
  <key>CFBundleVersion</key><string>101</string>\n\
  <key>CFBundleShortVersionString</key><string>2.0.0</string>\n\
  <key>CFBundleExecutable</key><string>{name}</string>\n\
  <key>MinimumOSVersion</key><string>16.4</string>\n\
  <key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>\n\
</dict></plist>\n"
    );
    fs::write(app_dir.join("Info.plist"), plist)?;
    Ok(app_dir)
}

#[test]
fn release_ipa_build_validates_roundtrips_and_hands_off_to_mock_xtoolbox_upload() {
    let dir = TempDir::new().unwrap();
    let app_dir = create_valid_app_bundle(dir.path(), "Harbour").unwrap();
    fs::write(app_dir.join("main.jsbundle"), "let a = 1;").unwrap();
    let profile = dir.path().join("dist.mobileprovision");
    fs::write(
        &profile,
        b"CMS<plist version=\"1.0\"><dict><key>Entitlements</key><dict><key>get-task-allow</key><false/></dict></dict></plist>",
    )
    .unwrap();

    let log_file = dir.path().join("upload.log");
    let mock_xtoolbox = dir.path().join("xtoolbox");
    fs::write(
        &mock_xtoolbox,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log_file.display()
        ),
    )
    .unwrap();
    executable::make_executable(&mock_xtoolbox).unwrap();

    let out_ipa = dir.path().join("dist/Harbour-Release.ipa");
    let out = isolated(dir.path())
        .args([
            "build",
            dir.path().to_str().unwrap(),
            "--release",
            "--app-bundle",
            app_dir.to_str().unwrap(),
            "--profile",
            profile.to_str().unwrap(),
            "--export-method",
            "app-store",
            "--output",
            out_ipa.to_str().unwrap(),
            "--upload",
            "--json",
        ])
        .env("XTOOLBOX_BIN", &mock_xtoolbox)
        .output()
        .unwrap();

    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["mode"], "packaged");
    assert_eq!(json["validated"], true);
    assert_eq!(json["uploaded"], true);
    assert_eq!(json["bundle_identifier"], "dev.stackflip.Harbour");
    assert_eq!(json["javascript"], "source");
    // A finished app is packaged as given, so there are no symbols to separate.
    assert!(json.get("debug_symbols").is_none());

    let dev_client_info = inspect_dev_client_ipa(&out_ipa).unwrap();
    assert_eq!(dev_client_info.app_bundle_name, "Harbour.app");
    assert_eq!(dev_client_info.bundle_identifier, "dev.stackflip.Harbour");
    assert_eq!(dev_client_info.executable_name, "Harbour");
    assert_eq!(dev_client_info.short_version.as_deref(), Some("2.0.0"));

    let recorded = fs::read_to_string(&log_file).unwrap();
    assert_eq!(recorded.trim(), format!("upload {}", out_ipa.display()));
}

#[test]
fn packaging_a_finished_app_starts_no_toolchain_program() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("Package.swift"), "").unwrap();
    let app = create_valid_app_bundle(root, "Demo").unwrap();
    fs::write(app.join("embedded.mobileprovision"), b"profile").unwrap();
    let calls = root.join("calls");
    // `cp` writes the mocks, so no concurrent test can hold them open while they start.
    let install = r#"mkdir bin && printf '#!/bin/sh\nprintf "%%s\\n" "${0##*/} $*" >> "%s"\n' "$PWD/calls" > mock
        for tool in xtoolbox swift swiftc xtool; do cp mock "bin/$tool" && chmod 755 "bin/$tool"; done"#;
    let installed = Command::new("/bin/sh")
        .args(["-ec", install])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(installed.success());

    let planned = isolated(root)
        .args(["build", "--release", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(planned.status.success(), "{planned:?}");
    assert!(!calls.exists(), "{:?}", fs::read_to_string(&calls));

    let ipa = root.join("Demo.ipa");
    let packaged = isolated(root)
        .args(["build", "--release", "--upload", "--json", "--app-bundle"])
        .arg(&app)
        .arg("--output")
        .arg(&ipa)
        .output()
        .unwrap();
    assert!(packaged.status.success(), "{packaged:?}");
    let report: serde_json::Value = serde_json::from_slice(&packaged.stdout).unwrap();
    assert_eq!(report["validated"], true);
    assert_eq!(report["uploaded"], true);
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        format!("xtoolbox upload {}\n", ipa.display())
    );

    // Building the app itself still asks for the toolchain. Other hosts refuse before they need one.
    let built = isolated(root)
        .args(["build", "--release", "--json"])
        .output()
        .unwrap();
    assert!(!built.status.success());
    let recorded = fs::read_to_string(&calls).unwrap();
    assert_eq!(
        recorded.contains("swift --version\n"),
        cfg!(target_os = "linux"),
        "{recorded}"
    );
}

#[test]
fn release_ipa_validator_rejects_bad_plist_signing_rpath_and_symlink_escape() {
    let dir = TempDir::new().unwrap();

    let conflict = isolated(dir.path())
        .args(["build", "--release", "--configuration", "Debug", "--json"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert_eq!(conflict.stderr, [] as [u8; 0]);
    let cj: serde_json::Value = serde_json::from_slice(&conflict.stdout).unwrap();
    assert_eq!(cj["code"], "invalid_argument");

    let missing_key_app = create_valid_app_bundle(dir.path(), "MissingKey").unwrap();
    fs::write(
        missing_key_app.join("Info.plist"),
        b"<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.x</string><key>CFBundleVersion</key><string>1</string><key>CFBundleShortVersionString</key><string>1.0</string><key>CFBundleExecutable</key><string>MissingKey</string><key>UIDeviceFamily</key><array><integer>1</integer></array></dict></plist>",
    )
    .unwrap();
    fs::write(missing_key_app.join("embedded.mobileprovision"), b"prov").unwrap();
    let missing_ipa = dir.path().join("missing-key.ipa");
    package_app_to_ipa(&missing_key_app, &missing_ipa).unwrap();
    assert_eq!(
        validate_release_ipa(&missing_ipa, ExportMethod::AppStore, true)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );

    let unsigned_app = create_valid_app_bundle(dir.path(), "Unsigned").unwrap();
    let unsigned_ipa = dir.path().join("unsigned.ipa");
    package_app_to_ipa(&unsigned_app, &unsigned_ipa).unwrap();
    assert_eq!(
        validate_release_ipa(&unsigned_ipa, ExportMethod::AppStore, true)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );

    let broken_rpath_app = create_valid_app_bundle(dir.path(), "BrokenRpath").unwrap();
    fs::remove_dir_all(broken_rpath_app.join("Frameworks")).unwrap();
    fs::write(broken_rpath_app.join("embedded.mobileprovision"), b"prov").unwrap();
    let broken_ipa = dir.path().join("broken-rpath.ipa");
    package_app_to_ipa(&broken_rpath_app, &broken_ipa).unwrap();
    assert_eq!(
        validate_release_ipa(&broken_ipa, ExportMethod::AppStore, true)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );

    let outside_secret = dir.path().join("secret.txt");
    fs::write(&outside_secret, b"top-secret").unwrap();
    let escape_app = create_valid_app_bundle(dir.path(), "EscapeApp").unwrap();
    symlink(&outside_secret, escape_app.join("leak.txt")).unwrap();
    assert_eq!(
        package_app_to_ipa(&escape_app, &dir.path().join("escape.ipa"))
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );
}

#[test]
fn release_ipa_validator_rejects_get_task_allow_in_app_store_mode() {
    let dir = TempDir::new().unwrap();
    let app = create_valid_app_bundle(dir.path(), "DebugEnt").unwrap();
    fs::write(
        app.join("embedded.mobileprovision"),
        b"<plist version=\"1.0\"><dict><key>Entitlements</key><dict><key>get-task-allow</key><true/></dict></dict></plist>",
    )
    .unwrap();
    let ipa = dir.path().join("debug-ent.ipa");
    package_app_to_ipa(&app, &ipa).unwrap();
    let err = validate_release_ipa(&ipa, ExportMethod::AppStore, true).unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidManifest);
    assert!(err.message().contains("get-task-allow"));
}

struct PoolShardRunner;

impl ShardCommandRunner for PoolShardRunner {
    fn run_shard(&self, shard: &TestShard) -> Result<ShardRunOutput, XdevError> {
        use std::fmt::Write as _;

        let mut lcov = String::from("SF:Sources/App.swift\n");
        for (offset, _test) in shard.tests.iter().enumerate() {
            let line = 10 + shard.shard_index * 10 + offset;
            let _ = writeln!(lcov, "DA:{line},1").ok();
        }
        lcov.push_str("end_of_record\n");
        Ok(ShardRunOutput {
            shard_index: shard.shard_index,
            device_id: shard.device_id.clone(),
            passed: true,
            lcov_raw: Some(lcov),
            duration_ms: 12,
            summary: format!("{} tests ok", shard.tests.len()),
        })
    }
}

#[test]
fn sharded_tests_partition_all_cases_and_enforce_merged_lcov_threshold() {
    let dir = TempDir::new().unwrap();
    let merged = dir.path().join("out/coverage.lcov");
    let tests: Vec<TestCaseSpec> = (1..=7)
        .map(|i| TestCaseSpec {
            id: format!("Suite/test_{i}"),
            estimated_duration_ms: u64::try_from(i * 100).unwrap(),
        })
        .collect();
    let req = ShardedTestRequest {
        devices: vec![
            "pool-sim-1".to_owned(),
            "pool-sim-2".to_owned(),
            "pool-sim-3".to_owned(),
        ],
        tests,
        strategy: ShardStrategy::DurationBalanced,
        min_coverage_pct: Some(100.0),
        merged_lcov_output: Some(merged.clone()),
    };

    let rep = run_sharded_tests(&req, &PoolShardRunner).unwrap();
    assert!(rep.all_passed);
    let assigned_total: usize = rep.shards.iter().map(|s| s.tests.len()).sum();
    assert_eq!(assigned_total, 7);
    assert_eq!(rep.coverage.lines_found, 7);
    assert_eq!(rep.coverage.lines_hit, 7);
    assert!(merged.is_file());
}

type HttpLog = Arc<Mutex<Vec<String>>>;
type CacheStore = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

fn spawn_loopback_cache_server(
    tamper_get_body: bool,
) -> io::Result<(String, HttpLog, CacheStore, thread::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let store: CacheStore = Arc::new(Mutex::new(BTreeMap::new()));
    let store_bg = Arc::clone(&store);
    let auth_headers: HttpLog = Arc::new(Mutex::new(Vec::new()));
    let auth_bg = Arc::clone(&auth_headers);

    let handle = thread::spawn(move || {
        // Longer than any test here needs, also when a slow computer starts xdev for the first time.
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    handle_cache_http_conn(&mut stream, &store_bg, &auth_bg, tamper_get_body);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    Ok((
        format!("http://127.0.0.1:{port}"),
        auth_headers,
        store,
        handle,
    ))
}

fn handle_cache_http_conn(
    stream: &mut std::net::TcpStream,
    store: &CacheStore,
    auth_log: &HttpLog,
    tamper_get_body: bool,
) {
    // Accepted sockets can inherit the listener's nonblocking mode on macOS.
    // Wait for the request even if accept finishes before the first byte arrives.
    let timeout = Some(Duration::from_secs(2));
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(timeout).is_err()
        || stream.set_write_timeout(timeout).is_err()
    {
        return;
    }
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let content_len = read_cache_headers(&mut reader, auth_log);
    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let (code, resp_body) = route_cache_http(method, path, body, store, tamper_get_body);
    let resp = format!(
        "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).ok();
    let _ = stream.write_all(&resp_body).ok();
}

fn read_cache_headers(reader: &mut BufReader<std::net::TcpStream>, auth_log: &HttpLog) -> usize {
    let mut content_len: usize = 0;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(val) = lower.strip_prefix("content-length:") {
            content_len = val.trim().parse().unwrap_or(0);
        }
        if let Some(val) = h
            .strip_prefix("Authorization:")
            .or_else(|| h.strip_prefix("authorization:"))
            && let Ok(mut guard) = auth_log.lock()
        {
            guard.push(val.trim().to_owned());
        }
    }
    content_len
}

fn route_cache_http(
    method: &str,
    path: &str,
    body: Vec<u8>,
    store: &CacheStore,
    tamper_get_body: bool,
) -> (u16, Vec<u8>) {
    match method {
        "PUT" => {
            if let Ok(mut guard) = store.lock() {
                guard.insert(path.to_owned(), body);
            }
            (201, Vec::new())
        }
        "GET" => {
            let found = store.lock().ok().and_then(|g| g.get(path).cloned());
            if let Some(mut payload) = found {
                if tamper_get_body && path.ends_with(".tar.gz") {
                    payload = b"TAMPERED-BYTES".to_vec();
                }
                (200, payload)
            } else {
                (404, b"not found".to_vec())
            }
        }
        _ => (405, Vec::new()),
    }
}

fn run_cache_cli(args: &[&str], url: &str, token: &str) -> io::Result<std::process::Output> {
    let project = TempDir::new()?;
    // Cache status also checks the native build root under HOME.
    let root = project.path().canonicalize()?;
    Command::new(xdev_bin())
        .args(args)
        .env_clear()
        .current_dir(&root)
        .env("HOME", &root)
        .env("XDEV_REMOTE_CACHE_URL", url)
        .env("XDEV_REMOTE_CACHE_TOKEN", token)
        .output()
}

#[test]
fn cache_mock_waits_for_request_on_nonblocking_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(true).unwrap();
    let store = CacheStore::default();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        client
            .write_all(b"PUT /archive HTTP/1.1\r\nContent-Length: 4\r\n\r\ntest")
            .unwrap();
        client
    });
    handle_cache_http_conn(&mut stream, &store, &HttpLog::default(), false);
    let _client = writer.join().unwrap();
    assert_eq!(store.lock().unwrap()["/archive"], b"test");
}

#[test]
fn loopback_remote_cache_push_pull_and_token_redaction() {
    let dir = TempDir::new().unwrap();
    let secret = "tok_secret_never_leak_999";
    let (base_url, auth_headers, _store, _server) = spawn_loopback_cache_server(false).unwrap();
    let archive = dir.path().join("sdk.tar.gz");
    fs::write(&archive, b"fake-tar-gz-xcframework-payload").unwrap();
    let expected_sha = sha256_file_streaming(&archive).unwrap();
    let cache_a = dir.path().join("cache-push");
    let cache_b = dir.path().join("cache-pull");

    let status_args = [
        "cache",
        "status",
        "--cache-dir",
        cache_a.to_str().unwrap(),
        "--json",
    ];
    let status_out = run_cache_cli(&status_args, &base_url, secret).unwrap();
    assert!(status_out.status.success());
    let status_str = String::from_utf8(status_out.stdout).unwrap();
    assert!(!status_str.contains(secret));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&status_str).unwrap()["has_auth_token"],
        true
    );

    let push_args = [
        "cache",
        "push",
        "--triple",
        "arm64-apple-ios",
        "--swift",
        "6.2.0",
        "--fingerprint",
        "fp1234",
        "--input",
        archive.to_str().unwrap(),
        "--cache-dir",
        cache_a.to_str().unwrap(),
        "--json",
    ];
    let push_out = run_cache_cli(&push_args, &base_url, secret).unwrap();
    assert!(push_out.status.success());
    let push_str = String::from_utf8(push_out.stdout).unwrap();
    assert!(!push_str.contains(secret));
    let push_json: serde_json::Value = serde_json::from_str(&push_str).unwrap();
    assert_eq!(push_json["pushed"], true);
    assert_eq!(push_json["sha256"], expected_sha);
    let bearer = format!("Bearer {secret}");
    assert!(auth_headers.lock().unwrap().iter().any(|h| h == &bearer));

    let pulled = dir.path().join("pulled.tar.gz");
    let pull_args = [
        "cache",
        "pull",
        "--triple",
        "arm64-apple-ios",
        "--swift",
        "6.2.0",
        "--fingerprint",
        "fp1234",
        "--output",
        pulled.to_str().unwrap(),
        "--cache-dir",
        cache_b.to_str().unwrap(),
        "--json",
    ];
    let pull_out = run_cache_cli(&pull_args, &base_url, secret).unwrap();
    assert!(pull_out.status.success());
    assert!(!String::from_utf8(pull_out.stdout).unwrap().contains(secret));
    assert_eq!(
        fs::read(&pulled).unwrap(),
        b"fake-tar-gz-xcframework-payload"
    );
}

#[test]
fn loopback_remote_cache_supports_offline_bypass() {
    let dir = TempDir::new().unwrap();
    let (base_url, auth_headers, _store, _server) = spawn_loopback_cache_server(false).unwrap();
    let dest = dir.path().join("offline.tar.gz");
    let out = run_cache_cli(
        &[
            "cache",
            "pull",
            "--triple",
            "arm64-apple-ios",
            "--swift",
            "6.2.0",
            "--fingerprint",
            "fp1234",
            "--output",
            dest.to_str().unwrap(),
            "--cache-dir",
            dir.path().join("cache").to_str().unwrap(),
            "--offline",
            "--json",
        ],
        &base_url,
        "tok_secret",
    )
    .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["offline_bypassed"], true);
    assert_eq!(json["hit"], false);
    assert!(!dest.exists());
    assert!(auth_headers.lock().unwrap().is_empty());
}

#[test]
fn loopback_remote_cache_rejects_tampered_sha256_fail_closed() {
    let dir = TempDir::new_in(tempfile::env::temp_dir().canonicalize().unwrap()).unwrap();
    let (tamper_url, _ah, _st, _srv) = spawn_loopback_cache_server(true).unwrap();
    let archive = dir.path().join("sdk.tar.gz");
    fs::write(&archive, b"original-archive-bytes").unwrap();

    let push_out = isolated(dir.path())
        .args([
            "cache",
            "push",
            "--triple",
            "arm64-apple-ios",
            "--swift",
            "6.2.0",
            "--fingerprint",
            "tamper1",
            "--input",
            archive.to_str().unwrap(),
            "--cache-dir",
            dir.path().join("cache-push").to_str().unwrap(),
            "--json",
        ])
        .env("XDEV_REMOTE_CACHE_URL", &tamper_url)
        .output()
        .unwrap();
    assert!(
        push_out.status.success(),
        "{}",
        String::from_utf8_lossy(&push_out.stdout)
    );

    let dest = dir.path().join("tampered.tar.gz");
    let pull_out = isolated(dir.path())
        .args([
            "cache",
            "pull",
            "--triple",
            "arm64-apple-ios",
            "--swift",
            "6.2.0",
            "--fingerprint",
            "tamper1",
            "--output",
            dest.to_str().unwrap(),
            "--cache-dir",
            dir.path().join("cache-pull").to_str().unwrap(),
            "--json",
        ])
        .env("XDEV_REMOTE_CACHE_URL", &tamper_url)
        .output()
        .unwrap();
    assert!(!pull_out.status.success());
    let err_json: serde_json::Value = serde_json::from_slice(&pull_out.stdout).unwrap();
    assert_eq!(err_json["code"], "invalid_manifest");
    assert!(!dest.exists());
}

fn call_rpc(sock: &Path, id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
    let resp = send_xdev_rpc_request(
        sock,
        &XdevRpcRequest {
            protocol: Some(XDEV_RPC_PROTOCOL_VERSION),
            id: serde_json::json!(id),
            method: method.to_owned(),
            params,
        },
    )
    .ok();
    resp.and_then(|r| if r.ok { r.result } else { None })
        .unwrap_or(serde_json::Value::Null)
}

#[test]
fn rpc_unix_socket_refuses_symlink_target() {
    let dir = TempDir::new().unwrap();
    let symlink_sock = dir.path().join("evil-link.sock");
    symlink("/tmp/nonexistent-rpc-target", &symlink_sock).unwrap();
    let sym_out = isolated(dir.path())
        .args([
            "rpc",
            "serve",
            "--socket",
            symlink_sock.to_str().unwrap(),
            "--max-requests",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!sym_out.status.success());
}

fn assert_rpc_control_round_trip(sock_path: &Path) {
    let empty = serde_json::json!({});
    assert_eq!(
        call_rpc(sock_path, 1, "ping", empty.clone()).get("pong"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        call_rpc(sock_path, 2, "detect", empty.clone()).get("kind"),
        Some(&serde_json::json!("expo"))
    );
    let metro_start = call_rpc(
        sock_path,
        3,
        "metro.start",
        serde_json::json!({"dry_run": true}),
    );
    assert_eq!(metro_start.get("running"), Some(&serde_json::json!(true)));
    assert_eq!(
        call_rpc(sock_path, 4, "metro.reload", empty.clone()).get("reloaded"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        call_rpc(sock_path, 5, "metro.stop", empty.clone()).get("running"),
        Some(&serde_json::json!(false))
    );
    let sim_list = call_rpc(sock_path, 6, "sim.list", empty.clone());
    assert_eq!(
        sim_list
            .get("devices")
            .and_then(|d| d.get("iOS-26-5"))
            .and_then(|arr| arr.get(0))
            .and_then(|item| item.get("udid")),
        Some(&serde_json::json!("SIM-1"))
    );
    let sim_boot = call_rpc(
        sock_path,
        7,
        "sim.boot",
        serde_json::json!({"device": "SIM-1", "fresh": true}),
    );
    assert_eq!(sim_boot.get("booted"), Some(&serde_json::json!(true)));
    let sim_down = call_rpc(
        sock_path,
        8,
        "sim.shutdown",
        serde_json::json!({"device": "SIM-1"}),
    );
    assert_eq!(sim_down.get("shutdown"), Some(&serde_json::json!(true)));
    assert_eq!(
        call_rpc(sock_path, 9, "shutdown", empty).get("shutting_down"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn rpc_unix_socket_enforces_0600_and_handles_controls() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("expo-app");
    fs::create_dir_all(&proj).unwrap();
    let pkg = r#"{"name":"rpc-demo","dependencies":{"expo":"~58.0.26"}}"#;
    fs::write(proj.join("package.json"), pkg).unwrap();

    let mock_simctl = dir.path().join("simctl");
    let simctl_script = "#!/bin/sh\nif [ \"$1\" = \"list\" ]; then\n  printf '{\"devices\":{\"iOS-26-5\":[{\"udid\":\"SIM-1\",\"name\":\"iPhone 16\",\"state\":\"Shutdown\"}]}}\\n'\nfi\n";
    fs::write(&mock_simctl, simctl_script).unwrap();
    executable::make_executable(&mock_simctl).unwrap();

    let sock_path = dir.path().join("state/xdev-rpc.sock");
    let args = [
        "rpc",
        "serve",
        "--project",
        proj.to_str().unwrap(),
        "--socket",
        sock_path.to_str().unwrap(),
        "--max-requests",
        "9",
        "--json",
    ];
    let child = Command::new(xdev_bin())
        .args(args)
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("XTOOLBOX_SIMCTL", &mock_simctl)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The socket appears before the server finishes setting private permissions.
    for _ in 0..500 {
        if fs::symlink_metadata(&sock_path)
            .is_ok_and(|meta| meta.permissions().mode() & 0o777 == 0o600)
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mode = fs::symlink_metadata(&sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    assert_rpc_control_round_trip(&sock_path);

    let exit = child.wait_with_output().unwrap();
    assert!(exit.status.success());
    assert_eq!(exit.stderr, [] as [u8; 0]);
    let summary: serde_json::Value = serde_json::from_slice(&exit.stdout).unwrap();
    assert_eq!(summary["requests_served"], 9);
    assert_eq!(summary["shutdown_requested"], true);
    assert!(!sock_path.exists());
}

#[test]
fn mcp_stdio_and_schema_commands_work_hermetically() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("nitro-app");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("package.json"),
        r#"{"name": "mcp-app", "dependencies": {"nitro-ui-cli": "0.2.0"}}"#,
    )
    .unwrap();

    let mut mcp_child = isolated(dir.path())
        .args(["mcp", "--project", proj.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp_child.stdin.take().unwrap();
        stdin
            .write_all(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"xdev_detect\",\"arguments\":{}}}\n"
                )
                .as_bytes(),
            )
            .unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    assert_eq!(mcp_out.stderr, [] as [u8; 0]);
    let mcp_lines: Vec<&str> = std::str::from_utf8(&mcp_out.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(mcp_lines.len(), 3);
    let mcp_detect: serde_json::Value = serde_json::from_str(mcp_lines[2]).unwrap();
    assert_eq!(
        mcp_detect["result"]["structuredContent"]["kind"],
        "nitro_ui"
    );

    let schema_out = isolated(dir.path())
        .args(["schema", "--format", "gpui", "--json"])
        .output()
        .unwrap();
    assert!(schema_out.status.success());
    assert_eq!(schema_out.stderr, [] as [u8; 0]);
    let gpui: serde_json::Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    assert!(gpui["groups"]["metro"].as_array().is_some());
    assert!(gpui["groups"]["simulator"].as_array().is_some());
    assert!(gpui["groups"]["devices"].as_array().is_some());
}

#[test]
fn ci_init_and_parked_setup_xsim_templates_match_targets() {
    let dir = TempDir::new().unwrap();
    let wf_path = dir.path().join(".github/workflows/ci-generated.yml");
    let ci_out = isolated(dir.path())
        .args([
            "ci",
            "init",
            "--output",
            wf_path.to_str().unwrap(),
            "--shards",
            "3",
            "--remote-cache",
            "--min-coverage",
            "85",
            "--release-ipa",
            "--upload",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(ci_out.status.success());
    assert_eq!(ci_out.stderr, [] as [u8; 0]);
    let wf_text = fs::read_to_string(&wf_path).unwrap();
    assert!(wf_text.contains("stackflip/setup-xsim@v1"));
    assert!(wf_text.contains("ubuntu-latest"));
    assert!(wf_text.contains("ubuntu-24.04-arm"));
    assert!(wf_text.contains("macos-15"));
    assert!(wf_text.contains("shard: [1, 2, 3]"));
    assert!(wf_text.contains("XDEV_REMOTE_CACHE_TOKEN"));

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    for rel in [
        "templates/ci/xdev-ios-ci.yml",
        "templates/ci/xdev-release-ipa.yml",
    ] {
        let tmpl = fs::read_to_string(repo_root.join(rel)).unwrap();
        assert!(tmpl.contains("stackflip/setup-xsim@v1"));
        assert!(tmpl.contains("ubuntu-latest"));
        assert!(tmpl.contains("ubuntu-24.04-arm"));
        assert!(tmpl.contains("macos-15"));
    }
}

#[test]
fn failed_release_validation_preserves_existing_ipa_and_cleans_private_stages() {
    let dir = TempDir::new().unwrap();
    let app = create_valid_app_bundle(dir.path(), "Bad").unwrap();
    let dest = dir.path().join("out.ipa");
    fs::write(&dest, b"previous").unwrap();
    let result = Command::new(xdev_bin())
        .args(["build", "--release", "--app-bundle"])
        .arg(&app)
        .arg("--output")
        .arg(&dest)
        .args(["--export-method", "app-store", "--json"])
        .env_clear()
        .env("PATH", dir.path())
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("embedded.mobileprovision"));
    assert_eq!(fs::read(dest).unwrap(), b"previous");
    assert!(
        !fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".xdev-stage-"))
    );
}

#[test]
fn failed_upload_does_not_echo_child_credentials() {
    let dir = TempDir::new().unwrap();
    let app = create_valid_app_bundle(dir.path(), "Demo").unwrap();
    fs::write(app.join("embedded.mobileprovision"), b"opaque-profile").unwrap();
    let tool = dir.path().join("xtoolbox");
    fs::write(&tool, "#!/bin/sh\nprintf '%s\\n' 'Authorization: Bearer opaque-value' 'opaque-profile' >&2\nexit 1\n").unwrap();
    executable::make_executable(&tool).unwrap();
    let out = Command::new(xdev_bin())
        .args(["build", "--release", "--app-bundle"])
        .arg(&app)
        .args(["--upload", "--json"])
        .env_clear()
        .env("PATH", dir.path())
        .env("HOME", dir.path())
        .env("XTOOLBOX_BIN", &tool)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json.to_string().contains("upload failed"));
    assert!(!json.to_string().contains("opaque"));
    assert_eq!(out.stderr, b"");
}

#[test]
fn human_upload_forwards_live_stderr_and_failure_keeps_ipa_and_retry_cmd() {
    let dir = TempDir::new().unwrap();
    let app = create_valid_app_bundle(dir.path(), "Demo").unwrap();
    fs::write(app.join("embedded.mobileprovision"), b"profile").unwrap();
    let ipa_out = dir.path().join("dist/Demo.ipa");
    let tool = dir.path().join("xtoolbox");
    fs::write(
        &tool,
        "#!/bin/sh\necho 'uploading Demo.ipa 50%...' >&2\necho 'simulated network drop' >&2\nexit 1\n",
    )
    .unwrap();
    executable::make_executable(&tool).unwrap();
    let out = Command::new(xdev_bin())
        .args(["build", "--release", "--app-bundle"])
        .arg(&app)
        .args(["--output"])
        .arg(&ipa_out)
        .args(["--upload"])
        .env_clear()
        .env("PATH", dir.path())
        .env("HOME", dir.path())
        .env("XTOOLBOX_BIN", &tool)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(ipa_out.is_file(), "completed IPA should remain on disk");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("uploading Demo.ipa 50%..."), "{stderr}");
    assert!(stderr.contains(&ipa_out.display().to_string()), "{stderr}");
    assert!(
        stderr.contains(&format!("xtoolbox upload {}", ipa_out.display())),
        "{stderr}"
    );
}

#[test]
fn cache_du_and_clean_cli_report_breakdown_and_reclaim_unlocked_entries() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("my-app");
    fs::create_dir_all(&proj).unwrap();
    let cache_dir = dir.path().join("cache-xdev");
    fs::create_dir_all(cache_dir.join("frameworks")).unwrap();
    fs::write(cache_dir.join("frameworks/Hermes.bin"), vec![1u8; 2048]).unwrap();
    let env_snap = xdev_runtime::toolchain::EnvSnapshot {
        xdev_cache_dir: Some(cache_dir.clone()),
        ..xdev_runtime::toolchain::EnvSnapshot::default()
    };
    let build_dir = xdev_runtime::build_common::resolve_build_root(&proj, &env_snap);
    fs::create_dir_all(&build_dir).unwrap();
    fs::write(build_dir.join("blob.o"), vec![2u8; 1024]).unwrap();

    let du_human = Command::new(xdev_bin())
        .args(["cache", "du"])
        .env_clear()
        .env("HOME", dir.path())
        .env("XDEV_CACHE_DIR", &cache_dir)
        .current_dir(&proj)
        .output()
        .unwrap();
    assert!(du_human.status.success());
    let du_text = String::from_utf8(du_human.stdout).unwrap();
    assert!(du_text.contains("shared xcframeworks"), "{du_text}");
    assert!(du_text.contains("total xdev cache:"), "{du_text}");

    let du_json = Command::new(xdev_bin())
        .args(["cache", "du", "--json"])
        .env_clear()
        .env("HOME", dir.path())
        .env("XDEV_CACHE_DIR", &cache_dir)
        .current_dir(&proj)
        .output()
        .unwrap();
    assert!(du_json.status.success());
    assert_eq!(du_json.stderr, [] as [u8; 0]);
    let du_val: serde_json::Value = serde_json::from_slice(&du_json.stdout).unwrap();
    assert_eq!(du_val["xdev_total_bytes"], 3072);

    let clean_proj = Command::new(xdev_bin())
        .args(["cache", "clean", "--project"])
        .arg(&proj)
        .arg("--json")
        .env_clear()
        .env("HOME", dir.path())
        .env("XDEV_CACHE_DIR", &cache_dir)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(clean_proj.status.success());
    assert!(!build_dir.exists());
    assert!(cache_dir.join("frameworks/Hermes.bin").is_file());

    let clean_all = Command::new(xdev_bin())
        .args(["cache", "clean", "--all", "--json"])
        .env_clear()
        .env("HOME", dir.path())
        .env("XDEV_CACHE_DIR", &cache_dir)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(clean_all.status.success());
    assert_eq!(clean_all.stderr, [] as [u8; 0]);
    assert!(!cache_dir.join("frameworks").exists());
}

#[test]
fn human_release_build_emits_timing_summary_while_json_stays_silent() {
    let dir = TempDir::new().unwrap();
    let app = create_valid_app_bundle(dir.path(), "Demo").unwrap();
    fs::write(app.join("embedded.mobileprovision"), b"profile").unwrap();
    let ipa_human = dir.path().join("dist/Demo-human.ipa");
    let ipa_json = dir.path().join("dist/Demo-json.ipa");

    let human = Command::new(xdev_bin())
        .args(["build", "--release", "--app-bundle"])
        .arg(&app)
        .args(["--output"])
        .arg(&ipa_human)
        .env_clear()
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let human_err = String::from_utf8(human.stderr).unwrap();
    assert!(
        human_err.contains("Timing: build ")
            && human_err.contains(" | archive ")
            && human_err.contains(" | total "),
        "{human_err}"
    );

    let json = Command::new(xdev_bin())
        .args(["build", "--release", "--app-bundle"])
        .arg(&app)
        .args(["--output"])
        .arg(&ipa_json)
        .arg("--json")
        .env_clear()
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(json.status.success());
    assert_eq!(json.stderr, [] as [u8; 0]);
}
