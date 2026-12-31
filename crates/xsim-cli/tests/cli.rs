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
    assert_eq!(ver_json["milestone"], "v1-dev");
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
    assert_eq!(doc_json["ok"], false);
    assert_eq!(doc_json["prepared_runtimes_count"], 0);
    // An ARM64 host is also told whether it can run x86_64 simulators.
    let checks = if cfg!(target_arch = "aarch64") { 6 } else { 5 };
    assert_eq!(doc_json["checks"].as_array().map(Vec::len), Some(checks));
    assert_eq!(doc_json["real_boot_budget_ms"], 20_000);
    assert_eq!(doc_json["standby_resume_budget_ms"], 5_000);
    assert_eq!(doc_json["pinned_forks"], 8);
    assert_eq!(doc_json["container_engine"], "podman");

    let doc_text = Command::new(bin)
        .args(["doctor"])
        .env("XSIM_APPLE_STORE", "/tmp/xsim-test-store")
        .env("XSIM_RUNTIMES_DIR", "/tmp/xsim-test-runtimes")
        .env("XSIM_STATE_DIR", "/tmp/xsim-test-state")
        .output()
        .unwrap();
    assert_eq!(doc_text.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&doc_text.stdout).contains("xsim doctor:"));

    let top_help = Command::new(bin).args(["--help"]).output().unwrap();
    assert_eq!(top_help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&top_help.stdout).contains("usage: xsim"));

    let top_ver = Command::new(bin).args(["--version"]).output().unwrap();
    assert_eq!(top_ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&top_ver.stdout).contains("xsim "));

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
        .env("XSIM_APPLE_STORE", "/tmp/xsim-test-store")
        .env("XSIM_RUNTIMES_DIR", "/tmp/xsim-test-runtimes-empty")
        .env("XSIM_STATE_DIR", "/tmp/xsim-test-state-empty")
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
        .env("XSIM_STATE_DIR", "/tmp/xsim-test-state-empty")
        .env("XSIM_RUNTIMES_DIR", "/tmp/xsim-test-runtimes-empty")
        .output()
        .unwrap();
    assert_eq!(boot.status.code(), Some(148));
    assert_eq!(boot.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&boot.stderr).contains("No devices are booted"));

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
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(bad.stderr, b"Unrecognized subcommand: boguscmd\n");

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

#[test]
fn simctl_end_to_end_cli_lifecycle_matches_apple_state_transitions() {
    let bin = env!("CARGO_BIN_EXE_xsim");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-simctl-{nanos}"));
    let rt_dir = root.join("runtimes/ios-26.5");
    let state_dir = root.join("state");
    assert!(std::fs::create_dir_all(&rt_dir).is_ok());
    assert!(std::fs::create_dir_all(&state_dir).is_ok());
    let manifest = serde_json::json!({
        "schema": "xsim-prepared-runtime-v1",
        "engine": "podman",
        "image": "localhost/xsim-runtime:v1-dev",
        "runtime_root": root.join("rt"),
        "runtime_version": "26.5",
        "runtime_build": "23F77",
        "coresim": { "coresim_root": root.join("cs"), "device_type_name": "iPhone 17e" },
        "catalog": { "catalog_sha256": "c", "entitlements_sha256": "e" },
        "overlay": { "overlay_dir": root.join("ovl") }
    });
    assert!(std::fs::write(rt_dir.join("prepared-manifest.json"), manifest.to_string()).is_ok());

    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("XSIM_APPLE_STORE", root.join("apple"))
            .env("XSIM_RUNTIMES_DIR", root.join("runtimes"))
            .env("XSIM_STATE_DIR", &state_dir)
            .output()
            .unwrap()
    };

    let rt_out = run(&["simctl", "list", "runtimes", "--json"]);
    assert_eq!(rt_out.status.code(), Some(0));
    let rt_json: serde_json::Value = serde_json::from_slice(&rt_out.stdout).unwrap();
    assert_eq!(rt_json["runtimes"][0]["version"], "26.5");

    let created = run(&["simctl", "create", "MyPhone", "iPhone 17e"]);
    assert_eq!(created.status.code(), Some(0));
    let udid = String::from_utf8_lossy(&created.stdout).trim().to_owned();
    assert_eq!(udid.len(), 36);

    let devs = run(&["simctl", "list", "devices", "--json"]);
    assert_eq!(devs.status.code(), Some(0));
    let devs_json: serde_json::Value = serde_json::from_slice(&devs.stdout).unwrap();
    assert_eq!(
        devs_json["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"][0]["state"],
        "Shutdown"
    );

    assert_eq!(run(&["simctl", "shutdown", &udid]).status.code(), Some(149));
    assert_eq!(run(&["simctl", "erase", &udid]).status.code(), Some(0));
    assert_eq!(run(&["simctl", "delete", &udid]).status.code(), Some(0));
    assert!(std::fs::remove_dir_all(root).is_ok());
}

