//! Integration tests for Milestone 3 (`simctl xctest`: `.xctestrun`, `.xcresult`,
//! `JUnit` XML, LCOV/profdata coverage, and Stage G fleet-aligned pool sharding).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use xsim_simctl::store::{DeviceSet, StoredDevice, save_device_set};
use xsim_simctl::xctest::{
    RunOptions, TestCaseSpec, TestFramework, acquire_xctest_shard_leases, build_test_shards,
    merge_lcov_reports, parse_lcov, parse_mixed_test_events, parse_xctestrun_plist,
    plan_recovery_shards, release_all_leases, render_lcov, should_run_identifier,
    summarize_coverage,
};
use xsim_simctl::{EXIT_OK, EXIT_USAGE, parse_simctl_args};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xxct-{label}-{}-{nanos}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

fn make_ctx(root: &Path) -> SimctlContext {
    let paths = XsimPaths {
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
        state_dir: root.join("state"),
    };
    assert!(fs::create_dir_all(&paths.apple_store).is_ok());
    assert!(fs::create_dir_all(&paths.runtimes_dir).is_ok());
    assert!(fs::create_dir_all(&paths.state_dir).is_ok());
    SimctlContext {
        paths,
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    }
}

fn run_cmd(ctx: &SimctlContext, args: &[&str]) -> SimctlOutcome {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match parse_simctl_args(&owned) {
        Ok(parsed) => execute_simctl(&parsed, ctx),
        Err(err) => SimctlOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: err.to_string(),
            raw_stdout: None,
        },
    }
}

fn write_sample_xctestrun_v1(path: &Path) {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>__xctestrun_metadata__</key>
  <dict>
    <key>FormatVersion</key><integer>1</integer>
  </dict>
  <key>AppTests</key>
  <dict>
    <key>BlueprintName</key><string>AppTests</string>
    <key>TestHostPath</key><string>__TESTROOT__/App.app</string>
    <key>TestHostBundleIdentifier</key><string>dev.example.App</string>
    <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/AppTests.xctest</string>
    <key>OnlyTestIdentifiers</key>
    <array><string>AppTests/SuiteA</string><string>AppTests/SuiteB</string></array>
    <key>SkipTestIdentifiers</key>
    <array><string>AppTests/SuiteB/testSlow</string></array>
  </dict>
  <key>SwiftTests</key>
  <dict>
    <key>BlueprintName</key><string>SwiftTests</string>
    <key>IsSwiftTesting</key><true/>
    <key>TestHostPath</key><string>__TESTROOT__/SwiftHost</string>
    <key>TestBundlePath</key><string>__TESTROOT__/SwiftTests.xctest</string>
  </dict>
</dict>
</plist>
"#;
    assert!(fs::write(path, xml).is_ok());
}

fn write_sample_xctestrun_v2(path: &Path) {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>__xctestrun_metadata__</key>
  <dict><key>FormatVersion</key><integer>2</integer></dict>
  <key>TestConfigurations</key>
  <array>
    <dict>
      <key>Name</key><string>Default</string>
      <key>TestTargets</key>
      <array>
        <dict>
          <key>BlueprintName</key><string>UITests</string>
          <key>IsUITestBundle</key><true/>
          <key>TestHostPath</key><string>__TESTROOT__/UITestRunner.app</string>
          <key>UITargetAppPath</key><string>__TESTROOT__/App.app</string>
          <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/UITests.xctest</string>
        </dict>
      </array>
    </dict>
  </array>
</dict>
</plist>
"#;
    assert!(fs::write(path, xml).is_ok());
}

