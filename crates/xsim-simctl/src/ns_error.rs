//! Failures in the form of Apple's `simctl`: an `NSError`, whose code modulo 256 is the exit code.

use crate::execute::{SimctlOutcome, push_fmt};

pub(crate) const HEADLINE: &str = "An error was encountered processing the command";
const SIM_ERROR: &str = "com.apple.CoreSimulator.SimError";
const POSIX: &str = "NSPOSIXErrorDomain";
const NOT_COMPLETED: &str = "The operation couldn’t be completed.";
const GUEST_MARK: &str = "Error Domain=";

/// Domain and code of an `NSError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NsError<'a> {
    domain: &'a str,
    code: i32,
}

impl<'a> NsError<'a> {
    pub(crate) const fn new(domain: &'a str, code: i32) -> Self {
        Self { domain, code }
    }

    pub(crate) const fn posix(code: i32) -> Self {
        Self::new(POSIX, code)
    }

    pub(crate) const fn sim(code: i32) -> Self {
        Self::new(SIM_ERROR, code)
    }

    /// The outcome with a line for each of `lines`.
    pub(crate) fn outcome(self, lines: &[&str]) -> SimctlOutcome {
        let mut text = format!("{HEADLINE} (domain={}, code={}):\n", self.domain, self.code);
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        // Zero is possible, as on a Mac: 3840 for a file that isn't JSON.
        SimctlOutcome::err(self.code & 0xff, text)
    }

    /// The outcome with the error that caused it below it.
    pub(crate) fn outcome_from(
        self,
        lines: &[&str],
        cause: Self,
        reasons: &[&str],
    ) -> SimctlOutcome {
        let mut outcome = self.outcome(lines);
        let NsError { domain, code } = cause;
        push_fmt(
            &mut outcome.stderr,
            format_args!("Underlying error (domain={domain}, code={code}):\n"),
        );
        for reason in reasons {
            push_fmt(&mut outcome.stderr, format_args!("\t{reason}\n"));
        }
        outcome
    }

    /// A failed request to the simulator: what failed, and why.
    pub(crate) fn request(self, what: &str, detail: &str, reason: &str) -> SimctlOutcome {
        self.outcome_from(&[what, reason], self, &[detail, reason])
    }
}

/// An operation that the state of the device doesn't allow, such as `boot device` on one that runs.
pub(crate) fn wrong_state(operation: &str, state: &str) -> SimctlOutcome {
    NsError::sim(405).outcome(&[&format!("Unable to {operation} in current state: {state}")])
}

/// A command that needs a booted device.
pub(crate) fn not_booted(state: &str) -> SimctlOutcome {
    wrong_state("lookup", state)
}

/// A folder that isn't there, for a file that was to be written into it. Apple names the file.
pub(crate) fn no_such_folder(file: &str) -> SimctlOutcome {
    let reason = "No such file or directory";
    NsError::new("NSCocoaErrorDomain", 4).outcome_from(
        &[
            &format!("The folder “{file}” doesn’t exist."),
            "The folder doesn’t exist.",
        ],
        NsError::posix(2),
        &[&format!("{NOT_COMPLETED} {reason}"), reason],
    )
}

/// A file or app that isn't there.
pub(crate) fn no_such_file() -> SimctlOutcome {
    let reason = "No such file or directory";
    NsError::posix(2).outcome(&[&format!("{NOT_COMPLETED} {reason}"), reason])
}

/// Turn the error that the simulator printed into Apple's form. `None` when it printed none.
pub(crate) fn from_guest(operation: &str, output: &str) -> Option<SimctlOutcome> {
    let error = GuestError::last(output)?;
    let what = summary(operation);
    let mut lines = vec![what.as_str()];
    let detail = error.detail();
    let mut reasons = vec![detail.as_str()];
    if let Some(reason) = error.reason() {
        lines.push(reason);
        reasons.push(reason);
    }
    Some(error.id.outcome_from(&lines, error.id, &reasons))
}

