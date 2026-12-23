"""Offline unit tests for StackFlip XSim OCI build helpers and hygiene rules."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

OCI_DIR = Path(__file__).resolve().parent
if str(OCI_DIR) not in sys.path:
    sys.path.insert(0, str(OCI_DIR))

import build_adapters  # noqa: E402
import build_runtime_image as oci_build  # noqa: E402

BANNED_HOST_TOKENS = (
    "/home/" + "sal",
    "/mnt/" + "DATA",
    "xsim-" + "linux",
)

STAGED_ELFS = (
    "apfs-fuse",
    "darling-rootfs/usr/bin/darling",
    "darling-rootfs/usr/bin/darlingserver",
    "darling-rootfs/usr/libexec/darling/bin/mldr",
    "darling-rootfs/usr/libexec/darling/usr/libexec/darling/mldr",
    "xsim-adapters/networking/xsim_mdns_bridge",
)
ADAPTER_EXECUTABLES = (
    "networking/xsim_configd_host",
    "networking/xsim_mdns_bridge",
    "helpers/bootstrap",
    "display/iosurface-remote-server",
    "display/sfb-listener",
    "display/indigo-input-bridge",
    "display/launchctl-context",
    "display/metal-sim-server",
)
ADAPTER_DYLIBS = (
    "display/test.dylib",
    "sim-bridge/test.dylib",
    "sim-system/test.dylib",
    "dyld-cache-tools/test.dylib",
    "dyld-cache-tools/stub-host-libs/test.dylib",
)


def write_fixture(path: Path, data: bytes = b"x") -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(0o644)


def elf_header(machine: int, elf_class: int = 2, byte_order: int = 1) -> bytes:
    return b"\x7fELF" + bytes((elf_class, byte_order)) + bytes(12) + machine.to_bytes(2, "little") + bytes(44)


def write_appctl(path: Path, **_kwargs: object) -> dict[str, object]:
    write_fixture(path, b"appctl")
    return {}


def make_context(context: Path, machine: int) -> None:
    for name in (*ADAPTER_EXECUTABLES, *ADAPTER_DYLIBS):
        write_fixture(context / "xsim-adapters" / name)
    for name in STAGED_ELFS:
        write_fixture(context / name, elf_header(machine))


class RuntimeStagingTests(unittest.TestCase):
    def setUp(self) -> None:
        self.context = Path(self.enterContext(tempfile.TemporaryDirectory())) / "context"
        self.rootfs = self.context / "darling-rootfs"
        self.darling = self.rootfs / "usr/libexec/darling"
        self.enterContext(patch.object(oci_build.prepare_runtime, "compile_appctl_bridge", side_effect=write_appctl))
        self.enterContext(patch.object(oci_build.prepare_runtime, "resolve_ios_sim_sdk", return_value=self.context))

    def test_prune_darling_rootfs(self) -> None:
        removed = (
            "usr/share/man/page",
            "usr/share/doc/readme",
            "usr/share/info/text",
            "Library/Documentation/doc",
            "usr/share/dict/words",
            "usr/share/file/magic.mgc",
            "Applications/Chess.app/Chess",
            "usr/bin/dig",
            "bin/zsh",
            "usr/share/zsh/completion",
            "usr/bin/groff",
            "usr/share/groff/data",
            "usr/include/lzma.h",
            "usr/share/foo.a",
            "System/Library/LaunchDaemons/com.apple.mDNSResponder.plist",
            "usr/sbin/mDNSResponder",
        )
        kept = (
            "usr/share/icu/icudt78l.dat",
            "usr/share/icu/data.a",
            "usr/lib/system/libsystem_kernel.dylib",
            "usr/lib/keep.a",
            "usr/lib/keep.h",
            "System/Library/Frameworks/Foundation.framework/Headers/Foundation.h",
            "usr/include/libfoo.dylib",
            "bin/sh",
            "bin/launchctl",
            "System/Library/LaunchDaemons/com.apple.notifyd.plist",
            "usr/bin/env",
        )
        for name in (*removed, *kept):
            write_fixture(self.darling / name)
        link = self.darling / "usr/bin/host"
        link.symlink_to("env")
        broken = self.darling / "usr/bin/nsupdate"
        broken.symlink_to("gone")
        (self.darling / "usr/share/doc/readme").chmod(0o444)
        (self.darling / "usr/share/doc").chmod(0o555)
        (self.darling / "usr/include").chmod(0o555)
        receipt = oci_build.prune_darling_rootfs(self.rootfs)
        self.assertEqual(receipt["schema_version"], 1)
        self.assertIs(receipt["protected_checks_passed"], True)
        self.assertEqual(receipt["removed_files"], len(removed) + 2)
        self.assertEqual(receipt["removed_dirs"], 10)
        self.assertEqual(receipt["removed_bytes"], len(removed) + len("env") + len("gone"))
        targets = receipt["removed_targets"]
        assert isinstance(targets, list)
        self.assertIn("Applications", targets)
        self.assertFalse(link.is_symlink())
        self.assertFalse(broken.is_symlink())
        for name in (*removed, "Applications", "usr/share/man", "usr/share/doc"):
            self.assertFalse((self.darling / name).exists(), name)
        for name in kept:
            self.assertEqual((self.darling / name).read_bytes(), b"x")
        self.assertEqual(stat.S_IMODE((self.darling / "usr/include").stat().st_mode), 0o555)

    def test_pruning_checks_all_candidates_before_removing_anything(self) -> None:
        ordinary = self.darling / "usr/share/doc/ordinary"
        write_fixture(ordinary)
        for name in ("Applications/Bad.app/foo.dylib", "usr/share/man/Bad.framework/Headers/foo.h"):
            with self.subTest(name=name):
                protected = self.darling / name
                write_fixture(protected)
                with self.assertRaisesRegex(RuntimeError, "protected"):
                    oci_build.prune_darling_rootfs(self.rootfs)
                self.assertTrue(protected.is_file())
                self.assertTrue(ordinary.is_file())
                protected.unlink()

    def test_pruning_never_follows_directory_symlinks(self) -> None:
        outside = self.context / "outside"
        write_fixture(outside / "bin/dig")
        write_fixture(outside / "file.h")
        self.darling.mkdir(parents=True)
        (self.darling / "usr").symlink_to(outside)
        (self.darling / "Applications").symlink_to(outside)
        oci_build.prune_darling_rootfs(self.rootfs)
        self.assertFalse((self.darling / "Applications").is_symlink())
        self.assertTrue((self.darling / "usr").is_symlink())
        self.assertTrue((outside / "bin/dig").exists())
        self.assertTrue((outside / "file.h").exists())

    def test_elf_architecture_and_encoding(self) -> None:
        for arch, machine, other, fmt in (
            ("x86_64", 62, "arm64", "elf_x86_64"),
            ("arm64", 183, "x86_64", "elf_aarch64"),
        ):
            make_context(self.context, machine)
            spec = build_adapters.ARCH_SPECS[arch]
            machines = oci_build.validate_staged_elf_arches(self.context, arch)
            self.assertEqual(machines, dict.fromkeys(STAGED_ELFS, machine))
            binary = self.context / STAGED_ELFS[-1]
            self.assertEqual(build_adapters.inspect_built_artifact(binary, spec)["format"], fmt)
            with self.assertRaisesRegex(RuntimeError, f"e_machine={machine}"):
                build_adapters.inspect_built_artifact(binary, build_adapters.ARCH_SPECS[other])
            with self.assertRaisesRegex(RuntimeError, f"e_machine={machine}"):
                oci_build.validate_staged_elf_arches(self.context, other)
            for bad in (elf_header(machine, 1), elf_header(machine, 2, 2), b"\x7fELF"):
                binary.write_bytes(bad)
                with self.assertRaisesRegex(RuntimeError, "little-endian"):
                    oci_build.validate_staged_elf_arches(self.context, arch)
                with self.assertRaisesRegex(RuntimeError, "little-endian"):
                    build_adapters.inspect_built_artifact(binary, spec)

    def test_stage_runtime_context_validates_before_prune_and_is_repeatable(self) -> None:
        make_context(self.context, 62)
        header = self.darling / "usr/include/foo.h"
        write_fixture(header)
        with self.assertRaisesRegex(RuntimeError, "e_machine"):
            oci_build.stage_runtime_context(self.context, "arm64")
        self.assertTrue(header.is_file())
        adapters = self.context / "xsim-adapters"
        target = adapters / "untouched"
        write_fixture(target)
        (adapters / "sim-system/link.dylib").symlink_to("../untouched")
        machines = dict.fromkeys(STAGED_ELFS, 62)
        for iteration in range(2):
            result = oci_build.stage_runtime_context(self.context, "x86_64")
            self.assertEqual(result["elf_machines"], machines)
            prune = result["darling_rootfs_prune"]
            assert isinstance(prune, dict)
            self.assertEqual(prune["removed_files"], 1 - iteration)
            machines["darling"] = machines.pop("darling-rootfs/usr/bin/darling", 62)
            self.assertFalse(header.exists())
            self.assertFalse((self.rootfs / "usr/bin/darling").exists())
            self.assertEqual((self.context / "darling").read_bytes(), elf_header(62))
            for name in ("darling", "apfs-fuse"):
                self.assertEqual(stat.S_IMODE((self.context / name).stat().st_mode), 0o755)
            for name in ADAPTER_EXECUTABLES:
                self.assertEqual(stat.S_IMODE((adapters / name).stat().st_mode), 0o755)
            for name in ADAPTER_DYLIBS:
                self.assertEqual(stat.S_IMODE((adapters / name).stat().st_mode), 0o555)
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o644)
            self.assertEqual(stat.S_IMODE((self.darling / "private/var/tmp").stat().st_mode), 0o1777)
            voices = "System/Library/PrivateFrameworks/TextToSpeechMauiSupport.framework"
            self.assertEqual(
                os.readlink(self.darling / voices),
                f"/Volumes/SystemRoot/var/lib/xsim/overlay/{voices}",
            )

    def test_a_real_host_framework_is_not_replaced(self) -> None:
        make_context(self.context, 62)
        write_fixture(self.darling / "System/Library/PrivateFrameworks/TextToSpeechMauiSupport.framework/Info.plist")
        with self.assertRaises(FileExistsError):
            oci_build.stage_runtime_context(self.context, "x86_64")

    def test_staging_rejects_redirected_private_tmp(self) -> None:
        make_context(self.context, 62)
        outside = self.context / "outside"
        outside.mkdir(mode=0o700)
        private = self.darling / "private"
        private.mkdir()
        (private / "var").symlink_to(outside)
        with self.assertRaisesRegex(RuntimeError, "symlink"):
            oci_build.stage_runtime_context(self.context, "x86_64")
        self.assertFalse((outside / "tmp").exists())

    def test_main_stages_before_build_and_records_receipt(self) -> None:
        make_context(self.context, 183)
        write_fixture(self.darling / "usr/share/doc/README")
        write_fixture(self.context / "xsim-adapters/adapters-manifest.json", b'{"artifact_count": 9}')
        build = self.context.parent
        archive = build / "image.tar"
        argv = [
            "--forks-dir",
            str(build),
            "--skip-fork-check",
            "--build-dir",
            str(build),
            "--arch",
            "arm64",
            "--export-oci-archive",
            str(archive),
            "--compression",
            "zstd",
            "--verify-image",
        ]

        def check_staged_context(**_kwargs: object) -> str:
            self.assertTrue((self.context / "darling").is_file())
            self.assertFalse((self.darling / "usr/share/doc").exists())
            return "image-id"

        with (
            patch.object(oci_build, "check_disk_floor"),
            patch.object(oci_build, "ensure_builder_image") as builder,
            patch.object(oci_build, "build_staged_artifacts") as artifacts,
            patch.object(oci_build, "build_runtime_image", side_effect=check_staged_context) as runtime,
            patch.object(oci_build, "verify_runtime_image_contract") as verify,
            patch.object(oci_build, "export_oci_archive", return_value="digest") as export,
            patch("builtins.print"),
        ):
            self.assertEqual(oci_build.main(argv), 0)
        for call in (builder, artifacts, runtime):
            self.assertEqual(call.call_args.kwargs["arch"], "arm64")
        verify.assert_called_once_with("podman", oci_build.DEFAULT_RUNTIME_TAG, "arm64")
        export.assert_called_once_with("podman", oci_build.DEFAULT_RUNTIME_TAG, archive, compression="zstd")
        receipt = json.loads((build / "oci-build-receipt.json").read_text())
        self.assertEqual(receipt["darling_rootfs_prune"]["removed_files"], 1)
        self.assertEqual(receipt["staged_elf_machines"], dict.fromkeys(STAGED_ELFS, 183))
        self.assertEqual(receipt["export_oci_compression"], "zstd")

    def test_export_oci_archive_commands(self) -> None:
        archive = self.context / "runtime.tar"
        tag = "localhost/test:runtime"
        for compression, expected in (
            ("gzip", ["podman", "save", "--format", "oci-archive", "-o", str(archive), tag]),
            (
                "zstd",
                [
                    "podman",
                    "push",
                    "--compression-format",
                    "zstd",
                    "--force-compression",
                    tag,
                    f"oci-archive:{archive}:{tag}",
                ],
            ),
        ):
            with patch.object(oci_build, "run_checked", side_effect=lambda _: archive.write_bytes(b"image")) as run:
                digest = oci_build.export_oci_archive("podman", tag, archive, compression)
            run.assert_called_once_with(expected)
            self.assertEqual(digest, oci_build.sha256_file(archive))
        with self.assertRaises(ValueError):
            oci_build.export_oci_archive("docker", tag, archive, "zstd")
        self.assertTrue(archive.exists())


class BuildRuntimeImageTests(unittest.TestCase):
    """Offline tests for OCI configuration, pins, disk checks, and hygiene."""

    def test_arch_build_arguments(self) -> None:
        for arch, target in (("x86_64", "amd64"), ("arm64", "arm64")):
            with patch.object(subprocess, "run") as inspect, patch.object(oci_build, "run_checked") as run:
                inspect.return_value.returncode = 1
                oci_build.ensure_builder_image("podman", "builder", OCI_DIR / "Builder.Containerfile", arch=arch)
                oci_build.build_runtime_image(
                    engine="podman",
                    runtime_file=OCI_DIR / "Runtime.Containerfile",
                    runtime_tag="runtime",
                    context_dir=OCI_DIR,
                    arch=arch,
                )
            for call in run.call_args_list[:2]:
                cmd = call.args[0]
                self.assertEqual(cmd[cmd.index("--build-arg") + 1], f"TARGETARCH={target}")

    def test_image_contract_uses_one_shell_probe(self) -> None:
        with patch.object(oci_build, "run_checked") as run:
            oci_build.verify_runtime_image_contract("docker", "runtime")
        run.assert_called_once()
        cmd = run.call_args.args[0]
        self.assertEqual(cmd[:-1], ["docker", "run", "--rm", "--entrypoint", "/bin/sh", "runtime", "-c"])
        subprocess.run(["/bin/sh", "-n", "-c", cmd[-1]], check=True)

    @unittest.skipUnless(os.environ.get("XSIM_VERIFY_OCI_IMAGE"), "XSIM_VERIFY_OCI_IMAGE is unset")
    def test_live_image_contract(self) -> None:
        oci_build.verify_runtime_image_contract("podman", os.environ["XSIM_VERIFY_OCI_IMAGE"])

    def test_default_disk_floor_is_20_gib(self) -> None:
        self.assertEqual(oci_build.DEFAULT_MIN_FREE_GIB, 20)
        args = oci_build.parse_args(["--forks-dir", "/tmp/f", "--build-dir", "/tmp/b"])
        self.assertEqual(args.min_free_gib, 20)
        self.assertEqual(args.engine, "podman")
        self.assertEqual(args.compression, "gzip")
        self.assertFalse(args.verify_image)

    def test_standalone_worker_imports(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            context = Path(tmp)
            with (
                patch.object(oci_build.prepare_runtime, "compile_appctl_bridge", side_effect=write_appctl),
                patch.object(oci_build.prepare_runtime, "resolve_ios_sim_sdk", return_value=context),
            ):
                oci_build.stage_preparation(context)
            self.assertEqual((context / "preparation/prebuilt/xsim-appctl").read_bytes(), b"appctl")
            worker = context / "preparation/runtime/prepare_worker.py"
            subprocess.run(
                [sys.executable, "-I", "-B", str(worker), "--help"], cwd=tmp, check=True, capture_output=True
            )
            self.assertTrue((context / "preparation/adapters/kernel/sim_kernel_init.c").is_file())
            self.assertFalse((context / "preparation/runtime/boot_session.py").exists())
            for source in ("__init__.py", "signature_catalog.py", "validator.py"):
                self.assertTrue((context / "preparation/xsim_catalog" / source).is_file())

    def test_image_without_appctl_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with (
                patch.object(oci_build.prepare_runtime, "resolve_ios_sim_sdk", return_value=None),
                patch.object(oci_build, "ensure_builder_image") as builder,
            ):
                with self.assertRaisesRegex(FileNotFoundError, "XSIM_IOS_SDK"):
                    oci_build.stage_preparation(Path(tmp))
                # The build fails before the long compile, not after it.
                with self.assertRaisesRegex(FileNotFoundError, "XSIM_IOS_SDK"):
                    oci_build.main(["--forks-dir", tmp, "--build-dir", tmp, "--skip-fork-check", "--min-free-gib", "0"])
            builder.assert_not_called()
        self.assertIn("/opt/xsim/prebuilt/xsim-appctl", oci_build.RUNTIME_IMAGE_PROBE)

    def test_runtime_containerfile_contract(self) -> None:
        runtime = (OCI_DIR / "Runtime.Containerfile").read_text()
        lines = runtime.replace("\\\n", " ").splitlines()
        runs = [line for line in lines if line.startswith("RUN ")]
        copies = [line for line in lines if line.startswith("COPY ")]
        self.assertEqual(len(runs), 1)
        self.assertLess(lines.index(runs[0]), lines.index(copies[0]))
        self.assertEqual(runtime.count("apt-get install"), 1)
        packages = runs[0].split("apt-get install -y --no-install-recommends")[1].split(";")[0].split()
        self.assertCountEqual(
            packages,
            [
                "python3",
                "python3-cryptography",
                "clang-19",
                "llvm-19",
                "lld-19",
                "fuse3",
                "libfuse3-3",
                "libbz2-1.0",
                "libstdc++6",
                "libxml2",
                "ca-certificates",
                "libssl3t64",
                "tzdata",
            ],
        )
        for banned in [
            "libc6-i386",
            "libavcodec60",
            "libavformat60",
            "libavutil58",
            "libswresample4",
            "libpulse0",
            "libfontconfig1",
            "libfreetype6",
            "libglib2.0-0t64",
            "libfuse2t64",
            "libudev1",
            "libicu74",
            "procps",
            "ldconfig",
        ]:
            self.assertNotIn(banned, runtime)
        self.assertEqual(
            copies,
            [
                "COPY --chown=0:0 darling-rootfs/ /",
                "COPY --chown=0:0 --chmod=4755 darling /usr/bin/darling",
                "COPY --chown=0:0 apfs-fuse /usr/local/bin/apfs-fuse",
                "COPY --chown=0:0 xsim-adapters/ /usr/local/libexec/xsim/",
                "COPY --chown=0:0 preparation/ /opt/xsim/",
            ],
        )
        self.assertIn("find /usr/lib/python* -depth -type d -name __pycache__ -exec rm -rf {} +", runtime)
        builder = (OCI_DIR / "Builder.Containerfile").read_text()
        for recipe in (runtime, builder):
            self.assertIn('[ -z "${TARGETARCH:-}" ] || [ "${TARGETARCH}" = "$(dpkg --print-architecture)" ]', recipe)
            command = recipe.split("RUN ", 1)[1].split("\n\n", 1)[0]
            subprocess.run(["/bin/sh", "-n", "-c", command], check=True)
        self.assertIn('arch="${TARGETARCH:-$(dpkg --print-architecture)}"', builder)
        self.assertIn('if [ "${arch}" = "amd64" ]', builder)

    def test_runtime_caches_boot_imports_after_pruning(self) -> None:
        runtime = (OCI_DIR / "Runtime.Containerfile").read_text()
        # Keep only the supervisor's standard library dependencies in the base
        # layer. Running compileall over the whole installation defeats pruning.
        prune = runtime.index("find /usr/lib/python*")
        base = runtime[prune : runtime.index("COPY ")]
        self.assertNotIn("compileall", base)
        self.assertIn("python3 -I -c", base)
        self.assertIn("pathlib.Path(plistlib.__cached__).is_file()", base)
        for module in ("argparse", "concurrent.futures.thread", "plistlib", "socket", "uuid"):
            self.assertIn(module, base)

    def test_load_fork_pins_matches_eight_wave_forks(self) -> None:
        milestone, pins = oci_build.load_fork_pins()
        self.assertEqual(milestone, "v1-dev")
        self.assertEqual(len(pins), 8)
        names = {pin.name for pin in pins}
        self.assertIn("darling", names)
        self.assertIn("darlingserver", names)
        self.assertIn("apfs-fuse", names)
        for pin in pins:
            self.assertEqual(len(pin.commit), 40)

    def test_verify_forks_rejects_missing_or_wrong_head_or_dirty_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "darling"
            repo.mkdir()
            subprocess.run(["git", "init", str(repo)], check=True, stdout=subprocess.DEVNULL)
            subprocess.run(
                ["git", "-C", str(repo), "config", "user.email", "test@example.com"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(repo), "config", "user.name", "Test"],
                check=True,
            )
            readme = repo / "README.md"
            readme.write_text("clean\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "README.md"], check=True)
            subprocess.run(
                ["git", "-C", str(repo), "-c", "commit.gpgsign=false", "commit", "-m", "init"],
                check=True,
                stdout=subprocess.DEVNULL,
            )
            head = subprocess.check_output(
                ["git", "-C", str(repo), "rev-parse", "HEAD"],
                text=True,
            ).strip()

            pin_ok = oci_build.ForkPin("darling", "x", "main", "t", head)
            resolved = oci_build.verify_forks(root, [pin_ok])
            self.assertEqual(resolved["darling"], head)

            # Wrong SHA fails
            pin_bad_sha = oci_build.ForkPin("darling", "x", "main", "t", "0" * 40)
            with self.assertRaises(RuntimeError):
                oci_build.verify_forks(root, [pin_bad_sha])

            # Dirty tree fails
            readme.write_text("dirty\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                oci_build.verify_forks(root, [pin_ok])

            # Missing fork fails
            missing = oci_build.ForkPin("missing", "x", "main", "t", head)
            with self.assertRaises(FileNotFoundError):
                oci_build.verify_forks(root, [missing])

    def test_render_build_script_uses_expected_toolchain(self) -> None:
        self.assertEqual(
            oci_build.DEFAULT_INSTALL_COMPONENTS,
            ("core", "core_native", "system", "cli", "cli_gui_common", "iokitd", "gui", "iosurface"),
        )
        for arch, sys_proc in (("x86_64", "x86_64"), ("arm64", "aarch64")):
            script = oci_build.render_in_container_build_script(jobs=8, arch=arch)
            self.assertEqual(script.count("rm -rf /out/"), 1)
            self.assertEqual(script.count("mkdir -p /out/darling-rootfs"), 1)
            self.assertIn("/out/xsim-adapters /out/darling-rootfs /out/darling\nmkdir -p /out/darling-rootfs", script)
            self.assertIn("JOBS=8", script)
            self.assertIn("/work/build_adapters.py", script)
            self.assertIn(f"--arch {arch}", script)
            self.assertIn(f"-DCMAKE_SYSTEM_PROCESSOR={sys_proc}", script)
            self.assertNotIn("xsim-opt-o2.cmake", script)
            darling_section = script.split("[2/3]")[1]
            self.assertIn("-DCMAKE_BUILD_TYPE=Release", darling_section)
            self.assertIn("-DCOMPONENTS=cli;gui", script)
            self.assertIn("apfs-fuse", script)

        with self.assertRaises(ValueError):
            oci_build.render_in_container_build_script(jobs=4, arch="riscv64")

    def test_verify_adapter_sources_and_rejects_opaque_binaries(self) -> None:
        import hashlib
        import shutil

        manifest_sha, hashes = build_adapters.verify_adapter_sources(OCI_DIR.parent / "adapters")
        self.assertEqual(len(manifest_sha), 64)
        self.assertEqual(len(hashes), 67)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "adapters"
            for grp in ("display", "kernel", "networking"):
                (root / grp).mkdir(parents=True)
            sample = root / "kernel" / "sample.c"
            sample.write_text("int ok(void) { return 0; }\n", encoding="utf-8")
            digest = hashlib.sha256(sample.read_bytes()).hexdigest()
            manifest = root / "MANIFEST.toml"
            manifest.write_text(
                'schema_version = 1\nmilestone = "v1-dev"\n'
                f'[[files]]\npath = "kernel/sample.c"\ngroup = "kernel"\nsha256 = "{digest}"\n',
                encoding="utf-8",
            )
            self.assertEqual(build_adapters.verify_adapter_sources(root)[1], {"kernel/sample.c": digest})

            opaque = root / "display" / "opaque.macho"
            opaque.write_bytes(b"\xcf\xfa\xed\xfe" + b"\x00" * 60)
            with self.assertRaises(RuntimeError):
                build_adapters.verify_adapter_sources(root)
            opaque.unlink()

            asm = root / "kernel" / "stub.S"
            asm.write_text(".text\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                build_adapters.verify_adapter_sources(root)
            asm.unlink()

            shutil.rmtree(root)

    def test_set_macho_platform_updates_build_version_x86_and_arm64(self) -> None:
        import struct

        for cpu in (build_adapters.MACHO_CPU_X86_64, build_adapters.MACHO_CPU_ARM64):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "test.dylib"
                lc = struct.pack("<6I", 0x32, 24, 1, 0x0B0000, 0x0B0000, 0)
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(lc), 0, 0)
                macho.write_bytes(hdr + lc + b"\x00" * 64)
                build_adapters.set_macho_platform(macho, 7, minos=0x1A0500, sdk=0x1A0500, expected_cpu=cpu)
                raw = macho.read_bytes()
                cmd, sz, plat, minos, sdk, ntools = struct.unpack_from("<6I", raw, 32)
                self.assertEqual((cmd, sz, plat, minos, sdk, ntools), (0x32, 24, 7, 0x1A0500, 0x1A0500, 0))
                with self.assertRaises(ValueError):
                    build_adapters.set_macho_platform(macho, 7, expected_cpu=cpu ^ 1)

    def test_append_empty_segment_split_info(self) -> None:
        import struct

        for cpu, align in (
            (build_adapters.MACHO_CPU_X86_64, 4096),
            (build_adapters.MACHO_CPU_ARM64, 16384),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "stub.dylib"
                segname = b"__LINKEDIT".ljust(16, b"\x00")
                le_cmd = struct.pack("<2I16s4Q4I", 0x19, 72, segname, 0x4000, align, 4096, 16, 1, 1, 0, 0)
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(le_cmd), 0, 0)
                blob = hdr + le_cmd + b"\x00" * (4096 - 32 - len(le_cmd)) + b"\x11" * 16 + b"\x22" * 5
                macho.write_bytes(blob)

                build_adapters.append_empty_segment_split_info(macho)
                updated = macho.read_bytes()
                _, _, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", updated, 0)
                self.assertEqual(ncmds, 2)
                self.assertEqual(sizeofcmds, 72 + 16)
                split_cmd, split_sz, dataoff, datasize = struct.unpack_from("<4I", updated, 32 + 72)
                self.assertEqual((split_cmd, split_sz, datasize), (0x1E, 16, 8))
                self.assertEqual(dataoff % 8, 0)
                self.assertEqual(len(updated), dataoff + 8)
                self.assertEqual(updated[dataoff:], b"\x00" * 8)
                _, _, new_vmsize, new_fileoff, new_filesize = struct.unpack_from("<16s4Q", updated, 32 + 8)
                self.assertEqual(new_filesize, (dataoff + 8) - new_fileoff)
                self.assertEqual(new_vmsize % align, 0)
                self.assertGreaterEqual(new_vmsize, new_filesize)

                with self.assertRaises(ValueError):
                    build_adapters.append_empty_segment_split_info(macho)

    def test_reexported_dylib_paths_and_arch_provenance_validation(self) -> None:
        import struct

        for cpu, arch_name in (
            (build_adapters.MACHO_CPU_X86_64, "x86_64"),
            (build_adapters.MACHO_CPU_ARM64, "arm64"),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "reexp.dylib"
                target_bytes = b"/usr/lib/system/libxsim_kernel.dylib\x00"
                cmdsize = ((24 + len(target_bytes) + 7) // 8) * 8
                lc = struct.pack("<6I", 0x8000001F, cmdsize, 24, 2, 0x10000, 0x10000) + target_bytes
                lc = lc.ljust(cmdsize, b"\x00")
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(lc), 0, 0)
                macho.write_bytes(hdr + lc)
                self.assertEqual(
                    build_adapters.reexported_dylib_paths(macho),
                    ["/usr/lib/system/libxsim_kernel.dylib"],
                )
                meta = build_adapters.inspect_built_artifact(macho, build_adapters.ARCH_SPECS[arch_name])
                self.assertEqual(meta["format"], f"macho_{arch_name}")
                self.assertEqual(meta["optimization"], "-O2")
                self.assertTrue(meta["source_built"])
                other = "arm64" if arch_name == "x86_64" else "x86_64"
                with self.assertRaises(RuntimeError):
                    build_adapters.inspect_built_artifact(macho, build_adapters.ARCH_SPECS[other])

        self.assertEqual(build_adapters.ARCH_SPECS["arm64"].metal_server_cflags, ())
        self.assertEqual(oci_build.resolve_target_platform("arm64", "linux/arm64"), "linux/arm64")

    def test_no_lab_paths_hardcoded_in_oci_files(self) -> None:
        for path in OCI_DIR.iterdir():
            if path.is_file() and path.suffix in {".py", ".Containerfile", ""}:
                content = path.read_text(encoding="utf-8", errors="ignore")
                for token in BANNED_HOST_TOKENS:
                    self.assertNotIn(
                        token,
                        content,
                        f"banned token {token!r} found in {path.name}",
                    )


if __name__ == "__main__":
    unittest.main()
