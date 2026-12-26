#!/usr/bin/env python3
"""Offline unit and differential parity tests for Stage I Mac-ref parity & SDK framework matrix."""

from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

from runtime import mac_ref_parity

REPO_ROOT = Path(__file__).resolve().parent.parent


class StageIMacRefParityTests(unittest.TestCase):
    def test_shipping_oss_ios_apps_present_and_typed(self) -> None:
        outcome = mac_ref_parity.validate_corpus_manifest()
        self.assertTrue(outcome.passed)
        manifest = json.loads((REPO_ROOT / "runtime/corpus_manifest.json").read_text(encoding="utf-8"))
        shipping = {a["slug"]: a for a in manifest["apps"] if a["category"] == "shipping-ios-app"}
        self.assertGreaterEqual(len(shipping), 6)
        for slug in (
            "netnewswire-ios",
            "bluesky-ios",
            "wikipedia-ios",
            "utm-ios",
            "duckduckgo-ios",
            "kickstarter-ios",
        ):
            self.assertIn(slug, shipping)
            self.assertIn(shipping[slug]["license"], ("MIT", "Apache-2.0"))

    def test_sdk_framework_matrix_covers_all_288_and_matches_corpus(self) -> None:
        self.assertIsNone(
            mac_ref_parity._resolve_live_sdk_frameworks_dir(
                explicit_dir=None,
                live_sdk=True,
                offline=True,
            )
        )
        outcome = mac_ref_parity.validate_sdk_framework_matrix(sdk_frameworks_dir=None)
        self.assertTrue(outcome.passed)
        self.assertIn("frameworks=288", outcome.detail)
        self.assertIn("sdk-disk=skipped", outcome.detail)

        # Positive & negative synthetic fixture tests for SDK disk scan branch.
        with tempfile.TemporaryDirectory() as td:
            synth_dir = Path(td) / "Frameworks"
            synth_dir.mkdir()
            matrix_path = REPO_ROOT / "crates/xsim-simctl/fixtures/sdk_framework_matrix.json"
            matrix = json.loads(matrix_path.read_text(encoding="utf-8"))
            for row in matrix["frameworks"]:
                (synth_dir / f"{row['framework']}.framework").mkdir()
            disk_outcome = mac_ref_parity.validate_sdk_framework_matrix(sdk_frameworks_dir=synth_dir)
            self.assertTrue(disk_outcome.passed)
            self.assertIn("sdk-disk=288-exact", disk_outcome.detail)

            (synth_dir / "RogueUnexpected.framework").mkdir()
            with self.assertRaises(mac_ref_parity.ParityFailureError):
                mac_ref_parity.validate_sdk_framework_matrix(sdk_frameworks_dir=synth_dir)

        # Negative test: drifting manifest framework rejects cleanly.
        with tempfile.TemporaryDirectory() as td:
            bad_manifest = Path(td) / "manifest.json"
            raw = json.loads((REPO_ROOT / "runtime/corpus_manifest.json").read_text(encoding="utf-8"))
            raw["apps"][0]["frameworks"].append("NoSuchAppleFramework")
            bad_manifest.write_text(json.dumps(raw), encoding="utf-8")
            with self.assertRaises(mac_ref_parity.ParityFailureError):
                mac_ref_parity.validate_sdk_framework_matrix(manifest_path=bad_manifest)

    def test_stage_i_contracts_and_manifest_only_report(self) -> None:
        report = mac_ref_parity.run_parity_suite(
            xsim_bin=None,
            sdk_frameworks_dir=None,
            mac_ssh=None,
            manifest_only=True,
        )
        self.assertEqual(report["schema"], "xsim-mac-ref-parity-v1")
        self.assertEqual(report["failed"], 0)
        self.assertGreaterEqual(report["passed"], 3)
        matrix_check = next(c for c in report["checks"] if c["name"] == "sdk_framework_matrix_288")
        self.assertIn("sdk-disk=skipped", matrix_check["detail"])

    def test_mac_comparison_runs_the_same_commands_on_both_sides(self) -> None:
        device: dict[str, object] = dict.fromkeys(("udid", "name", "state"), "x")
        payload: dict[str, object] = {"devices": {"iOS": [device]}, "devicetypes": [], "pairs": {}, "runtimes": []}
        booted = payload | {"devices": {"iOS": [device | {"lastBootedAt": "x"}, device]}}
        with tempfile.TemporaryDirectory() as td:
            calls, fake_xsim = Path(td) / "calls", Path(td) / "xsim"
            fake_xsim.write_text(
                f"#!/bin/sh\necho \"$*\" >>'{calls}'\n"
                f"[ $2 = list ] && echo '{json.dumps(payload)}' && exit\n[ $2 = boot ] && exit 5\nexit 164\n",
                encoding="utf-8",
            )
            fake_xsim.chmod(0o755)

            def compare(mac_list: dict[str, object], boot_code: int) -> tuple[bool, str]:
                mac_calls = []

                def on_mac(cmd: list[str], **_: object) -> subprocess.CompletedProcess[str]:
                    self.assertEqual(cmd[:3], ["ssh", "mac-host", "xcrun"])
                    mac_calls.append(" ".join(cmd[3:]))
                    code = {"list": 0, "boot": boot_code}.get(cmd[4], 164)
                    return subprocess.CompletedProcess(cmd, code, stdout=json.dumps(mac_list), stderr="")

                calls.unlink(missing_ok=True)
                [outcome] = mac_ref_parity.run_ssh_differential(
                    mac_ssh="mac-host", xsim_bin=fake_xsim, env={}, runner=on_mac
                )
                self.assertEqual(mac_calls, calls.read_text(encoding="utf-8").splitlines())
                return outcome.passed, outcome.detail

            # A key that only some devices of the Mac have is not needed.
            self.assertTrue(compare(booted, 5)[0])
            passed, detail = compare(booted, 149)
            self.assertFalse(passed)
            self.assertIn("boot without a device: exit code 149 on the Mac, 5 in xsim", detail)
            other = payload | {"devices": {"iOS": [{"udid": "x", "name": "x", "dataPath": "x"}]}, "extra": 1}
            detail = compare(other, 5)[1]
            for text in ("`extra` is only", "device: `dataPath` is missing", "device: `state` is only in xsim"):
                self.assertIn(text, detail)
            with self.assertRaises(mac_ref_parity.ParityFailureError):
                compare(booted, 255)

    def test_report_writes_json_file_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_path = Path(td) / "sub" / "parity.json"
            rc = mac_ref_parity.main(["--manifest-only", "--out", str(out_path)])
            self.assertEqual(rc, 0)
            payload = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(payload["schema"], "xsim-mac-ref-parity-v1")
            self.assertEqual(payload["mode"], "manifest-only")
            self.assertEqual(payload["failed"], 0)
            self.assertEqual(payload["passed"], 3)


if __name__ == "__main__":
    unittest.main()
