//! Exercise the watchdog in a child with a fake engine and the real CLI parser.

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::{HOSTED_WAIT_OUTER_GRACE, XctestAction, hosted_wait_limit};
use crate as simctl;
use crate::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use crate::{SimctlCommand, parse_simctl_args, test_support};
use serde_json::Value;

#[path = "xctest.rs"]
mod fixture;
use fixture::{fresh_temp_dir, hosted_fixture, run_staged_fixture};

fn run_cmd(ctx: &SimctlContext, args: &[&str], outer: bool) -> SimctlOutcome {
    let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut command = parse_simctl_args(&args).unwrap();
    // Only shorten the grace for the hung engine. The guest teardown case uses the default.
    if outer
        && let SimctlCommand::XcTest {
            action: XctestAction::Run { options, .. },
        } = &mut command
    {
        options.hosted_grace = Some(Duration::from_millis(100));
    }
    execute_simctl(&command, ctx)
}

#[test]
fn hosted_watchdog_allows_engine_startup_and_preserves_unbounded_waits() {
    let limit = |timeout| hosted_wait_limit(timeout, HOSTED_WAIT_OUTER_GRACE);
    assert_eq!(limit(None), None);
    assert_eq!(
        limit(Some(Duration::from_secs(1))),
        Some(Duration::from_secs(16))
    );
    assert_eq!(limit(Some(Duration::MAX)), Some(Duration::MAX));
}

#[test]
fn hosted_timeout_allows_guest_teardown_and_collects_partial_artifacts() -> std::io::Result<()> {
    hosted_timeout_case(false)
}

#[test]
fn hosted_outer_watchdog_terminates_and_collects_partial_artifacts() -> std::io::Result<()> {
    hosted_timeout_case(true)
}

#[expect(
    clippy::disallowed_methods,
    reason = "isolate the fake engine PATH and capture stderr in a child test"
)]
fn hosted_timeout_case(outer: bool) -> std::io::Result<()> {
    const ROOT: &str = "XSIM_TEST_HOSTED_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        return run_hosted_timeout_fixture(Path::new(&root), outer);
    }
    let root = fresh_temp_dir("hosted-timeout");
    let engine = root.join("docker");
    let (name, wait, invalid) = if outer {
        (
            "hosted_outer_watchdog_terminates_and_collects_partial_artifacts",
            "exec sleep 30",
            "XSIM_XCTEST_TIMEOUT_SECS",
        )
    } else {
        (
            "hosted_timeout_allows_guest_teardown_and_collects_partial_artifacts",
            "sleep 1.1",
            "XSIM_XCTEST_HOSTED_TIMEOUT_SECS",
        )
    };
    fs::write(
        &engine,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = exec
test "$7" = exit || exit 0
test "$9" = 1
{wait}
exit 124
"#
        ),
    )?;
    test_support::make_executable(&engine)?;
    let result = std::process::Command::new(std::env::current_exe()?)
        .arg("--exact")
        .arg(format!("xctest::hosted_timeout::{name}"))
        .arg("--nocapture")
        .env(ROOT, &root)
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .output()?;
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert_eq!(
        stderr
            .matches(&format!("warning: invalid {invalid}"))
            .count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("XSIM_XCTEST_TIMEOUT_SECS"), "{stderr}");
    fs::remove_dir_all(root)
}

fn run_hosted_timeout_fixture(root: &Path, outer: bool) -> std::io::Result<()> {
    let mut ctx = hosted_fixture(root)?;
    let (hosted, legacy) = if outer { ("1", "bad") } else { ("bad", "1") };
    ctx.env_vars
        .insert("XSIM_XCTEST_HOSTED_TIMEOUT_SECS".into(), hosted.into());
    ctx.env_vars
        .insert("XSIM_XCTEST_TIMEOUT_SECS".into(), legacy.into());
    let script = r#"
case "$2" in
  install) exit 0 ;;
  get_app_container) echo /Volumes/SystemRoot/Host.app ;;
  terminate) echo "$4" >> terminated ;;
  launch)
    echo '{"udid":"D","engine":"docker","container_name":"stub","socket_dir":".","session_dir":"."}' > devices/D/session.json
    echo partial-stdout > "$base/xsim-tests/output/host.stdout.log"
    echo partial-stderr > "$base/xsim-tests/output/host.stderr.log"
    echo partial-event > "$base/xsim-tests/output/events.jsonl"
    echo profile > "$base/xsim-tests/output/test.profraw"
    ;;
  *) exit 2 ;;
esac
"#;
    let run = run_staged_fixture(&ctx, root, script, &["--coverage"], |ctx, args| {
        run_cmd(ctx, args, outer)
    })?;
    assert_eq!(run.exit_code, 1, "{run:?}");
    assert_eq!(
        run.stderr.contains("hosted wait watchdog"),
        outer,
        "{run:?}"
    );
    for marker in [
        "hosted test app `dev.test.Host` timed out",
        "partial-stdout",
        "partial-stderr",
        "partial-event",
    ] {
        assert!(run.stderr.contains(marker), "{run:?}");
    }
    let state = &ctx.paths.state_dir;
    assert_eq!(
        fs::read_to_string(state.join("terminated"))?,
        "dev.test.Host\ndev.test.Host\n"
    );
    let summary: Value = serde_json::from_str(&run.stdout)?;
    let run_id = summary
        .get("run_id")
        .and_then(Value::as_str)
        .ok_or_else(|| std::io::Error::other("missing run id"))?;
    let profiles = state.join("fleet/profraw").join(run_id);
    let mut copied = Vec::new();
    for entry in profiles.read_dir()? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "profraw") {
            copied.push(fs::read(path)?);
        }
    }
    assert_eq!(copied, [b"profile\n"]);
    Ok(())
}
