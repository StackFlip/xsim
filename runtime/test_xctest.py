#!/usr/bin/env python3
"""Unit tests for `runtime/xctest_runner.py`."""

from __future__ import annotations

import json
import plistlib
import tempfile
import unittest
from pathlib import Path

from runtime import xctest_runner

REPO_ROOT = Path(__file__).resolve().parent.parent


class XctestRunnerTests(unittest.TestCase):
    def test_parses_v1_and_v2_xctestrun_and_filters(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-") as tmp:
            root = Path(tmp)
            v2_path = root / "v2.xctestrun"
            payload = {
                "__xctestrun_metadata__": {"FormatVersion": 2},
                "TestConfigurations": [
                    {
                        "Name": "Default",
                        "TestTargets": [
                            {
                                "BlueprintName": "SampleSwiftTests",
                                "IsSwiftTesting": True,
                                "TestHostPath": "__TESTROOT__/HostApp.app",
                                "TestBundlePath": "__TESTHOST__/PlugIns/Tests.xctest",
                                "OnlyTestIdentifiers": ["SampleSwiftTests/Math"],
                                "SkipTestIdentifiers": ["SampleSwiftTests/Math/slow"],
                            }
                        ],
                    }
                ],
            }
            with v2_path.open("wb") as fh:
                plistlib.dump(payload, fh, fmt=plistlib.FMT_XML)
            fmt, targets = xctest_runner.parse_xctestrun(v2_path)
            self.assertEqual(fmt, 2)
            self.assertEqual(len(targets), 1)
            self.assertEqual(targets[0].framework, "swift-testing")
            self.assertTrue(str(targets[0].test_bundle_path).endswith("HostApp.app/PlugIns/Tests.xctest"))
            self.assertTrue(
                xctest_runner.should_run_identifier(
                    "SampleSwiftTests/Math/fast",
                    targets[0].only_identifiers,
                    targets[0].skip_identifiers,
                )
            )
            self.assertFalse(
                xctest_runner.should_run_identifier(
                    "SampleSwiftTests/Math/slow",
                    targets[0].only_identifiers,
                    targets[0].skip_identifiers,
                )
            )

    def test_fleet_lease_flock_contention_and_release(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-lease-") as tmp:
            state_dir = Path(tmp)
            guard = xctest_runner.acquire_fleet_lease(state_dir, "DEV-1", "run1", 0)
            self.assertTrue(guard.json_path.is_file())
            with self.assertRaises(RuntimeError):
                xctest_runner.acquire_fleet_lease(state_dir, "DEV-1", "run2", 0)
            guard.release()
            self.assertFalse(guard.json_path.exists())

    def test_dry_run_end_to_end_writes_xcresult_and_junit(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-dry-") as tmp:
            root = Path(tmp)
            xcr = root / "app.xctestrun"
            plist_data = {
                "__xctestrun_metadata__": {"FormatVersion": 1},
                "UnitTests": {
                    "BlueprintName": "UnitTests",
                    "TestHostPath": "__TESTROOT__/Host.app",
                    "TestBundlePath": "__TESTHOST__/PlugIns/UnitTests.xctest",
                },
            }
            with xcr.open("wb") as fh:
                plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML)

            rb = root / "out.xcresult"
            junit = root / "junit.xml"
            rc = xctest_runner.main(
                [
                    "--xctestrun",
                    str(xcr),
                    "--devices",
                    "DEV-A,DEV-B",
                    "--state-dir",
                    str(root / "state"),
                    "--result-bundle",
                    str(rb),
                    "--junit",
                    str(junit),
                    "--dry-run",
                ]
            )
            self.assertEqual(rc, 0)
            summary = json.loads((rb / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(summary["total_count"], 1)
            self.assertTrue(junit.is_file())

    def test_parses_mixed_xctest_swift_testing_and_lcov(self) -> None:
        raw = "\n".join(
            [
                "Test Case '-[AuthTests testOk]' passed (0.015 seconds).",
                json.dumps(
                    {
                        "kind": "event",
                        "payload": {"kind": "issueRecorded", "testID": "Suite/failCase", "message": "boom"},
                    }
                ),
            ]
        )
        outcomes = xctest_runner.parse_test_events(raw, "DEV-1", 0)
        self.assertEqual(len(outcomes), 2)
        self.assertEqual(outcomes[0].status, "passed")
        self.assertEqual(outcomes[1].status, "failed")
        cov = xctest_runner.summarize_lcov_text("SF:/a.swift\nDA:1,2\nDA:2,0\nend_of_record\n")
        self.assertEqual(cov.lines_found, 2)
        self.assertEqual(cov.lines_hit, 1)
        self.assertEqual(cov.line_coverage_pct, 50.0)

    def test_rejects_malformed_lcov_and_zero_shards(self) -> None:
        for bad in ("", "not lcov", "DA:1,2\nend_of_record\n", "SF:/a.swift\nDA:1,bad\n"):
            with self.assertRaises(ValueError):
                xctest_runner.summarize_lcov_text(bad)
        with tempfile.TemporaryDirectory(prefix="xsim-xct-bad-") as tmp:
            root = Path(tmp)
            xcr = root / "a.xctestrun"
            with xcr.open("wb") as fh:
                plistlib.dump({"T": {"TestHostPath": "A", "TestBundlePath": "B"}}, fh, fmt=plistlib.FMT_XML)
            with self.assertRaises(SystemExit) as cm:
                xctest_runner.main(
                    ["--xctestrun", str(xcr), "--devices", "D1", "--state-dir", str(root), "--shards", "0"]
                )
            self.assertNotEqual(cm.exception.code, 0)

    def test_lease_records_starttime_and_live_leases_held_per_shard(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-held-") as tmp:
            root = Path(tmp)
            guard = xctest_runner.acquire_fleet_lease(root / "state", "DEV-A", "run-held", 0)
            self.assertGreater(guard.payload["holder_start_ticks"], 0)
            lock_inode_before = guard.lock_path.stat().st_ino
            guard.release()
            self.assertTrue(guard.lock_path.is_file())
            self.assertEqual(guard.lock_path.stat().st_ino, lock_inode_before)

            stub = root / "xsim-stub"
            log_file = root / "argv.log"
            stub.write_text(
                f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{log_file}"\necho "Test Case \'-[S t]\' passed (0.01 seconds)."\n',
                encoding="utf-8",
            )
            stub.chmod(0o755)
            xcr = root / "two.xctestrun"
            with xcr.open("wb") as fh:
                plistlib.dump(
                    {
                        "T": {
                            "TestHostPath": "H.app",
                            "TestBundlePath": "H.app/T.xctest",
                            "OnlyTestIdentifiers": ["S/t1", "S/t2"],
                        }
                    },
                    fh,
                    fmt=plistlib.FMT_XML,
                )
            leases_dir = root / "state" / "fleet" / "leases"
            leases_dir.mkdir(parents=True, exist_ok=True)
            for dev in ("DEV-A", "DEV-B"):
                (leases_dir / f"{dev}.json").write_text('{"lease_id":"ext"}', encoding="utf-8")
            rc = xctest_runner.main(
                [
                    "--xctestrun",
                    str(xcr),
                    "--devices",
                    "DEV-A,DEV-B",
                    "--state-dir",
                    str(root / "state"),
                    "--xsim-bin",
                    str(stub),
                    "--run-id",
                    "ext",
                    "--leases-held",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue((leases_dir / "DEV-A.json").is_file())
            logged = log_file.read_text(encoding="utf-8")
            self.assertIn("--only-testing:S/t1", logged)
            self.assertIn("--only-testing:S/t2", logged)


if __name__ == "__main__":
    unittest.main()
