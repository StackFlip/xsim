"""Offline profile measurements from synthetic health and PNG data."""

import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

from runtime import bench_lavapipe_ci as bench
from runtime.frame_receiver import XSIM_FRAME_RGBA, encode_png


class FakeClock:
    """Time advances only when a simulated operation takes time."""

    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        return self.now

    def monotonic_ns(self) -> int:
        return round(self.now * 1e9)

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class LavapipeTests(unittest.TestCase):
    def test_shared_gpud_binding_and_pid_precedence(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            binding = Path(folder) / "fleet-gpud.json"
            record = {"session_dir": folder, "gpud_pid": True}
            self.assertEqual(bench._resolve_gpud_pid(record), (None, False))
            for raw in ("{", "[]", '{"gpud_pid":false}', '{"gpud_pid":-1}', '{"gpud_pid":"42"}'):
                binding.write_text(raw)
                self.assertEqual(bench._resolve_gpud_pid(record), (None, False))
            binding.write_text('{"gpud_pid":42,"shared":true}')
            self.assertEqual(bench._resolve_gpud_pid({**record, "gpud_pid": 12}), (12, False))
            with (
                patch.object(bench, "_read_proc_rss_mib", return_value=32) as rss,
                patch.object(bench, "_counters", return_value={"Pss": 2048}) as counters,
                patch.object(bench, "_counter", return_value=11) as counter,
            ):
                result = bench.memory(record)
            rss.assert_called_once_with(42)
            counters.assert_called_once_with(Path("/proc/42/smaps_rollup"))
            counter.assert_any_call(Path("/proc/42/ksm_merging_pages"))
            self.assertIs(result["gpud_shared"], True)
            self.assertEqual(result["process_rss_mib"], {"gpud_pid": 32})
            self.assertEqual(result["gpud_pss_mib"], 2)
            self.assertEqual(result["gpud_pages_shared"], 11)

    def test_cgroup_limit_peak_and_events(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            record = {"cgroup_freeze_path": str(root / "cgroup.freeze")}
            (root / "memory.max").write_text("max\n")
            (root / "memory.events").write_text("")
            empty = bench.memory(record)
            self.assertIsNone(empty["cgroup_memory_limit_bytes"])
            self.assertIsNone(empty["cgroup_memory_peak_bytes"])
            self.assertEqual(empty["cgroup_memory_events"], {})
            (root / "memory.max").write_text("4294967296\n")
            (root / "memory.peak").write_text("3221241856\n")
            (root / "memory.events").write_text("low 0\noom 3\noom_kill 2\nbad value\n")
            result = bench.memory(record)
            self.assertEqual(result["cgroup_memory_limit_bytes"], 4294967296)
            self.assertEqual(result["cgroup_memory_peak_bytes"], 3221241856)
            self.assertEqual(result["cgroup_memory_events"], {"low": 0, "oom": 3, "oom_kill": 2})

    def test_oom_kill_fails_either_profile(self) -> None:
        argv = ["--udid", "D", "--state-dir", ".", "--output-dir", ".", "--json"]
        for low, high in ((0, 0), (2, 0), (0, 1)):
            samples = [
                {"width": scale, "height": scale, "cgroup_memory_events": {"oom": 3, "oom_kill": kills}}
                for scale, kills in enumerate((low, high), start=1)
            ]
            with (
                self.subTest(low=low, high=high),
                patch.object(bench, "measure", side_effect=samples) as measure,
                redirect_stderr(io.StringIO()) as err,
                redirect_stdout(io.StringIO()) as out,
            ):
                self.assertEqual(bench.main(argv), int(bool(low or high)))
                self.assertEqual(measure.call_count, 1 if low else 2)
                if low or high:
                    self.assertIn(
                        f"lavapipe-{1 if low else 2}x memory.events reported oom_kill={low or high}", err.getvalue()
                    )
                    self.assertEqual(out.getvalue(), "")
                else:
                    self.assertEqual(json.loads(out.getvalue())["results"], samples)

    def test_kill_at_boot_skips_home_and_sampling_and_still_shuts_down(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            session = root / "devices/D/session.json"
            session.parent.mkdir(parents=True)
            (root / "memory.events").write_text("oom_kill 2\n")
            (root / "memory.peak").write_text("4096\n")

            def simctl(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
                if cmd[2] == "boot":
                    session.write_text(json.dumps({"cgroup_freeze_path": str(root / "cgroup.freeze")}))
                return subprocess.CompletedProcess(cmd, 0)

            with (
                patch.object(bench.subprocess, "run", side_effect=simctl) as run,
                patch.object(bench, "wait_for_home_settled") as wait,
                patch.object(bench, "sample") as sample,
                self.assertRaisesRegex(RuntimeError, "lavapipe-1x after bootstatus.*oom_kill=2, memory.peak=4096"),
            ):
                bench.measure("xsim", root, "D", "lavapipe-1x", root, 1)
            self.assertEqual([call.args[0][2] for call in run.call_args_list], ["boot", "bootstatus", "shutdown"])
            wait.assert_not_called()
            sample.assert_not_called()

    def test_kill_during_settling_stops_before_another_snapshot(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            events = root / "memory.events"
            record = {"socket_dir": folder, "cgroup_freeze_path": str(root / "cgroup.freeze")}
            bench._check_oom(record, "missing counters")
            events.write_text("oom 1\noom_kill 0\n")
            with (
                patch.object(bench, "unix_get", return_value=b"{}") as fetch,
                patch.object(bench.time, "sleep", side_effect=lambda _: events.write_text("oom_kill 1\n")),
                self.assertRaisesRegex(RuntimeError, "waiting for Home.*oom_kill=1"),
            ):
                bench.wait_for_home_settled(record)
            fetch.assert_called_once()

    def test_bootstatus_budget_and_implicit_session_dir(self) -> None:
        key = "XSIM_BOOTSTATUS_TIMEOUT_SECS"
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            session = root / "devices/D/session"
            session.mkdir(parents=True)
            cases = ((None, 240), ("420", 420), ("15", 15), ("0", 240), ("-1", 240), ("bad", 240), (str(2**64), 240))

            def simctl(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
                if cmd[2] == "boot":
                    session.with_suffix(".json").write_text("{}")
                elif cmd[2] == "shutdown":
                    session.with_suffix(".json").unlink()
                return subprocess.CompletedProcess(cmd, 0)

            for raw, budget in cases:
                with (
                    self.subTest(raw=raw),
                    patch.dict(bench.os.environ, {key: raw} if raw else {}, clear=True),
                    patch.object(bench.subprocess, "run", side_effect=simctl) as run,
                    patch.object(bench, "wait_for_home_settled"),
                    patch.object(bench, "sample", return_value={}) as sample,
                ):
                    bench.measure("xsim", root, "D", "lavapipe-1x", root, 1)
                    boot, status, shutdown = run.call_args_list
                    self.assertEqual(status.args[0][2], "bootstatus")
                    self.assertEqual(status.kwargs["env"][key], str(budget))
                    self.assertEqual(status.kwargs["timeout"], budget + 60)
                    self.assertEqual((boot.kwargs["timeout"], shutdown.kwargs["timeout"]), (240, 240))
                    self.assertEqual(sample.call_args.args[0]["session_dir"], str(session))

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
                patch.object(bench, "time", FakeClock()),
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
            clock = FakeClock()

            def simctl(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                verbs.append(cmd[2])
                env = kwargs["env"]
                assert isinstance(env, dict)
                self.assertNotIn("XSIM_DISPLAY_SCALE", env)
                self.assertIn(env["XSIM_CI_PROFILE"], bench.PROFILES)
                if cmd[2] == "boot":
                    clock.sleep(1)
                    session.write_text("{}")
                if cmd[2] == "bootstatus":
                    clock.sleep(2)
                if cmd[2] == "shutdown":
                    session.unlink()
                return subprocess.CompletedProcess(cmd, 0)

            argv = ["--udid", "D", "--state-dir", folder, "--output-dir", folder, "--json"]
            out = io.StringIO()
            results = [{"width": 4, "height": 2}, {"width": 8, "height": 4}]
            # Boot takes 1s, bootstatus takes 2s, then Home settles 0.25s later.
            expected = [{**item, "home_settle_s": 2.25, "bootstatus_ms": 2000} for item in results]
            with (
                patch.object(bench, "time", clock),
                patch.object(bench.subprocess, "run", side_effect=simctl),
                patch.object(bench, "wait_for_home_settled", side_effect=lambda _: clock.sleep(0.25)) as wait_mock,
                patch.object(bench, "sample", side_effect=[*results, ValueError("bad PNG")]),
                redirect_stdout(out),
            ):
                self.assertEqual(bench.main(argv), 0)
                self.assertEqual(json.loads(out.getvalue())["results"], expected)
                self.assertEqual(wait_mock.call_count, 2)
                with redirect_stderr(io.StringIO()) as err:
                    self.assertEqual(bench.main(argv), 1)
                self.assertIn("bad PNG", err.getvalue())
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
                patch.object(bench, "time", FakeClock()),
            ):
                settle_s = bench.wait_for_home_settled(record, timeout=10.0)
            self.assertEqual(settle_s, 0.5)

            with (
                patch.object(bench, "unix_get", return_value=b'{"bundle_id":"com.apple.springboard","nodes":[]}'),
                patch.object(bench, "time", FakeClock()),
                self.assertRaises(TimeoutError),
            ):
                bench.wait_for_home_settled(record, timeout=1.0)

            frame = encode_png(bytes([255, 0, 0, 255]) * 8, 4, 2, 16, XSIM_FRAME_RGBA)
            health_seq = [
                json.dumps(dict(ok=True, width=4, height=2, frames_received=n)).encode() for n in (10, 40, 40, 56)
            ]
            health_gets = [health_seq[0], health_seq[1], frame, health_seq[2], health_seq[3]]
            clock = FakeClock()
            with (
                patch.object(bench, "unix_get", side_effect=health_gets),
                patch.object(bench, "unix_post_json", side_effect=lambda *a, **kw: clock.sleep(0.25)) as post_mock,
                patch.object(bench, "time", clock),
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