fn summary(operation: &str) -> String {
    match operation.split_once(' ') {
        Some(("install", _)) => "Simulator device failed to install the application.".to_owned(),
        Some(("openurl", url)) => format!("Simulator device failed to open {url}."),
        Some((verb @ ("launch" | "terminate" | "uninstall"), app)) => {
            format!("Simulator device failed to {verb} {app}.")
        }
        _ => "Simulator device failed to complete the requested operation.".to_owned(),
    }
}

/// The parts of `-[NSError description]`.
struct GuestError<'a> {
    id: NsError<'a>,
    text: Option<&'a str>,
    failure: Option<&'a str>,
    failure_reason: Option<&'a str>,
}

impl<'a> GuestError<'a> {
    /// The error of the last try. Tries begin their lines alike, and other ways come after them.
    fn last(output: &'a str) -> Option<Self> {
        let mut tries = output.lines().filter_map(|line| {
            let (before, _) = line.split_once(GUEST_MARK)?;
            Some((before, line))
        });
        let (first, line) = tries.next()?;
        let (_, line) = tries
            .rfind(|(before, _)| *before == first)
            .unwrap_or((first, line));
        // The description can go on for more lines.
        let start = output.rfind(line)?;
        let (_, rest) = output.get(start..)?.split_once(GUEST_MARK)?;
        Self::parse(rest)
    }

    fn parse(rest: &'a str) -> Option<Self> {
        let (domain, rest) = rest.split_once(" Code=")?;
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '-')
            .unwrap_or(rest.len());
        let (code, rest) = rest.split_at_checked(end)?;
        let (text, info) = rest.split_once(" UserInfo={").unwrap_or((rest, ""));
        let text = text.trim().trim_matches('"');
        Some(Self {
            id: NsError::new(domain, code.parse().ok()?),
            text: Some(text).filter(|text| !text.is_empty() && *text != "(null)"),
            failure: user_info(info, "NSLocalizedFailure"),
            failure_reason: user_info(info, "NSLocalizedFailureReason"),
        })
    }

    fn reason(&self) -> Option<&'a str> {
        let posix = self.text.filter(|_| self.id.domain == POSIX);
        self.failure_reason.or(posix)
    }

    fn detail(&self) -> String {
        match (self.failure, self.reason(), self.text) {
            (Some(failure), Some(reason), _) => format!("{failure} {reason}"),
            (Some(failure), None, _) => failure.to_owned(),
            (None, Some(reason), _) => format!("{NOT_COMPLETED} {reason}"),
            (None, None, Some(text)) => text.to_owned(),
            (None, None, None) => {
                let NsError { domain, code } = self.id;
                format!("{NOT_COMPLETED} ({domain} error {code}.)")
            }
        }
    }
}

