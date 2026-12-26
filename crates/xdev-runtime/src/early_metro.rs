//! Metro started while `xdev run:ios` installs the app, kept off the terminal until launch.

use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::io::{FdFlags, fcntl_setfd};
use xdev_core::error::XdevError;
use xdev_core::overlay::SafeOutputRoot;

use crate::metro::{DevServerPlan, ManagedDevServer};

const GATE_SUBDIR: &str = "shims/metro-gate";
const GATE_FILENAME: &str = "metro-terminal-gate.cjs";
const GATE_CJS: &str = include_str!("metro_terminal_gate.cjs");
/// The gate script stops recording at 1 MiB plus a short notice.
const HELD_OUTPUT_BYTES_MAX: u64 = 2 * 1024 * 1024;
const RELEASE_POLL: Duration = Duration::from_millis(100);
const RELEASE_POLLS_MAX: u32 = 600;

/// A dev server whose output is held back and that cannot use the terminal yet.
///
/// Dropping it stops the server. If `xdev` dies first, the gate socket closes and the server
/// stops itself.
#[derive(Debug)]
pub(crate) struct GatedServer {
    server: ManagedDevServer,
    gate: UnixStream,
    output: HeldOutput,
}

/// Metro output that has not reached the terminal. The file is removed on drop.
#[derive(Debug)]
struct HeldOutput(PathBuf);

impl HeldOutput {
    fn read(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Ok(file) = File::open(&self.0) {
            drop(file.take(HELD_OUTPUT_BYTES_MAX).read_to_end(&mut bytes));
        }
        bytes
    }
}

impl Drop for HeldOutput {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.0));
    }
}

impl GatedServer {
    /// Starts the Node dev server in `plan` behind a gate whose files live in `build_root`.
    pub(crate) fn spawn(plan: &DevServerPlan, build_root: &Path) -> Result<Self, XdevError> {
        let dir =
            SafeOutputRoot::open_or_create(build_root)?.open_subdir(Path::new(GATE_SUBDIR))?;
        dir.write_if_changed(Path::new(GATE_FILENAME), GATE_CJS.as_bytes())?;
        let script = dir.assert_contained(Path::new(GATE_FILENAME))?;
        let log = PathBuf::from(format!("held-{}.log", plan.port));
        dir.write_if_changed(&log, b"")?;
        let output = HeldOutput(dir.assert_contained(&log)?);

        let socket_error = |err: std::io::Error| XdevError::io(&output.0, &err);
        let (gate, server_end) = UnixStream::pair().map_err(socket_error)?;
        gate.set_read_timeout(Some(RELEASE_POLL))
            .map_err(socket_error)?;
        // Only the server's end may be inherited: a copy of the other end would keep it open.
        fcntl_setfd(&server_end, FdFlags::empty()).map_err(|err| socket_error(err.into()))?;

        let mut gated = plan.clone();
        gated.args.splice(
            0..0,
            ["-r".to_owned(), script.to_string_lossy().into_owned()],
        );
        gated.env_overrides.extend([
            (
                "XDEV_METRO_GATE_FD".to_owned(),
                server_end.as_raw_fd().to_string(),
            ),
            (
                "XDEV_METRO_GATE_LOG".to_owned(),
                output.0.to_string_lossy().into_owned(),
            ),
        ]);
        let server = ManagedDevServer::spawn_background(&gated, false)?;
        Ok(Self {
            server,
            gate,
            output,
        })
    }

    /// Hands the terminal to the server and returns once its held output is printed.
    ///
    /// Returns `None` after printing that output to `stderr` when the server has stopped.
    pub(crate) fn release(mut self, stderr: &mut dyn Write) -> Option<ManagedDevServer> {
        drop(self.gate.write_all(b"1"));
        for _ in 0..RELEASE_POLLS_MAX {
            match self.gate.read(&mut [0u8; 1]) {
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) && self.server.is_running() => {}
                // The server has printed its output, or has stopped.
                _ => break,
            }
        }
        if self.server.is_running() {
            return Some(self.server);
        }
        drop(stderr.write_all(&self.output.read()));
        None
    }
}

#[cfg(target_os = "linux")]
#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use tempfile::TempDir;
    use xdev_core::cli::{Command as Cli, parse_command};
    use xdev_core::model::{HostPlatform, ProjectKind, RunIosOptions};

    use super::GATE_CJS;
    use crate::metro::{EarlyDevServer, MetroStatusProbe, RunIosDevServer, probe_metro_status};
    use crate::toolchain::{EnvSnapshot, ToolchainProbe, probe_toolchain};

    /// Serves `/status` like Metro and records each start in `starts`.
    const FAKE_METRO: &str = r"
