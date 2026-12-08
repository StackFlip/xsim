//! Integration tests for the compiled `xsim` binary.

use std::process::Command;

#[test]
fn version_and_doctor_and_simctl_list_emit_clean_json() {
    let bin = env!("CARGO_BIN_EXE_xsim");

    let ver = Command::new(bin)
        .args(["version", "--json"])
        .output()
        .unwrap();
    assert_eq!(ver.status.code(), Some(0));
    assert_eq!(ver.stderr, [] as [u8; 0]);
    let ver_json: serde_json::Value = serde_json::from_slice(&ver.stdout).unwrap();
    assert_eq!(ver_json["milestone"], "xsim-wave6.27e");
    assert_eq!(ver_json["fork_count"], 8);

    let doc = Command::new(bin)
        .args(["doctor", "--json"])
        .env("XSIM_APPLE_STORE", "/tmp/xsim-test-store")
        .env("XSIM_RUNTIMES_DIR", "/tmp/xsim-test-runtimes")
        .env("XSIM_STATE_DIR", "/tmp/xsim-test-state")
        .output()
        .unwrap();
    assert_eq!(doc.status.code(), Some(0));
    let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(doc_json["ok"], true);
    assert_eq!(doc_json["real_boot_budget_ms"], 20_000);
    assert_eq!(doc_json["standby_resume_budget_ms"], 5_000);
    assert_eq!(doc_json["pinned_forks"], 8);
    assert_eq!(doc_json["container_engine"], "podman");

    for args in [
        ["--engine", "docker", "doctor", "--json"],
        ["doctor", "--json", "--engine", "docker"],
    ] {
        let doc_docker = Command::new(bin)
            .args(args)
            .env("XSIM_APPLE_STORE", "/tmp/xsim-test-store")
            .env("XSIM_RUNTIMES_DIR", "/tmp/xsim-test-runtimes")
            .env("XSIM_STATE_DIR", "/tmp/xsim-test-state")
            .output()
            .unwrap();
        assert_eq!(doc_docker.status.code(), Some(0));
        let docker_json: serde_json::Value = serde_json::from_slice(&doc_docker.stdout).unwrap();
        assert_eq!(docker_json["container_engine"], "docker");
    }

    let list = Command::new(bin)
        .args(["simctl", "list", "devices", "--json"])
        .output()
        .unwrap();
    assert_eq!(list.status.code(), Some(0));
    let list_json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json, serde_json::json!({"devices": {}}));
}

#[test]
fn unimplemented_runtime_and_invalid_flags_return_non_zero_without_faking() {
    let bin = env!("CARGO_BIN_EXE_xsim");

    let boot = Command::new(bin)
        .args(["simctl", "boot", "booted"])
        .output()
        .unwrap();
    assert_eq!(boot.status.code(), Some(2));
    assert_eq!(boot.stdout, [] as [u8; 0]);
    assert_ne!(boot.stderr, [] as [u8; 0]);

    let bad_engine = Command::new(bin)
        .args(["--engine", "bwrap", "doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(bad_engine.status.code(), Some(64));
    assert_eq!(bad_engine.stdout, [] as [u8; 0]);
    assert_ne!(bad_engine.stderr, [] as [u8; 0]);

    let bad = Command::new(bin)
        .args(["simctl", "boguscmd"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(64));

    let serve_help = Command::new(bin)
        .args(["serve", "--help"])
        .output()
        .unwrap();
    assert_eq!(serve_help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&serve_help.stdout).contains("xsim serve"));

    let serve_bad = Command::new(bin)
        .args([
            "serve",
            "--display-socket",
            "rel/display.sock",
            "--input-socket",
            "/tmp/in.sock",
            "--http-listen",
            "127.0.0.1:0",
        ])
        .output()
        .unwrap();
    assert_eq!(serve_bad.status.code(), Some(64));
}

#[test]
fn viewer_and_gpud_subcommands_dispatch_cleanly() {
    let bin = env!("CARGO_BIN_EXE_xsim");

    let viewer_help = Command::new(bin)
        .args(["viewer", "--help"])
        .output()
        .unwrap();
    assert_eq!(viewer_help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&viewer_help.stdout).contains("usage: xsim viewer"));

    let viewer_bad = Command::new(bin)
        .args(["viewer", "--shm-path", "relative.shm"])
        .output()
        .unwrap();
    assert_eq!(viewer_bad.status.code(), Some(64));

    let viewer_bench = Command::new(bin)
        .args(["viewer", "--headless-bench", "2", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(viewer_bench.status.code(), Some(0));

    let gpud_ok = Command::new(bin)
        .args(["gpud"])
        .env("XSIM_GPUD_BIN", "/bin/true")
        .output()
        .unwrap();
    assert_eq!(gpud_ok.status.code(), Some(0));

    if let Some(sibling) = std::path::Path::new(bin)
        .parent()
        .map(|d| d.join("xsim-gpud"))
        && sibling.is_file()
    {
        let gpud_help = Command::new(bin).args(["gpud", "--help"]).output().unwrap();
        assert_eq!(gpud_help.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&gpud_help.stdout).contains("Usage: xsim-gpud"));
    }

    let gpud_missing = Command::new(bin)
        .args(["gpud", "--help"])
        .env("XSIM_GPUD_BIN", "/nonexistent/xsim-gpud")
        .output()
        .unwrap();
    assert_eq!(gpud_missing.status.code(), Some(1));
    assert_ne!(gpud_missing.stderr, [] as [u8; 0]);
}
