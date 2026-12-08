"""Offline unit tests and zero-lab-path audit for StackFlip XSim runtime tooling."""

from __future__ import annotations

import hashlib
import json
import plistlib
import struct
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import boot_session, common, frame_receiver, in_container_boot, prepare_runtime  # noqa: E402

BANNED_HOST_TOKENS = (
    "/home/" + "sal",
    "/mnt/" + "DATA",
    "xsim-" + "linux",
)


def _make_trampoline_macho(tramp_uuid: bytes) -> bytes:
    """Construct minimal valid x86_64 Mach-O containing LC_UUID + __TEXT LC_SEGMENT_64 at 0x100000000."""
    # File offsets: 0..4096 headers, 4096..12288 mapped at 0x100000000..0x100002000
    text_seg = struct.pack(
        "<II16s4Q4I",
        0x19,  # LC_SEGMENT_64
        72,
        b"__TEXT".ljust(16, b"\x00"),
        0x100000000,
        0x3000,
        0,
        0x3000,
        5,
        5,
        0,
        0,
    )
    uuid_cmd = struct.pack("<II", 0x1B, 24) + tramp_uuid
    cmds = text_seg + uuid_cmd
    hdr = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 2, 2, len(cmds), 0, 0)
    buf = bytearray(0x3000)
    buf[: len(hdr)] = hdr
    buf[len(hdr) : len(hdr) + len(cmds)] = cmds
    buf[0x169A : 0x169A + 8] = prepare_runtime.EXPECTED_TRAMPOLINE_SPECIAL_BYTES
    buf[0x16EA : 0x16EA + 8] = prepare_runtime.EXPECTED_TRAMPOLINE_SPAWN_BYTES
    return bytes(buf)


def _make_test_catalog(src_dir: Path) -> tuple[str, str]:
    slot5 = struct.pack(">II", prepare_runtime.SLOT5_MAGIC, 16) + b"slot5abc"
    ent_body = slot5
    stub_sha = "1" * 64
    ent_bytes = prepare_runtime.ENTITLEMENTS_MAGIC + stub_sha.encode("ascii") + b"\n" + ent_body
    off = len(prepare_runtime.ENTITLEMENTS_MAGIC) + 65
    ent_sha = hashlib.sha256(ent_bytes).hexdigest()
    slot5_sha = hashlib.sha256(slot5).hexdigest()
    fields = [
        "a" * 64,
        "b" * 64,
        "4096",
        "0",
        "4096",
        "2048",
        "c" * 40,
        "com.example.App",
        "-",
        "d" * 64,
        "e" * 64,
        "f" * 64,
        str(off),
        str(len(slot5)),
        slot5_sha,
        "0",
        "0",
        "-",
        "0",
        "0",
        "-",
        "0",
        "0",
        "-",
    ]
    tsv = f"XSIM_CATALOG_V2\t{stub_sha}\t{ent_sha}\n" + "\t".join(fields) + "\n"
    (src_dir / "entitlements.bin").write_bytes(ent_bytes)
    (src_dir / "server.v2.tsv").write_text(tsv)
    return hashlib.sha256(tsv.encode()).hexdigest(), ent_sha


