//! Host clipboard synchronization helper (`wl-copy`/`wl-paste`, `xclip`, or `xsel`).

use std::ffi::OsStr;
use std::io::Write;
use std::process::{Child, Command, Stdio};

/// Host clipboard CLI backend detected on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardTool {
    Wayland,
    Xclip,
    Xsel,
}

impl ClipboardTool {
    /// Detect the first working host clipboard tool (`wl-paste` -> `xclip` -> `xsel`).
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "host clipboard environment boundary"
    )]
    pub fn detect() -> Option<Self> {
        Self::detect_with(
            std::env::var_os("WAYLAND_DISPLAY").as_deref(),
            |bin, arg| {
                Command::new(bin)
                    .arg(arg)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            },
        )
    }

    fn detect_with(display: Option<&OsStr>, probe: impl Fn(&str, &str) -> bool) -> Option<Self> {
        if display.is_some_and(|name| !name.is_empty()) && probe("wl-paste", "--version") {
            Some(Self::Wayland)
        } else if probe("xclip", "-version") {
            Some(Self::Xclip)
        } else if probe("xsel", "--version") {
            Some(Self::Xsel)
        } else {
            None
        }
    }

    /// Read plain UTF-8 text from the host clipboard.
    ///
    /// # Errors
    /// Returns a diagnostic message when the tool fails or returns non-UTF-8 output.
    pub fn read_text(self) -> Result<String, String> {
        let (bin, args): (&str, &[&str]) = match self {
            Self::Wayland => ("wl-paste", &["--no-newline"]),
            Self::Xclip => ("xclip", &["-o", "-selection", "clipboard"]),
            Self::Xsel => ("xsel", &["--output", "--clipboard"]),
        };
        let out = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("{bin} failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{bin} exited with {}: {}", out.status, err.trim()));
        }
        String::from_utf8(out.stdout).map_err(|e| format!("clipboard text not UTF-8: {e}"))
    }

    /// Write plain UTF-8 text to the host clipboard.
    ///
    /// # Errors
    /// Returns a diagnostic message when spawning or writing stdin fails.
    pub fn write_text(self, text: &str) -> Result<(), String> {
        let (bin, args): (&str, &[&str]) = match self {
            Self::Wayland => ("wl-copy", &[]),
            Self::Xclip => ("xclip", &["-i", "-selection", "clipboard"]),
            Self::Xsel => ("xsel", &["--input", "--clipboard"]),
        };
        let mut child = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{bin} spawn failed: {e}"))?;
        Self::write_and_wait(bin, &mut child, text)
    }

    fn write_and_wait(bin: &str, child: &mut Child, text: &str) -> Result<(), String> {
        let write = child
            .stdin
            .take()
            .ok_or_else(|| format!("{bin} missing stdin"))
            .and_then(|mut stdin| {
                stdin
                    .write_all(text.as_bytes())
                    .map_err(|e| format!("{bin} stdin write failed: {e}"))
            });
        if write.is_err() {
            drop(child.kill());
        }
        let status = child
            .wait()
            .map_err(|e| format!("{bin} wait failed: {e}"))?;
        write?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{bin} exited with {status}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_wayland_without_a_display() {
        for display in [None, Some(OsStr::new(""))] {
            assert_eq!(
                ClipboardTool::detect_with(display, |_, _| true),
                Some(ClipboardTool::Xclip)
            );
            assert_eq!(
                ClipboardTool::detect_with(display, |bin, _| bin == "xsel"),
                Some(ClipboardTool::Xsel)
            );
        }
        assert_eq!(
            ClipboardTool::detect_with(Some(OsStr::new("wayland-0")), |_, _| true),
            Some(ClipboardTool::Wayland)
        );
    }

    #[test]
    fn broken_pipe_reaps_writer() {
        use std::io::Read;
        let mut child = Command::new("sh")
            .args(["-c", "exec 0<&-; printf x; exec sleep 5"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
        let result = ClipboardTool::write_and_wait("test", &mut child, "broken");
        assert!(result.unwrap_err().contains("stdin write failed"));
        assert!(!std::path::Path::new(&format!("/proc/{}", child.id())).exists());
    }
}
