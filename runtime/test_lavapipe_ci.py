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
            with (
                patch.object(bench.subprocess, "run", side_effect=simctl),
                patch.object(bench, "sample", side_effect=[*results, ValueError("bad PNG")]),
                redirect_stdout(out),
            ):
                self.assertEqual(bench.main(argv), 0)
                self.assertEqual(json.loads(out.getvalue())["results"], results)
                self.assertEqual(bench.main(argv), 1)
            self.assertEqual(verbs, ["boot", "bootstatus", "shutdown"] * 3)

    def test_rejects_unhealthy_or_empty_framebuffer(self) -> None:
        for ok, width in ((False, 1), (True, 0)):
            body = json.dumps(dict(ok=ok, width=width, height=2, frames=1))
            with patch.object(bench, "unix_get", return_value=body), self.assertRaises(ValueError):
                bench.health(Path("unused"))
