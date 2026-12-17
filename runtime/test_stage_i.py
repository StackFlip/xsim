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

    def test_mocked_ssh_differential_parity_detects_match_and_drift(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fake_xsim = Path(td) / "xsim"
            fake_xsim.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if args[:3] == ['simctl', 'list', '--json']:\n"
                "    dev = {'udid': 'U1', 'name': 'iPhone', 'state': 'Shutdown',\n"
                "           'deviceTypeIdentifier': 'DT', 'isAvailable': True, 'dataPath': '/d', 'logPath': '/l'}\n"
                "    print(json.dumps({'devices': {'iOS': [dev]}, 'devicetypes': [{'identifier': 'DT'}],\n"
                "                      'pairs': {}, 'runtimes': [{'identifier': 'RT'}]}))\n"
                "    sys.exit(0)\n"
                "if args[:2] == ['simctl', 'clone']:\n"
                "    sys.exit(164)\n"
                "sys.exit(1)\n",
                encoding="utf-8",
            )
            fake_xsim.chmod(0o755)

            def fake_mac_runner(cmd: list[str], **_: object) -> subprocess.CompletedProcess[str]:
                if "list" in cmd:
                    mac_dev = {
                        "udid": "U2",
                        "name": "iPhone",
                        "state": "Booted",
                        "deviceTypeIdentifier": "DT",
                        "isAvailable": True,
                        "dataPath": "/Users/mac/d",
                        "logPath": "/Users/mac/l",
                    }
                    return subprocess.CompletedProcess(
                        cmd,
                        0,
                        stdout=json.dumps(
                            {
                                "devices": {"iOS": [mac_dev]},
                                "devicetypes": [{"identifier": "DT", "name": "iPhone"}],
                                "pairs": {},
                                "runtimes": [{"identifier": "RT", "name": "iOS"}],
                            }
                        ),
                        stderr="",
                    )
                return subprocess.CompletedProcess(cmd, 164, stdout="", stderr="Invalid device")

            ok_outcomes = mac_ref_parity.run_ssh_differential(
                mac_ssh="mac-host",
                xsim_bin=fake_xsim,
                env={},
                udid="11111111-1111-4111-8111-111111111111",
                runner=fake_mac_runner,
            )
            self.assertEqual(len(ok_outcomes), 1)
            self.assertTrue(ok_outcomes[0].passed)

            def mismatched_mac_runner(cmd: list[str], **_: object) -> subprocess.CompletedProcess[str]:
                if "list" in cmd:
                    return subprocess.CompletedProcess(cmd, 0, stdout='{"devices":{}}', stderr="")
                return subprocess.CompletedProcess(cmd, 164, stdout="", stderr="")

            with self.assertRaises(mac_ref_parity.ParityFailureError):
                mac_ref_parity.run_ssh_differential(
                    mac_ssh="mac-host",
                    xsim_bin=fake_xsim,
                    env={},
                    udid="11111111-1111-4111-8111-111111111111",
                    runner=mismatched_mac_runner,
                )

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