class RuntimeUnitTests(unittest.TestCase):
    """Offline tests covering preparation, frame protocol, boot staging, and hygiene."""

    def test_macho_trampoline_and_platform_rewrite(self) -> None:
        raw_uuid = bytes(range(16))
        tramp = _make_trampoline_macho(raw_uuid)
        macros, meta = prepare_runtime.extract_trampoline_macros(tramp)
        self.assertEqual(meta["x86_uuid"], raw_uuid.hex())
        self.assertEqual(len(macros), 3)
        self.assertIn("XSIM_TRAMPOLINE_UUID=", macros[0])

        # Fat Mach-O wrapper around same slice
        fat = struct.pack(">II5I", 0xCAFEBABE, 1, 0x01000007, 3, 4096, len(tramp), 12)
        fat_blob = fat.ljust(4096, b"\x00") + tramp
        macros_fat, _ = prepare_runtime.extract_trampoline_macros(fat_blob)
        self.assertEqual(macros_fat, macros)

        # Mutated callsite fails fast
        bad = bytearray(tramp)
        bad[0x16EA] ^= 0xFF
        with self.assertRaises(ValueError):
            prepare_runtime.extract_trampoline_macros(bytes(bad))

        with tempfile.TemporaryDirectory() as tmp:
            dylib = Path(tmp) / "lib.dylib"
            lc = struct.pack("<6I", 0x32, 24, 1, 0x0B0000, 0x0B0000, 0)
            hdr = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 6, 1, len(lc), 0, 0)
            dylib.write_bytes(hdr + lc + b"\x00" * 32)
            common.set_macho_platform(dylib, 7)
            cmd, sz, plat, minos, sdk, _ = struct.unpack_from("<6I", dylib.read_bytes(), 32)
            self.assertEqual((cmd, sz, plat, minos, sdk), (0x32, 24, 7, 0x0D0000, 0x0D0000))

    def test_tbd_generation_and_catalog_v2_verification(self) -> None:
        sample = (
            "Exports trie:\n"
            "0x00001000  ___init_libsystem_sim_kernel\n"
            "0x00001100  _objc_msgSend_shim\n"
            "0x00001100  _objc_msgSend_shim\n"
        )
        tbd, names = prepare_runtime.build_sim_kernel_tbd(
            sample, "/Volumes/SystemRoot/ios-mount/usr/lib/system/libsystem_sim_kernel.dylib"
        )
        self.assertEqual(names, ["___init_libsystem_sim_kernel", "_objc_msgSend_shim"])
        self.assertIn("tbd-version: 4", tbd)

        with self.assertRaises(ValueError):
            prepare_runtime.build_sim_kernel_tbd("0x100 _other\n", "/a")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cat_in = root / "in"
            cat_out = root / "out"
            cat_in.mkdir()
            cat_sha, ent_sha = _make_test_catalog(cat_in)
            res = prepare_runtime.verify_and_install_catalog_v2(cat_in, cat_out)
            self.assertEqual(res["catalog_sha256"], cat_sha)
            self.assertEqual(res["entitlements_sha256"], ent_sha)
            self.assertEqual(res["record_count"], 1)
            self.assertEqual((cat_out / "server.v2.tsv").stat().st_mode & 0o777, 0o444)

            # Corrupt entitlements rejects cleanly
            (cat_in / "entitlements.bin").write_bytes(b"corrupt")
            with self.assertRaises(ValueError):
                prepare_runtime.verify_and_install_catalog_v2(cat_in, root / "bad_out")
            prepare_runtime.make_tree_writable_for_replace(cat_out)

    def test_build_overlay_structure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "RuntimeRoot"
            (rr / "Applications/SpringBoard.app").mkdir(parents=True)
            (rr / "System/Library").mkdir(parents=True)
            (rr / "usr/bin").mkdir(parents=True)
            (rr / "usr/lib/system/host").mkdir(parents=True)
            (rr / "usr/lib/system/libsystem_sim_kernel.dylib").write_bytes(b"orig")
            (rr / "usr/lib/system/libsystem_c.dylib").write_bytes(b"libc")

            sim_sys = root / "sim-system"
            sim_sys.mkdir()
            for name in prepare_runtime.SIM_SYSTEM_LIBS:
                (sim_sys / name).write_bytes(name.encode())

            bridges = root / "bridges"
            bridges.mkdir()
            (bridges / "libsystem_sim_kernel.dylib").write_bytes(b"bridge-sim-kernel")

            overlay = root / "overlay"
            info = prepare_runtime.build_overlay(
                runtime_root=rr,
                sim_system_dir=sim_sys,
                bridges_dir=bridges,
                overlay_dir=overlay,
            )
            self.assertTrue((overlay / "Applications").is_dir())
            self.assertFalse((overlay / "Applications").is_symlink())
            self.assertEqual(list((overlay / "Applications").iterdir()), [])
            self.assertEqual(
                (overlay / "usr/lib/system/host").readlink().as_posix(),
                "/Volumes/SystemRoot/ios-mount/usr/lib/system/host",
            )
            self.assertEqual(
                (overlay / "usr/lib/system/libsystem_c.dylib").readlink().as_posix(),
                "/Volumes/SystemRoot/ios-mount/usr/lib/system/libsystem_c.dylib",
            )
            self.assertFalse((overlay / "usr/lib/system/libsystem_sim_kernel.dylib").is_symlink())
            self.assertEqual(
                (overlay / "usr/lib/system/libsystem_sim_kernel.dylib").read_bytes(),
                b"bridge-sim-kernel",
            )
            sys_overrides = info["system_overrides"]
            assert isinstance(sys_overrides, dict)
            self.assertIn("libxsim_kernel.dylib", sys_overrides)

    def test_frame_receiver_classification_png_and_indigo(self) -> None:
        w, h, bpr = 32, 32, 32 * 4 + 16
        hdr_bytes = struct.pack(
            frame_receiver.XSIM_FRAME_HEADER_FMT,
            frame_receiver.XSIM_FRAME_MAGIC,
            frame_receiver.XSIM_FRAME_VERSION,
            frame_receiver.XSIM_FRAME_HEADER_SIZE,
            0,
            7,
            w,
            h,
            bpr,
            frame_receiver.XSIM_FRAME_BGRA,
            bpr * h,
        )
        hdr = frame_receiver.FrameHeader.unpack(hdr_bytes)
        self.assertEqual((hdr.sequence, hdr.width, hdr.height), (7, 32, 32))

        black = bytearray(bpr * h)
        self.assertEqual(
            frame_receiver.analyze_frame_pixels(
                black, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2
            ).classification,
            "black",
        )

        # Monochrome white logo on black
        logo = bytearray(black)
        for y in range(8, 24):
            for x in range(8, 24):
                off = y * bpr + x * 4
                logo[off : off + 4] = b"\xfa\xfa\xfa\xff"
        self.assertEqual(
            frame_receiver.analyze_frame_pixels(
                logo, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2
            ).classification,
            "boot_logo",
        )

        # Colorful Home Screen UI
        home = bytearray(black)
        for y in range(h):
            for x in range(w):
                off = y * bpr + x * 4
                home[off : off + 4] = bytes([(x * 8) & 0xFF, (y * 8) & 0xFF, 220, 255])  # BGRA -> red-heavy colorful
        metrics = frame_receiver.analyze_frame_pixels(home, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2)
        self.assertEqual(metrics.classification, "home_or_ui")

        png = frame_receiver.encode_png(bytes(home), w, h, bpr, frame_receiver.XSIM_FRAME_BGRA)
        self.assertTrue(png.startswith(b"\x89PNG\r\n\x1a\n"))
        # Verify IHDR width/height and un-swizzled first pixel RGB = (220, 0, 0)
        self.assertEqual(struct.unpack_from(">II", png, 16), (w, h))
        idat_pos = png.index(b"IDAT")
        idat_len = struct.unpack_from(">I", png, idat_pos - 4)[0]
        raw_scan = zlib.decompress(png[idat_pos + 4 : idat_pos + 4 + idat_len])
        self.assertEqual(raw_scan[0], 0)
        self.assertEqual(list(raw_scan[1:5]), [220, 0, 0, 255])

        pkt = frame_receiver.encode_input_packet(
            event_type=frame_receiver.XSIM_INPUT_BUTTON,
            sequence=1,
            code=frame_receiver.XSIM_BUTTON_HOME,
            state=frame_receiver.XSIM_INPUT_DOWN,
        )
        self.assertEqual(len(pkt), 48)
        magic, ver, sz, etype, seq, _, _, code, st = struct.unpack(frame_receiver.XSIM_INPUT_FMT, pkt)
        self.assertEqual((magic, ver, sz, etype, seq, code, st), (0x494D5358, 1, 48, 3, 1, 0, 1))

    def test_stage_boot_configurations_and_oci_command(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "prepared/RuntimeRoot"
            daemons = rr / "System/Library/LaunchDaemons"
            angels = rr / "System/Library/LaunchAngels"
            daemons.mkdir(parents=True)
            angels.mkdir(parents=True)

            base_symlinks = (
                *in_container_boot.REWRITTEN_BASE_JOBS,
                *in_container_boot.CORE_SYMLINK_JOBS,
                *in_container_boot.DEFERRED_SYMLINK_JOBS,
            )
            for label in base_symlinks:
                (daemons / f"{label}.plist").write_bytes(
                    plistlib.dumps({"Label": label, "Program": f"/usr/libexec/{label}"})
                )
            for label in in_container_boot.UI_JOBS:
                parent_dir = angels if label == "com.apple.SpringBoard" else daemons
                (parent_dir / f"{label}.plist").write_bytes(
                    plistlib.dumps({"Label": label, "ProgramArguments": [f"/usr/libexec/{label}"]})
                )

            cs = root / "coresim"
            dt_res = (
                cs
                / "Library/Developer/CoreSimulator/Profiles/DeviceTypes"
                / "iPhone 17e.simdevicetype/Contents/Resources"
            )
            dt_res.mkdir(parents=True)
            profile_path = dt_res / "profile.plist"
            profile_path.write_bytes(
                plistlib.dumps(
                    {
                        "name": "iPhone 17e",
                        "mainScreenWidth": 1170,
                        "mainScreenHeight": 2532,
                        "mainScreenScale": 3,
                        "modelIdentifier": "iPhone18,5",
                    }
                )
            )

            overlay = root / "prepared/overlay"
            overlay.mkdir(parents=True)
            manifest = {
                "runtime_root": str(rr),
                "runtime_version": "26.5",
                "runtime_build": "23F77",
                "coresim": {
                    "coresim_root": str(cs),
                    "coresimulator_version": "1051.55",
                    "device_profile_rel": str(profile_path.relative_to(cs)),
                    "device_type_name": "iPhone 17e",
                },
                "dyld_cache": {"path": str(root / "dyld-cache")},
                "catalog": {"catalog_sha256": "a" * 64, "entitlements_sha256": "b" * 64},
                "overlay": {"overlay_dir": str(overlay)},
            }
            (root / "prepared/prepared-manifest.json").write_text(json.dumps(manifest))

            sess_fast = root / "sess-fast"
            sess_fast.mkdir()
            staged = in_container_boot.stage_boot_configurations(
                session_dir=sess_fast,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="fast",
                dyld_cache_darwin="/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
                debug_logs=False,
            )
            deferred = staged["deferred_jobs"]
            assert isinstance(deferred, list)
            self.assertEqual(len(deferred), 4)
            bp = plistlib.loads((sess_fast / "config/launchd_bootstrap.plist").read_bytes())
            self.assertEqual(bp["Bootstrap"]["Self"]["XSIM_RUNTIME_HOST_INIT"], "0")
            self.assertNotIn("XSIM_RUNTIME_HOST_INIT", bp["Bootstrap"]["Child"])
            self.assertEqual(
                bp["Bootstrap"]["Child"]["DYLD_SHARED_CACHE_DIR"],
                "/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
            )
            self.assertEqual(bp["Bootstrap"]["Child"]["DYLD_SHARED_REGION"], "use")
            sb = plistlib.loads((sess_fast / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            self.assertEqual(sb["EnvironmentVariables"]["XSIM_RUNTIME_HOST_INIT"], "1")
            self.assertEqual(sb["EnvironmentVariables"]["OS_ACTIVITY_MODE"], "off")
            self.assertEqual(bp["Bootstrap"]["Child"]["OS_ACTIVITY_MODE"], "off")
            self.assertTrue((sess_fast / "deferred-config/jobs/com.apple.chronod.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.chronod.plist").exists())

            sess_full = root / "sess-full"
            sess_full.mkdir()
            in_container_boot.stage_boot_configurations(
                session_dir=sess_full,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=True,
            )
            bp_full = plistlib.loads((sess_full / "config/launchd_bootstrap.plist").read_bytes())
            self.assertNotIn("DYLD_SHARED_REGION", bp_full["Bootstrap"]["Child"])
            self.assertNotIn("OS_ACTIVITY_MODE", bp_full["Bootstrap"]["Child"])
            self.assertTrue((sess_full / "config/jobs/com.apple.chronod.plist").is_symlink())

            self.assertEqual(boot_session.sanitize_power_owner("Xsim_Boot.01"), "xsim-boot-01")
            self.assertEqual(boot_session.sanitize_power_owner("___"), "xsim")
            self.assertEqual(len(boot_session.sanitize_power_owner("a" * 50)), 32)
            parsed = boot_session.parse_args(
                [
                    "--prepared-dir",
                    str(root / "prepared"),
                    "--session-dir",
                    str(sess_fast),
                    "--out-dir",
                    str(root / "out"),
                    "--standby-timeout-ms",
                    "2500",
                ]
            )
            self.assertEqual(parsed.standby_timeout_ms, 2500.0)

            # Test OCI command generation on both engines
            for engine in ("podman", "docker"):
                argv = boot_session.build_session_container_argv(
                    engine=engine,
                    image=common.DEFAULT_IMAGE,
                    session_id="test-boot",
                    prepared_dir=root / "prepared",
                    session_dir=sess_fast,
                    socket_dir=root / "sock",
                )
                self.assertEqual(argv[0], engine)
                self.assertNotIn("--privileged", argv)
                self.assertFalse(any("/dev/dri" in tok or "nvidia" in tok for tok in argv))
                self.assertTrue(any("XSIM_CATALOG_PATH=" in tok for tok in argv))
                self.assertIn(f"XSIM_IOKIT_POWER_BRIDGE={common.CONTAINER_SOCKET_MOUNT}/power.sock", argv)
                sock_suffix = ":rw,Z" if engine == "podman" else ":rw"
                self.assertTrue(any(tok.endswith(f":{common.CONTAINER_SOCKET_MOUNT}{sock_suffix}") for tok in argv))

    def test_zero_lab_paths_across_repo_code(self) -> None:
        for rel_dir in ("oci", "runtime", "crates"):
            base = REPO_ROOT / rel_dir
            for path in base.rglob("*"):
                if not path.is_file() or path.suffix not in {".py", ".rs", ".toml", ".Containerfile", ""}:
                    continue
                if path.name == "test_runtime.py" or path.name == "test_build_runtime_image.py":
                    continue
                content = path.read_text(encoding="utf-8", errors="ignore")
                for token in BANNED_HOST_TOKENS:
                    self.assertNotIn(
                        token,
                        content,
                        f"banned lab token {token!r} found in {path.relative_to(REPO_ROOT)}",
                    )


if __name__ == "__main__":
    unittest.main()