#[test]
fn compat_catalog_emits_tier3_rules() {
    let bin = env!("CARGO_BIN_EXE_xsim");
    let catalog = Command::new(bin)
        .args(["compat", "catalog", "--json"])
        .output()
        .unwrap();
    assert_eq!(catalog.status.code(), Some(0));
    let entries: serde_json::Value = serde_json::from_slice(&catalog.stdout).unwrap();
    let arr = entries.as_array().unwrap();
    assert!(arr.iter().any(|e| {
        e["code"] == 440
            && e["symbol"] == "memorystatus_control"
            && e["tier"] == "Tier3IntentionalUnsupported"
    }));
}

#[test]
fn compat_audit_strict_enforces_tier1_and_fatal_faults() {
    let bin = env!("CARGO_BIN_EXE_xsim");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-audit-{nanos}"));
    let clean_logs = root.join("clean");
    let bad_logs = root.join("bad");
    assert!(std::fs::create_dir_all(&clean_logs).is_ok());
    assert!(std::fs::create_dir_all(&bad_logs).is_ok());
    assert!(
        std::fs::write(
            clean_logs.join("com.apple.SpringBoard.stdout.log"),
            "Unimplemented syscall (440)\nUnimplemented syscall (435)\n",
        )
        .is_ok()
    );
    assert!(
        std::fs::write(
            bad_logs.join("com.apple.Maps.stdout.log"),
            "Unimplemented syscall (999)\nXSIM_FATAL_SIGNAL signo=11\n",
        )
        .is_ok()
    );
    assert!(
        std::fs::write(
            bad_logs.join("metal-sim-server.log"),
            "metal-sim-server submit seq=7 commandBufferRef=1 vulkan_rc=1 status=4\n",
        )
        .is_ok()
    );

    let clean_out = Command::new(bin)
        .args([
            "compat",
            "audit",
            &clean_logs.display().to_string(),
            "--strict",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(clean_out.status.code(), Some(0));
    let clean_json: serde_json::Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean_json["passed"], true);
    assert_eq!(clean_json["tier3_expected_count"], 2);

    let bad_out = Command::new(bin)
        .args([
            "compat",
            "audit",
            &bad_logs.display().to_string(),
            "--strict",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(1));
    let bad_json: serde_json::Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(bad_json["passed"], false);
    assert!(bad_json["tier1_blocking_count"].as_u64().unwrap() >= 2);
    assert_eq!(bad_json["fatal_fault_count"], 1);
    assert!(std::fs::remove_dir_all(root).is_ok());
}

#[test]
fn compat_matrix_renders_markdown_and_json() {
    let bin = env!("CARGO_BIN_EXE_xsim");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-matrix-{nanos}"));
    assert!(std::fs::create_dir_all(&root).is_ok());

    let scan_path = root.join("scan.json");
    let scan = serde_json::json!({
        "runtime_version": "26.5",
        "binaries_scanned": 12,
        "bsd_syscalls_xnu_total": 468,
        "bsd_syscalls_implemented": 287,
        "bsd_syscalls_xsim_adapters": 24,
        "bsd_syscalls_referenced_in_runtime": 90,
        "bsd_syscalls_uncovered_tier1": [],
        "mach_traps_implemented": 50,
        "mach_traps_referenced": 20,
        "iosurface_methods_implemented": 18,
        "metal_rpc_ops_implemented": 21,
        "metal_cmdbuf_opcodes_implemented": 42,
        "iokit_symbols_referenced": 6,
        "categories": []
    });
    assert!(std::fs::write(&scan_path, scan.to_string()).is_ok());
    let audit_path = root.join("audit.json");
    let audit = serde_json::json!({
        "logs_scanned": 4,
        "total_refusals": 1,
        "fatal_fault_count": 0,
        "tier1_blocking_count": 0,
        "tier2_blocking_count": 0,
        "tier3_expected_count": 1,
        "ledger_truncated": false,
        "passed": true,
        "buckets": [],
        "fatal_faults": []
    });
    assert!(std::fs::write(&audit_path, audit.to_string()).is_ok());

    let out_md = root.join("matrix.md");
    let out_json = root.join("matrix.json");
    let matrix = Command::new(bin)
        .args([
            "compat",
            "matrix",
            "--scan",
            &scan_path.display().to_string(),
            "--audit",
            &format!("clean={}", audit_path.display()),
            "--generated-at",
            "2026-12-08T19:00:00Z",
            "--out-md",
            &out_md.display().to_string(),
            "--out-json",
            &out_json.display().to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(matrix.status.code(), Some(0));
    let md = std::fs::read_to_string(&out_md).unwrap();
    assert!(md.contains("## 5-Part Guarantee Status"));
    assert!(md.contains("## Static iOS Binary Coverage"));
    assert!(md.contains("## Unified Refusal Ledger Audits"));
    assert!(md.contains("## Intentional Tier 3 Unsupported Surface (Rule 2)"));
    assert!(out_json.is_file());
    assert!(std::fs::remove_dir_all(root).is_ok());
}

#[test]
fn setup_persists_engine_config_and_doctor_reports_pinned_oci_digest() {
    let bin = env!("CARGO_BIN_EXE_xsim");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-setup-{nanos}"));
    let cfg_dir = root.join("config");
    let state_dir = root.join("state");
    assert!(std::fs::create_dir_all(&state_dir).is_ok());

    let setup_out = Command::new(bin)
        .args(["setup", "--json"])
        .env("XSIM_CONFIG_DIR", &cfg_dir)
        .output()
        .unwrap();
    assert_eq!(setup_out.status.code(), Some(0));
    let setup_json: serde_json::Value = serde_json::from_slice(&setup_out.stdout).unwrap();
    assert_eq!(setup_json["ok"], true);
    assert!(
        setup_json["pinned_oci_ref"]
            .as_str()
            .unwrap()
            .starts_with("ghcr.io/stackflip/xsim-runtime@sha256:")
    );
    assert_eq!(setup_json["persisted"], false);

    let persist_out = Command::new(bin)
        .args(["setup", "--json", "--engine", "docker", "--persist"])
        .env("XSIM_CONFIG_DIR", &cfg_dir)
        .output()
        .unwrap();
    assert_eq!(persist_out.status.code(), Some(0));
    let persist_json: serde_json::Value = serde_json::from_slice(&persist_out.stdout).unwrap();
    assert_eq!(persist_json["persisted"], true);
    assert_eq!(persist_json["configured_engine"], "docker");
    assert!(cfg_dir.join("config.toml").is_file());

    let doc_persisted = Command::new(bin)
        .args(["doctor", "--json"])
        .env("XSIM_CONFIG_DIR", &cfg_dir)
        .env("XSIM_STATE_DIR", &state_dir)
        .output()
        .unwrap();
    assert_eq!(doc_persisted.status.code(), Some(0));
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_persisted.stdout).unwrap();
    assert_eq!(doc_json["container_engine"], "docker");
    assert_eq!(doc_json["configured_engine"], "docker");
    assert!(
        doc_json["pinned_oci_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(doc_json["state_fs_type"].is_string());

    let doc_override = Command::new(bin)
        .args(["--engine", "podman", "doctor", "--json"])
        .env("XSIM_CONFIG_DIR", &cfg_dir)
        .env("XSIM_STATE_DIR", &state_dir)
        .output()
        .unwrap();
    assert_eq!(doc_override.status.code(), Some(0));
    let override_json: serde_json::Value = serde_json::from_slice(&doc_override.stdout).unwrap();
    assert_eq!(override_json["container_engine"], "podman");
    assert_eq!(override_json["configured_engine"], "docker");

    assert!(std::fs::remove_dir_all(root).is_ok());
}

#[test]
fn a_device_set_keeps_its_simulators_apart() {
    use std::{fs, path::Path, process};

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("set-{}", process::id()));
    let set = root.join("own");
    fs::create_dir_all(set.join("devices")).unwrap();
    let udid = "11111111-2222-3333-4444-555555555555";
    let devices = serde_json::json!({"schema": "xsim-device-set-v1", "devices": [{
        "udid": udid,
        "name": "Apart",
        "device_type_identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
        "runtime_identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
        "created_at_epoch_s": 1,
    }]});
    fs::write(set.join("devices/device_set.json"), devices.to_string()).unwrap();
    let list = |options: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_xsim"))
            .arg("simctl")
            .args(options)
            .args(["list", "devices", "-j"])
            .env("XSIM_STATE_DIR", root.join("usual"))
            .env("XSIM_RUNTIMES_DIR", root.join("runtimes"))
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(list(&["--set", set.to_str().unwrap()]).contains(udid));
    assert!(
        list(&["--set=own"]).contains(udid),
        "relative to where simctl runs"
    );
    assert!(!list(&[]).contains(udid));
    assert!(!list(&["--set", "testing"]).contains(udid));
    fs::remove_dir_all(root).unwrap();
}

/// A stand-in for the clipboard tool, so that the clipboard of whoever runs the tests stays as it is.
#[test]
fn pbsync_reads_and_writes_the_clipboard_of_the_computer() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::{fs, process};

    let tools = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pbsync-{}", process::id()));
    fs::create_dir_all(&tools).unwrap();
    let pbsync = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xsim"))
            .args(["simctl", "pbsync"])
            .args(args)
            .env("PATH", &tools)
            .env("CLIPBOARD", &tools)
            .env("XSIM_STATE_DIR", tools.join("state"))
            .env("XSIM_RUNTIMES_DIR", tools.join("runtimes"))
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap()
    };
    let none = pbsync(&["host", "host"]);
    assert_eq!(none.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&none.stderr).contains("wl-clipboard"));

    let tool = tools.join("xclip");
    let script = "#!/bin/sh\ncase \"$*\" in\n *TARGETS) echo UTF8_STRING;;\n -o*) printf 'Grüße\\n';;\n -i*) /bin/cat >\"$CLIPBOARD/written\";;\nesac\n";
    fs::write(&tool, script).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let copied = pbsync(&["-v", "host", "host"]);
    assert_eq!(copied.status.code(), Some(0), "{copied:?}");
    assert_eq!(copied.stderr, b"public.utf8-plain-text\n");
    assert_eq!(copied.stdout, b"");
    assert_eq!(
        fs::read_to_string(tools.join("written")).unwrap(),
        "Grüße\n"
    );
    assert_ne!(pbsync(&["host", "booted"]).status.code(), Some(0));

    // A picture, as a browser offers it. Its bytes are not UTF-8.
    let script = "#!/bin/sh\ncase \"$*\" in\n *TARGETS) printf 'text/html\\nimage/png\\n';;\n -o*'-t image/png') printf '\\211PNG\\377';;\n -i*'-t image/png') /bin/cat >\"$CLIPBOARD/written\";;\nesac\n";
    fs::write(&tool, script).unwrap();
    let copied = pbsync(&["-v", "host", "host"]);
    assert_eq!(copied.status.code(), Some(0), "{copied:?}");
    assert_eq!(copied.stderr, b"public.png\n");
    assert_eq!(fs::read(tools.join("written")).unwrap(), b"\x89PNG\xff");

    fs::write(&tool, "#!/bin/sh\necho application/x-color\n").unwrap();
    let neither = pbsync(&["host", "host"]);
    assert_eq!(neither.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&neither.stderr).contains("neither text nor a picture"));
    fs::remove_dir_all(&tools).unwrap();
}

