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

/// A kind of content that we copy between computer and simulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    Text,
    Png,
    Jpeg,
    Gif,
    Tiff,
    Heic,
}

impl ClipboardKind {
    /// The kinds of pictures, the preferred one first.
    pub const PICTURES: [Self; 5] = [Self::Png, Self::Jpeg, Self::Gif, Self::Tiff, Self::Heic];

    /// The name on Linux.
    #[must_use]
    pub fn mime(self) -> &'static str {
        match self {
            Self::Text => "text/plain",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Tiff => "image/tiff",
            Self::Heic => "image/heic",
        }
    }

    /// Apple's name (uniform type identifier).
    #[must_use]
    pub fn uti(self) -> &'static str {
        match self {
            Self::Text => "public.utf8-plain-text",
            Self::Png => "public.png",
            Self::Jpeg => "public.jpeg",
            Self::Gif => "com.compuserve.gif",
            Self::Tiff => "public.tiff",
            Self::Heic => "public.heic",
        }
    }

    /// What to copy from a clipboard that offers these types. A browser offers a copied picture as HTML too, so HTML
    /// counts as text only without a picture.
    fn choose(offered: &str) -> Option<Self> {
        let has = |wanted: &dyn Fn(&str) -> bool| offered.lines().any(|kind| wanted(kind.trim()));
        if has(&|kind| {
            kind.starts_with("text/plain") || ["UTF8_STRING", "STRING", "TEXT"].contains(&kind)
        }) {
            return Some(Self::Text);
        }
        Self::PICTURES
            .into_iter()
            .find(|picture| has(&|kind| kind == picture.mime()))
            .or_else(|| has(&|kind| kind.starts_with("text/")).then_some(Self::Text))
    }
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
        String::from_utf8(self.output(&[])?).map_err(|e| format!("clipboard text not UTF-8: {e}"))
    }

    /// Read the text or the picture on the host clipboard.
    ///
    /// # Errors
    /// Returns a diagnostic message when the tool fails, or when the clipboard has neither.
    pub fn read(self) -> Result<(ClipboardKind, Vec<u8>), String> {
        let offered = match self {
            Self::Wayland => self.output(&["--list-types"])?,
            Self::Xclip => self.output(&["-t", "TARGETS"])?,
            // `xsel` knows only text.
            Self::Xsel => b"STRING".to_vec(),
        };
        match ClipboardKind::choose(&String::from_utf8_lossy(&offered)) {
            Some(ClipboardKind::Text) => Ok((ClipboardKind::Text, self.read_text()?.into_bytes())),
            Some(picture) => {
                let kind = if self == Self::Wayland {
                    "--type"
                } else {
                    "-t"
                };
                Ok((picture, self.output(&[kind, picture.mime()])?))
            }
            None => Err("the clipboard has neither text nor a picture".to_owned()),
        }
    }

    fn output(self, more: &[&str]) -> Result<Vec<u8>, String> {
        let (bin, args): (&str, &[&str]) = match self {
            Self::Wayland => ("wl-paste", &["--no-newline"]),
            Self::Xclip => ("xclip", &["-o", "-selection", "clipboard"]),
            Self::Xsel => ("xsel", &["--output", "--clipboard"]),
        };
        let out = Command::new(bin)
            .args(args)
            .args(more)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("{bin} failed: {e}"))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{bin} exited with {}: {}", out.status, err.trim()))
    }

    /// Write plain UTF-8 text to the host clipboard.
    ///
    /// # Errors
    /// Returns a diagnostic message when spawning or writing stdin fails.
    pub fn write_text(self, text: &str) -> Result<(), String> {
        self.write(ClipboardKind::Text, text.as_bytes())
    }

    /// Write text or a picture to the host clipboard.
    ///
    /// # Errors
    /// Returns a diagnostic message when spawning or writing stdin fails, or when the tool cannot copy pictures.
    pub fn write(self, kind: ClipboardKind, bytes: &[u8]) -> Result<(), String> {
        let (bin, args): (&str, &[&str]) = match self {
            Self::Wayland => ("wl-copy", &[]),
            Self::Xclip => ("xclip", &["-i", "-selection", "clipboard"]),
            Self::Xsel => ("xsel", &["--input", "--clipboard"]),
        };
        let mut command = Command::new(bin);
        command.args(args);
        match (self, kind) {
            (_, ClipboardKind::Text) => {}
            (Self::Wayland, _) => drop(command.args(["--type", kind.mime()])),
            (Self::Xclip, _) => drop(command.args(["-t", kind.mime()])),
            (Self::Xsel, _) => {
                return Err(
                    "xsel copies only text. Install wl-clipboard (Wayland) or xclip for pictures"
                        .to_owned(),
                );
            }
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{bin} spawn failed: {e}"))?;
        Self::write_and_wait(bin, &mut child, bytes)
    }

    fn write_and_wait(bin: &str, child: &mut Child, bytes: &[u8]) -> Result<(), String> {
        let write = child
            .stdin
            .take()
            .ok_or_else(|| format!("{bin} missing stdin"))
            .and_then(|mut stdin| {
                stdin
                    .write_all(bytes)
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
    fn a_picture_counts_unless_there_is_plain_text() {
        for (offered, kind) in [
            ("text/html\nimage/png\nimage/jpeg", Some(ClipboardKind::Png)),
            ("TARGETS\nimage/jpeg", Some(ClipboardKind::Jpeg)),
            (
                "image/png\ntext/plain;charset=utf-8",
                Some(ClipboardKind::Text),
            ),
            ("TARGETS\nUTF8_STRING", Some(ClipboardKind::Text)),
            ("text/html", Some(ClipboardKind::Text)),
            ("application/x-color\nimage/x-unknown", None),
            ("", None),
        ] {
            assert_eq!(ClipboardKind::choose(offered), kind, "{offered}");
        }
    }

    #[test]
    fn xsel_refuses_a_picture_before_it_starts() {
        let refused = ClipboardTool::Xsel.write(ClipboardKind::Png, b"x");
        assert!(refused.unwrap_err().contains("only text"));
    }

    #[test]
    #[ignore = "runs as the child of the next test, with a stand-in for the clipboard tool"]
    fn write_back_what_was_read() {
        let (kind, bytes) = ClipboardTool::Xclip.read().unwrap();
        ClipboardTool::Xclip.write(kind, &bytes).unwrap();
        println!("kind={}", kind.uti());
    }

    /// The clipboard of whoever runs the tests stays as it is.
    #[test]
    fn text_and_pictures_pass_through_unchanged() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        let tools = std::path::PathBuf::from(format!("/tmp/xsim-xclip-{}", std::process::id()));
        fs::create_dir_all(&tools).unwrap();
        let tool = tools.join("xclip");
        for (script, uti, content) in [
            (
                "case \"$*\" in *TARGETS) echo UTF8_STRING;; -o*) printf 'Grüße\\n';; -i*) /bin/cat >\"$CLIPBOARD/written\";; esac",
                "public.utf8-plain-text",
                "Grüße\n".as_bytes(),
            ),
            // A picture, as a browser offers it. Its bytes are not UTF-8.
            (
                "case \"$*\" in *TARGETS) printf 'text/html\\nimage/png\\n';; -o*'-t image/png') printf '\\211PNG\\377';; -i*'-t image/png') /bin/cat >\"$CLIPBOARD/written\";; esac",
                "public.png",
                b"\x89PNG\xff",
            ),
        ] {
            fs::write(&tool, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["clipboard::tests::write_back_what_was_read", "--exact"])
                .args(["--ignored", "--nocapture"])
                .env("PATH", &tools)
                .env("CLIPBOARD", &tools)
                .output()
                .unwrap();
            let printed = String::from_utf8_lossy(&child.stdout);
            assert!(printed.contains(&format!("kind={uti}\n")), "{child:?}");
            assert_eq!(fs::read(tools.join("written")).unwrap(), content);
        }
        fs::remove_dir_all(&tools).unwrap();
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
        let result = ClipboardTool::write_and_wait("test", &mut child, b"broken");
        assert!(result.unwrap_err().contains("stdin write failed"));
        assert!(!std::path::Path::new(&format!("/proc/{}", child.id())).exists());
    }
}
