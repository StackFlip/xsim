"""Offline tests for Home polling during warm and unmigrated boots."""

import os
import subprocess
import unittest
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from runtime import in_container_boot_readiness as readiness


class HomeWaitTests(unittest.TestCase):
    def poll(self, *, cold: bool, polls: list[float]) -> tuple[list[dict[str, float]], str]:
        phases: dict[str, float] = {}
        writes: list[dict[str, float]] = []
        stderr = StringIO()
        times = iter(polls)
        now = 0.0

        def wait(_delay: float) -> bool:
            nonlocal now
            now = next(times)
            return False

        with (
            TemporaryDirectory() as tmp,
            redirect_stderr(stderr),
            patch.object(readiness.time, "monotonic", lambda: now),
        ):
            root = Path(tmp)
            marker = root / "home-ready"
            ready = readiness._wait_for_home(
                wait,
                phases,
                lambda: writes.append(phases.copy()),
                0.0,
                marker,
                root / "shm",
                "fast",
                root / "migration" if cold else None,
                sample_ratios=lambda *_: None,
                has_home_ui=lambda *_: now == polls[-1],
            )
            self.assertTrue(ready)
            self.assertTrue(marker.is_file())
        return writes, stderr.getvalue()

    def test_timeout_once_at_deadline_and_polling_continues(self) -> None:
        for cold, deadline in ((False, 90.0), (True, 105.0)):
            with self.subTest(cold=cold):
                writes, stderr = self.poll(
                    cold=cold, polls=[45.0, deadline - 0.01, deadline, deadline + 1, deadline + 2]
                )
                self.assertLess(writes[0]["home_wait_timeout_ms"], 120_000)
                self.assertEqual(writes[0], {"home_wait_timeout_ms": deadline * 1000})
                self.assertEqual(writes[-1]["home_ready_ms"], (deadline + 2) * 1000)
                self.assertEqual(stderr, f"[xsim-boot] Home UI unseen after {deadline}s, still polling\n")

    def test_home_by_deadline_skips_diagnostic(self) -> None:
        for cold, polls in ((False, [5.0, 10.0]), (False, [89.9, 90.0]), (True, [90.0, 104.9, 105.0])):
            with self.subTest(cold=cold, polls=polls):
                writes, stderr = self.poll(cold=cold, polls=polls)
                self.assertNotIn("home_wait_timeout_ms", writes[-1])
                self.assertEqual(stderr, "")

    def test_first_frame_once_and_slow_migration_sampling(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            migration = root / "migration"
            delays: list[float] = []
            samples: list[int] = []
            first: list[int] = []
            phases: dict[str, float] = {}

            def wait(delay: float) -> bool:
                delays.append(delay)
                if len(delays) == 6:
                    migration.touch()
                return len(delays) > 7

            def sample(*_args: object) -> tuple[int, int, int]:
                samples.append(len(delays))
                return (1, 1, 32)

            with patch.object(readiness.time, "monotonic", lambda: sum(delays)):
                readiness._wait_for_home(
                    wait,
                    phases,
                    lambda: None,
                    0,
                    root / "home",
                    root / "shm",
                    "full",
                    migration,
                    sample_ratios=sample,
                    has_home_ui=lambda *_: False,
                    on_first_frame=lambda: first.append(len(delays)),
                )
            self.assertEqual(first, [1])
            self.assertEqual(samples, [1, 6, 7])
            self.assertEqual(delays, [0, *([0.2] * 5), 0.1, 0.1])
            self.assertEqual(phases["migration_seen_ms"], 1000)

    def test_early_migration_does_not_enable_continuous_cold_scans(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            migration = root / "migration"
            migration.touch()
            phases: dict[str, float] = {}
            delays: list[float] = []

            def wait(delay: float) -> bool:
                delays.append(delay)
                return len(delays) > 4

            with patch.object(readiness.time, "monotonic", lambda: sum(delays)):
                readiness._wait_for_home(
                    wait,
                    phases,
                    lambda: None,
                    0,
                    root / "home",
                    root / "shm",
                    "full",
                    migration,
                    sample_ratios=lambda *_: None if len(delays) == 1 else (0, 0, 1),
                    has_home_ui=lambda *_: len(delays) >= 4,
                )
            self.assertEqual(delays, [0, 0.01, 0.1, 0.1, 0.01])
            self.assertEqual(phases["migration_seen_ms"], 0)
            self.assertEqual(phases["first_frame_ms"], 10)
            self.assertNotIn("home_ready_ms", phases)

    def test_missing_migration_after_first_frame_diagnoses_once_without_rescanning(self) -> None:
        with TemporaryDirectory() as tmp, redirect_stderr(StringIO()) as stderr:
            root = Path(tmp)
            phases: dict[str, float] = {}
            polls = iter([1, 104, 105, 106, 107])
            now = 0
            samples = []

            def wait(_delay: float) -> bool:
                nonlocal now
                now = next(polls)
                return now == 107

            with patch.object(readiness.time, "monotonic", lambda: now):
                ready = readiness._wait_for_home(
                    wait,
                    phases,
                    lambda: None,
                    0,
                    root / "home",
                    root / "shm",
                    "full",
                    root / "migration",
                    sample_ratios=lambda *_: samples.append(now) or (1, 1, 32),
                )
            self.assertFalse(ready)
            self.assertEqual(samples, [1])
            self.assertEqual(phases, {"first_frame_ms": 1000, "home_wait_timeout_ms": 105000})
            self.assertEqual(stderr.getvalue().count("Home UI unseen"), 1)

    def test_wallpaper_settle_depends_on_boot_migration_state(self) -> None:
        for cold, seconds in ((False, 0.05), (True, 0.25)):
            with self.subTest(cold=cold):
                self.check_settle(cold, seconds)

    def check_settle(self, cold: bool, seconds: float) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            migration = root / "migration"
            migration.touch()
            times = iter([0, seconds - 0.001, seconds])
            now = 0.0
            delays = []
            phases: dict[str, float] = {}

            def wait(delay: float) -> bool:
                nonlocal now
                delays.append(delay)
                now = next(times)
                return False

            with patch.object(readiness.time, "monotonic", lambda: now):
                self.assertTrue(
                    readiness._wait_for_home(
                        wait,
                        phases,
                        lambda: None,
                        0,
                        root / "ready",
                        root / "frames",
                        "full",
                        migration if cold else None,
                        sample_ratios=lambda *_: None,
                        has_home_ui=lambda *_: True,
                        has_full_wallpaper=lambda *_: True,
                    )
                )
            self.assertEqual(delays, [0, 0.01, 0.01])
            self.assertEqual(phases["home_ready_ms"], seconds * 1000)


class HostLaunchTests(unittest.TestCase):
    def test_registration_without_import_and_stale_markers(self) -> None:
        for fail in (False, True):
            with self.subTest(fail=fail), TemporaryDirectory() as tmp:
                self.run_batch(Path(tmp), fail)

    def run_batch(self, root: Path, fail: bool) -> None:
        logs = root / "logs"
        logs.mkdir()
        for marker in ("services-ready", "services-failed", "jobs-loaded"):
            (logs / marker).touch()
        script = readiness.build_host_and_parent_batch_script(session_darwin=str(root))
        script = script.replace("/Volumes/SystemRoot/usr/local/libexec/xsim/display/launchctl-context", "/bin/true")
        script = script.replace("/bin/launchctl", "/bin/true")
        imported = root / "imported"
        registered = root / "registered"
        registrar = root / "registrar"
        registrar.write_text(
            '#!/bin/sh\n[ "$1" = register-parent ] && [ "$XSIM_BOOTSTRAP_REGISTRAR_EUID" = 1000 ] && : > "$2"\n'
        )
        registrar.chmod(0o755)

        def launch() -> None:
            result = subprocess.run(
                ["/bin/sh", "-c", script, "_", registrar, registered, "label", "/usr/bin/touch", imported],
                timeout=5,
                check=False,
            )
            self.assertEqual(result.returncode, 0)

        def check_services() -> dict[str, float]:
            self.assertTrue((logs / "jobs-loaded").exists())
            self.assertFalse((logs / "services-ready").exists())
            self.assertFalse(imported.exists())
            if fail:
                raise TimeoutError("Metal unavailable")
            return {"metal-sim-server": 3.0}

        if fail:
            with self.assertRaisesRegex(TimeoutError, "Metal unavailable"):
                readiness.launch_and_wait_for_services(logs, launch, check_services)
        else:
            timings = readiness.launch_and_wait_for_services(logs, launch, check_services)
            self.assertEqual(timings, {"metal-sim-server": 3.0})
        self.assertTrue(registered.is_file())
        self.assertFalse(imported.is_file())

    def test_host_mdns_waits_without_replacing_the_host_socket(self) -> None:
        with TemporaryDirectory() as tmp, patch.dict(os.environ, {"XSIM_HOST_MDNS": "1"}):
            root = Path(tmp)
            for ready, sleeps in ((True, 2), (False, 100)):
                with (
                    patch.object(readiness, "mdns_socket_live", side_effect=[False] * sleeps + [ready]),
                    patch.object(readiness.time, "sleep") as sleep,
                    patch.object(readiness.subprocess, "Popen") as spawn,
                ):
                    self.assertIsNone(readiness.start_mdns_bridge(root, root, Path("/bin/true"), 1))
                    self.assertEqual(sleep.call_count, sleeps)
                    sleep.assert_called_with(0.005)
                    spawn.assert_not_called()

    def test_metal_readiness_only_when_staged(self) -> None:
        for metal in (True, False):
            script = readiness.build_host_and_parent_batch_script(session_darwin="/session", metal=metal)
            self.assertEqual("XSIM_REQUIRE_METAL=1" in script, metal)
            self.assertIn("XSIM_BOOTSTRAP_FAIL_MARKER=/session/logs/services-failed", script)
            self.assertNotIn("ui-config", script)

    def test_stage_host_jobs_sets_keepalive_and_0755_dir(self) -> None:
        import plistlib
        import stat

        with TemporaryDirectory() as tmp:
            jobs = Path(tmp) / "host-jobs"
            readiness.stage_host_jobs(
                jobs,
                "/logs",
                [("sfb-listener", "org.xsim.sfb", "ready", ["A=1"], ["/bin/sfb"])],
            )
            self.assertEqual(stat.S_IMODE(jobs.stat().st_mode), 0o755)
            data = plistlib.loads((jobs / "sfb-listener.plist").read_bytes())
            self.assertTrue(data["KeepAlive"])
            self.assertTrue(data["RunAtLoad"])

    def test_wait_for_host_services_fails_fast_on_sfb_load_error(self) -> None:
        with TemporaryDirectory() as tmp:
            logs = Path(tmp)
            (logs / "sfb-listener.log").write_text(
                "SimFramebuffer presentation listener ready\nApple SFB initialization failed: lib\n"
            )
            with self.assertRaisesRegex(RuntimeError, "Apple SFB initialization failed"):
                readiness.wait_for_host_services_ready(
                    logs_dir=logs,
                    services=[("sfb-listener", "org.xsim.sfb", "presentation listener ready", [], ["/bin/sfb"])],
                    timeout=2.0,
                )

    def test_boot_pace_marker_cleared_when_ls_main_store_appears(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            data = root / "data"
            lsd_dir = data / "var/db/lsd"
            lsd_dir.mkdir(parents=True)
            pace = root / ".boot-splash-pace"
            pace.write_text("1\n")
            marker = root / "home-ready"
            shm = root / "frames.shm"
            migration = root / "com.apple.migration.plist"
            migration.write_text("1\n")
            phases: dict[str, float] = {}
            tick = 0
            now = [100.0]

            def wait(_delay: float) -> bool:
                nonlocal tick
                tick += 1
                if tick == 2:
                    # SystemDataOnly store must not clear the pace marker early.
                    (lsd_dir / "SystemDataOnly-com.apple.LaunchServices-100-v2.csstore").write_bytes(b"x" * 16)
                    self.assertTrue(pace.is_file())
                elif tick == 3:
                    # Empty main store must not clear the pace marker early.
                    (lsd_dir / "com.apple.LaunchServices-100-v2.csstore").write_bytes(b"")
                    self.assertTrue(pace.is_file())
                elif tick == 4:
                    (lsd_dir / "com.apple.LaunchServices-100-v2.csstore").write_bytes(b"x" * 1024)
                elif tick == 5:
                    # Still held during the 3 s post-LS migration wait.
                    now[0] = 102.0
                    self.assertTrue(pace.is_file())
                elif tick == 6:
                    # Cleared once 3 s have elapsed after LS store.
                    now[0] = 103.5
                elif tick == 7:
                    self.assertFalse(pace.exists())
                    marker.write_text("1\n")
                return tick > 8

            with patch.object(readiness.time, "monotonic", side_effect=lambda: now[0]):
                ok = readiness._wait_for_home(
                    wait,
                    phases,
                    lambda: None,
                    100.0,
                    marker,
                    shm,
                    "full",
                    migration,
                    sample_ratios=lambda _p, _c: (0.01, 0.0, 2),
                    pace_marker=pace,
                    ls_data_dir=data,
                )
            self.assertTrue(ok)
            self.assertFalse(pace.exists())