#[test]
fn list_warns_for_one_stuck_init_and_retries_cleanup_after_exit() {
    use std::{fs, path::Path, process};
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stuck-{}", process::id()));
    let mut init = Command::new("sleep").arg("120").spawn().unwrap();
    setup_stuck_device(&root, init.id()).unwrap();
    let devices = root.join("devices");
    let runtime = "com.apple.CoreSimulator.SimRuntime.iOS-26-5";
    let mut list = Command::new(env!("CARGO_BIN_EXE_xsim"));
    list.args(["simctl", "list", "devices", "--json"])
        .env("PATH", &root)
        .env("INIT", init.id().to_string())
        .env("XSIM_STATE_DIR", &root)
        .env("XSIM_CONFIG_DIR", root.join("config"))
        .env("XSIM_RUNTIMES_DIR", root.join("runtimes"));
    let first = list.output().unwrap();
    let retained = devices.join("stuck/session.json").exists();
    init.kill().unwrap();
    init.wait().unwrap();
    assert!(first.status.success() && retained, "{first:?}");
    let warning = String::from_utf8(first.stderr).unwrap();
    assert_eq!(warning.lines().count(), 1);
    assert!(
        warning.contains("stuck") && warning.contains("still stopping"),
        "{warning}"
    );
    let json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let group = json["devices"][runtime].as_array().unwrap();
    assert_eq!(group.len(), 2);
    assert!(
        group
            .iter()
            .any(|d| d["udid"] == "healthy" && d["state"] == "Booted")
    );
    let retry = list.output().unwrap();
    assert!(
        retry.status.success() && retry.stderr.is_empty(),
        "{retry:?}"
    );
    assert!(!devices.join("stuck/session.json").exists());
    assert!(devices.join("healthy/session.json").exists());
    assert_eq!(
        fs::read_to_string(root.join("removals")).unwrap(),
        "removed\nremoved\n"
    );
    fs::remove_dir_all(root).unwrap();
}

