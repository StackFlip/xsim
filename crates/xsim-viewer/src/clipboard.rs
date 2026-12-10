//! Host clipboard synchronization helper (`wl-copy`/`wl-paste`, `xclip`, or `xsel`).

use std::io::Write;
use std::process::{Command, Stdio};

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
    pub fn detect() -> Option<Self> {
        let probes: [(&[&str], Self); 3] = [
            (&["wl-paste", "--version"], Self::Wayland),
            (&["xclip", "-version"], Self::Xclip),
            (&["xsel", "--version"], Self::Xsel),
        ];
        for (cmd_args, kind) in probes {
            if let Some((bin, args)) = cmd_args.split_first()
                && Command::new(bin)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            {
                return Some(kind);
            }
        }
        None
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
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{bin} spawn failed: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("{bin} stdin write failed: {e}"))?;
            drop(stdin);
        }
        let status = child
            .wait()
            .map_err(|e| format!("{bin} wait failed: {e}"))?;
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
    fn detect_completes_cleanly_without_panics() {
        assert!(matches!(ClipboardTool::detect(), Some(_) | None));
    }
}
