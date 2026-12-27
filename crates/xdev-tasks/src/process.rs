//! Child processes with a time limit and captured output.

use std::io::{ErrorKind, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::{Result, TaskError};

const POLL: Duration = Duration::from_millis(5);
/// Attempts to start a program that is briefly busy, see [`start`].
const STARTS_MAX: u32 = 20;

/// What a finished process returned.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Runs `command` without input and collects its output. Kills it at the limit. The limit also covers
/// the output, which a process started by `command` can hold open after `command` has ended.
pub(crate) fn capture(command: &mut Command, limit: Duration) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let end = Instant::now() + limit;
    let mut child =
        start(command).map_err(|error| TaskError::new(format!("cannot start {name}: {error}")))?;
    let stdout = collect(child.stdout.take());
    let stderr = collect(child.stderr.take());
    let late = || TaskError::new(format!("{name} timed out after {}s", limit.as_secs()));
    let status = wait(&mut child, end)?.ok_or_else(late)?;
    Ok(Output {
        status,
        stdout: text(&stdout, end)?.ok_or_else(late)?,
        stderr: text(&stderr, end)?.ok_or_else(late)?,
    })
}

/// Linux refuses to start a file that is still open for writing. A script written a moment ago can be
/// in that state while another thread starts a process, which briefly inherits the open file.
fn start(command: &mut Command) -> std::io::Result<Child> {
    for _ in 1..STARTS_MAX {
        match command.spawn() {
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy => thread::sleep(POLL),
            result => return result,
        }
    }
    command.spawn()
}

type Collector = mpsc::Receiver<std::io::Result<Vec<u8>>>;

// Read both pipes at the same time, so a full pipe never blocks the child.
fn collect(pipe: Option<impl Read + Send + 'static>) -> Collector {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
        // Nobody is listening any more if the time limit has passed.
        let _ignored = sender.send(result.map(|_| bytes));
    });
    receiver
}

fn text(collector: &Collector, end: Instant) -> Result<Option<String>> {
    match collector.recv_timeout(end.saturating_duration_since(Instant::now())) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes?).into_owned())),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(TaskError::new("cannot read the output of a process"))
        }
    }
}

fn wait(child: &mut Child, end: Instant) -> Result<Option<ExitStatus>> {
    while Instant::now() < end {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        thread::sleep(POLL);
    }
    child.kill()?;
    child.wait()?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn waits_for_a_program_that_is_still_open_for_writing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script");
        std::fs::write(&path, "#!/bin/sh\necho ready\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut command = Command::new(&path);
        assert_eq!(
            command.spawn().unwrap_err().kind(),
            ErrorKind::ExecutableFileBusy
        );
        let release = thread::spawn(move || {
            thread::sleep(POLL * 4);
            drop(writer);
        });
        let output = capture(&mut command, Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout, "ready\n");
        release.join().unwrap();
    }

    #[test]
    fn the_limit_covers_output_held_open_by_another_process() {
        let start = Instant::now();
        let error = capture(
            Command::new("sh").args(["-c", "sleep 3 & echo done"]),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(error.0.contains("timed out"), "{}", error.0);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn collects_both_streams_and_the_status() {
        let output = capture(
            Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(
            (output.stdout.as_str(), output.stderr.as_str()),
            ("out\n", "err\n")
        );
    }

    #[test]
    fn stops_a_process_at_the_limit() {
        let error =
            capture(Command::new("sleep").arg("30"), Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }
}
