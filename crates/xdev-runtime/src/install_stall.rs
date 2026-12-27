//! Notices when a device stops making progress on an app installation.
//!
//! `xtool` reports `[Installing] N%` while it uploads the app and `[Verifying] N%` while the
//! device installs it. Only the second part can wait for an open app, so only that is watched.

use std::time::Duration;

use crate::dvt_launch::{DvtLaunchError, DvtTarget};

/// Restarts per installation; one is enough unless the app is opened again in the meantime.
const RESTARTS_MAX: u32 = 3;

/// Restarts the target app if its executable is running, and returns whether it was.
///
/// Tests replace the real backend to simulate a device.
pub(crate) type AppRestarter = fn(&DvtTarget<'_>, &str) -> Result<bool, DvtLaunchError>;

/// Watches the progress line of one `xtool install` run.
pub(crate) struct InstallStall {
    limit: Duration,
    status: String,
    since: Duration,
    restarts_left: u32,
}

impl InstallStall {
    pub(crate) const fn new(limit: Duration) -> Self {
        Self {
            limit,
            status: String::new(),
            since: Duration::ZERO,
            restarts_left: RESTARTS_MAX,
        }
    }

    /// Returns `true` when the device has shown the same progress for the whole limit.
    ///
    /// The limit then starts over, a bounded number of times.
    pub(crate) fn observe(&mut self, elapsed: Duration, status: &str) -> bool {
        let status = status.trim();
        if status != self.status {
            status.clone_into(&mut self.status);
            self.since = elapsed;
            return false;
        }
        let stalled = self.restarts_left > 0
            && is_installing_on_device(status)
            && elapsed.saturating_sub(self.since) >= self.limit;
        if stalled {
            self.since = elapsed;
            self.restarts_left -= 1;
        }
        stalled
    }
}

/// A finished upload stays at 100% until the device reports its first step.
fn is_installing_on_device(status: &str) -> bool {
    status.starts_with("[Verifying]") || status == "[Installing] 100%"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stalls(statuses: &[&str]) -> Vec<usize> {
        let mut stall = InstallStall::new(Duration::from_secs(3));
        let observe = |(second, status): (usize, &&str)| {
            let elapsed = Duration::from_secs(u64::try_from(second).unwrap());
            stall.observe(elapsed, status).then_some(second)
        };
        statuses.iter().enumerate().filter_map(observe).collect()
    }

    #[test]
    fn reports_a_device_that_stops_installing_a_bounded_number_of_times() {
        assert_eq!(stalls(&["[Verifying]  60%"; 30]), [3, 6, 9]);
        assert_eq!(stalls(&["[Installing] 100%"; 5]), [3]);
    }

    #[test]
    fn progress_and_work_on_this_computer_are_never_a_stall() {
        for status in [
            "",
            "[Provisioning]  66%",
            "[Packaging] ...",
            "[Installing]  99%",
        ] {
            assert_eq!(stalls(&[status; 30]), [0; 0], "{status}");
        }
        let moving = [
            "[Installing] 100%",
            "[Installing] 100%",
            "[Verifying]  20%",
            "[Verifying]  20%",
            "[Verifying]  40%",
            "[Verifying]  40%",
            "[Verifying]  40%",
        ];
        assert_eq!(stalls(&moving), [0; 0]);
    }
}
