//! Phase A tools: `ui content_size|increase_contrast`, privacy `faceid`/`location*`, `frontmost`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::command_table::{find_by_cli, find_by_rpc, params_to_simctl_argv};
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::{
    EXIT_INVALID_DEVICE, PrivacyAction, SimctlCommand, UiAction, UiContentSize, exec_frontmost,
    parse_simctl_args,
};

const SIZE_TOKENS: [&str; 12] = [
    "extra-small",
    "small",
    "medium",
    "large",
    "extra-large",
    "extra-extra-large",
    "extra-extra-extra-large",
    "accessibility-medium",
    "accessibility-large",
    "accessibility-extra-large",
    "accessibility-extra-extra-large",
    "accessibility-extra-extra-extra-large",
];

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_owned()).collect()
}

fn temp_ctx(label: &str) -> (SimctlContext, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = PathBuf::from(format!("/tmp/xs-{label}-{}-{nanos}", std::process::id()));
    let paths = XsimPaths {
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
        state_dir: root.join("state"),
    };
    for dir in [&paths.apple_store, &paths.runtimes_dir, &paths.state_dir] {
        assert!(fs::create_dir_all(dir).is_ok());
    }
    let ctx = SimctlContext {
        paths,
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    };
    (ctx, root)
}

fn appctl_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/xsim_appctl.m");
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn parses_every_content_size_token_and_getter() {
    for token in SIZE_TOKENS.iter().chain(&["increment", "decrement"]) {
        let cmd = parse_simctl_args(&argv(&["ui", "booted", "content_size", token]));
        let Ok(SimctlCommand::Ui { action, .. }) = cmd else {
            panic!("`{token}` should parse");
        };
        let UiAction::ContentSize(Some(size)) = action else {
            panic!("expected setter for `{token}`");
        };
        assert_eq!(size.as_str(), *token);
        assert_eq!(UiContentSize::from_token(token), Some(size));
    }
    let get = parse_simctl_args(&argv(&["ui", "booted", "content_size"]));
    assert!(matches!(
        get,
        Ok(SimctlCommand::Ui {
            action: UiAction::ContentSize(None),
            ..
        })
    ));
}

#[test]
fn rejects_bad_content_size_and_contrast_values() {
    for bad in [
        ["ui", "booted", "content_size", "huge"],
        ["ui", "booted", "increase_contrast", "on"],
        ["ui", "booted", "increase_contrast", "Enabled"],
    ] {
        assert!(parse_simctl_args(&argv(&bad)).is_err(), "{bad:?}");
    }
    assert!(parse_simctl_args(&argv(&["ui", "booted", "content_size", "large", "x"])).is_err());
    assert!(
        parse_simctl_args(&argv(&[
            "ui",
            "booted",
            "increase_contrast",
            "enabled",
            "x"
        ]))
        .is_err()
    );
}

#[test]
fn parses_increase_contrast_getter_and_setters() {
    let cases = [
        (vec!["ui", "booted", "increase_contrast"], None),
        (
            vec!["ui", "booted", "increase_contrast", "enabled"],
            Some(true),
        ),
        (
            vec!["ui", "booted", "increase_contrast", "disabled"],
            Some(false),
        ),
    ];
    for (args, expected) in cases {
        let cmd = parse_simctl_args(&argv(&args));
        assert!(matches!(
            cmd,
            Ok(SimctlCommand::Ui { action: UiAction::IncreaseContrast(v), .. }) if v == expected
        ));
    }
}

#[test]
fn parses_privacy_faceid_and_location_services() {
    for service in ["faceid", "location", "location-always"] {
        for verb in ["grant", "revoke", "reset"] {
            let cmd = parse_simctl_args(&argv(&["privacy", "booted", verb, service, "com.x.app"]));
            let Ok(SimctlCommand::Privacy {
                action,
                service: parsed,
                bundle_id,
                ..
            }) = cmd
            else {
                panic!("{verb} {service} should parse");
            };
            assert_eq!(action.as_str(), verb);
            assert_eq!(parsed, service);
            assert_eq!(bundle_id.as_deref(), Some("com.x.app"));
        }
    }
    let reset = parse_simctl_args(&argv(&["privacy", "booted", "reset", "location"]));
    assert!(matches!(
        reset,
        Ok(SimctlCommand::Privacy {
            action: PrivacyAction::Reset,
            bundle_id: None,
            ..
        })
    ));
    assert!(parse_simctl_args(&argv(&["privacy", "booted", "grant", "faceid"])).is_err());
}

#[test]
fn command_table_exposes_new_ui_operations_and_round_trips() {
    let Some(spec) = find_by_cli("ui") else {
        panic!("ui spec missing");
    };
    assert_eq!(find_by_rpc("sim.ui"), Some(spec));
    let ops = spec
        .params
        .iter()
        .find(|p| p.name == "operation")
        .map_or_default(|p| p.enum_values.to_vec());
    for op in ["content_size", "increase_contrast"] {
        assert!(ops.contains(&op), "{op} missing from table enum");
        assert!(spec.usage.contains(op));
    }
    let params = json!({"device": "booted", "operation": "content_size", "args": ["large"]});
    let Ok((args, _)) = params_to_simctl_argv(spec, &params) else {
        panic!("params should convert");
    };
    assert_eq!(args, argv(&["ui", "booted", "content_size", "large"]));
    assert!(parse_simctl_args(&args).is_ok());
}

#[test]
fn ui_and_frontmost_report_unknown_device_truthfully() {
    let (ctx, root) = temp_ctx("phase-a");
    let cmds = [
        argv(&["ui", "NOPE", "content_size"]),
        argv(&["ui", "NOPE", "increase_contrast", "enabled"]),
        argv(&["privacy", "NOPE", "grant", "faceid", "com.x.app"]),
        argv(&["privacy", "NOPE", "grant", "location-always", "com.x.app"]),
    ];
    for cmd in cmds {
        let Ok(parsed) = parse_simctl_args(&cmd) else {
            panic!("{cmd:?} should parse");
        };
        let out = execute_simctl(&parsed, &ctx);
        assert_eq!(out.exit_code, EXIT_INVALID_DEVICE, "{cmd:?}");
        assert_eq!(out.stdout, "");
    }
    let front = exec_frontmost(&ctx, "NOPE");
    assert_eq!(front.exit_code, EXIT_INVALID_DEVICE);
    assert_eq!(front.stdout, "");
    assert_ne!(front.stderr, "");
    drop(fs::remove_dir_all(root));
}

#[test]
fn appctl_source_uses_verified_spis_and_drops_liverpool() {
    let src = appctl_source();
    assert!(!src.is_empty(), "runtime/xsim_appctl.m must be readable");
    for needle in [
        "_AXSCopyPreferredContentSizeCategoryName",
        "_AXSSetPreferredContentSizeCategoryName",
        "ApplePreferredContentSizeCategoryChangedNotification",
        "_AXDarkenSystemColors",
        "_AXSSetDarkenSystemColors",
        "kTCCServiceFaceID",
        "setAuthorizationStatusByType:forBundleIdentifier:",
        "SBSCopyFrontmostApplicationDisplayIdentifier",
        "SBSProcessIDForDisplayIdentifier",
        "\"frontmost\"",
        "\"ui-content-size\"",
        "\"ui-increase-contrast\"",
    ] {
        assert!(src.contains(needle), "missing `{needle}`");
    }
    assert!(!src.contains("kTCCServiceLiverpool"));
    for token in SIZE_TOKENS {
        assert!(src.contains(&format!("\"{token}\"")), "missing `{token}`");
    }
}
