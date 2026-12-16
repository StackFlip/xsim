"""Offline tests for Home polling during warm and unmigrated boots."""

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
