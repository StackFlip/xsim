//! What `simctl bootstatus` prints while a simulator starts, in Apple's form.

use std::io::{self, Write as _};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::store::StoredDevice;

/// A step of the start, with Apple's number for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Booting,
    /// There is no picture yet.
    BackBoard,
    /// The Home screen is still missing.
    SystemApp,
    Finished,
}

impl Step {
    const fn number(self) -> u32 {
        match self {
            Self::Booting => 0,
            Self::BackBoard => 1,
            Self::SystemApp => 4,
            Self::Finished => u32::MAX,
        }
    }

    const fn text(self) -> &'static str {
        match self {
            Self::Booting => "Booting",
            Self::BackBoard => "Waiting on BackBoard",
            Self::SystemApp => "Waiting on System App",
            Self::Finished => "Finished",
        }
    }
}

/// Prints each line at once, or keeps them all for a caller that wants the whole text.
#[derive(Debug)]
pub(crate) struct Report {
    start: Instant,
    live: bool,
    kept: String,
}

impl Report {
    pub(crate) fn new(device: &StoredDevice, live: bool) -> Self {
        let mut report = Self {
            start: Instant::now(),
            live,
            kept: String::new(),
        };
        let (name, udid) = (&device.name, &device.udid);
        report.print(&format!("Monitoring boot status for {name} ({udid}).\n"));
        report
    }

    pub(crate) fn print(&mut self, text: &str) {
        if self.live {
            let mut out = io::stdout().lock();
            // The exit code still counts when nobody reads the text.
            drop(out.write_all(text.as_bytes()).and_then(|()| out.flush()));
        } else {
            self.kept.push_str(text);
        }
    }

    pub(crate) fn step(&mut self, step: Step) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        self.print(&block(step, now, self.start.elapsed()));
    }

    /// The text for standard output that is not printed yet.
    pub(crate) fn rest(self) -> String {
        self.kept
    }
}

fn block(step: Step, now: u64, elapsed: Duration) -> String {
    let date = crate::dates::utc_seconds(now)
        .replace('T', " ")
        .replace('Z', " +0000");
    let ended = if step == Step::Finished { "YES" } else { "NO" };
    let seconds = elapsed.as_secs();
    format!(
        "[{date}] Status={}, isTerminal={ended}, Elapsed={:02}:{:02}.\n\t{}\n\n",
        step.number(),
        seconds / 60,
        seconds % 60,
        step.text()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_looks_as_on_a_mac() {
        assert_eq!(
            block(Step::BackBoard, 1_798_706_931, Duration::from_secs(7)),
            "[2026-12-31 08:48:51 +0000] Status=1, isTerminal=NO, Elapsed=00:07.\n\tWaiting on BackBoard\n\n"
        );
        assert_eq!(
            block(Step::Finished, 1_798_706_931, Duration::from_secs(151)),
            "[2026-12-31 08:48:51 +0000] Status=4294967295, isTerminal=YES, Elapsed=02:31.\n\tFinished\n\n"
        );
    }
}