const fs = require('fs');
fs.appendFileSync('starts', 'start\n');
console.log('metro banner');
if (fs.existsSync('crash-once')) {
    fs.unlinkSync('crash-once');
    throw new Error('metro config is broken');
}
const port = Number(process.argv[process.argv.indexOf('--port') + 1]);
require('fake-http')
    .createServer((_, response) => response.end('packager-status:running'))
    .listen(port, '127.0.0.1');
";

    struct Fixture {
        options: RunIosOptions,
        probe: ToolchainProbe,
        env: EnvSnapshot,
        dir: TempDir,
    }

    impl Fixture {
        /// Returns `None` on hosts without Node.
        fn new() -> Option<Self> {
            let node = PathBuf::from("node");
            Command::new(&node)
                .arg("--version")
                .output()
                .ok()
                .filter(|run| run.status.success())?;
            let dir = TempDir::new().unwrap();
            // As pnpm lays it out: the CLI is a symlink, and its dependencies are only next to its
            // real folder.
            let modules = dir.path().join("node_modules");
            let store = modules.join(".pnpm/node_modules");
            for (file, content) in [
                ("react-native/cli.js", FAKE_METRO),
                ("fake-http/index.js", "module.exports = require('http');"),
            ] {
                let path = store.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            symlink(store.join("react-native"), modules.join("react-native")).unwrap();
            let port = TcpListener::bind("127.0.0.1:0")
                .and_then(|listener| listener.local_addr())
                .unwrap()
                .port();
            let args = ["run:ios", "--port", &port.to_string()].map(str::to_owned);
            let Cli::RunIos(options) = parse_command(&args, dir.path()).unwrap() else {
                return None;
            };
            Some(Self {
                options,
                probe: ToolchainProbe {
                    node_bin: Some(node),
                    ..probe_toolchain(HostPlatform::Linux, &EnvSnapshot::default())
                },
                env: EnvSnapshot {
                    xdev_build_dir: Some(dir.path().join("build")),
                    ..EnvSnapshot::default()
                },
                dir,
            })
        }

        fn server(&self, kind: ProjectKind) -> RunIosDevServer<'_> {
            RunIosDevServer {
                kind,
                options: &self.options,
                has_expo_dev_client: false,
                probe: &self.probe,
                env: &self.env,
                xdev_exe: None,
            }
        }

        fn start_early(&self) -> Option<EarlyDevServer> {
            self.server(ProjectKind::BareReactNative)
                .start_before_install(&mut Vec::new())
        }

        fn starts(&self) -> usize {
            fs::read_to_string(self.dir.path().join("starts"))
                .unwrap_or_default()
                .lines()
                .count()
        }

        fn held_log(&self) -> PathBuf {
            let name = format!("held-{}.log", self.options.port);
            self.dir.path().join("build/shims/metro-gate").join(name)
        }

        fn status(&self) -> MetroStatusProbe {
            probe_metro_status(self.options.port, Duration::from_secs(1))
        }
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "{what}");
            sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn early_metro_loads_during_the_install_and_is_the_one_that_is_used() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let early = fixture.start_early().unwrap();
        // Nothing has asked for a ready server yet.
        wait_for("Metro did not load before the launch stage", || {
            fixture.status() == MetroStatusProbe::Ready
        });
        assert_eq!(
            fs::read_to_string(fixture.held_log()).unwrap(),
            "metro banner\n"
        );

        let mut stderr = Vec::new();
        let released = Instant::now();
        let server = fixture
            .server(ProjectKind::BareReactNative)
            .ensure_ready(Some(early), None, &mut stderr)
            .unwrap()
            .unwrap();
        // Far below the limit that applies when the server never confirms its release.
        assert!(released.elapsed() < Duration::from_secs(30));
        assert_eq!(fixture.starts(), 1);
        assert!(!fixture.held_log().exists());
        assert!(String::from_utf8_lossy(&stderr).starts_with("Metro ready at "));
        drop(server);
        assert_eq!(fixture.status(), MetroStatusProbe::NotListening);
    }

    #[test]
    fn failed_install_leaves_no_metro_port_or_held_output() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        // Stopped before Node has loaded, and while serving.
        drop(fixture.start_early().unwrap());
        assert_eq!(fixture.status(), MetroStatusProbe::NotListening);
        let early = fixture.start_early().unwrap();
        wait_for("Metro did not load", || {
            fixture.status() == MetroStatusProbe::Ready
        });
        drop(early);
        assert_eq!(fixture.status(), MetroStatusProbe::NotListening);
        assert!(!fixture.held_log().exists());
    }

    #[test]
    fn metro_crash_during_the_install_is_shown_and_metro_starts_again() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        fs::write(fixture.dir.path().join("crash-once"), "").unwrap();
        let early = fixture.start_early().unwrap();
        wait_for("the crash was not recorded", || {
            fs::read_to_string(fixture.held_log()).is_ok_and(|log| log.contains("is broken"))
        });
        let mut stderr = Vec::new();
        let server = fixture
            .server(ProjectKind::BareReactNative)
            .ensure_ready(Some(early), None, &mut stderr)
            .unwrap();
        assert!(server.is_some());
        assert_eq!(fixture.starts(), 2);
        let stderr = String::from_utf8(stderr).unwrap();
        let order = [
            "metro banner",
            "metro config is broken",
            "note: Metro stopped while the app was installing",
            "before launch...",
            "Metro ready at ",
        ]
        .map(|text| stderr.find(text));
        assert!(order.iter().all(Option::is_some), "{stderr}");
        assert!(order.is_sorted(), "{stderr}");
    }

    #[test]
    fn early_start_leaves_busy_ports_and_nitro_ui_to_the_launch_stage() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let nitro = fixture.server(ProjectKind::NitroUi);
        assert!(nitro.start_before_install(&mut Vec::new()).is_none());
        let _listener = TcpListener::bind(("127.0.0.1", fixture.options.port)).unwrap();
        let mut stderr = Vec::new();
        let busy = fixture.server(ProjectKind::BareReactNative);
        assert!(busy.start_before_install(&mut stderr).is_none());
        assert_eq!(stderr, b"");
        assert_eq!(fixture.starts(), 0);
    }

    /// Runs `test` in Node with a fake terminal on stdin and `gate.cjs` loaded.
    fn run_gate_script(node: &Path, test: &str) {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("gate.cjs"), GATE_CJS).unwrap();
        let harness = r"