fn setup_stuck_device(root: &std::path::Path, init: u32) -> std::io::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt as _, process};
    let devices = root.join("devices");
    fs::create_dir_all(&devices)?;
    let engine = root.join("podman");
    fs::write(
        &engine,
        r#"#!/bin/sh
case "$1" in
    inspect) echo "$INIT";;
    rm) [ "$3" = stuck ] && [ "$#" = 3 ] || exit 125
        echo removed >> "$XSIM_STATE_DIR/removals";;
    *) exit 1;;
esac
"#,
    )?;
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o755))?;
    let runtime = "com.apple.CoreSimulator.SimRuntime.iOS-26-5";
    let mut entries = Vec::new();
    for (name, pid) in [("stuck", init), ("healthy", process::id())] {
        let dir = devices.join(name);
        fs::create_dir_all(dir.join("session"))?;
        entries.push(serde_json::json!({"udid":name,"name":name,"runtime_identifier":runtime,
            "device_type_identifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17e","created_at_epoch_s":1}));
        let ticks = xsim_simctl::session::read_proc_starttime(pid)
            .ok_or_else(|| std::io::Error::other("missing test process"))?;
        let rec = serde_json::json!({"udid":name,"engine":"podman","container_name":name,
            "container_pid":pid,"container_starttime":ticks,"session_dir":dir.join("session"),
            "socket_dir":dir.join("sockets"),"serve_pid":(name=="healthy").then_some(pid),"serve_starttime":ticks});
        fs::write(dir.join("session.json"), rec.to_string())?;
    }
    let set = serde_json::json!({"schema":"xsim-device-set-v1","devices":entries});
    fs::write(devices.join("device_set.json"), set.to_string())
}
