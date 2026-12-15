"""Offline profile measurements from synthetic health and PNG data."""

import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from runtime import bench_lavapipe_ci as bench
from runtime.frame_receiver import XSIM_FRAME_RGBA, encode_png


class LavapipeTests(unittest.TestCase):
    def test_hitch_spanning_post_end_keeps_deceleration_frames(self) -> None:
        end = 1.0
        stats = bench.frame_timing([end - 0.15, end + 0.05, end + 0.07], [(0.8, end)])
        self.assertEqual(stats["request_intervals_ms"], [])
        self.assertEqual(stats["decel_intervals_ms"], [200, 20])
        self.assertEqual(stats["in_run_intervals_ms"], [200, 20])
        self.assertEqual(stats["decel_hitches_2vsync_count"], 1)
        self.assertEqual(stats["hitches_2vsync_count"], 1)

    def test_silence_after_post_end_excludes_late_frames(self) -> None:
        end = 1.0
        stats = bench.frame_timing([end - 0.02, end + 0.20, end + 0.22], [(0.8, end)])
        self.assertEqual(stats["raw_intervals_ms"], [220, 20])
        self.assertEqual(stats["decel_intervals_ms"], [])
        self.assertEqual(stats["in_run_intervals_ms"], [])

    def test_sample_uses_counter_delta_and_checks_screen(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "memory.current").write_text("123456")
            record = {"socket_dir": folder, "cgroup_freeze_path": str(root / "cgroup.freeze"), "gpud_pid": 1}
            frame = encode_png(bytes([255, 0, 0, 255]) * 8, 4, 2, 16, XSIM_FRAME_RGBA)
            data = [json.dumps(dict(ok=True, width=4, height=2, frames_received=n)).encode() for n in (10, 40)]
            with (
                patch.object(bench, "unix_get", side_effect=[*data, frame]),
                patch.object(bench.time, "sleep"),
                patch.object(bench.time, "monotonic", side_effect=[1, 3]),
                patch.object(bench, "_read_proc_rss_mib", return_value=42),
            ):
                result = bench.sample(record, "lavapipe-1x", root, 2)
            self.assertEqual(result["fps"], 15)
            self.assertEqual(result["visual"]["color_frac"], 1)
            self.assertEqual(result["process_rss_mib"]["gpud_pid"], 42)
            self.assertEqual(result["cgroup_memory_bytes"], 123456)
            self.assertEqual(Path(result["screenshot"]).read_bytes(), frame)

    def test_both_profiles_and_cleanup(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            session = root / "devices/D/session.json"
            session.parent.mkdir(parents=True)
            verbs = []

            def simctl(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                verbs.append(cmd[2])
                env = kwargs["env"]
                assert isinstance(env, dict)
                self.assertNotIn("XSIM_DISPLAY_SCALE", env)
                self.assertIn(env["XSIM_CI_PROFILE"], bench.PROFILES)
                if cmd[2] == "boot":
                    session.write_text("{}")
                if cmd[2] == "shutdown":
                    session.unlink()
                return subprocess.CompletedProcess(cmd, 0)

            argv = ["--udid", "D", "--state-dir", folder, "--output-dir", folder, "--json"]
            out = io.StringIO()
            results = [{"width": 4, "height": 2}, {"width": 8, "height": 4}]
            # Boot takes 1s, bootstatus takes 2s, then Home settles 0.25s later.
            expected = [{**item, "home_settle_s": 2.25, "bootstatus_ms": 2000} for item in results]
            with (
                patch.object(bench.time, "monotonic", side_effect=[0, 1, 3, 3.25] * 3),
                patch.object(bench.subprocess, "run", side_effect=simctl),
                patch.object(bench, "wait_for_home_settled", return_value=0.25) as wait_mock,
                patch.object(bench, "sample", side_effect=[*results, ValueError("bad PNG")]),
                redirect_stdout(out),
            ):
                self.assertEqual(bench.main(argv), 0)
                self.assertEqual(json.loads(out.getvalue())["results"], expected)
                self.assertEqual(wait_mock.call_count, 2)
                self.assertEqual(bench.main(argv), 1)
            self.assertEqual(verbs, ["boot", "bootstatus", "shutdown"] * 3)

    def test_wait_for_home_settled_and_active_swipes(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            sess = root / "session"
            sess.mkdir()
            sock = root / "serve.sock"
            sock.write_text("")
            record = {"socket_dir": str(root), "session_dir": str(sess)}

            def fake_a11y(_sock: Path, endpoint: str, _timeout: float) -> bytes:
                self.assertEqual(endpoint, "/a11y/snapshot")
                if not (sess / "home-ready").exists():
                    (sess / "home-ready").write_text("1\n")
                    return json.dumps({"bundle_id": "com.apple.springboard", "nodes": []}).encode()
                return json.dumps(
                    {"bundle_id": "com.apple.springboard", "nodes": [{"id": i} for i in range(12)]}
                ).encode()

            with (
                patch.object(bench, "unix_get", side_effect=fake_a11y),
                patch.object(bench.time, "sleep"),
                patch.object(bench.time, "monotonic", side_effect=[10.0, 10.5, 11.2, 11.5]),
            ):
                settle_s = bench.wait_for_home_settled(record, timeout=10.0)
            self.assertGreaterEqual(settle_s, 0.0)

            with (
                patch.object(bench, "unix_get", return_value=b'{"bundle_id":"com.apple.springboard","nodes":[]}'),
                patch.object(bench.time, "sleep"),
                patch.object(bench.time, "monotonic", side_effect=[0.0, 0.1, 2.0]),
                self.assertRaises(TimeoutError),
            ):
                bench.wait_for_home_settled(record, timeout=1.0)

            frame = encode_png(bytes([255, 0, 0, 255]) * 8, 4, 2, 16, XSIM_FRAME_RGBA)
            health_seq = [
                json.dumps(dict(ok=True, width=4, height=2, frames_received=n)).encode() for n in (10, 40, 40, 56)
            ]
            health_gets = [health_seq[0], health_seq[1], frame, health_seq[2], health_seq[3]]
            with (
                patch.object(bench, "unix_get", side_effect=health_gets),
                patch.object(bench, "unix_post_json", return_value=b'{"ok":true}') as post_mock,
                patch.object(bench.time, "sleep"),
                patch.object(bench.time, "monotonic", side_effect=[1.0, 3.0, 4.0, 6.0]),
                patch.object(bench, "_read_proc_rss_mib", return_value=12),
            ):
                sampled = bench.sample(record, "lavapipe-1x", root, 2)
            self.assertEqual(sampled["fps"], 15.0)
            self.assertEqual(sampled["active_frames"], 16)
            self.assertEqual(sampled["active_fps"], 8.0)
            self.assertEqual(post_mock.call_count, 2)

    def test_rejects_unhealthy_or_empty_framebuffer(self) -> None:
        for ok, width in ((False, 1), (True, 0)):
            body = json.dumps(dict(ok=ok, width=width, height=2, frames=1))
            with patch.object(bench, "unix_get", return_value=body), self.assertRaises(ValueError):
                bench.health(Path("unused"))