#[test]
fn parses_v1_and_v2_xctestrun_and_filters_identifiers() {
    let root = fresh_temp_dir("parse");
    let v1 = root.join("v1.xctestrun");
    let v2 = root.join("v2.xctestrun");
    write_sample_xctestrun_v1(&v1);
    write_sample_xctestrun_v2(&v2);

    let plan1 = parse_xctestrun_plist(&v1);
    assert!(plan1.is_ok());
    if let Ok(p) = plan1 {
        assert_eq!(p.format_version, 1);
        assert_eq!(p.targets.len(), 2);
        assert!(
            p.targets
                .iter()
                .any(|t| t.framework == TestFramework::SwiftTesting)
        );
        assert!(p.targets.iter().any(|t| {
            t.test_bundle_path
                .ends_with("App.app/PlugIns/AppTests.xctest")
        }));
    }

    let plan2 = parse_xctestrun_plist(&v2);
    assert!(plan2.is_ok());
    if let Ok(p) = plan2 {
        assert_eq!(p.format_version, 2);
        assert_eq!(
            p.targets.first().map(|t| t.framework),
            Some(TestFramework::Xcuitest)
        );
    }

    assert!(should_run_identifier(
        "AppTests/SuiteA/testFast",
        &["AppTests/SuiteA".to_owned()],
        &["AppTests/SuiteB".to_owned()]
    ));
    assert!(!should_run_identifier(
        "AppTests/SuiteA/testSlow",
        &["AppTests/SuiteA".to_owned()],
        &["AppTests/SuiteA/testSlow".to_owned()]
    ));

    let empty = root.join("empty.xctestrun");
    assert!(
        fs::write(
            &empty,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict/></plist>"
        )
        .is_ok()
    );
    assert!(parse_xctestrun_plist(&empty).is_err());
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn lpt_sharding_recovery_and_stage_g_lease_lifecycle() {
    let root = fresh_temp_dir("leases");
    let ctx = make_ctx(&root);
    let cases = vec![
        TestCaseSpec {
            identifier: "T/Suite1/a".to_owned(),
            target: "T".to_owned(),
            suite: "Suite1".to_owned(),
            name: "a".to_owned(),
            framework: TestFramework::Xctest,
            estimated_duration_ms: 400,
        },
        TestCaseSpec {
            identifier: "T/Suite2/b".to_owned(),
            target: "T".to_owned(),
            suite: "Suite2".to_owned(),
            name: "b".to_owned(),
            framework: TestFramework::Xctest,
            estimated_duration_ms: 200,
        },
        TestCaseSpec {
            identifier: "T/Suite3/c".to_owned(),
            target: "T".to_owned(),
            suite: "Suite3".to_owned(),
            name: "c".to_owned(),
            framework: TestFramework::SwiftTesting,
            estimated_duration_ms: 150,
        },
    ];
    let devices = vec!["DEV-A".to_owned(), "DEV-B".to_owned()];
    let shards = build_test_shards(&cases, &devices, true);
    assert_eq!(shards.len(), 2);
    let total_cases: usize = shards.iter().map(|s| s.cases.len()).sum();
    assert_eq!(total_cases, 3);

    let recovered = plan_recovery_shards(
        &shards.first().map_or_default(|s| s.cases.clone()),
        &["DEV-B".to_owned()],
    );
    assert_eq!(recovered.len(), 1);
    assert_eq!(
        recovered.first().map(|s| s.device_udid.as_str()),
        Some("DEV-B")
    );

    let leased = acquire_xctest_shard_leases(&ctx.paths, "r1", &devices, 60_000, "warm");
    assert!(leased.is_ok());
    let conflict =
        acquire_xctest_shard_leases(&ctx.paths, "r2", &["DEV-A".to_owned()], 60_000, "warm");
    assert!(conflict.is_err());

    let lease_json = ctx.paths.state_dir.join("fleet/leases/DEV-A.json");
    assert!(lease_json.is_file());
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&lease_json).unwrap_or_default())
        .unwrap_or(Value::Null);
    assert_eq!(
        parsed.get("owner_kind").and_then(Value::as_str),
        Some("xctest")
    );
    assert_eq!(
        parsed.get("reset_policy").and_then(Value::as_str),
        Some("warm")
    );

    if let Ok(handles) = leased {
        release_all_leases(&ctx.paths, &handles);
    }
    assert!(!lease_json.exists());
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn assert_mixed_report_outputs(ctx: &SimctlContext, root: &Path, merged_path: &Path) {
    let events_raw = concat!(
        "Test Case '-[AuthTests testLogin]' passed (0.042 seconds).\n",
        "Test Case '-[AuthTests testBad<Xml>]' failed (0.100 seconds).\n",
        "{\"kind\":\"event\",\"payload\":{\"kind\":\"testEnded\",\"testID\":\"SwiftSuite/fastMath\",\"durationMs\":12}}\n"
    );
    let parsed_events = parse_mixed_test_events(events_raw, "DEV-1", 0);
    assert_eq!(parsed_events.len(), 3);

    let ev_path = root.join("events.log");
    let xcr_dir = root.join("out.xcresult");
    let junit_path = root.join("junit.xml");
    let junit_alias_path = root.join("junit-alias.xml");
    assert!(fs::write(&ev_path, events_raw).is_ok());

    let rep = run_cmd(
        ctx,
        &[
            "xctest",
            "report",
            "--events",
            &ev_path.display().to_string(),
            "--xcresult",
            &xcr_dir.display().to_string(),
            "--junit",
            &junit_path.display().to_string(),
            "--lcov",
            &merged_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(rep.exit_code, EXIT_OK, "stderr: {}", rep.stderr);
    let rep_alias = run_cmd(
        ctx,
        &[
            "xctest",
            "report",
            "--events",
            &ev_path.display().to_string(),
            "--junit-xml",
            &junit_alias_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(rep_alias.exit_code, EXIT_OK, "stderr: {}", rep_alias.stderr);
    assert!(xcr_dir.join("Info.plist").is_file());
    assert!(xcr_dir.join("summary.json").is_file());
    let xml = fs::read_to_string(&junit_path).unwrap_or_default();
    let alias_xml = fs::read_to_string(&junit_alias_path).unwrap_or_default();
    assert!(xml.contains("&lt;Xml&gt;"));
    assert!(xml.contains("<failure "));
    assert!(alias_xml.contains("&lt;Xml&gt;"));
    assert!(alias_xml.contains("<failure "));
    assert!(alias_xml.contains("name=\"fastMath\""));
    assert!(parse_lcov("SF:/x.swift\nDA:bad,1\nend_of_record\n").is_err());
}

#[test]
fn lcov_merge_threshold_and_mixed_report_xcresult_junit_outputs() {
    let root = fresh_temp_dir("cov-report");
    let ctx = make_ctx(&root);
    let cov_a = parse_lcov(
        "SF:/src/a.swift\nFN:1,f1\nFNDA:2,f1\nDA:1,2\nDA:2,0\nLF:2\nLH:1\nend_of_record\n",
    );
    let cov_b = parse_lcov(
        "SF:/src/a.swift\nFN:1,f1\nFNDA:1,f1\nDA:1,1\nDA:2,3\nLF:2\nLH:2\nend_of_record\n",
    );
    assert!(cov_a.is_ok() && cov_b.is_ok());
    let merged = merge_lcov_reports(&[cov_a.unwrap_or_default(), cov_b.unwrap_or_default()]);
    let summary = summarize_coverage(&merged);
    assert_eq!(summary.lines_hit, 2);
    assert_eq!(summary.lines_found, 2);
    assert!(render_lcov(&merged).contains("DA:2,3"));

    let lcov_a_path = root.join("a.info");
    let lcov_b_path = root.join("b.info");
    let merged_path = root.join("merged.info");
    assert!(
        fs::write(
            &lcov_a_path,
            "SF:/src/x.swift\nDA:1,1\nDA:2,0\nend_of_record\n"
        )
        .is_ok()
    );
    assert!(
        fs::write(
            &lcov_b_path,
            "SF:/src/x.swift\nDA:1,0\nDA:2,1\nend_of_record\n"
        )
        .is_ok()
    );

    let merge_ok = run_cmd(
        &ctx,
        &[
            "xctest",
            "merge-lcov",
            &lcov_a_path.display().to_string(),
            &lcov_b_path.display().to_string(),
            "-o",
            &merged_path.display().to_string(),
            "--min-pct",
            "100",
            "--json",
        ],
    );
    assert_eq!(merge_ok.exit_code, EXIT_OK, "stderr: {}", merge_ok.stderr);
    assert_mixed_report_outputs(&ctx, &root, &merged_path);
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn seed_pool_devices(ctx: &SimctlContext, d1: &str, d2: &str) {
    seed_devices(ctx, &[d1, d2]);
}

fn seed_devices(ctx: &SimctlContext, ids: &[&str]) {
    let set = DeviceSet {
        devices: ids
            .iter()
            .zip(1_u64..)
            .map(|(&udid, number)| StoredDevice {
                udid: udid.to_owned(),
                name: format!("PoolPhone{number}"),
                device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16"
                    .to_owned(),
                runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                created_at_epoch_s: number,
                last_booted_at: None,
            })
            .collect(),
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
}

fn assert_dry_run_junit_xml_alias(ctx: &SimctlContext, root: &Path, xcr: &Path) {
    let out_junit_alias = root.join("dry-junit-alias.xml");
    let res_alias = run_cmd(
        ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--shards",
            "2",
            "--junit-xml",
            &out_junit_alias.display().to_string(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(res_alias.exit_code, EXIT_OK, "stderr: {}", res_alias.stderr);
    assert!(out_junit_alias.is_file());
}

#[test]
fn dry_run_xctest_leases_and_releases_pool_devices_and_rejects_bad_flags() {
    let root = fresh_temp_dir("dryrun");
    let ctx = make_ctx(&root);
    let d1 = "AAAAAAAA-1111-4111-8111-111111111111";
    let d2 = "BBBBBBBB-2222-4222-8222-222222222222";
    seed_pool_devices(&ctx, d1, d2);

    let xcr = root.join("plan.xctestrun");
    write_sample_xctestrun_v1(&xcr);
    let out_xcresult = root.join("dry.xcresult");
    let out_junit = root.join("dry-junit.xml");
    let res = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--shards",
            "2",
            "--result-bundle",
            &out_xcresult.display().to_string(),
            "--junit",
            &out_junit.display().to_string(),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(res.exit_code, EXIT_OK, "stderr: {}", res.stderr);
    let payload: Value = serde_json::from_str(&res.stdout).unwrap_or(Value::Null);
    assert_eq!(
        payload
            .get("shards")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    assert!(
        !ctx.paths
            .state_dir
            .join(format!("fleet/leases/{d1}.json"))
            .exists()
    );
    assert!(out_xcresult.join("summary.json").is_file());
    assert!(out_junit.is_file());
    assert_dry_run_junit_xml_alias(&ctx, &root, &xcr);

    // Negative space: missing llvm binary for profdata export fails truthfully.
    let bad_cov = run_cmd(
        &ctx,
        &[
            "xctest",
            "coverage",
            "--profdata",
            &root.join("missing.profdata").display().to_string(),
        ],
    );
    assert_ne!(bad_cov.exit_code, EXIT_OK);
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn rejects_invalid_xctest_flags_malformed_lcov_and_threshold_failure() {
    let root = fresh_temp_dir("neg");
    let ctx = make_ctx(&root);
    let xcr = root.join("plan.xctestrun");
    write_sample_xctestrun_v1(&xcr);

    let zero_shards = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--shards",
            "0",
        ],
    );
    assert_eq!(zero_shards.exit_code, 64);

    let bad_gran = run_cmd(
        &ctx,
        &[
            "xctest",
            "shard",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--granularity",
            "bogus",
        ],
    );
    assert_eq!(bad_gran.exit_code, 64);

    assert!(parse_lcov("").is_err());
    assert!(parse_lcov("arbitrary non-lcov text").is_err());
    assert!(parse_lcov("DA:1,1\nend_of_record\n").is_err());
    assert!(parse_lcov("SF:/a.swift\nDA:1,oops\nend_of_record\n").is_err());

    let lcov_a = root.join("half.info");
    let merged = root.join("merged.info");
    assert!(fs::write(&lcov_a, "SF:/a.swift\nDA:1,1\nDA:2,0\nend_of_record\n").is_ok());
    let low_cov = run_cmd(
        &ctx,
        &[
            "xctest",
            "merge-lcov",
            &lcov_a.display().to_string(),
            "-o",
            &merged.display().to_string(),
            "--min-pct",
            "90",
        ],
    );
    assert_ne!(low_cov.exit_code, EXIT_OK);
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn write_two_case_xctestrun(path: &Path) {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>__xctestrun_metadata__</key>
  <dict><key>FormatVersion</key><integer>1</integer></dict>
  <key>AppTests</key>
  <dict>
    <key>BlueprintName</key><string>AppTests</string>
    <key>TestHostPath</key><string>__TESTROOT__/App.app</string>
    <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/AppTests.xctest</string>
    <key>OnlyTestIdentifiers</key>
    <array>
      <string>AppTests/SuiteA/testOne</string>
      <string>AppTests/SuiteB/testTwo</string>
    </array>
  </dict>
</dict>
</plist>"#;
    assert!(fs::write(path, xml).is_ok());
}

#[test]
fn omitted_run_shards_use_available_devices_up_to_case_count() {
    let root = fresh_temp_dir("default-shards");
    let ctx = make_ctx(&root);
    seed_devices(&ctx, &["D1", "D2", "D3"]);
    let plan = root.join("plan.xctestrun");
    write_two_case_xctestrun(&plan);
    let run = |selector| {
        let result = run_cmd(
            &ctx,
            &[
                "xctest",
                "run",
                selector,
                "--xctestrun",
                plan.to_str().unwrap(),
                "--dry-run",
                "--json",
            ],
        );
        assert_eq!(result.exit_code, EXIT_OK, "{}", result.stderr);
        let data: Value = serde_json::from_str(&result.stdout).unwrap();
        data["shards"]
            .as_array()
            .unwrap()
            .iter()
            .map(|shard| shard["device_udid"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(run("pool"), ["D1", "D2"]);
    assert_eq!(run("D3,D3,D2,D1"), ["D3", "D2"]);
    let leases =
        acquire_xctest_shard_leases(&ctx.paths, "busy", &["D1".to_owned()], 60_000, "warm")
            .unwrap();
    assert_eq!(run("pool"), ["D2", "D3"]);
    release_all_leases(&ctx.paths, &leases);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shard_caps_deduplicated_devices_only_when_requested() {
    let root = fresh_temp_dir("shard-cap");
    let ctx = make_ctx(&root);
    seed_devices(&ctx, &["D1", "D2", "D3"]);
    let plan = root.join("plan.xctestrun");
    write_two_case_xctestrun(&plan);
    for (selector, flags, expected) in [
        ("D1,D2,D3", vec!["--shards", "2"], vec!["D1", "D2"]),
        ("D1,D1,D2,D3", vec!["--shards", "2"], vec!["D1", "D2"]),
        ("D1,D2,D3", vec![], vec!["D1", "D2", "D3"]),
        ("pool", vec![], vec!["D1", "D2", "D3"]),
    ] {
        let mut args = vec![
            "xctest",
            "shard",
            selector,
            "--xctestrun",
            plan.to_str().unwrap(),
            "--json",
        ];
        args.extend(flags);
        let result = run_cmd(&ctx, &args);
        assert_eq!(result.exit_code, EXIT_OK, "{}", result.stderr);
        let shards: Vec<Value> = serde_json::from_str(&result.stdout).unwrap();
        let devices: Vec<_> = shards
            .iter()
            .map(|s| s["device_udid"].as_str().unwrap())
            .collect();
        assert_eq!(devices, expected);
    }
    fs::remove_dir_all(root).unwrap();
}

fn write_stub_xsim_script(path: &Path, log_path: &Path, leases_dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let script = format!(
        "#!/bin/sh\nset -eu\nudid=\"$3\"\n[ -f \"{}/${{udid}}.json\" ]\nprintf '%s\\n' \"$*\" >> \"{}\"\necho \"Test Case '-[Shard testPass]' passed (0.005 seconds).\"\n",
        leases_dir.display(),
        log_path.display()
    );
    assert!(fs::write(path, script).is_ok());
    assert!(fs::set_permissions(path, fs::Permissions::from_mode(0o755)).is_ok());
}

fn assert_single_pool_device(ctx: &SimctlContext, xcr: &Path, expected: &str) {
    let pool_plan = run_cmd(
        ctx,
        &[
            "xctest",
            "shard",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--shards",
            "2",
            "--json",
        ],
    );
    assert_eq!(pool_plan.exit_code, EXIT_OK);
    let plan_val: Value = serde_json::from_str(&pool_plan.stdout).unwrap_or(Value::Null);
    let udids: Vec<&str> = plan_val
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("device_udid").and_then(Value::as_str))
        .collect();
    assert_eq!(udids, vec![expected]);
}

#[test]
fn pool_skips_leased_device_and_live_run_forwards_bin_and_filters() {
    let root = fresh_temp_dir("liverun");
    let ctx = make_ctx(&root);
    let d1 = "11111111-1111-4111-8111-111111111111";
    let d2 = "22222222-2222-4222-8222-222222222222";
    seed_pool_devices(&ctx, d1, d2);
    let xcr = root.join("two.xctestrun");
    write_two_case_xctestrun(&xcr);

    let held = acquire_xctest_shard_leases(&ctx.paths, "ext", &[d1.to_owned()], 60_000, "warm");
    assert!(held.is_ok());
    let lock_f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ctx.paths.state_dir.join(format!("fleet/leases/{d1}.lock")));
    assert!(lock_f.is_ok_and(|f| f.try_lock().is_err()));

    assert_single_pool_device(&ctx, &xcr, d2);
    if let Ok(h) = held {
        release_all_leases(&ctx.paths, &h);
    }

    let stub = root.join("fake-xsim");
    let log = root.join("invocations.log");
    write_stub_xsim_script(&stub, &log, &ctx.paths.state_dir.join("fleet/leases"));
    let live = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            &xcr.display().to_string(),
            "--shards",
            "2",
            "--xsim-bin",
            &stub.display().to_string(),
            "--result-bundle",
            &root.join("live.xcresult").display().to_string(),
        ],
    );
    assert_eq!(live.exit_code, EXIT_OK, "stderr: {}", live.stderr);
    let logged = fs::read_to_string(&log).unwrap_or_default();
    assert!(logged.contains("--only-testing:AppTests/SuiteA/testOne"));
    assert!(logged.contains("--only-testing:AppTests/SuiteB/testTwo"));
    assert!(
        !ctx.paths
            .state_dir
            .join(format!("fleet/leases/{d1}.json"))
            .exists()
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn xctest_zero_events_fail_even_when_spawn_exits_zero() {
    let root = fresh_temp_dir("zero-events");
    let ctx = make_ctx(&root);
    seed_pool_devices(&ctx, "D1", "D2");
    let plan = root.join("plan.xctestrun");
    write_two_case_xctestrun(&plan);
    let result = root.join("out.xcresult");
    let junit = root.join("junit.xml");
    let run = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            plan.to_str().unwrap(),
            "--sdk-root",
            root.to_str().unwrap(),
            "--xsim-bin",
            "/bin/true",
            "--result-bundle",
            result.to_str().unwrap(),
            "--junit",
            junit.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    let failure = "zero test events emitted; refusing silent pass";
    assert!(run.stderr.contains(failure));
    let summary: Value =
        serde_json::from_slice(&fs::read(result.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_count"], 2);
    assert_eq!(
        summary["cases"][0]["identifier"],
        "AppTests/__zero_events__"
    );
    assert_eq!(summary["cases"][0]["failure_message"], failure);
    assert!(result.join("Info.plist").is_file());
    let xml = fs::read_to_string(junit).unwrap();
    assert!(xml.contains("failures=\"2\""));
    assert!(xml.contains(&format!(
        "<failure message=\"{failure}\">{failure}</failure>"
    )));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn xctest_missing_sdk_is_an_explicit_error() {
    let root = fresh_temp_dir("missing-sdk");
    let ctx = make_ctx(&root);
    seed_pool_devices(&ctx, "D1", "D2");
    let plan = root.join("plan.xctestrun");
    write_two_case_xctestrun(&plan);
    let run = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            "pool",
            "--xctestrun",
            plan.to_str().unwrap(),
            "--sdk-root",
            root.to_str().unwrap(),
        ],
    );
    assert_eq!(run.exit_code, 1);
    assert!(
        run.stderr
            .contains("Missing Apple iPhoneSimulator XCTest.framework"),
        "{}",
        run.stderr
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn xctest_swift_abi_and_console_outcomes_preserve_failures() {
    use xsim_simctl::xctest::TestStatus::{Failed, Passed, Skipped};
    let events = r#"
{"kind":"test","payload":{"kind":"suite","id":"M/Suite"}}
{"version":0,"kind":"event","payload":{"kind":"issueRecorded","testID":"M/Suite/bad","messages":[{"text":"a < b"}]}}
{"version":0,"kind":"event","payload":{"kind":"testCaseEnded","testID":"M/Suite/bad","durationMs":14}}
{"version":0,"kind":"event","payload":{"kind":"testEnded","testID":"M/Suite/bad"}}
{"version":0,"kind":"event","payload":{"kind":"testEnded","testID":"M/Suite"}}
{"version":0,"kind":"event","payload":{"kind":"caseEnded","testID":"M/Suite/good"}}
{"version":0,"kind":"event","payload":{"kind":"testSkipped","testID":"M/Suite/disabled"}}
✔ Test add() passed after 0.002 seconds.
✘ Test subtract() failed after 0.003 seconds with 1 issue.
◇ Test wait() skipped.
Test.swift:10: error: expected 4
Test Case 'Module.MathTests.testBad' failed (0.004 seconds).
"#;
    let cases = parse_mixed_test_events(events, "device", 0);
    assert_eq!(
        cases.iter().map(|c| c.status).collect::<Vec<_>>(),
        [Failed, Passed, Skipped, Passed, Failed, Skipped, Failed]
    );
    assert_eq!(cases[0].failure_message.as_deref(), Some("a < b"));
    assert_eq!(cases[0].duration_ms, 14);
    assert_eq!(cases[3].duration_ms, 2);
    assert_eq!(cases[6].suite, "Module.MathTests");
    assert_eq!(
        cases[6].failure_message.as_deref(),
        Some("Test.swift:10: error: expected 4")
    );
}

#[test]
fn xctest_live_swift_stream_without_coverage_and_failed_exit() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fresh_temp_dir("swift-stream");
    let ctx = make_ctx(&root);
    seed_pool_devices(&ctx, "D1", "D2");
    let plan = root.join("plan.xctestrun");
    write_sample_xctestrun_v1(&plan);
    let stub = root.join("stub");
    for code in [0, 7] {
        let script = r#"#!/bin/sh
set -eu
test "$5" = "--event-stream-output-path"
test "$7 $8 $9 ${10}" = "--event-stream-version 0 --filter Suite/test"
echo '{"kind":"event","payload":{"kind":"testCaseEnded","testID":"Suite/test"}}' > "$6"
"#;
        fs::write(&stub, format!("{script}exit {code}\n")).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let run = run_cmd(
            &ctx,
            &[
                "xctest",
                "run",
                "pool",
                "--xctestrun",
                plan.to_str().unwrap(),
                "--only-testing",
                "SwiftTests/Suite/test",
                "--xsim-bin",
                stub.to_str().unwrap(),
                "--json",
            ],
        );
        assert_eq!(run.exit_code, i32::from(code != 0), "{}", run.stderr);
        let summary: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(summary["passed_count"], 1);
        assert_eq!(summary["failed_count"], i32::from(code != 0));
    }
    fs::remove_dir_all(root).unwrap();
}

fn seed_fleet_lease(ctx: &SimctlContext, udid: &str, owner_kind: &str) -> PathBuf {
    let leases_dir = ctx.paths.state_dir.join("fleet/leases");
    assert!(fs::create_dir_all(&leases_dir).is_ok());
    let lease_file = leases_dir.join(format!("{udid}.json"));
    let pid = std::process::id();
    let lease = serde_json::json!({
        "version": 1,
        "lease_id": "boot-lease-1",
        "udid": udid,
        "holder_id": format!("{owner_kind}-1111"),
        "holder_pid": pid,
        "holder_start_ticks": xsim_simctl::session::read_proc_starttime(pid),
        "external_process_lease": owner_kind=="simctl",
        "owner_kind": owner_kind,
        "reset_policy": "warm",
        "acquired_unix_ms": 1,
        "expires_unix_ms": if owner_kind=="simctl" {0} else {u64::MAX/2}
    });
    assert!(fs::write(&lease_file, lease.to_string()).is_ok());
    lease_file
}

#[test]
fn xctest_explicit_booted_device_reuses_active_simctl_lease_and_blocks_xctest_lease() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fresh_temp_dir("simctl-lease");
    let ctx = make_ctx(&root);
    let d1 = "11111111-1111-4111-8111-111111111111";
    seed_pool_devices(&ctx, d1, "22222222-2222-4222-8222-222222222222");
    let lease_file = seed_fleet_lease(&ctx, d1, "simctl");

    let xcr = root.join("same.xctestrun");
    let xml = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<plist version=\"1.0\"><dict>",
        "<key>SameTests</key><dict><key>BlueprintName</key><string>SameTests</string>",
        "<key>TestHostPath</key><string>xctest</string>",
        "<key>TestBundlePath</key><string>__TESTROOT__/SameTests.xctest</string>",
        "<key>OnlyTestIdentifiers</key><array><string>SameTests/testAlpha</string></array>",
        "</dict></dict></plist>"
    );
    assert!(fs::write(&xcr, xml).is_ok());
    let stub = root.join("stub");
    let log = root.join("argv.log");
    assert!(
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\necho \"Test Case '-[SameTests testAlpha]' passed (0.01 seconds).\"\n",
                log.display()
            ),
        )
        .is_ok()
    );
    assert!(fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).is_ok());

    let run = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            d1,
            "--xctestrun",
            &xcr.display().to_string(),
            "--xsim-bin",
            &stub.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(run.exit_code, EXIT_OK, "{}", run.stderr);
    assert!(lease_file.is_file(), "simctl lease must remain intact");
    assert!(
        fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("--only-testing:SameTests/testAlpha")
    );

    seed_fleet_lease(&ctx, d1, "xctest");
    let blocked = run_cmd(
        &ctx,
        &[
            "xctest",
            "run",
            d1,
            "--xctestrun",
            &xcr.display().to_string(),
            "--xsim-bin",
            &stub.display().to_string(),
        ],
    );
    assert_ne!(blocked.exit_code, EXIT_OK);
    assert!(fs::remove_dir_all(root).is_ok());
}

fn staged_context(root: &Path) -> std::io::Result<SimctlContext> {
    let mut ctx = make_ctx(root);
    ctx.engine = ContainerEngine::Docker;
    seed_pool_devices(&ctx, "D", "E");
    fs::create_dir_all(ctx.paths.state_dir.join("devices/D/session/device/data"))?;
    let dev = &ctx.paths.apple_store;
    for name in ["XCTest", "XCUIAutomation", "Testing"] {
        fs::create_dir_all(dev.join(format!("Library/Frameworks/{name}.framework")))?;
    }
    for name in [
        "XCTestCore",
        "XCTAutomationSupport",
        "XCTestSupport",
        "XCUnit",
        "ResultDataPublisher",
    ] {
        fs::create_dir_all(dev.join(format!("Library/PrivateFrameworks/{name}.framework")))?;
    }
    for name in [
        "libXCTestBundleInject",
        "libXCTestSwiftSupport",
        "lib_TestingInterop",
    ] {
        fs::create_dir_all(dev.join("usr/lib"))?;
        fs::write(dev.join(format!("usr/lib/{name}.dylib")), [])?;
    }
    fs::create_dir_all(dev.join("usr/bin"))?;
    fs::write(dev.join("usr/bin/xctest"), [])?;
    Ok(ctx)
}

fn staged_run(
    ctx: &SimctlContext,
    root: &Path,
    script: &str,
    extra: &[&str],
) -> std::io::Result<SimctlOutcome> {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = root.join("xsim");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nset -eu\ncd \"$XSIM_STATE_DIR\"\nbase=devices/D/session/device/data/tmp\n{script}\n"
        ),
    )?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
    let plan = root.join("plan.xctestrun");
    let result = root.join("result.xcresult");
    let junit = root.join("result.xml");
    let mut args = vec![
        "xctest",
        "run",
        "D",
        "--xctestrun",
        plan.to_str().unwrap_or_default(),
        "--xsim-bin",
        bin.to_str().unwrap_or_default(),
        "--sdk-root",
        ctx.paths.apple_store.to_str().unwrap_or_default(),
        "--result-bundle",
        result.to_str().unwrap_or_default(),
        "--junit",
        junit.to_str().unwrap_or_default(),
        "--json",
    ];
    args.extend_from_slice(extra);
    let run = run_cmd(ctx, &args);
    let tmp = ctx
        .paths
        .state_dir
        .join("devices/D/session/device/data/tmp");
    assert_eq!(tmp.read_dir()?.count(), 0, "{}", run.stderr);
    Ok(run)
}

const UI_SCRIPT: &str = r#"
test "$1" = simctl && test "$3" = D
if test "$2" = install; then
    test "$4" = "$(dirname "$XSIM_STATE_DIR")/Target.app"
    touch installed
    exit 0
fi
test -f installed
test "$2" = spawn
test "$4" = "$SIMCTL_CHILD_XCInjectBundleInto"
test "$SIMCTL_CHILD_XSIM_XCUITEST_BRIDGE" = 1
test "$SIMCTL_CHILD_XSIM_UI_TARGET_BUNDLE_ID" = org.target
test "$SIMCTL_CHILD_XSIM_SERVE_SOCKET" = /Volumes/SystemRoot/run/xsim/serve.sock
test "$SIMCTL_CHILD_IDEInjectionDisableCheckForMainThread" = YES
lib=$SIMCTL_CHILD_DYLD_LIBRARY_PATH
test "$SIMCTL_CHILD_DYLD_INSERT_LIBRARIES" = "$lib/XsimXCUITestBridge.dylib:$lib/libXCTestBundleInject.dylib"
test "$SIMCTL_CHILD_DYLD_FRAMEWORK_PATH" = "$(dirname "$4")/Frameworks:${lib%/usr/lib}/Frameworks"
test -d "$base/xsim-tests/External.xctest"
test "$(cat "$base/xsim-devtools/usr/lib/XsimXCUITestBridge.dylib")" = bridge
cp "$base/xsim-tests/session.xctestconfiguration" archive
test -z "${SIMCTL_CHILD_XCTestSessionIdentifier:-}"
echo "Test Case '-[UI launch]' passed (0.1 seconds)."
"#;

#[test]
fn staged_ui_installs_before_injecting_host_with_external_bundle() {
    let root = fresh_temp_dir("ui-host");
    let ctx = staged_context(&root).unwrap();
    fs::create_dir_all(root.join("Runner.app/Frameworks")).unwrap();
    fs::create_dir_all(root.join("Target.app")).unwrap();
    fs::create_dir_all(root.join("External.xctest")).unwrap();
    fs::write(root.join("Runner.app/Run"), []).unwrap();
    fs::write(
        root.join("Runner.app/Info.plist"),
        "<plist><dict><key>CFBundleExecutable</key><string>Run</string></dict></plist>",
    )
    .unwrap();
    fs::write(
        root.join("Target.app/Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>org.target</string></dict></plist>",
    )
    .unwrap();
    let bridges = ctx.paths.runtimes_dir.join("bridges");
    fs::create_dir(&bridges).unwrap();
    fs::write(bridges.join("XsimXCUITestBridge.dylib"), "bridge").unwrap();
    fs::write(
        root.join("plan.xctestrun"),
        r"<plist><dict><key>UI</key><dict>
    <key>TestHostPath</key><string>Runner.app</string>
    <key>TestBundlePath</key><string>External.xctest</string>
    <key>UITargetAppPath</key><string>Target.app</string></dict></dict></plist>",
    )
    .unwrap();
    let run = staged_run(&ctx, &root, UI_SCRIPT, &[]).unwrap();
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    check_ui_archive(&ctx.paths.state_dir);
    let failed = staged_run(
        &ctx,
        &root,
        "test \"$2\" = install; echo refused >&2; exit 7",
        &[],
    )
    .unwrap();
    assert_eq!(failed.exit_code, 1);
    assert!(
        failed.stdout.contains("UI target install failed") && failed.stdout.contains("refused")
    );
    fs::remove_dir_all(root).unwrap();
}

#[expect(
    clippy::unwrap_used,
    reason = "assert the exact shape of the keyed archive fixture"
)]
fn check_ui_archive(dir: &Path) {
    let archive = plist::Value::from_file(dir.join("archive")).unwrap();
    let objects = archive.as_dictionary().unwrap()["$objects"]
        .as_array()
        .unwrap();
    let deref = |value: &plist::Value| {
        objects
            .get(usize::try_from(value.as_uid().unwrap().get()).unwrap())
            .unwrap()
    };
    let cfg = objects.get(1).unwrap().as_dictionary().unwrap();
    assert_eq!(cfg["initializeForUITesting"].as_boolean(), Some(true));
    assert_eq!(
        deref(&cfg["targetApplicationBundleID"]).as_string(),
        Some("org.target")
    );
    assert!(
        deref(&cfg["targetApplicationPath"])
            .as_string()
            .unwrap()
            .ends_with("/xsim-tests/Target.app")
    );
    let url = deref(&cfg["testBundleURL"]).as_dictionary().unwrap();
    assert!(
        deref(&url["NS.relative"])
            .as_string()
            .unwrap()
            .ends_with("/xsim-tests/External.xctest")
    );
    let session = deref(&cfg["sessionIdentifier"]).as_dictionary().unwrap();
    assert_eq!(session["NS.uuidbytes"].as_data().map(<[u8]>::len), Some(16));
}

#[test]
fn standalone_swift_stages_filters_coalesces_and_fails_closed() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fresh_temp_dir("swift-bin");
    let ctx = staged_context(&root).unwrap();
    fs::remove_file(ctx.paths.apple_store.join("usr/bin/xctest")).unwrap();
    let host = root.join("SwiftTests");
    fs::write(
        &host,
        [0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1, 3, 0, 0, 0, 2, 0, 0, 0],
    )
    .unwrap();
    fs::set_permissions(&host, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(
        root.join("plan.xctestrun"),
        r"<plist><dict><key>Swift</key><dict>
        <key>TestHostPath</key><string>SwiftTests</string>
        <key>IsSwiftTesting</key><true/></dict></dict></plist>",
    )
    .unwrap();
    let args = [
        "--only-testing",
        "Swift/Math",
        "--skip-testing",
        "Swift/Math/slow",
    ];
    let script = r#"
test "$#" = 12
test "$4" = /Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/xsim-tests/SwiftTests
test "$(stat -c %a "$base/xsim-tests/SwiftTests")" = 755
test -f "$base/xsim-devtools/usr/lib/lib_TestingInterop.dylib"
test -d "$base/xsim-devtools/Frameworks/Testing.framework"
test "$5 $6" = "--event-stream-output-path $(dirname "$4")/output/events.jsonl"
test "$7 $8 $9 ${10} ${11} ${12}" = "--event-stream-version 0 --filter Math --skip Math/slow"
echo "✔ Test friendly passed after 0.02 seconds."
cat > "$base/xsim-tests/output/events.jsonl" <<'EOF'
{"kind":"event","payload":{"kind":"testStarted","instant":{"absolute":1.4},"testID":"Math/bad"}}
{"eventType":"testPassed","testID":"Math/good","durationMs":20}
{"kind":"event","payload":{"kind":"issueRecorded","testID":"Math/bad","messages":[{"text":"a < b"}]}}
{"kind":"event","payload":{"kind":"issueRecorded","testID":"Math/bad","issue":{"description":"second"}}}
{"kind":"event","payload":{"kind":"testCaseEnded","instant":{"absolute":1.425},"testID":"Math/bad"}}
{"kind":"event","payload":{"kind":"testEnded","instant":{"absolute":1.45},"testID":"Math/bad"}}
{"kind":"event","payload":{"kind":"testSkipped","testID":"Math/off"}}
EOF"#;
    let run = staged_run(&ctx, &root, script, &args).unwrap();
    assert_eq!(run.exit_code, 1);
    let summary: Value =
        serde_json::from_slice(&fs::read(root.join("result.xcresult/summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["total_count"], 3, "{}", run.stderr);
    assert_eq!(summary["cases"][1]["duration_ms"], 50);
    assert_eq!(summary["cases"][1]["failure_message"], "a < b\nsecond");
    assert!(
        fs::read_to_string(root.join("result.xml"))
            .unwrap()
            .contains("a &lt; b")
    );
    assert_eq!(host.metadata().unwrap().permissions().mode() & 0o777, 0o644);
    let zero = staged_run(
        &ctx,
        &root,
        r#"echo '{"kind":"event","payload":{"kind":"runEnded"}}'"#,
        &[],
    )
    .unwrap();
    assert_eq!(zero.exit_code, 1);
    assert!(zero.stdout.contains("__zero_events__"));
    fs::remove_dir_all(root).unwrap();
}

fn hosted_fixture(root: &Path) -> std::io::Result<SimctlContext> {
    let ctx = staged_context(root)?;
    fs::create_dir_all(root.join("Host.app/PlugIns/HostTests.xctest"))?;
    fs::write(root.join("Host.app/Host"), [])?;
    fs::write(
        root.join("Host.app/Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>dev.test.Host</string><key>CFBundleExecutable</key><string>Host</string></dict></plist>",
    )?;
    fs::write(
        root.join("plan.xctestrun"),
        r"<plist><dict><key>HostTests</key><dict>
    <key>TestHostPath</key><string>Host.app</string>
    <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/HostTests.xctest</string></dict></dict></plist>",
    )?;
    Ok(ctx)
}

#[test]
fn hosted_app_with_bundle_id_launches_via_frontboard_and_collects_logs() {
    let root = fresh_temp_dir("hosted-fb");
    let ctx = hosted_fixture(&root).unwrap();
    let script = r#"
test "$1" = simctl && test "$3" = D
case "$2" in
  install)
    test "$4" = "$(dirname "$XSIM_STATE_DIR")/Host.app"
    mkdir -p devices/D/session/device/data/Containers/Bundle/Application/UUID-1/Host.app
    exit 0
    ;;
  get_app_container)
    test "$4" = dev.test.Host
    echo "$XSIM_STATE_DIR/devices/D/session/device/data/Containers/Bundle/Application/UUID-1/Host.app"
    exit 0
    ;;
  terminate)
    test "$4" = dev.test.Host
    exit 0
    ;;
  launch)
    test "$4" = dev.test.Host
    test -f "$base/xsim-tests/output/host.stdout.log"
    test -f "$base/xsim-tests/output/host.stderr.log"
    test "$(stat -c %a "$base/xsim-tests/output/host.stdout.log")" = "666"
    test "$SIMCTL_CHILD_XCInjectBundleInto" = "/Volumes/SystemRoot/var/lib/xsim/session/device/data/Containers/Bundle/Application/UUID-1/Host.app/Host"
    test "$SIMCTL_CHILD_DYLD_INSERT_LIBRARIES" = "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/xsim-devtools/usr/lib/libXCTestBundleInject.dylib"
    test -z "${SIMCTL_CHILD_XCTestSessionIdentifier:-}"
    echo "Test Case '-[HostSuite testAppHost]' passed (0.04 seconds)." > "$base/xsim-tests/output/host.stderr.log"
    exit 0
    ;;
  *)
    exit 2
    ;;
esac
"#;
    let run = staged_run(&ctx, &root, script, &[]).unwrap();
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    let summary: Value =
        serde_json::from_slice(&fs::read(root.join("result.xcresult/summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["total_count"], 1);
    assert_eq!(summary["failed_count"], 0);
    fs::remove_dir_all(root).unwrap();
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
    use std::os::unix::fs::PermissionsExt as _;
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
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o755))?;
    let result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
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
    let run = staged_run(&ctx, root, script, &["--coverage"])?;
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

fn run_ci_fixture(
    ctx: &SimctlContext,
    root: &Path,
    script: &str,
    flags: &[&str],
) -> std::io::Result<SimctlOutcome> {
    use std::os::unix::fs::PermissionsExt as _;
    let plan = root.join("plan.xctestrun");
    write_two_case_xctestrun(&plan);
    let stub = root.join("runner");
    fs::write(&stub, format!("#!/bin/sh\nset -eu\n{script}\n"))?;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
    let mut args = vec![
        "xctest",
        "run",
        "pool",
        "--xctestrun",
        plan.to_str().unwrap_or_default(),
        "--xsim-bin",
        stub.to_str().unwrap_or_default(),
        "--json",
    ];
    args.extend(flags);
    Ok(run_cmd(ctx, &args))
}

const CONCURRENT_RUNNER: &str = r#"
cd "$XSIM_STATE_DIR"
touch "$3.started"
i=0
until test -e A.started && test -e B.started; do i=$((i+1)); test "$i" -lt 500; sleep .01; done
if test "$3" = A; then
    if test ! -f failed; then
        touch failed
        echo "Test Case '-[SuiteA testOther]' passed (0.1 seconds)."
        echo "Test Case '-[SuiteA testOne]' failed (0.1 seconds)."
        echo "attempt stderr" >&2
        exit 1
    fi
    test "$SIMCTL_CHILD_XSIM_SHARD_TEST_ID" = SuiteA/testOne
    echo "Test Case '-[SuiteA testOne]' passed (0.2 seconds)."
else
    echo "Test Case '-[SuiteB test<script>]' passed (0.1 seconds)."
fi"#;

#[test]
fn concurrent_shards_retry_only_failures_and_keep_attempt_evidence() {
    let root = fresh_temp_dir("retry");
    let ctx = make_ctx(&root);
    seed_pool_devices(&ctx, "A", "B");
    let logs = ctx.paths.state_dir.join("devices/A/host-logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("gpud.log"), "gpu tail").unwrap();
    let artifacts = root.join("evidence & logs");
    let html = root.join("report/index.html");
    let junit = root.join("report/junit.xml");
    let bundle = root.join("out.xcresult");
    let script = CONCURRENT_RUNNER;
    let outcome = run_ci_fixture(
        &ctx,
        &root,
        script,
        &[
            "--retries",
            "2",
            "--shards",
            "2",
            "--artifacts-dir",
            artifacts.to_str().unwrap(),
            "--html-report",
            html.to_str().unwrap(),
            "--junit",
            junit.to_str().unwrap(),
            "--result-bundle",
            bundle.to_str().unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    let s: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(
        s,
        serde_json::from_slice::<Value>(&fs::read(bundle.join("summary.json")).unwrap()).unwrap()
    );
    assert_eq!(s["flaky_count"], 1);
    assert_eq!(s["total_count"], 3);
    let case = &s["cases"][1];
    assert_eq!(case["attempts"], 2);
    assert_eq!(case["flaky"], true);
    let log = artifacts.join(case["artifacts"][0].as_str().unwrap());
    let raw = fs::read_to_string(&log).unwrap();
    assert!(raw.contains("attempt stderr") && raw.contains("gpu tail"));
    assert!(
        fs::read_to_string(log.with_file_name("a11y.json"))
            .unwrap()
            .contains("error")
    );
    let report = fs::read_to_string(html).unwrap();
    assert!(report.contains("Flaky") && report.contains("test&lt;script&gt;"));
    assert!(report.contains("../evidence%20%26%20logs/"));
    let xml = fs::read_to_string(junit).unwrap();
    assert!(xml.contains(r#"<property name="attempts" value="2"/>"#));
    fs::remove_dir_all(root).unwrap();
}

fn mock_watchdog(
    ctx: &SimctlContext,
    root: &Path,
    udid: &str,
) -> std::io::Result<std::os::unix::net::UnixListener> {
    let socket_dir = root.join(udid);
    fs::create_dir_all(&socket_dir)?;
    let listener = std::os::unix::net::UnixListener::bind(socket_dir.join("serve.sock"))?;
    let freeze = socket_dir.join("cgroup.freeze");
    fs::write(&freeze, "0\n")?;
    let pid = std::process::id();
    let session = serde_json::json!({
        "udid":udid, "engine":"docker", "container_name":"offline",
        "session_dir":socket_dir, "socket_dir":socket_dir, "cgroup_freeze_path":freeze,
        "container_pid":pid,"container_starttime":xsim_simctl::session::read_proc_starttime(pid),
    });
    let dir = ctx.paths.state_dir.join("devices").join(udid);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("session.json"), session.to_string())?;
    Ok(listener)
}

#[test]
fn pool_replaces_failed_device_releases_lease_and_keeps_work_on_replacement() {
    let root = fresh_temp_dir("watchdog");
    let ctx = make_ctx(&root);
    let pool = ctx.paths.state_dir.join("fleet/pool/ios");
    fs::create_dir_all(&pool).unwrap();
    for udid in ["A", "B"] {
        let slot = serde_json::json!({"slot_id":udid,"udid":udid,"state":"ready"});
        fs::write(pool.join(format!("{udid}.json")), slot.to_string()).unwrap();
    }
    let listener = mock_watchdog(&ctx, &root, "B").unwrap();
    fs::write(root.join("B/cgroup.freeze"), "1\n").unwrap();
    let server = serve_health_replies(listener, vec![HEALTHY; 2]);
    let script = r#"
test "$3" = B
test ! -f "$XSIM_STATE_DIR/fleet/leases/A.json"
test -f "$XSIM_STATE_DIR/fleet/leases/B.json"
echo "Test Case '-[Test $SIMCTL_CHILD_XSIM_SHARD_TEST_ID]' passed (0.1 seconds).""#;
    let outcome = run_ci_fixture(
        &ctx,
        &root,
        script,
        &["--shards", "1", "--replace-dead", "--watchdog-timeout", "2"],
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    let s: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(s["device_replacements"][0]["failed_udid"], "A");
    assert_eq!(s["device_replacements"][0]["replacement_udid"], "B");
    assert_eq!(s["passed_count"], 2);
    assert_eq!(
        fs::read_to_string(root.join("B/cgroup.freeze")).unwrap(),
        "0\n"
    );
    assert!(
        fs::read_to_string(pool.join("A.json"))
            .unwrap()
            .contains("faulted")
    );
    assert!(!ctx.paths.state_dir.join("fleet/leases/B.json").exists());
    fs::remove_dir_all(root).unwrap();
}

fn seed_session_with_pid(ctx: &SimctlContext, root: &Path, udid: &str, pid: u32) {
    let starttime = xsim_simctl::session::read_proc_starttime(pid).unwrap_or(1);
    assert!(
        fs::write(
            ctx.paths
                .state_dir
                .join(format!("devices/{udid}/session.json")),
            serde_json::json!({
                "udid": udid, "engine": "/bin/false", "container_name": "offline",
                "session_dir": root.join(udid), "socket_dir": root.join(udid),
                "cgroup_freeze_path": root.join(udid).join("cgroup.freeze"),
                "container_pid": pid, "container_starttime": starttime
            })
            .to_string(),
        )
        .is_ok()
    );
}

#[test]
fn pool_replace_cleans_dead_session_and_simctl_lease() {
    use xsim_runtime::supervisor::{
        FleetSupervisor, HostAdmissionPolicy, LeaseOwnerKind, LeaseRequest,
    };
    let root = fresh_temp_dir("replace-clean");
    let ctx = make_ctx(&root);
    let pool = ctx.paths.state_dir.join("fleet/pool/ios");
    fs::create_dir_all(&pool).unwrap();
    for udid in ["A", "B"] {
        let slot = serde_json::json!({"slot_id":udid,"udid":udid,"state":"ready"});
        fs::write(pool.join(format!("{udid}.json")), slot.to_string()).unwrap();
    }
    let _dead_sock = mock_watchdog(&ctx, &root, "A").unwrap();
    seed_session_with_pid(&ctx, &root, "A", 999_999_999);
    let sup = FleetSupervisor::new(&ctx.paths.state_dir, HostAdmissionPolicy::default());
    let mut lease_req = LeaseRequest::new("A", "simctl-A", LeaseOwnerKind::Simctl);
    lease_req.requires_gpu = false;
    let guard = sup.acquire_lease(&lease_req).unwrap();
    let pid = std::process::id();
    let ticks = xsim_runtime::jetsam::read_proc_start_ticks(pid).unwrap();
    sup.handoff_lease_to_process(guard, pid, ticks, None)
        .unwrap();

    let listener = mock_watchdog(&ctx, &root, "B").unwrap();
    seed_session_with_pid(&ctx, &root, "B", pid);
    fs::write(root.join("B/cgroup.freeze"), "1\n").unwrap();
    let server = serve_health_replies(listener, vec![HEALTHY; 2]);
    let outcome = run_ci_fixture(
        &ctx,
        &root,
        "test \"$3\" = B\necho \"Test Case '-[Test $SIMCTL_CHILD_XSIM_SHARD_TEST_ID]' passed (0.1 seconds).\"",
        &["--shards", "1", "--replace-dead", "--watchdog-timeout", "2"],
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    assert!(!ctx.paths.state_dir.join("devices/A/session.json").exists());
    assert!(!ctx.paths.state_dir.join("fleet/leases/A.json").exists());
    assert!(!root.join("A/serve.sock").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hosted_commands_are_unbounded_without_recovery_or_explicit_timeout() {
    use std::time::Duration;
    let mut env = BTreeMap::new();
    let ordinary = RunOptions::default();
    let recovery = RunOptions {
        replace_dead: true,
        ..RunOptions::default()
    };
    let key = "XSIM_XCTEST_HOSTED_TIMEOUT_SECS";
    assert_eq!(ordinary.hosted_timeout(&env), None);
    assert_eq!(
        recovery.hosted_timeout(&env),
        Some(Duration::from_secs(120))
    );
    for raw in ["", "0", "-1", "bad"] {
        env.insert(key.to_owned(), raw.to_owned());
        assert_eq!(ordinary.hosted_timeout(&env), None);
        assert_eq!(
            recovery.hosted_timeout(&env),
            Some(Duration::from_secs(120))
        );
    }
    env.insert("XSIM_XCTEST_TIMEOUT_SECS".to_owned(), "900".to_owned());
    env.remove(key);
    assert_eq!(ordinary.hosted_timeout(&env), Some(Duration::from_mins(15)));
    for seconds in [1, 601, 3600] {
        env.insert(key.to_owned(), format!(" {seconds} "));
        for options in [&ordinary, &recovery] {
            assert_eq!(
                options.hosted_timeout(&env),
                Some(Duration::from_secs(seconds))
            );
        }
    }
}

#[test]
fn explicit_timeout_interrupts_an_ordinary_runner() {
    let root = fresh_temp_dir("command-limit");
    let mut ctx = make_ctx(&root);
    seed_pool_devices(&ctx, "A", "B");
    ctx.env_vars
        .insert("XSIM_XCTEST_HOSTED_TIMEOUT_SECS".to_owned(), "1".to_owned());
    let outcome = run_ci_fixture(&ctx, &root, "exec sleep 5", &[]).unwrap();
    assert_ne!(outcome.exit_code, EXIT_OK);
    assert!(outcome.stdout.contains("timed out"), "{outcome:?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_out_of_range_ci_flags_and_unresponsive_serve() {
    use std::time::Duration;
    use xsim_simctl::session::probe_device_watchdog;
    let root = fresh_temp_dir("deadline");
    let ctx = make_ctx(&root);
    for (flag, value) in [
        ("--retries", "6"),
        ("--retries", "-1"),
        ("--watchdog-timeout", "0"),
        ("--watchdog-timeout", "121"),
    ] {
        assert_eq!(
            run_cmd(
                &ctx,
                &["xctest", "run", "pool", "--xctestrun", "file", flag, value]
            )
            .exit_code,
            EXIT_USAGE
        );
    }
    let _listener = mock_watchdog(&ctx, &root, "D").unwrap();
    let start = std::time::Instant::now();
    assert!(probe_device_watchdog(&ctx.paths, "D", Duration::from_millis(50)).is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stage_clears_stale_dirs_and_rejects_symlinks() {
    use std::os::unix::fs::symlink;
    let root = fresh_temp_dir("stage-recover");
    let ctx = staged_context(&root).unwrap();
    fs::create_dir_all(root.join("Tests.xctest")).unwrap();
    fs::write(
        root.join("plan.xctestrun"),
        "<plist><dict><key>Unit</key><dict><key>TestBundlePath</key><string>Tests.xctest</string></dict></dict></plist>",
    )
    .unwrap();
    let tmp = ctx
        .paths
        .state_dir
        .join("devices/D/session/device/data/tmp");
    fs::create_dir_all(tmp.join("xsim-devtools/stale")).unwrap();
    fs::write(tmp.join("xsim-devtools/stale/leftover"), b"old").unwrap();
    fs::create_dir_all(tmp.join("xsim-tests/output")).unwrap();
    fs::write(tmp.join("xsim-tests/output/old.log"), b"old").unwrap();

    let recovered = staged_run(
        &ctx,
        &root,
        "test ! -e \"$base/xsim-devtools/stale\"\n\
         test ! -e \"$base/xsim-tests/output/old.log\"\n\
         echo \"Test Case '-[Unit testRecover]' passed (0.01 seconds).\"",
        &[],
    )
    .unwrap();
    assert_eq!(recovered.exit_code, 0, "{}", recovered.stderr);

    let keep = root.join("do-not-delete");
    fs::create_dir_all(&keep).unwrap();
    fs::write(keep.join("sentinel"), b"safe").unwrap();
    fs::create_dir_all(&tmp).unwrap();
    symlink(&keep, tmp.join("xsim-devtools")).unwrap();
    let mut symlink_args = Vec::new();
    let bin = root.join("xsim");
    let plan = root.join("plan.xctestrun");
    symlink_args.extend([
        "xctest",
        "run",
        "D",
        "--xctestrun",
        plan.to_str().unwrap_or_default(),
        "--xsim-bin",
        bin.to_str().unwrap_or_default(),
        "--sdk-root",
        ctx.paths.apple_store.to_str().unwrap_or_default(),
        "--json",
    ]);
    let failed = run_cmd(&ctx, &symlink_args);
    assert_eq!(failed.exit_code, 1);
    assert!(keep.join("sentinel").is_file());
    fs::remove_dir_all(root).unwrap();
}

fn serve_health_replies(
    listener: std::os::unix::net::UnixListener,
    replies: Vec<&'static str>,
) -> std::thread::JoinHandle<()> {
    use std::io::{Read as _, Write as _};
    std::thread::spawn(move || {
        assert!(listener.set_nonblocking(true).is_ok());
        let start = std::time::Instant::now();
        for body in replies {
            let mut stream = loop {
                if let Ok((stream, _)) = listener.accept() {
                    break stream;
                }
                assert!(start.elapsed().as_secs() < 10, "missing health request");
                std::thread::sleep(std::time::Duration::from_millis(2));
            };
            let mut buf = [0; 1024];
            assert!(stream.read(&mut buf).is_ok_and(|n| n > 0));
            assert!(buf.starts_with(b"GET /health "));
            assert!(write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").is_ok());
        }
    })
}

const HEALTHY: &str = r#"{"ok":true,"frames_received":2,"input_connected":true}"#;

#[test]
fn watchdog_requires_health_and_does_not_fault_on_transient_probe_failure() {
    use xsim_simctl::session::{probe_device_watchdog, probe_serve_health};
    let root = fresh_temp_dir("health");
    let ctx = make_ctx(&root);
    let listener = mock_watchdog(&ctx, &root, "A").unwrap();
    let server = serve_health_replies(
        listener,
        vec!["", "{", "", r#"{"ok":false}"#, "{}", "", HEALTHY, HEALTHY],
    );
    for _ in 0..2 {
        assert!(probe_serve_health(&root.join("A/serve.sock")).is_none());
    }
    for _ in 0..3 {
        assert!(probe_device_watchdog(&ctx.paths, "A", std::time::Duration::from_secs(1)).is_err());
    }
    let pool = ctx.paths.state_dir.join("fleet/pool/ios");
    fs::create_dir_all(&pool).unwrap();
    fs::write(
        pool.join("A.json"),
        r#"{"udid":"A","slot_id":"A","state":"ready"}"#,
    )
    .unwrap();
    let out = run_ci_fixture(
        &ctx,
        &root,
        "echo \"Test Case '-[S b]' passed (0.1 seconds).\"",
        &["--replace-dead"],
    )
    .unwrap();
    assert_eq!(out.exit_code, 1);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(report["passed_count"], 1);
    assert_eq!(report["failed_count"], 1);
    assert_eq!(report["device_replacements"], serde_json::json!([]));
    assert!(ctx.paths.state_dir.join("devices/A/session.json").exists());
    assert!(
        fs::read_to_string(pool.join("A.json"))
            .unwrap()
            .contains("ready")
    );
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sdk_staging_runner_and_artifact_failures_preserve_healthy_pool_session() {
    let root = fresh_temp_dir("healthy");
    let ctx = make_ctx(&root);
    let listener = mock_watchdog(&ctx, &root, "A").unwrap();
    let server = serve_health_replies(listener, vec![HEALTHY; 8]);
    let pool = ctx.paths.state_dir.join("fleet/pool/ios");
    fs::create_dir_all(&pool).unwrap();
    fs::write(
        pool.join("A.json"),
        r#"{"udid":"A","slot_id":"A","state":"ready"}"#,
    )
    .unwrap();
    let dir = ctx.paths.state_dir.join("devices/A");
    fs::create_dir_all(dir.join("session/device/data")).unwrap();
    let blocker = root.join("file");
    fs::write(&blocker, "not a directory").unwrap();
    let sdk = run_ci_fixture(
        &ctx,
        &root,
        "exit 0",
        &["--replace-dead", "--sdk-root", root.to_str().unwrap()],
    )
    .unwrap();
    assert!(sdk.stderr.contains("Missing Apple"), "{}", sdk.stderr);
    let lock = ctx.paths.state_dir.join(".xctest-A.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let stage = run_ci_fixture(&ctx, &root, "exit 0", &["--replace-dead"]).unwrap();
    assert!(stage.stderr.contains("Staging"), "{}", stage.stderr);
    fs::remove_dir(lock).unwrap();
    for script in [
        "echo 'runner timed out'; exit 7",
        "echo \"Test Case '-[S bad]' failed (0.1 seconds).\"; exit 1",
    ] {
        let out = run_ci_fixture(
            &ctx,
            &root,
            script,
            &[
                "--replace-dead",
                "--artifacts-dir",
                blocker.to_str().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(out.exit_code, 1);
        assert!(
            out.stderr.contains("Artifact capture failed"),
            "{}",
            out.stderr
        );
        let report: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(report["failed_count"], 2);
        assert_eq!(report["device_replacements"], serde_json::json!([]));
    }
    assert!(dir.join("session.json").exists());
    assert!(
        fs::read_to_string(pool.join("A.json"))
            .unwrap()
            .contains("ready")
    );
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn interrupted_case_replays_once_after_loss_even_if_artifacts_are_unwritable() {
    let root = fresh_temp_dir("interrupted");
    let ctx = make_ctx(&root);
    let pool = ctx.paths.state_dir.join("fleet/pool/ios");
    fs::create_dir_all(&pool).unwrap();
    let mut servers = Vec::new();
    for udid in ["A", "B"] {
        let slot = serde_json::json!({"slot_id":udid,"udid":udid,"state":"ready"});
        fs::write(pool.join(format!("{udid}.json")), slot.to_string()).unwrap();
        let listener = mock_watchdog(&ctx, &root, udid).unwrap();
        servers.push(serve_health_replies(
            listener,
            vec![HEALTHY; if udid == "A" { 2 } else { 1 }],
        ));
    }
    let script = r#"
cd "$XSIM_STATE_DIR"
echo "$3 $SIMCTL_CHILD_XSIM_SHARD_TEST_ID" >> calls
if test "$3" = A && test "$(wc -l < calls)" -eq 2; then
    rm devices/A/session.json
    echo "Test Case '-[Suite extra]' passed (0.1 seconds)."
    kill -TERM $$
fi
echo "Test Case '-[Suite $SIMCTL_CHILD_XSIM_SHARD_TEST_ID]' passed (0.1 seconds)."
"#;
    let blocker = root.join("blocked");
    fs::write(&blocker, "blocked").unwrap();
    let out = run_ci_fixture(
        &ctx,
        &root,
        script,
        &[
            "--shards",
            "1",
            "--replace-dead",
            "--artifacts-dir",
            blocker.to_str().unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("Artifact capture failed"));
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(report["passed_count"], 3);
    assert_eq!(report["device_replacements"][0]["replacement_udid"], "B");
    let calls = fs::read_to_string(ctx.paths.state_dir.join("calls")).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1].strip_prefix("A "), lines[2].strip_prefix("B "));
    assert_ne!(lines[0], lines[1]);
    for server in servers {
        server.join().unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}
