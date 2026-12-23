//! Helper shared by the unit tests of this crate.

use std::io;
use std::path::Path;
use std::process::Command;

/// Make a script that this process has just written executable, so that it can be started at once.
///
/// A child forked by a concurrent test inherits every open descriptor until it executes its
/// program. Such a child can still hold the script open for writing, and starting it then fails
/// with `ETXTBSY`. A copy made by another process is a file that no test ever had open.
pub(crate) fn make_executable(path: &Path) -> io::Result<()> {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"cp "$1" "$1.new" && chmod 755 "$1.new" && mv "$1.new" "$1""#,
            "sh",
        ])
        .arg(path)
        // Some tests run with a `PATH` that contains only their mock programs.
        .env("PATH", "/usr/bin:/bin")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "copy {} failed: {status}",
            path.display()
        )))
    }
}
