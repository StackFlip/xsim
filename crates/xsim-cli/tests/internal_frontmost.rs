//! `xsim internal frontmost <udid>` routing and error handling (offline, temp state only).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use xsim_cli::{CliOutcome, EXIT_USAGE, run_cli};

fn run(args: &[&str], with_state: bool) -> CliOutcome {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = PathBuf::from(format!("/tmp/xs-internal-{}-{nanos}", std::process::id()));
    let mut env = BTreeMap::new();
    if with_state {
        for (key, sub) in [
            ("XSIM_APPLE_STORE", "apple"),
            ("XSIM_RUNTIMES_DIR", "runtimes"),
            ("XSIM_STATE_DIR", "state"),
        ] {
            let dir = root.join(sub);
            assert!(fs::create_dir_all(&dir).is_ok());
            env.insert(key.to_owned(), dir.display().to_string());
        }
    }
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let out = run_cli(&owned, &env);
    drop(fs::remove_dir_all(root));
    out
}

#[test]
fn internal_frontmost_rejects_bad_usage_with_clean_stdout() {
    for args in [
        vec!["internal"],
        vec!["internal", "bogus"],
        vec!["internal", "frontmost"],
        vec!["internal", "frontmost", "a", "b"],
    ] {
        let out = run(&args, true);
        assert_eq!(out.exit_code, EXIT_USAGE, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert!(out.stderr.contains("usage: xsim internal frontmost <udid>"));
    }
}

#[test]
fn internal_frontmost_unknown_device_fails_truthfully() {
    let out = run(&["internal", "frontmost", "NO-SUCH-UDID"], true);
    assert_ne!(out.exit_code, 0);
    assert_eq!(out.stdout, "");
    assert_ne!(out.stderr, "");
}

#[test]
fn frontmost_is_not_a_simctl_verb() {
    let out = run(&["simctl", "frontmost", "booted"], true);
    assert_ne!(out.exit_code, 0);
    assert_eq!(out.stderr, "Unrecognized subcommand: frontmost\n");
}
