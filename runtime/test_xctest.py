#!/usr/bin/env python3
"""Unit tests for `runtime/xctest_runner.py`."""

from __future__ import annotations

import fcntl
import io
import json
import os
import plistlib
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import xml.etree.ElementTree as ET
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

from runtime import xctest_runner

REPO_ROOT = Path(__file__).resolve().parent.parent


class XctestRunnerTests(unittest.TestCase):
    def test_ci_retry_parallel_artifacts_and_escaped_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = root / "plan.xctestrun"
            plan.write_bytes(
                plistlib.dumps({"T": {"TestBundlePath": "T.xctest", "OnlyTestIdentifiers": ["S/a", "S/b"]}})
            )
            logs = root / "devices/A/session/logs"
            logs.mkdir(parents=True)
            (logs / "guest.log").write_text("guest tail")
            (root / "devices/A/session.json").write_text(json.dumps({"socket_dir": tmp}))
            barrier = threading.Barrier(2, timeout=10)
            calls = []

            def invoke(
                args: object, target: object, ident: str, udid: str, index: int, profiles: object
            ) -> tuple[int, str]:
                calls.append((ident, udid))
                if ident != "S/test<bad>":
                    barrier.wait()
                if ident == "S/a":
                    return (
                        1,
                        "Test Case '-[S test<bad>]' failed (0.1 seconds).\nTest Case '-[S good]' passed (0.2 seconds).",
                    )
                return 0, f"Test Case '-[S {ident.split('/')[-1]}]' passed (0.1 seconds)."

            out = io.StringIO()
            with (
                patch.object(xctest_runner, "_invoke", side_effect=invoke),
                patch.object(xctest_runner, "unix_get", side_effect=[b"png", b'{"items":[]}']),
                redirect_stdout(out),
            ):
                rc = xctest_runner.main(
                    [
                        "--state-dir",
                        tmp,
                        "--devices",
                        "A,B",
                        "--xctestrun",
                        str(plan),
                        "--retries",
                        "2",
                        "--artifacts-dir",
                        str(root / "shots & logs"),
                        "--html-report",
                        str(root / "results/report.html"),
                        "--junit",
                        str(root / "tests.xml"),
                        "--result-bundle",
                        str(root / "out.xcresult"),
                        "--json",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(calls[-1], ("S/test<bad>", "A"))
            summary = json.loads(out.getvalue())
            self.assertEqual(summary, json.loads((root / "out.xcresult/summary.json").read_text()))
            self.assertEqual(summary["flaky_count"], 1)
            self.assertEqual(summary["total_count"], 3)
            case = summary["cases"][0]
            self.assertEqual(case["attempts"], 2)
            self.assertTrue(case["flaky"])
            log, snapshot, shot = [root / "shots & logs" / rel for rel in case["artifacts"]]
            self.assertEqual(log.parent.name, "attempt-1")
            self.assertIn("guest tail", log.read_text())
            self.assertEqual(shot.read_bytes(), b"png")
            self.assertEqual(json.loads(snapshot.read_text()), {"items": []})
            report = (root / "results/report.html").read_text()
            self.assertIn("test&lt;bad&gt;", report)
            self.assertIn("../shots%20%26%20logs/", report)
            self.assertEqual(
                [e.get("value") for e in ET.parse(root / "tests.xml").findall(".//property")], ["true", "2"]
            )

    def test_ci_retry_limit_and_fallback_snapshot(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = root / "p.xctestrun"
            plan.write_bytes(plistlib.dumps({"T": {"TestBundlePath": "T.xctest"}}))
            raw = "a: error: <script>alert(0)</script>\nTest Case '-[S bad]' failed (0.1 seconds)."
            argv = ["--devices", "A", "--state-dir", tmp, "--xctestrun", str(plan)]
            with patch.object(xctest_runner, "_invoke", return_value=(1, raw)) as invoke:
                rc = xctest_runner.main(
                    [*argv, "--retries", "2", "--artifacts-dir", tmp, "--html-report", str(root / "report.html")]
                )
            self.assertEqual(rc, 1)
            self.assertEqual(invoke.call_count, 3)
            snapshots = list(root.glob("*/attempt-*/a11y.json"))
            self.assertEqual(len(snapshots), 3)
            self.assertTrue(all("error" in json.loads(p.read_text()) for p in snapshots))
            self.assertNotIn("<script>", (root / "report.html").read_text())
            for flag, value in [("--retries", "6"), ("--watchdog-timeout", "0"), ("--watchdog-timeout", "121")]:
                with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                    xctest_runner.main([*argv, flag, value])

    def test_mid_run_replacement_replays_interrupted_case_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            slots = root / "fleet/pool/ios"
            slots.mkdir(parents=True)
            for udid in ("A", "B", "C"):
                (slots / f"{udid}.json").write_text(json.dumps({"udid": udid, "state": "ready"}))
            plan = root / "p.xctestrun"
            plan.write_bytes(
                plistlib.dumps({"T": {"TestBundlePath": "T.xctest", "OnlyTestIdentifiers": ["S/a", "S/b", "S/c"]}})
            )
            calls = []

            def invoke(
                args: object, target: object, ident: str, udid: str, index: int, profiles: object
            ) -> tuple[int, str]:
                calls.append((ident, udid))
                if (ident, udid) == ("S/b", "A"):
                    raise RuntimeError("runner died")
                if udid == "C":
                    self.assertFalse((root / "fleet/leases/A.json").exists())
                    self.assertTrue((root / "fleet/leases/C.json").exists())
                return 0, f"Test Case '-[S {ident}]' passed (0.1 seconds)."

            held = xctest_runner.acquire_fleet_lease(root, "B", "another", 0)
            out = io.StringIO()
            try:
                with (
                    patch.object(xctest_runner, "probe_device_watchdog"),
                    patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired("shutdown", 10)) as shutdown,
                    patch.object(xctest_runner, "_invoke", side_effect=invoke),
                    redirect_stdout(out),
                ):
                    rc = xctest_runner.main(
                        [
                            "--devices",
                            "pool",
                            "--shards",
                            "1",
                            "--state-dir",
                            tmp,
                            "--xctestrun",
                            str(plan),
                            "--replace-dead",
                            "--json",
                        ]
                    )
                self.assertEqual(rc, 0)
                shutdown.assert_called_once()
                self.assertEqual(shutdown.call_args.args[0], ["xsim", "simctl", "shutdown", "A"])
                self.assertEqual(shutdown.call_args.kwargs["env"]["XSIM_STATE_DIR"], tmp)
                self.assertEqual(shutdown.call_args.kwargs["timeout"], 10)
                self.assertEqual(calls, [("S/a", "A"), ("S/b", "A"), ("S/b", "C"), ("S/c", "C")])
                self.assertEqual(json.loads((slots / "A.json").read_text())["state"], "faulted")
                self.assertEqual(
                    json.loads(out.getvalue())["device_replacements"],
                    [{"failed_udid": "A", "replacement_udid": "C", "reason": "runner died"}],
                )
                self.assertFalse((root / "fleet/leases/C.json").exists())
                self.assertTrue(held.json_path.exists())
            finally:
                held.release()

    def test_zero_events_and_crashed_runner_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = root / "t.xctestrun"
            plan.write_bytes(plistlib.dumps({"T": {"TestBundlePath": "T.xctest"}}))
            stub = root / "stub"
            for script, name in [
                ("exit 0", "__zero_events__"),
                ("echo 'Executed 0 tests'; exit 7", "__zero_events__"),
                ("echo \"Test Case '-[A b]' passed (0.2 seconds).\"; exit 7", "__runner_exit__"),
            ]:
                stub.write_text("#!/bin/sh\n" + script + "\n")
                stub.chmod(0o755)
                result = root / "out.xcresult"
                junit = root / "junit.xml"
                rc = xctest_runner.main(
                    [
                        "--xctestrun",
                        str(plan),
                        "--state-dir",
                        str(root),
                        "--devices",
                        "D",
                        "--xsim-bin",
                        str(stub),
                        "--result-bundle",
                        str(result),
                        "--junit",
                        str(junit),
                    ]
                )
                self.assertEqual(rc, 1)
                summary = json.loads((result / "summary.json").read_text())
                self.assertEqual((summary["status"], summary["failed_count"]), ("failed", 1))
                failure = summary["cases"][-1]
                self.assertEqual(failure["identifier"], f"T/{name}")
                if name == "__zero_events__":
                    self.assertEqual(failure["failure_message"], "zero test events emitted; refusing silent pass")
                self.assertEqual(ET.parse(junit).findtext(".//failure"), failure["failure_message"])

    def test_swift_abi_and_console_failures(self) -> None:
        events = [
            {"kind": "test", "payload": {"kind": "suite", "id": "M/Suite"}},
            *(
                {"version": 0, "kind": "event", "payload": p}
                for p in [
                    {"kind": "issueRecorded", "testID": "M/Suite/bad", "messages": [{"text": "a < b"}]},
                    {"kind": "testCaseEnded", "testID": "M/Suite/bad", "durationMs": 14},
                    {"kind": "testEnded", "testID": "M/Suite/bad"},
                    {"kind": "testEnded", "testID": "M/Suite"},
                    {"kind": "caseEnded", "testID": "M/Suite/good"},
                    {"kind": "testSkipped", "testID": "M/Suite/disabled"},
                ]
            ),
        ]
        raw = "\n".join(
            [
                *(json.dumps(e) for e in events),
                "\u2714 Test add() passed after 0.002 seconds.",
                "\u2718 Test subtract() failed after 0.003 seconds with 1 issue.",
                "\u25c7 Test wait() skipped.",
                "Test.swift:10: error: expected 4",
                "Test Case 'Module.MathTests.testBad' failed (0.004 seconds).",
            ]
        )
        outcomes = xctest_runner.parse_test_events(raw, "DEV", 0)
        self.assertEqual(
            [o.status for o in outcomes], ["failed", "passed", "skipped", "passed", "failed", "skipped", "failed"]
        )
        self.assertEqual((outcomes[0].failure_message, outcomes[0].duration_ms), ("a < b", 14))
        self.assertEqual(outcomes[3].duration_ms, 2)
        self.assertEqual(outcomes[-1].suite, "Module.MathTests")
        self.assertIn("expected 4", outcomes[-1].failure_message or "")

    def test_configuration_round_trip(self) -> None:
        cases = [([], []), (["Suite/one"], ["Suite/two()"]), (["SuiteOnly"], [])]
        for only, skip in cases:
            bundle = Path("/tmp/Two Words.xctest")
            raw = xctest_runner.xctest_configuration("T", bundle, only, skip)
            self.assertTrue(raw.startswith(b"bplist00"))
            archive = plistlib.loads(raw)
            self.assertEqual(archive["$archiver"], "NSKeyedArchiver")
            self.assertEqual(archive["$version"], 100000)
            self.assertEqual(archive["$top"], {"root": plistlib.UID(1)})
            objects = archive["$objects"]
            config = objects[1]
            self.assertEqual(objects[config["$class"].data]["$classname"], "XCTestConfiguration")
            self.assertEqual(objects[config["productModuleName"].data], "T")
            for key in ("treatMissingBaselinesAsFailures", "reportResultsToIDE", "disablePerformanceMetrics"):
                self.assertIs(config[key], False)
            url = objects[config["testBundleURL"].data]
            self.assertEqual(objects[url["$class"].data]["$classname"], "NSURL")
            self.assertEqual(objects[url["NS.relative"].data], bundle.as_uri())
            session = objects[config["sessionIdentifier"].data]
            self.assertEqual(objects[session["$class"].data]["$classname"], "NSUUID")
            self.assertEqual(len(session["NS.uuidbytes"]), 16)
            for key, ids in (("testIdentifiersToRun", only), ("testIdentifiersToSkip", skip)):
                value = objects[config[key].data]
                if ids:
                    self.assertEqual(objects[value["$class"].data]["$classname"], "XCTTestIdentifierSet")
                    arr = objects[value["identifiers"].data]
                    self.assertEqual(objects[arr["$class"].data]["$classname"], "NSArray")
                    encoded_id = objects[arr["NS.objects"][0].data]
                    self.assertEqual(objects[encoded_id["$class"].data]["$classname"], "XCTTestIdentifier")
                    parts = ids[0].split("/")
                    self.assertEqual(objects[encoded_id["className"].data], parts[0])
                    expected_method = parts[1].removesuffix("()") if len(parts) > 1 else "$null"
                    self.assertEqual(objects[encoded_id["methodName"].data], expected_method)
                else:
                    self.assertEqual(value, "$null")

    def _fixture_sdk(self, root: Path) -> Path:
        dev = root / "Developer" / xctest_runner.PLATFORM
        sdk = dev / "SDKs/iPhoneSimulator.sdk"
        sdk.mkdir(parents=True)
        for name in ("XCTest", "Testing", "XCUIAutomation", "_Testing_Optional"):
            (dev / "Library/Frameworks" / f"{name}.framework").mkdir(parents=True)
        for name in ("XCTestCore", "XCTAutomationSupport", "XCTestSupport", "XCUnit", "ResultDataPublisher"):
            (dev / "Library/PrivateFrameworks" / f"{name}.framework").mkdir(parents=True)
        (dev / "usr/lib").mkdir(parents=True)
        for lib in ("libXCTestSwiftSupport", "libXCTestBundleInject", "lib_TestingInterop"):
            (dev / "usr/lib" / f"{lib}.dylib").touch()
        runner = root / "Xcode.app/Contents/Developer" / xctest_runner.PLATFORM / "Library/Xcode/Agents/xctest"
        runner.parent.mkdir(parents=True)
        runner.touch()
        return sdk

    def test_staged_logic_and_ui_spawn_and_cleanup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaisesRegex(FileNotFoundError, "XCTest.framework"):
                xctest_runner.discover_simulator_devtools(root)
            sdk = self._fixture_sdk(root)
            data = root / "devices/D/session/device/data"
            data.mkdir(parents=True)
            (root / "Swift.xctest").mkdir()
            host = root / "Runner.app"
            (host / "PlugIns/UI.xctest").mkdir(parents=True)
            (host / "Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": "RealRunner"}))
            (host / "RealRunner").touch()
            (host / "Frameworks").mkdir()
            bridges = root / "prepared/bridges"
            bridges.mkdir(parents=True)
            (bridges / "XsimXCUITestBridge.dylib").write_text("bridge")
            (root / "App.app").mkdir()
            (root / "App.app/Info.plist").write_bytes(plistlib.dumps({"CFBundleIdentifier": "test.app"}))
            plan = root / "t.xctestrun"
            plan.write_bytes(
                plistlib.dumps(
                    {
                        "Swift": {
                            "TestBundlePath": "Swift.xctest",
                            "IsSwiftTesting": True,
                            "OnlyTestIdentifiers": ["Swift/S/t"],
                        },
                        "UI": {
                            "TestHostPath": "Runner.app",
                            "UITargetAppPath": "App.app",
                            "TestBundlePath": "__TESTHOST__/PlugIns/UI.xctest",
                            "EnvironmentVariables": {"A": "__TESTROOT__", "B": "old"},
                            "TestingEnvironmentVariables": {"B": "__TESTHOST__"},
                        },
                    }
                )
            )
            tool = root / "xsim"
            tool.write_text("""#!/bin/sh
set -eu
base=$XSIM_STATE_DIR/devices/D/session/device/data/tmp
if test "$2" = install; then
    test "$3" = D
    test "$4" = "$XSIM_STATE_DIR/App.app"
    touch "$XSIM_STATE_DIR/installed"
    exit 0
fi
test "$2" = spawn
test -x "$base/xsim-devtools/xctest"
test -d "$base/xsim-devtools/Frameworks/_Testing_Optional.framework"
lib=$SIMCTL_CHILD_DYLD_LIBRARY_PATH
case "$4" in
 */xsim-devtools/xctest)
    test "$lib" = "$(dirname "$SIMCTL_CHILD_DYLD_FRAMEWORK_PATH")/usr/lib"
    test "$5" = --event-stream-output-path
    test "$7 $8 $9 ${10}" = '--event-stream-version 0 --filter S/t'
    test "${11}" = "$(dirname "$(dirname "$6")")/Swift.xctest"
    echo '{"kind":"event","payload":{"kind":"testEnded","testID":"S/t"}}' > "$base/xsim-tests/output/events.jsonl"
    ;;
 */Runner.app/RealRunner)
    test "$SIMCTL_CHILD_XCInjectBundleInto" = "$4"
    test "$SIMCTL_CHILD_B" = "$SIMCTL_CHILD_A/Runner.app"
    test -f "$XSIM_STATE_DIR/installed"
    rm "$XSIM_STATE_DIR/installed"
    test "$SIMCTL_CHILD_XSIM_XCUITEST_BRIDGE" = 1
    test "$SIMCTL_CHILD_XSIM_UI_TARGET_BUNDLE_ID" = test.app
    test "$SIMCTL_CHILD_XSIM_SERVE_SOCKET" = /Volumes/SystemRoot/run/xsim/serve.sock
    test "$SIMCTL_CHILD_DYLD_FRAMEWORK_PATH" = "$SIMCTL_CHILD_B/Frameworks:${lib%/usr/lib}/Frameworks"
    test "$SIMCTL_CHILD_DYLD_INSERT_LIBRARIES" = "$lib/XsimXCUITestBridge.dylib:$lib/libXCTestBundleInject.dylib"
    test "$(cat "$base/xsim-devtools/usr/lib/XsimXCUITestBridge.dylib")" = bridge
    test -z "${SIMCTL_CHILD_XCTestSessionIdentifier:-}"
    cp "$base/xsim-tests/$(basename "$SIMCTL_CHILD_XCTestConfigurationFilePath")" "$XSIM_STATE_DIR/archive"
    echo "Test Case '-[UI launch]' passed (0.01 seconds)."
    ;;
 *) exit 2 ;;
esac
""")
            tool.chmod(0o755)
            podman = root / "podman"
            podman.write_text('#!/bin/sh\nset -eu\ntest "$1" = unshare\nshift\nexport UNSHARED=1\nexec "$@"\n')
            podman.chmod(0o755)
            chown = root / "chown"
            chown.write_text('#!/bin/sh\nset -eu\ntest "$UNSHARED $1 $2" = "1 -R 1000:1000"\necho ok >> "$HOME/log"\n')
            chown.chmod(0o755)
            for engine in ("docker", "podman"):
                env = {
                    "PATH": f"{root}:/usr/bin:/bin",
                    "XSIM_ENGINE": engine,
                    "HOME": tmp,
                    "XSIM_IOS_SDK_ROOT": str(sdk),
                    "XSIM_RUNTIMES_DIR": str(root / "prepared"),
                }
                with patch.dict(os.environ, env, clear=True):
                    rc = xctest_runner.main(["--xctestrun", str(plan), "--state-dir", tmp, "--devices", "D"])
                self.assertEqual(rc, 0)
            self.assertEqual((root / "log").read_text().splitlines(), ["ok", "ok"])
            obj = plistlib.loads((root / "archive").read_bytes())["$objects"]
            self.assertEqual(obj[obj[1]["targetApplicationBundleID"].data], "test.app")
            self.assertTrue(obj[1]["initializeForUITesting"])
            self.assertEqual(obj[obj[1]["targetApplicationPath"].data], str(xctest_runner.TESTS / "App.app"))
            session = obj[obj[1]["sessionIdentifier"].data]
            self.assertEqual(len(session["NS.uuidbytes"]), 16)
            url = obj[obj[1]["testBundleURL"].data]
            self.assertEqual(
                obj[url["NS.relative"].data], (xctest_runner.TESTS / "Runner.app/PlugIns/UI.xctest").as_uri()
            )
            self.assertEqual(list((data / "tmp").iterdir()), [])

    def test_external_hosted_bundle_and_ui_install_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sdk = self._fixture_sdk(root)
            host = root / "Host.app"
            host.mkdir()
            (host / "Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": "Main"}))
            (host / "Main").touch()
            bundle = root / "External Tests.xctest"
            bundle.mkdir()
            plan = root / "test.xctestrun"
            target = {"TestHostPath": host.name, "TestBundlePath": bundle.name}
            plan.write_bytes(plistlib.dumps({"Unit": target}))
            _, targets = xctest_runner.parse_xctestrun(plan, guest=True)
            env: dict[str, str] = {}
            dev = xctest_runner.discover_simulator_devtools(sdk)
            cmd, copies = xctest_runner._guest_command(targets[0], "Unit/S/test", dev, root, env)
            self.assertIn(bundle, copies)
            self.assertEqual(cmd, [str(xctest_runner.TESTS / "Host.app/Main")])
            self.assertEqual(env["SIMCTL_CHILD_XCInjectBundleInto"], cmd[0])
            self.assertEqual(env["SIMCTL_CHILD_IDEInjectionDisableCheckForMainThread"], "YES")
            self.assertEqual(
                env["SIMCTL_CHILD_DYLD_INSERT_LIBRARIES"],
                str(xctest_runner.TOOLS / "usr/lib/libXCTestBundleInject.dylib"),
            )
            obj = plistlib.loads((root / "session.xctestconfiguration").read_bytes())["$objects"]
            url = obj[obj[1]["testBundleURL"].data]
            self.assertEqual(obj[url["NS.relative"].data], (xctest_runner.TESTS / bundle.name).as_uri())
            self.assertNotIn("initializeForUITesting", obj[1])
            data = root / "devices/D/session/device/data"
            data.mkdir(parents=True)
            app = root / "Target.app"
            app.mkdir()
            (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleIdentifier": "id"}))
            target["UITargetAppPath"] = app.name
            plan.write_bytes(plistlib.dumps({"UI": target}))
            tool = root / "xsim"
            tool.write_text('#!/bin/sh\necho "$2" >> "$XSIM_STATE_DIR/log"\nexit 7\n')
            tool.chmod(0o755)
            with patch.dict(os.environ, {"XSIM_ENGINE": "docker"}, clear=True):
                rc = xctest_runner.main(
                    [
                        "--xctestrun",
                        str(plan),
                        "--state-dir",
                        tmp,
                        "--devices",
                        "D",
                        "--sdk-root",
                        str(sdk),
                        "--xsim-bin",
                        str(tool),
                    ]
                )
            self.assertEqual(rc, 1)
            self.assertEqual((root / "log").read_text().splitlines(), ["install"])
            self.assertEqual(list((data / "tmp").iterdir()), [])

    def test_standalone_swift_stream_and_filters(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sdk = self._fixture_sdk(root)
            data = root / "devices/D/session/device/data"
            data.mkdir(parents=True)
            (sdk.parent.parent / "Library/Frameworks/XCTest.framework").rmdir()
            host = root / "Suite"
            host.write_bytes(bytes.fromhex("cffaedfe 07000001 03000000 02000000"))
            host.chmod(0o644)
            plan = root / "test.xctestrun"
            plan.write_bytes(plistlib.dumps({"T": {"TestHostPath": "Suite", "TestingLibrary": "swift-testing"}}))
            tool = root / "xsim"
            tool.write_text("""#!/bin/sh
set -eu
base=$XSIM_STATE_DIR/devices/D/session/device/data/tmp
test "$4" = /Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/xsim-tests/Suite
test "$(stat -c %a "$base/xsim-tests/Suite")" = 755
test -d "$base/xsim-devtools/Frameworks/Testing.framework"
test -f "$base/xsim-devtools/usr/lib/lib_TestingInterop.dylib"
test "$5 $6" = "--event-stream-output-path $(dirname "$4")/output/events.jsonl"
test "$7 $8 $9 ${10} ${11} ${12}" = "--event-stream-version 0 --filter Math --skip Math/slow"
test "$#" = 12
echo "\u2714 Test unrelated display name passed after 0.3 seconds."
cp "$XSIM_STATE_DIR/events" "$base/xsim-tests/output/events.jsonl"
""")
            tool.chmod(0o755)
            events = [
                {"kind": "testStarted", "testID": "Math/bad", "instant": {"absolute": 4.0}},
                {"kind": "testStarted", "testID": "Math/good", "instant": {"since1970": 1000.0}},
                {"kind": "issueRecorded", "testID": "Math/bad", "messages": [{"text": "a < b"}]},
                {"kind": "issueRecorded", "testID": "Math/good", "issue": {"isKnown": True}},
                {"kind": "testEnded", "testID": "Math/good", "instant": {"since1970": 1000.125}},
                {"kind": "issueRecorded", "testID": "Math/bad", "issue": {"description": "second"}},
                {"kind": "testCaseEnded", "testID": "Math/bad", "instant": {"absolute": 4.25}},
                {"kind": "testEnded", "testID": "Math/bad", "instant": {"absolute": 4.5}},
            ]
            stream = [json.dumps({"version": 0, "kind": "event", "payload": pl}) for pl in events]
            stream.append(json.dumps({"eventType": "testSkipped", "testID": "Math/disabled"}))
            result = root / "result.xcresult"
            junit = root / "result.xml"
            args = [
                "--xctestrun",
                str(plan),
                "--state-dir",
                tmp,
                "--devices",
                "D",
                "--sdk-root",
                str(sdk),
                "--xsim-bin",
                str(tool),
                "--only-testing",
                "T/Math",
                "--skip-testing",
                "T/Math/slow",
                "--result-bundle",
                str(result),
                "--junit",
                str(junit),
            ]
            with patch.dict(os.environ, {"XSIM_ENGINE": "docker"}, clear=True):
                (root / "events").write_text("\n".join(stream))
                self.assertEqual(xctest_runner.main(args), 1)
                cases = json.loads((result / "summary.json").read_text())["cases"]
                self.assertEqual(
                    [(c["status"], c["duration_ms"]) for c in cases], [("failed", 500), ("passed", 125), ("skipped", 0)]
                )
                self.assertEqual(ET.parse(junit).findtext(".//failure"), "a < b\nsecond")
                (root / "events").write_text(stream[4])
                self.assertEqual(xctest_runner.main(args), 0)
                (root / "events").write_text(stream[0])
                self.assertEqual(xctest_runner.main(args), 1)
                self.assertIn("__zero_events__", junit.read_text())
            self.assertEqual(host.stat().st_mode & 0o777, 0o644)
            self.assertEqual(list((data / "tmp").iterdir()), [])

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

    def test_rejects_non_list_plan_fields(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "plan.xctestrun"
            for key in ("CommandLineArguments", "OnlyTestIdentifiers", "SkipTestIdentifiers", "TestTargets"):
                for value in (42, "Tests", {"name": "Tests"}):
                    with self.subTest(key=key, value=value):
                        target = {"TestBundlePath": "T.xctest", key: value}
                        cfg = {"TestTargets": value if key == "TestTargets" else [target]}
                        path.write_bytes(plistlib.dumps({"TestConfigurations": [cfg, {"TestTargets": [{}]}]}))
                        with self.assertRaisesRegex(ValueError, key):
                            xctest_runner.parse_xctestrun(path)

    def test_run_id_must_be_one_safe_path_component(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            argv = ["--devices", "D", "--state-dir", tmp, "--xctestrun", "p.xctestrun", "--coverage", "--run-id"]
            for value in ("", ".", "..", "../escape", "/absolute", "a/b", "bad id", "end\n"):
                with self.subTest(value=value), self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                    xctest_runner._parse_args([*argv, value])
            args, _ = xctest_runner._parse_args([*argv, "CI_1.2-3"])
            self.assertEqual(args.run_id, "CI_1.2-3")
            self.assertFalse((Path(tmp) / "fleet").exists())

    def test_release_closes_lock_even_if_lease_is_corrupt_or_replaced(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            for contents in ("", "{", "null", "[]", '{"lease_id":"someone-else"}'):
                with self.subTest(contents=contents):
                    guard = xctest_runner.acquire_fleet_lease(state, "A", "test", 0)
                    guard.json_path.write_text(contents)
                    guard.release()
                    guard.release()
                    with self.assertRaises(OSError):
                        os.fstat(guard.lock_fd)
                    with guard.lock_path.open() as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    self.assertEqual(guard.json_path.read_text(), contents)
                    guard.json_path.unlink()

    def test_pool_holds_shared_scan_and_exclusive_lease_locks_while_reading(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fleet = root / "fleet"
            slots = fleet / "pool/ios"
            slots.mkdir(parents=True)
            slot = slots / "slot.json"
            slot.write_text('{"udid":"A","state":"ready"}')
            lease = fleet / "leases/A.json"
            lease.parent.mkdir()
            lease.write_text(json.dumps({"owner_kind": "simctl", "holder_pid": os.getpid(), "expires_unix_ms": 10**15}))
            read = xctest_runner._fleet_record

            def check_lock(path: Path) -> dict:
                lock_path = fleet / "fleet.lock" if path == slot else lease.with_suffix(".lock")
                with lock_path.open() as lock:
                    if path == slot:
                        fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
                        fcntl.flock(lock, fcntl.LOCK_UN)
                    conflict = fcntl.LOCK_EX if path == slot else fcntl.LOCK_SH
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, conflict | fcntl.LOCK_NB)
                return read(path)

            with patch.object(xctest_runner, "_fleet_record", side_effect=check_lock):
                self.assertEqual(xctest_runner._pool_devices(root), ["A"])
            xctest_runner._mark_faulted(root, "A")
            self.assertEqual(read(slot)["state"], "faulted")
            self.assertEqual(xctest_runner._pool_devices(root), [])

    def test_pool_skips_corrupt_and_disappearing_records(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            slots = root / "fleet/pool/ios"
            slots.mkdir(parents=True)
            for i, data in enumerate(("{", "null", "{}", '{"udid":[],"state":"ready"}')):
                (slots / f"{i}.json").write_text(data)
            for udid in ("A", "B", "C"):
                (slots / f"{udid}.json").write_text(json.dumps({"udid": udid, "state": "ready"}))
            leases = root / "fleet/leases"
            leases.mkdir()
            (leases / "A.json").write_text("[]")
            (leases / "B.json").write_text('{"owner_kind":"simctl","expires_unix_ms":null}')
            missing = slots / "missing.json"
            missing.write_text("{}")
            read = xctest_runner._fleet_record

            def unlink_first(path: Path) -> dict:
                if path == missing:
                    path.unlink()
                return read(path)

            with patch.object(xctest_runner, "_fleet_record", side_effect=unlink_first):
                self.assertEqual(xctest_runner._pool_devices(root), ["C"])
            xctest_runner._mark_faulted(root, "C")
            self.assertEqual(read(slots / "C.json")["consecutive_failures"], 1)
            self.assertEqual(xctest_runner._pool_devices(root), [])

    def test_exhausted_shard_releases_failed_standby_without_shutting_down_on_config_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            slots = root / "fleet/pool/ios"
            slots.mkdir(parents=True)
            (slots / "B.json").write_text('{"udid":"B","state":"ready"}')
            args, _ = xctest_runner._parse_args(
                ["--devices", "pool", "--state-dir", tmp, "--xctestrun", "p", "--replace-dead", "--xsim-bin", "stub"]
            )
            args.lock, args.used, args.run_id = threading.Lock(), {"A"}, "test"
            lease = xctest_runner.acquire_fleet_lease(root, "A", "test", 0)
            worker = xctest_runner._Shard(args, 0, "A", None, lease)
            with (
                patch.object(worker, "prepare", side_effect=ValueError("config")),
                patch.object(subprocess, "run", side_effect=OSError("unavailable")) as shutdown,
                redirect_stderr(io.StringIO()),
            ):
                self.assertFalse(worker.replace_dead("lost"))
            self.assertTrue(lease.released)
            self.assertIsNone(worker.lease)
            self.assertTrue(worker.exhausted)
            self.assertEqual(worker.udid, "A")
            self.assertEqual(xctest_runner._pool_devices(root), ["B"])
            shutdown.assert_called_once()
            self.assertEqual(shutdown.call_args.args[0], ["stub", "simctl", "shutdown", "A"])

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
            junit_alias = root / "junit-alias.xml"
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
            rc_alias = xctest_runner.main(
                [
                    "--xctestrun",
                    str(xcr),
                    "--devices",
                    "DEV-A,DEV-B",
                    "--state-dir",
                    str(root / "state"),
                    "--junit-xml",
                    str(junit_alias),
                    "--dry-run",
                ]
            )
            self.assertEqual(rc_alias, 0)
            summary = json.loads((rb / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(summary["total_count"], 1)
            self.assertTrue(junit.is_file())
            self.assertEqual(junit_alias.read_text(encoding="utf-8"), junit.read_text(encoding="utf-8"))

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

    def test_guest_command_preserves_class_when_target_matches_class(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-sel-") as tmp:
            root = Path(tmp)
            dev_root = root / "dev"
            fw = dev_root / "Frameworks"
            lib = dev_root / "usr/lib"
            fw.mkdir(parents=True)
            lib.mkdir(parents=True)
            (dev_root / "xctest").write_text("", encoding="utf-8")
            bundle = root / "SameNameTests.xctest"
            bundle.mkdir()
            dev = xctest_runner.SimulatorDevtools(runner=dev_root / "xctest", frameworks=[], libraries=[])
            target = xctest_runner.XctestTarget(
                target_name="SameNameTests",
                framework="xctest",
                test_host_path=Path("xctest"),
                test_host_bundle_id=None,
                test_bundle_path=bundle,
                ui_target_app_path=None,
                command_line_args=[],
                env_vars={},
                only_identifiers=["SameNameTests/testOne"],
                skip_identifiers=["SameNameTests/testTwo"],
            )
            cmd, _copies = xctest_runner._guest_command(target, "SameNameTests/testOne", dev, root, {})
            self.assertEqual(cmd[cmd.index("-XCTest") + 1], "SameNameTests/testOne")
            self.assertEqual(cmd[cmd.index("-XCTestSkip") + 1], "SameNameTests/testTwo")
            target_three = xctest_runner.XctestTarget(
                target_name="AppTests",
                framework="xctest",
                test_host_path=Path("xctest"),
                test_host_bundle_id=None,
                test_bundle_path=bundle,
                ui_target_app_path=None,
                command_line_args=[],
                env_vars={},
                only_identifiers=["AppTests/SuiteA/testOne"],
                skip_identifiers=["AppTests/SuiteB/testTwo"],
            )
            cmd3, _ = xctest_runner._guest_command(target_three, "AppTests/SuiteA/testOne", dev, root, {})
            self.assertEqual(cmd3[cmd3.index("-XCTest") + 1], "SuiteA/testOne")
            self.assertEqual(cmd3[cmd3.index("-XCTestSkip") + 1], "SuiteB/testTwo")

    def test_hosted_app_with_bundle_id_uses_frontboard_launch_and_logs(self) -> None:
        with tempfile.TemporaryDirectory(prefix="xsim-xct-fb-") as tmp:
            root = Path(tmp)
            sdk = self._fixture_sdk(root)
            data = root / "devices/D/session/device/data"
            data.mkdir(parents=True)
            host = root / "Host.app"
            (host / "PlugIns/HostTests.xctest").mkdir(parents=True)
            (host / "Host").touch()
            (host / "Info.plist").write_bytes(
                plistlib.dumps({"CFBundleIdentifier": "dev.test.Host", "CFBundleExecutable": "Host"})
            )
            plan = root / "app.xctestrun"
            plan.write_bytes(
                plistlib.dumps(
                    {
                        "HostTests": {
                            "TestHostPath": "Host.app",
                            "TestBundlePath": "__TESTHOST__/PlugIns/HostTests.xctest",
                        }
                    }
                )
            )
            tool = root / "xsim"
            tool.write_text("""#!/bin/sh
set -eu
base=$XSIM_STATE_DIR/devices/D/session/device/data/tmp
case "$2" in
  install)
    mkdir -p "$XSIM_STATE_DIR/devices/D/session/device/data/Containers/Bundle/Application/U1/Host.app"
    ;;
  get_app_container)
    echo "$XSIM_STATE_DIR/devices/D/session/device/data/Containers/Bundle/Application/U1/Host.app"
    ;;
  terminate)
    ;;
  launch)
    test "$4" = dev.test.Host
    test -f "$base/xsim-tests/output/host.stdout.log"
    expected="/Volumes/SystemRoot/var/lib/xsim/session/device/data/Containers"
    test "$SIMCTL_CHILD_XCInjectBundleInto" = "$expected/Bundle/Application/U1/Host.app/Host"
    test -z "${SIMCTL_CHILD_XCTestSessionIdentifier:-}"
    echo "Test Case '-[HostSuite testAppHost]' passed (0.04 seconds)." > "$base/xsim-tests/output/host.stderr.log"
    ;;
  *) exit 2 ;;
esac
""")
            tool.chmod(0o755)
            rb = root / "out.xcresult"
            with patch.dict(os.environ, {"XSIM_ENGINE": "docker"}, clear=True):
                rc = xctest_runner.main(
                    [
                        "--xctestrun",
                        str(plan),
                        "--state-dir",
                        tmp,
                        "--devices",
                        "D",
                        "--sdk-root",
                        str(sdk),
                        "--xsim-bin",
                        str(tool),
                        "--result-bundle",
                        str(rb),
                    ]
                )
            self.assertEqual(rc, 0)
            summary = json.loads((rb / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(summary["total_count"], 1)
            self.assertEqual(summary["failed_count"], 0)
            self.assertEqual(list((data / "tmp").iterdir()), [])

    def test_hosted_wait_script_matches_argv0_and_enforces_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app = root / "Host.app"
            app.mkdir()
            exe = app / "Host"
            exe.symlink_to(sys.executable)
            # lives until the first check is done, however long that takes on a busy computer
            code = "import sys, time; sys.stdin.read(); time.sleep(0.4)"
            child = subprocess.Popen([str(exe), "-c", code], stdin=subprocess.PIPE)
            assert child.stdin is not None
            try:
                timed_out = subprocess.run(
                    [sys.executable, "-I", "-c", xctest_runner._HOSTED_WAIT_SCRIPT, "exit", str(app), "0.08"],
                    capture_output=True,
                    timeout=30,
                )
                self.assertEqual(timed_out.returncode, 124)
                child.stdin.close()
                finished = subprocess.run(
                    [sys.executable, "-I", "-c", xctest_runner._HOSTED_WAIT_SCRIPT, "exit", str(app), "5"],
                    capture_output=True,
                    timeout=30,
                )
                self.assertEqual(finished.returncode, 0)
                self.assertIsNotNone(child.poll())
            finally:
                child.kill()
                child.wait()

            log = root / "host.stderr.log"
            mldr = root / "mldr"
            mldr.symlink_to(sys.executable)
            log.write_text("Test Suite 'All tests' started at 2026.\n", encoding="utf-8")
            mldr_child = subprocess.Popen([str(mldr), "-c", "import time; time.sleep(0.35)", str(exe)])
            try:
                waited = subprocess.run(
                    [sys.executable, "-I", "-c", xctest_runner._HOSTED_WAIT_SCRIPT, "exit", str(app), "5", str(log)],
                    capture_output=True,
                    timeout=30,
                )
                self.assertEqual(waited.returncode, 0)
                self.assertIsNotNone(mldr_child.poll())
            finally:
                mldr_child.kill()
                mldr_child.wait()

            log.write_text("Test Suite 'All tests' passed at 2026.\n", encoding="utf-8")
            t0 = time.monotonic()
            fast = subprocess.run(
                [sys.executable, "-I", "-c", xctest_runner._HOSTED_WAIT_SCRIPT, "exit", str(app), "5", str(log)],
                capture_output=True,
                timeout=30,
            )
            self.assertEqual(fast.returncode, 0)
            self.assertLess(time.monotonic() - t0, 1.5)

    def test_stage_clears_stale_dirs_and_rejects_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sdk = self._fixture_sdk(root)
            data = root / "devices/D/session/device/data"
            data.mkdir(parents=True)
            (root / "Unit.xctest").mkdir()
            plan = root / "plan.xctestrun"
            plan.write_text(
                plistlib.dumps({"Unit": {"TestBundlePath": "Unit.xctest"}}).decode("utf-8"),
                encoding="utf-8",
            )
            tool = root / "xsim"
            tool.write_text(
                """#!/bin/sh
set -eu
base=$XSIM_STATE_DIR/devices/D/session/device/data/tmp
test ! -e "$base/xsim-devtools/stale"
test ! -e "$base/xsim-tests/output/old.log"
echo "Test Case '-[Unit testRecover]' passed (0.01 seconds)."
""",
                encoding="utf-8",
            )
            tool.chmod(0o755)

            tmp_dir = data / "tmp"
            (tmp_dir / "xsim-devtools/stale").mkdir(parents=True)
            (tmp_dir / "xsim-devtools/stale/leftover").write_text("old", encoding="utf-8")
            (tmp_dir / "xsim-tests/output").mkdir(parents=True)
            (tmp_dir / "xsim-tests/output/old.log").write_text("old", encoding="utf-8")

            with patch.dict(os.environ, {"XSIM_ENGINE": "docker"}, clear=True):
                rc = xctest_runner.main(
                    [
                        "--xctestrun",
                        str(plan),
                        "--state-dir",
                        tmp,
                        "--devices",
                        "D",
                        "--sdk-root",
                        str(sdk),
                        "--xsim-bin",
                        str(tool),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(list(tmp_dir.iterdir()), [])

            keep = root / "do-not-delete"
            keep.mkdir()
            (keep / "sentinel").write_text("safe", encoding="utf-8")
            (tmp_dir / "xsim-devtools").symlink_to(keep)
            with patch.dict(os.environ, {"XSIM_ENGINE": "docker"}, clear=True):
                rc_sym = xctest_runner.main(
                    [
                        "--xctestrun",
                        str(plan),
                        "--state-dir",
                        tmp,
                        "--devices",
                        "D",
                        "--sdk-root",
                        str(sdk),
                        "--xsim-bin",
                        str(tool),
                    ]
                )
            self.assertEqual(rc_sym, 1)
            self.assertTrue((keep / "sentinel").is_file())


if __name__ == "__main__":
    unittest.main()
