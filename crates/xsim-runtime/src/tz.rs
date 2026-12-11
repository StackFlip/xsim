//! Host local timezone discovery for the simulator guest clock (`XSIM_HOST_TZ`).
//!
//! Resolution is pure and strict: names are IANA-style relative paths such as
//! `Europe/Paris` or `Etc/GMT+5`, never absolute paths and never containing `..`.

use std::fs;
use std::path::Path;

/// Zone used when the host timezone is missing or fails validation.
pub const FALLBACK_TIMEZONE: &str = "UTC";
/// Host `tzdata` directory consulted for existence checks.
pub const HOST_ZONEINFO_DIR: &str = "/usr/share/zoneinfo";
/// Maximum accepted zone name length in bytes.
pub const MAX_TIMEZONE_NAME_BYTES: usize = 64;

/// Return `true` when `zone` is a syntactically safe IANA zone name.
///
/// Accepts at most [`MAX_TIMEZONE_NAME_BYTES`] ASCII bytes made of `/`-separated
/// segments matching `[A-Za-z0-9_+-]+`; rejects `..`, absolute paths, and empty segments.
#[must_use]
pub fn is_valid_timezone_name(zone: &str) -> bool {
    if zone.is_empty() || zone.len() > MAX_TIMEZONE_NAME_BYTES || !zone.is_ascii() {
        return false;
    }
    if zone.contains("..") {
        return false;
    }
    zone.split('/').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
    })
}

fn zone_is_usable(zone: &str, zoneinfo_dir: Option<&Path>) -> bool {
    if !is_valid_timezone_name(zone) {
        return false;
    }
    zoneinfo_dir.is_none_or(|dir| dir.join(zone).is_file())
}

/// Reduce a raw candidate (`TZ` value, symlink target, or file contents) to a zone name.
fn normalize_candidate(raw: &str) -> &str {
    let trimmed = raw.trim().trim_start_matches(':');
    match trimmed.rfind("zoneinfo/") {
        Some(idx) => trimmed.get(idx + "zoneinfo/".len()..).unwrap_or(""),
        None => trimmed,
    }
}

/// Pure resolver returning `(zone, warning)`.
///
/// Priority: `env_tz` (leading `:` stripped), `/etc/localtime` symlink suffix after
/// `zoneinfo/`, then `/etc/timezone`. The first candidate that is syntactically valid and
/// (when `zoneinfo_dir` is given) present on disk wins. When none qualifies the result is
/// [`FALLBACK_TIMEZONE`] with a human-readable warning.
#[must_use]
pub fn resolve_host_timezone_from(
    env_tz: Option<&str>,
    localtime_link: Option<&str>,
    etc_timezone: Option<&str>,
    zoneinfo_dir: Option<&Path>,
) -> (String, Option<String>) {
    let mut rejected: Option<String> = None;
    for raw in [env_tz, localtime_link, etc_timezone].into_iter().flatten() {
        let zone = normalize_candidate(raw);
        if zone.is_empty() {
            continue;
        }
        if zone_is_usable(zone, zoneinfo_dir) {
            return (zone.to_owned(), None);
        }
        rejected.get_or_insert_with(|| raw.trim().chars().take(80).collect());
    }
    let warning = match rejected {
        Some(bad) => {
            format!("invalid or unknown host timezone {bad:?}; falling back to {FALLBACK_TIMEZONE}")
        }
        None => format!("host timezone not detected; falling back to {FALLBACK_TIMEZONE}"),
    };
    (FALLBACK_TIMEZONE.to_owned(), Some(warning))
}