/// The value of `key`, without looking into the errors that are values themselves.
fn user_info<'a>(info: &'a str, key: &str) -> Option<&'a str> {
    let mut depth = 0_usize;
    let mut start = 0;
    for (at, c) in info.char_indices() {
        let ends = match c {
            '{' | '(' => {
                depth += 1;
                false
            }
            '}' | ')' if depth > 0 => {
                depth -= 1;
                false
            }
            '}' => true,
            // A comma inside a sentence doesn't begin the next key.
            ',' => {
                depth == 0
                    && info.get(at..).is_some_and(|rest| {
                        rest.trim_start_matches([',', ' '])
                            .split(['=', ' '])
                            .next()
                            .is_some_and(|word| {
                                word.starts_with(['N', 'B', '_', 'F', 'S']) && word.len() > 6
                            })
                    })
            }
            _ => false,
        };
        if ends {
            let entry = info.get(start..at)?.trim_start_matches([',', ' ']);
            if let Some((name, value)) = entry.split_once('=')
                && name == key
            {
                return Some(value);
            }
            if c == '}' {
                return None;
            }
            start = at;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_are_the_low_byte_of_the_error() {
        for (error, code) in [
            (NsError::sim(405), 149),
            (NsError::sim(403), 147),
            (NsError::posix(22), 22),
            (NsError::new("NSCocoaErrorDomain", 260), 4),
            (NsError::new("NSCocoaErrorDomain", 3840), 0),
        ] {
            assert_eq!(error.outcome(&[]).exit_code, code, "{error:?}");
        }
        assert_eq!(
            wrong_state("boot device", "Booted").stderr,
            "An error was encountered processing the command (domain=com.apple.CoreSimulator.SimError, code=405):\n\
             Unable to boot device in current state: Booted\n"
        );
    }

    /// Left: what the simulator prints. Right: what simctl on a Mac prints about the same call.
    #[test]
    fn errors_of_the_simulator_read_as_on_a_mac() {
        for (operation, guest, code, expected) in [
            (
                "terminate com.example.none",
                "terminateApplication -> w=0 ok=0 err=Error Domain=NSPOSIXErrorDomain Code=3 \"No such process\" UserInfo={NSLocalizedFailure=The request to terminate \"com.example.none\" failed., NSLocalizedFailureReason=found nothing to terminate, BSErrorCodeDescription=No such process}\n",
                3,
                "An error was encountered processing the command (domain=NSPOSIXErrorDomain, code=3):\n\
                 Simulator device failed to terminate com.example.none.\n\
                 found nothing to terminate\n\
                 Underlying error (domain=NSPOSIXErrorDomain, code=3):\n\
                 \tThe request to terminate \"com.example.none\" failed. found nothing to terminate\n\
                 \tfound nothing to terminate\n",
            ),
            (
                "launch com.example.none",
                "FBSOpenApplicationService err=Error Domain=FBSOpenApplicationServiceErrorDomain Code=3 \"busy\"\n\
                 FBSOpenApplicationService err=Error Domain=FBSOpenApplicationServiceErrorDomain Code=4 \"The request to open \"com.example.none\" failed.\" UserInfo={NSUnderlyingError=0x70ca {Error Domain=FBSOpenApplicationErrorDomain Code=4 \"nil\" UserInfo={BSErrorCodeDescription=NotFound, NSLocalizedFailureReason=returned nil}}, FBSOpenApplicationRequestID=0x4e7a}\n\
                 FBSSystemService openApplication err=Error Domain=Other Code=9 \"x\"\n",
                4,
                "An error was encountered processing the command (domain=FBSOpenApplicationServiceErrorDomain, code=4):\n\
                 Simulator device failed to launch com.example.none.\n\
                 Underlying error (domain=FBSOpenApplicationServiceErrorDomain, code=4):\n\
                 \tThe request to open \"com.example.none\" failed.\n",
            ),
            (
                "openurl none://open",
                "openURL: -> raw=0x0 err=Error Domain=LSApplicationWorkspaceErrorDomain Code=115 \"(null)\" UserInfo={_LSFile=LSDOpenService.mm, _LSLine=282}\n",
                115,
                "An error was encountered processing the command (domain=LSApplicationWorkspaceErrorDomain, code=115):\n\
                 Simulator device failed to open none://open.\n\
                 Underlying error (domain=LSApplicationWorkspaceErrorDomain, code=115):\n\
                 \tThe operation couldn’t be completed. (LSApplicationWorkspaceErrorDomain error 115.)\n",
            ),
            (
                "openurl https://x.invalid/",
                "err=Error Domain=NSPOSIXErrorDomain Code=60 \"Operation timed out\"",
                60,
                "An error was encountered processing the command (domain=NSPOSIXErrorDomain, code=60):\n\
                 Simulator device failed to open https://x.invalid/.\n\
                 Operation timed out\n\
                 Underlying error (domain=NSPOSIXErrorDomain, code=60):\n\
                 \tThe operation couldn’t be completed. Operation timed out\n\
                 \tOperation timed out\n",
            ),
        ] {
            let outcome = from_guest(operation, guest).unwrap();
            assert_eq!(outcome.stderr, expected);
            assert_eq!((outcome.exit_code, outcome.stdout.as_str()), (code, ""));
        }
    }

    #[test]
    fn other_output_of_the_simulator_is_no_error_of_apple() {
        for guest in [
            "",
            "openURL timed out",
            "Error Domain=",
            "Error Domain=X Code=",
            "Error Domain=X Code=abc",
        ] {
            assert_eq!(from_guest("launch app", guest), None, "{guest}");
        }
    }
}
