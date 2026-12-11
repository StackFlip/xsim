"""Offline unit tests for Stage G multi-GPU / multi-device / cross-arch fleet benchmark harness."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import bench_fleet_matrix as bfm  # noqa: E402


class FleetMatrixTests(unittest.TestCase):
    def test_parses_meminfo_and_vulkaninfo_and_builds_truthful_matrix(self) -> None:
        mem = bfm.parse_meminfo_total_mib("MemTotal:       32654328 kB\nMemFree: 100 kB\n")
        self.assertEqual(mem, 31888)

        vk_sample = """
GPU0:
    deviceName = NVIDIA GeForce GTX 1660 Ti
    driverName = nvidia
    deviceUUID = 11112222-3333-4444-5555-666677778888
GPU1:
    deviceName = llvmpipe (LLVM 19.1.1, 256 bits)
    driverName = llvmpipe
    deviceUUID = aaaaaaaabbbbccccddddeeeeeeeeeeee
"""
        gpus = bfm.parse_vulkaninfo_summary(vk_sample)
        self.assertEqual(len(gpus), 2)
        self.assertEqual(gpus[0]["driverName"], "nvidia")

        probe = bfm.HostProbe(
            arch="x86_64",
            cpu_count=12,
            mem_total_mib=31888,
            ksm_run=0,
            udmabuf_rw=True,
            drm_render_nodes=["renderD128"],
            podman_present=True,
            docker_present=True,
            vulkan_devices=gpus,
            codec_libs={"libopenh264.so.7": True},
        )
        report = bfm.build_matrix_report(
            probe,
            viewer_results={"nvidia": {"status": "measured_live", "bench_fps": 310.5}},
            gpud_scaling={
                "lavapipe": {
                    1: {
                        "status": "measured_live",
                        "clients_connected": 1,
                        "clients_requested": 1,
                        "connect_and_ping_ms": 1.2,
                        "gpud_rss_mib": 14.5,
                    }
                }
            },
            serve_bench={
                "http": {
                    "status": "measured_live",
                    "displays_active": 2,
                    "display_ids": [0, 1],
                    "audio_opus_ready": True,
                    "png_status": 200,
                    "png_bytes": 1234,
                    "png_roundtrip_ms": 4.2,
                    "mcp_tools_count": 9,
                    "mcp_roundtrip_ms": 0.9,
                }
            },
        )
        cells = report["matrix"]
        self.assertEqual(len(cells), 12)  # 4 GPUs x (1, 4, 8)
        radv_1 = next(c for c in cells if c["backend"] == "radv" and c["device_count"] == 1)
        self.assertEqual(radv_1["status"], "code_and_unit_qualified_no_local_gpu")
        nv_1 = next(c for c in cells if c["backend"] == "nvidia" and c["device_count"] == 1)
        self.assertEqual(nv_1["status"], "measured_live_host_components")

        md = bfm.render_markdown_report(report)
        self.assertIn("| `radv` | 1 | no | `code_and_unit_qualified_no_local_gpu` |", md)
        self.assertIn("310.50", md)
        self.assertIn("mac_apple_silicon", md)
        self.assertIn("`POST /mcp`", md)

    def test_fleet_lease_flock_prevents_double_acquire_and_live_fleet_requires_confirm(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            json_path, lock_fd = bfm.acquire_fleet_lease(tmp, "DEV-BENCH-1", "bench-harness")
            self.assertTrue(json_path.is_file())
            payload = json.loads(json_path.read_text(encoding="utf-8"))
            self.assertEqual(payload["udid"], "DEV-BENCH-1")
            with self.assertRaises(OSError):
                bfm.acquire_fleet_lease(tmp, "DEV-BENCH-1", "contender")
            bfm.release_fleet_lease(json_path, lock_fd)
            self.assertFalse(json_path.exists())

            with self.assertRaises(SystemExit):
                bfm.main(["--live-fleet"])

    def test_disk_floor_rejects_low_free_space(self) -> None:
        fake_usage = mock.Mock(free=10 * 1024 * 1024 * 1024)
        with (
            mock.patch("runtime.bench_fleet_matrix.shutil.disk_usage", return_value=fake_usage),
            self.assertRaises(RuntimeError),
        ):
            bfm.check_disk_floor([Path("/")])

    def test_parses_drm_vendor_devices_for_nvidia_radv_anv(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            drm = Path(tmp_str)
            for node, vid in (("renderD128", "0x10de\n"), ("renderD129", "0x1002\n"), ("renderD130", "0x8086\n")):
                dev_dir = drm / node / "device"
                dev_dir.mkdir(parents=True)
                (dev_dir / "vendor").write_text(vid, encoding="utf-8")
            parsed = bfm.parse_drm_vendor_devices(drm)
            self.assertEqual([d["driverName"] for d in parsed], ["nvidia", "radv", "anv"])


if __name__ == "__main__":
    unittest.main()