/// Resolve the host local timezone from `TZ`, `/etc/localtime`, and `/etc/timezone`.
///
/// `env_tz` is the caller-provided `TZ` value. Returns `(zone, warning)`; the caller reports
/// `warning` on stderr when `zone` fell back to `"UTC"`.
#[must_use]
pub fn resolve_host_timezone(env_tz: Option<&str>) -> (String, Option<String>) {
    let link = fs::read_link("/etc/localtime")
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let etc_tz = fs::read_to_string("/etc/timezone")
        .ok()
        .and_then(|s| s.lines().next().map(str::to_owned));
    let dir = Path::new(HOST_ZONEINFO_DIR);
    let zoneinfo = dir.is_dir().then_some(dir);
    resolve_host_timezone_from(env_tz, link.as_deref(), etc_tz.as_deref(), zoneinfo)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// Temporary zoneinfo tree removed on drop.
    struct Fixture(PathBuf);

    impl Fixture {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn zoneinfo_fixture(zones: &[&str]) -> Fixture {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/xsim-tz-{}-{n}", std::process::id()));
        for zone in zones {
            let path = root.join(zone);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, b"TZif").expect("write");
        }
        Fixture(root)
    }

    #[test]
    fn name_validation_accepts_iana_names() {
        for ok in [
            "UTC",
            "Europe/Paris",
            "Etc/GMT+5",
            "America/Argentina/Buenos_Aires",
        ] {
            assert!(is_valid_timezone_name(ok), "{ok}");
        }
    }

    #[test]
    fn name_validation_rejects_unsafe_names() {
        let long = "A".repeat(MAX_TIMEZONE_NAME_BYTES + 1);
        for bad in [
            "",
            "/etc/passwd",
            "../etc/passwd",
            "Europe/../Paris",
            "Europe//Paris",
            "Europe/Paris/",
            "Europe/Pa ris",
            "Europe/Pa.ris",
            "Zürich",
            "a;rm -rf",
            long.as_str(),
        ] {
            assert!(!is_valid_timezone_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn env_tz_wins_and_strips_leading_colon() {
        let dir = zoneinfo_fixture(&["Europe/Paris", "Asia/Tokyo"]);
        let (zone, warn) = resolve_host_timezone_from(
            Some(":Europe/Paris"),
            Some("../usr/share/zoneinfo/Asia/Tokyo"),
            None,
            Some(dir.path()),
        );
        assert_eq!((zone.as_str(), warn), ("Europe/Paris", None));
    }

    #[test]
    fn localtime_symlink_suffix_is_used() {
        let dir = zoneinfo_fixture(&["Asia/Tokyo"]);
        let (zone, warn) = resolve_host_timezone_from(
            None,
            Some("../usr/share/zoneinfo/Asia/Tokyo"),
            Some("Europe/Paris"),
            Some(dir.path()),
        );
        assert_eq!((zone.as_str(), warn), ("Asia/Tokyo", None));
    }

    #[test]
    fn etc_timezone_is_last_resort_and_missing_files_fall_back() {
        let dir = zoneinfo_fixture(&["Europe/Paris"]);
        let (zone, _) =
            resolve_host_timezone_from(None, None, Some("Europe/Paris\n"), Some(dir.path()));
        assert_eq!(zone, "Europe/Paris");
        let (zone, warn) = resolve_host_timezone_from(None, None, None, Some(dir.path()));
        assert_eq!(zone, FALLBACK_TIMEZONE);
        assert!(warn.is_some_and(|w| w.contains("not detected")));
    }

    #[test]
    fn invalid_or_unknown_zone_falls_back_to_utc_with_warning() {
        let dir = zoneinfo_fixture(&["Europe/Paris"]);
        for bad in ["../../etc/passwd", "Mars/Olympus", "Europe/Paris; reboot"] {
            let (zone, warn) = resolve_host_timezone_from(Some(bad), None, None, Some(dir.path()));
            assert_eq!(zone, FALLBACK_TIMEZONE, "{bad}");
            assert!(warn.is_some_and(|w| w.contains("falling back")), "{bad}");
        }
    }

    #[test]
    fn later_valid_candidate_beats_earlier_invalid_one() {
        let dir = zoneinfo_fixture(&["Europe/Paris"]);
        let (zone, warn) = resolve_host_timezone_from(
            Some("Bogus/Zone"),
            None,
            Some("Europe/Paris"),
            Some(dir.path()),
        );
        assert_eq!((zone.as_str(), warn), ("Europe/Paris", None));
    }

    #[test]
    fn without_zoneinfo_dir_only_syntax_is_checked() {
        let (zone, warn) = resolve_host_timezone_from(Some("Europe/Paris"), None, None, None);
        assert_eq!((zone.as_str(), warn), ("Europe/Paris", None));
    }
}