const assert = require('assert');
const fs = require('fs');
const net = require('net');
setTimeout(() => process.exit(3), 30000);
const calls = [];
const stdin = {
    isRaw: false,
    __proto__: {
        setRawMode(mode) { calls.push(`raw ${mode}`); this.isRaw = mode; return this; },
        _read() { calls.push('read'); },
    },
};
Object.defineProperty(process, 'stdin', { value: stdin });
require('tty').isatty = (fd) => fd === 0;
const written = [];
for (const name of ['stdout', 'stderr']) {
    class Terminal extends require('stream').Writable {
        _write(chunk, _, done) { written.push(`${name} ${chunk}`); done(); }
    }
    const stream = new Terminal();
    Object.defineProperty(process, name, { value: stream });
}
const server = net.createServer().listen('gate.sock', () => {
    const client = net.connect('gate.sock');
    server.on('connection', (owner) => client.on('ready', () => {
        process.env.XDEV_METRO_GATE_FD = String(client._handle.fd);
        process.env.XDEV_METRO_GATE_LOG = 'held.log';
        fs.writeFileSync('held.log', '');
        require('./gate.cjs');
        server.close();
        run(owner);
    }));
});
";
        let output = Command::new(node)
            .current_dir(dir.path())
            .args(["-e", &format!("{harness}\n{test}")])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn gate_keeps_metro_off_the_terminal_until_it_is_released() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        run_gate_script(
            fixture.probe.node_bin.as_deref().unwrap(),
            r"
function run(owner) {
    assert.strictEqual(process.env.XDEV_METRO_GATE_FD, undefined);
    process.stdin.setRawMode(true);
    process.stdin._read();
    assert.strictEqual(process.stdin.isRaw, true);
    process.stdout.write('one', () => {
        process.stderr.write('two');
        setTimeout(() => {
            assert.deepStrictEqual([calls, written], [[], []]);
            assert.strictEqual(fs.readFileSync('held.log', 'utf8'), 'onetwo');
            owner.write('1');
            owner.on('close', () => {
                process.stdout.write('three');
                process.stdin.setRawMode(false);
                assert.deepStrictEqual(calls, ['raw true', 'read', 'raw false']);
                assert.deepStrictEqual(written, ['stdout one', 'stderr two', 'stdout three']);
                assert.strictEqual(fs.readFileSync('held.log', 'utf8'), '');
                process.exit(0);
            });
            owner.resume();
        }, 50);
    });
}
",
        );
    }
}
