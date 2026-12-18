#!/usr/bin/env python3
"""Host-side OCI session orchestrator verifying real cold/warm boot and Tier-2 standby resume."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import IO

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime.common import (  # noqa: E402
    CONTAINER_BOOT_READINESS_MOUNT,
    CONTAINER_BOOT_SCRIPT_MOUNT,
    CONTAINER_CORESIM_MOUNT,
    CONTAINER_DYLD_CACHE_MOUNT,
    CONTAINER_OVERLAY_MOUNT,
    CONTAINER_PREFIX_MOUNT,
    CONTAINER_PREPARED_MOUNT,
    CONTAINER_RUNTIME_MOUNT,
    CONTAINER_SESSION_MOUNT,
    CONTAINER_SOCKET_MOUNT,
    DEFAULT_IMAGE,
    DEFAULT_MIN_FREE_GIB,
    build_oci_run_argv,
    check_disk_floor,
)
from runtime.frame_receiver import FrameReceiverServer  # noqa: E402
from runtime.prepare_runtime import compile_iokit_power_bridge  # noqa: E402


def sanitize_power_owner(name: str) -> str:
    """Sanitize `--owner` for `iokit-power-bridge` (1-32 chars of `[a-z0-9-]`)."""
    cleaned = "".join(ch if ("a" <= ch <= "z" or "0" <= ch <= "9" or ch == "-") else "-" for ch in name.lower())
    cleaned = cleaned.strip("-")[:32].strip("-")
    return cleaned or "xsim"


def ensure_iokit_power_bridge_binary(manifest: dict, out_dir: Path) -> Path:
    """Locate prepared `iokit-power-bridge` or compile it lazily into `out_dir`."""
    meta = manifest.get("bridges", {}).get("iokit_power_bridge")
    if isinstance(meta, dict):
        raw = meta.get("path")
        if raw:
            candidate = Path(str(raw))
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return candidate
    target = out_dir / "iokit-power-bridge"
    if target.is_file() and os.access(target, os.X_OK):
        return target
    compile_iokit_power_bridge(target)
    return target


def resolve_gpud_binary(gpud_bin: Path | None = None) -> Path:
    """Locate host `xsim-gpud` executable from explicit path, env var, target build, or PATH."""
    if gpud_bin is not None:
        candidate = Path(gpud_bin).expanduser().resolve()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
        raise FileNotFoundError(f"xsim-gpud binary not executable: {candidate}")

    candidates: list[Path] = []
    env_bin = os.environ.get("XSIM_GPUD_BIN")
    if env_bin:
        candidates.append(Path(env_bin).expanduser())
    candidates.append(REPO_ROOT / "target/release/xsim-gpud")
    candidates.append(REPO_ROOT / "target/debug/xsim-gpud")
    which_bin = shutil.which("xsim-gpud")
    if which_bin:
        candidates.append(Path(which_bin))

    for candidate in candidates:
        resolved = candidate.resolve()
        if resolved.is_file() and os.access(resolved, os.X_OK):
            return resolved
    checked = ", ".join(str(c) for c in candidates) or "<none>"
    raise FileNotFoundError(f"Could not find executable xsim-gpud binary (checked: {checked})")


def build_session_container_argv(
    *,
    engine: str,
    image: str,
    session_id: str,
    prepared_dir: Path,
    session_dir: Path,
    socket_dir: Path,
    boot_profile: str = "full",
    debug_logs: bool = False,
    refresh_centihz: int = 12000,
    udid: str | None = None,
    metal_enabled: bool = False,
    metal_target_prog: str = "",
) -> list[str]:
    """Build exact Podman/Docker detached container command from `prepared-manifest.json`."""
    prepared_dir = Path(prepared_dir).resolve()
    manifest = json.loads((prepared_dir / "prepared-manifest.json").read_text())
    runtime_root = Path(manifest["runtime_root"])
    coresim_root = Path(manifest["coresim"]["coresim_root"])
    overlay_dir = Path(manifest["overlay"]["overlay_dir"])
    catalog = manifest["catalog"]
    dyld_info = manifest.get("dyld_cache")

    mounts: list[tuple[Path | str, str, str]] = [
        (socket_dir, CONTAINER_SOCKET_MOUNT, "rw"),
        (runtime_root, CONTAINER_RUNTIME_MOUNT, "ro"),
        (runtime_root, CONTAINER_OVERLAY_MOUNT, "ro"),
        (overlay_dir / "usr/lib/system", f"{CONTAINER_OVERLAY_MOUNT}/usr/lib/system", "ro"),
        (prepared_dir, CONTAINER_PREPARED_MOUNT, "ro"),
        (coresim_root, CONTAINER_CORESIM_MOUNT, "ro"),
        (session_dir, CONTAINER_SESSION_MOUNT, "rw"),
        (RUNTIME_DIR / "in_container_boot.py", CONTAINER_BOOT_SCRIPT_MOUNT, "ro"),
        (RUNTIME_DIR / "in_container_boot_readiness.py", CONTAINER_BOOT_READINESS_MOUNT, "ro"),
    ]
    if dyld_info and dyld_info.get("path"):
        mounts.append((Path(dyld_info["path"]), CONTAINER_DYLD_CACHE_MOUNT, "ro"))

    env_vars = [
        ("DPREFIX", CONTAINER_PREFIX_MOUNT),
        ("XSIM_CATALOG_PATH", f"{CONTAINER_PREPARED_MOUNT}/catalog/server.v2.tsv"),
        ("XSIM_CATALOG_SHA", str(catalog["catalog_sha256"])),
        ("XSIM_ENTITLEMENTS_PATH", f"{CONTAINER_PREPARED_MOUNT}/catalog/entitlements.bin"),
        ("XSIM_ENTITLEMENTS_SHA", str(catalog["entitlements_sha256"])),
        ("XSIM_IOKIT_POWER_BRIDGE", f"{CONTAINER_SOCKET_MOUNT}/power.sock"),
        ("DSERVER_LOG_LEVEL", "info" if debug_logs else "warning"),
    ]

    cmd: list[str] = [
        "python3",
        CONTAINER_BOOT_SCRIPT_MOUNT,
        "--boot-profile",
        boot_profile,
        "--refresh-centihz",
        str(refresh_centihz),
    ]
    if debug_logs:
        cmd.append("--debug-logs")
    if udid:
        cmd.extend(["--udid", udid])
    if metal_enabled:
        cmd.extend(["--metal-socket", f"{CONTAINER_SOCKET_MOUNT}/gpud.sock"])
        cleaned_target = metal_target_prog.strip()
        if cleaned_target:
            cmd.extend(["--metal-target-prog", cleaned_target])

    return build_oci_run_argv(
        engine=engine,
        image=image,
        session_id=session_id,
        mounts=mounts,
        env_vars=env_vars,
        detach=True,
        remove=False,
        command=cmd,
    )


def proc_starttime(pid: int) -> int | None:
    """Return start ticks, zero for an exited process, or None if identity is unavailable."""
    if type(pid) is not int or pid <= 0:
        return None
    try:
        raw = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return 0
    except OSError:
        return None
    fields = raw.rpartition(b")")[2].split()
    if b")" not in raw or len(fields) <= 19 or not fields[19].isdigit():
        return None
    return 0 if fields[0] in (b"Z", b"X") else int(fields[19]) or None


def proc_alive(pid: int | None, start: int | None) -> bool | None:
    if type(pid) is not int or type(start) is not int or start <= 0:
        return None
    current = proc_starttime(pid)
    return None if current is None else current == start


def frozen_state(path: Path | None) -> bool | None:
    if path:
        with contextlib.suppress(OSError, ValueError):
            return {"0": False, "1": True}.get(path.read_text().strip())
    return None


def _freeze_path(pid: int) -> Path | None:
    with contextlib.suppress(OSError, ValueError):
        for line in Path(f"/proc/{pid}/cgroup").read_text().splitlines():
            if line.startswith("0::/"):
                rel = Path(line[4:])
                if rel.parts and ".." not in rel.parts and not rel.is_absolute():
                    return Path("/sys/fs/cgroup") / rel / "cgroup.freeze"
    return None


@dataclass
class ContainerWatch:
    engine: str
    name: str
    pid: int | None = None
    ticks: int | None = None
    freeze: Path | None = None

    def running(self, deadline: float) -> bool:
        alive = proc_alive(self.pid, self.ticks)
        frozen = frozen_state(self.freeze)
        if alive is False or frozen is True:
            return False
        if alive and frozen is False:
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        try:
            insp = subprocess.run(
                [self.engine, "inspect", self.name, "--format", "{{.State.Running}}|{{.State.Paused}}|{{.State.Pid}}"],
                capture_output=True,
                text=True,
                timeout=min(remaining, 5.0),
            )
        except subprocess.TimeoutExpired:
            return False
        fields = insp.stdout.strip().split("|")
        if insp.returncode or fields[:2] != ["true", "false"]:
            return False
        if len(fields) == 3 and fields[2].isdigit() and (pid := int(fields[2])) > 0:
            self.pid = pid
            self.ticks = proc_starttime(pid)
            self.freeze = _freeze_path(pid)
            return self.ticks != 0 and frozen_state(self.freeze) is not True
        return True


def _container_logs(engine: str, name: str, out_dir: Path) -> str:
    """Collect diagnostics without replacing the boot failure with a log error."""
    try:
        result = subprocess.run(
            [engine, "logs", name],
            timeout=8,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            check=False,
        )
        logs = result.stdout or ""
        if result.returncode:
            logs += f"\nContainer logs exited with status {result.returncode}"
    except (OSError, subprocess.TimeoutExpired) as exc:
        logs = f"Container logs unavailable: {exc}"
    try:
        (out_dir / "container.log").write_text(logs)
    except OSError as exc:
        return f"{logs}\nCannot write container.log: {exc}"
    return logs


def remove_container_force(engine: str, container_name: str) -> None:
    with contextlib.suppress(subprocess.TimeoutExpired):
        subprocess.run([engine, "rm", "-f", container_name], capture_output=True, timeout=8)


def _cleanup_owned_container(engine: str, cidfile: Path) -> None:
    try:
        cid = cidfile.read_text().strip()
    except FileNotFoundError:
        return
    cidfile.unlink(missing_ok=True)
    if len(cid) != 64 or any(ch not in "0123456789abcdef" for ch in cid):
        return
    with contextlib.suppress(subprocess.TimeoutExpired):
        subprocess.run([engine, "stop", "-t", "3", cid], capture_output=True, timeout=8)
    remove_container_force(engine, cid)


def _stop_daemon(proc: subprocess.Popen[str]) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2)
    if proc.stdout is not None:
        proc.stdout.close()


def _start_gpud_daemon(
    *,
    gpud_bin_path: Path,
    gpud_sock: Path,
    gpud_log: Path,
    gpud_cache_dir: Path,
    gpu_backend: str,
    vk_icd: str | None,
    debug_logs: bool,
) -> tuple[subprocess.Popen[str], IO[str], str]:
    gpud_cache_dir.mkdir(parents=True, exist_ok=True)
    gpud_sock.unlink(missing_ok=True)
    gpud_log.unlink(missing_ok=True)

    gpud_env = dict(os.environ)
    if vk_icd:
        gpud_env["VK_ICD_FILENAMES"] = vk_icd
        gpud_env["VK_DRIVER_FILES"] = vk_icd

    gpud_cmd = [
        str(gpud_bin_path),
        "--socket",
        str(gpud_sock),
        "--backend",
        gpu_backend,
        "--cache-dir",
        str(gpud_cache_dir),
    ]
    if not debug_logs:
        gpud_cmd.append("--quiet")

    with contextlib.ExitStack() as cleanup:
        gpud_log_fh = cleanup.enter_context(gpud_log.open("w", encoding="utf-8"))
        gpud_proc = subprocess.Popen(
            gpud_cmd,
            env=gpud_env,
            stdout=gpud_log_fh,
            stderr=subprocess.STDOUT,
            text=True,
        )

        cleanup.callback(_stop_daemon, gpud_proc)
        deadline = time.monotonic() + 15.0
        ready_line: str | None = None
        while time.monotonic() < deadline:
            rc = gpud_proc.poll()
            if gpud_log.is_file():
                for line in gpud_log.read_text(errors="replace").splitlines():
                    if "xsim-gpud ready " in line:
                        ready_line = line
                        break
            if rc is None and ready_line is not None and gpud_sock.exists():
                cleanup.pop_all()
                return gpud_proc, gpud_log_fh, ready_line
            if rc is not None:
                gpud_log_fh.flush()
                tail = gpud_log.read_text(errors="replace")[-2000:] if gpud_log.is_file() else ""
                raise RuntimeError(f"xsim-gpud exited early ({rc}): {tail}")
            time.sleep(0.02)

        gpud_log_fh.flush()
        tail = gpud_log.read_text(errors="replace")[-2000:] if gpud_log.is_file() else ""
        raise RuntimeError(f"Timed out waiting for xsim-gpud ready on {gpud_sock}: {tail}")


def run_boot_session(
    *,
    prepared_dir: Path,
    session_dir: Path,
    out_dir: Path,
    engine: str = "podman",
    image: str = DEFAULT_IMAGE,
    session_id: str = "boot01",
    boot_profile: str = "full",
    boot_timeout: float = 90.0,
    test_standby: bool = False,
    standby_timeout_ms: float = 5000.0,
    debug_logs: bool = False,
    udid: str | None = None,
    min_free_gib: int = DEFAULT_MIN_FREE_GIB,
    metal_enabled: bool = True,
    gpud_bin: Path | None = None,
    gpu_backend: str = "auto",
    vk_icd: str | None = None,
    metal_target_prog: str = "",
    settle_seconds: float = 0.0,
) -> dict[str, object]:
    """Start frame receiver, optional Metal daemon, and boot unmodified iOS runtime inside container."""
    prepared_dir = Path(prepared_dir).resolve()
    session_dir = Path(session_dir).resolve()
    out_dir = Path(out_dir).resolve()
    session_dir.mkdir(parents=True, exist_ok=True)
    out_dir.mkdir(parents=True, exist_ok=True)
    check_disk_floor(session_dir, min_free_gib)

    home_marker = session_dir / "home-ready"
    home_marker.unlink(missing_ok=True)

    socket_dir = out_dir / "sockets"
    socket_dir.mkdir(parents=True, exist_ok=True)

    container_name = f"xsim-{session_id}"
    cidfile = out_dir / f".cid-{uuid.uuid4().hex}"

    manifest = json.loads((prepared_dir / "prepared-manifest.json").read_text())
    power_bridge_bin = ensure_iokit_power_bridge_binary(manifest, out_dir)
    power_sock = socket_dir / "power.sock"
    power_log = out_dir / "iokit-power-bridge.jsonl"
    power_sock.unlink(missing_ok=True)
    power_log.unlink(missing_ok=True)
    power_owner = sanitize_power_owner(container_name)
    power_proc = subprocess.Popen(
        [
            str(power_bridge_bin),
            "--socket",
            str(power_sock),
            "--log",
            str(power_log),
            "--owner",
            power_owner,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )

    with contextlib.ExitStack() as cleanup:
        cleanup.callback(power_sock.unlink, missing_ok=True)
        cleanup.callback(_stop_daemon, power_proc)
        power_deadline = time.monotonic() + 5.0
        while not power_sock.exists():
            rc = power_proc.poll()
            if rc is not None:
                out = power_proc.stdout.read() if power_proc.stdout else ""
                raise RuntimeError(f"iokit-power-bridge exited early ({rc}): {out}")
            if time.monotonic() >= power_deadline:
                raise RuntimeError(f"Timed out waiting for {power_sock}")
            time.sleep(0.02)

        def _on_home_ready(_frame: object) -> None:
            home_marker.write_text("1\n")

        receiver = FrameReceiverServer(
            display_socket=socket_dir / "display.sock",
            input_socket=socket_dir / "input.sock",
            output_dir=out_dir,
            on_home_ready=_on_home_ready,
        )
        receiver.start()
        cleanup.callback(receiver.stop)

        container_logs = ""
        standby_result: dict[str, object] | None = None
        home_frame = None
        settled_frame = None
        settled_png: Path | None = None
        boot_elapsed_ms: float | None = None
        gpud_sock = socket_dir / "gpud.sock"
        gpud_proc: subprocess.Popen[str] | None = None
        gpud_log_fh: IO[str] | None = None
        gpu_info: dict[str, object] = {"mode": "software_ca"}

        if metal_enabled:
            gpud_bin_path = resolve_gpud_binary(gpud_bin)
            gpud_log = out_dir / "xsim-gpud.log"
            gpud_cache_dir = session_dir / "m2v-cache"
            gpud_proc, gpud_log_fh, ready_line = _start_gpud_daemon(
                gpud_bin_path=gpud_bin_path,
                gpud_sock=gpud_sock,
                gpud_log=gpud_log,
                gpud_cache_dir=gpud_cache_dir,
                gpu_backend=gpu_backend,
                vk_icd=vk_icd,
                debug_logs=debug_logs,
            )
            cleanup.callback(gpud_sock.unlink, missing_ok=True)
            cleanup.callback(gpud_log_fh.close)
            cleanup.callback(_stop_daemon, gpud_proc)
            gpu_info = {
                "mode": "vulkan",
                "backend": gpu_backend,
                "vk_icd": vk_icd,
                "binary": str(gpud_bin_path),
                "socket": str(gpud_sock),
                "log": str(gpud_log),
                "cache_dir": str(gpud_cache_dir),
                "ready_line": ready_line,
            }

        run_argv = build_session_container_argv(
            engine=engine,
            image=image,
            session_id=session_id,
            prepared_dir=prepared_dir,
            session_dir=session_dir,
            socket_dir=socket_dir,
            boot_profile=boot_profile,
            debug_logs=debug_logs,
            udid=udid,
            metal_enabled=metal_enabled,
            metal_target_prog=metal_target_prog,
        )
        run_argv[2:2] = ["--cidfile", str(cidfile)]
        cleanup.callback(_cleanup_owned_container, engine, cidfile)
        t_boot0 = time.monotonic()
        receiver.reset_boot_clock()
        subprocess.run(run_argv, check=True, stdout=subprocess.DEVNULL, timeout=boot_timeout)
        watch = ContainerWatch(engine, container_name)

        # Wait for Home Screen frame while also watching for early container exit.
        deadline = t_boot0 + boot_timeout
        while time.monotonic() < deadline:
            home_frame = receiver.wait_for_home_frame(timeout=min(0.5, max(0.0, deadline - time.monotonic())))
            if home_frame is not None:
                boot_elapsed_ms = round((time.monotonic() - t_boot0) * 1000.0, 2)
                break
            if not watch.running(deadline):
                break

        if home_frame is None:
            container_logs = _container_logs(engine, container_name, out_dir)
            raise RuntimeError(
                f"Did not reach Home Screen frame within {boot_timeout}s; "
                f"frames={receiver.current_frame_count()} logs={container_logs[-2000:]}"
            )

        if settle_seconds > 0:
            settle_deadline = time.monotonic() + settle_seconds
            while time.monotonic() < settle_deadline:
                rem = settle_deadline - time.monotonic()
                if rem <= 0:
                    break
                time.sleep(min(rem, 0.5))
                if not watch.running(settle_deadline):
                    break
            receiver.flush_pngs()
            latest_png = out_dir / "frames/latest.png"
            settled_png = out_dir / "frames/settled.png"
            if latest_png.is_file():
                settled_png.write_bytes(latest_png.read_bytes())
            settled_frame = receiver.latest_frame()

        if test_standby:
            if not receiver.wait_for_input_client(timeout=15.0):
                raise TimeoutError("No input client before standby")
            subprocess.run([engine, "pause", container_name], check=True, stdout=subprocess.DEVNULL, timeout=8)
            time.sleep(2.0)

            before_count = receiver.current_frame_count()
            t_res0 = time.monotonic()
            subprocess.run([engine, "unpause", container_name], check=True, stdout=subprocess.DEVNULL, timeout=8)
            budget_s = standby_timeout_ms / 1000.0
            first_wait_s = min(2.5, budget_s)
            receiver.send_touch_tap(0.50, 0.832, hold_seconds=0.05)
            resumed_frame = receiver.wait_for_new_frame(before_count, timeout=first_wait_s)
            resume_ms = round((time.monotonic() - t_res0) * 1000.0, 2)
            if resumed_frame is None:
                remaining_s = max(0.0, (t_res0 + budget_s) - time.monotonic())
                if remaining_s > 0.05:
                    receiver.send_touch_tap(0.845, 0.465, hold_seconds=0.05)
                    resumed_frame = receiver.wait_for_new_frame(before_count, timeout=remaining_s)
                    resume_ms = round((time.monotonic() - t_res0) * 1000.0, 2)
            receiver.flush_pngs()
            latest_png = out_dir / "frames/latest.png"
            post_resume_png = out_dir / "frames/post-standby-resume.png"
            if latest_png.is_file():
                post_resume_png.write_bytes(latest_png.read_bytes())
            standby_result = {
                "resume_elapsed_ms": resume_ms,
                "within_budget": resume_ms <= standby_timeout_ms and resumed_frame is not None,
                "resumed_frame": asdict(resumed_frame) if resumed_frame else None,
                "post_resume_png": str(post_resume_png) if post_resume_png.is_file() else None,
            }

        container_logs = _container_logs(engine, container_name, out_dir)

    phases_path = session_dir / "boot-phases.json"
    boot_phases = json.loads(phases_path.read_text()) if phases_path.is_file() else {}
    report = {
        "schema": "xsim-boot-report-v1",
        "engine": engine,
        "image": image,
        "session_id": session_id,
        "boot_profile": boot_profile,
        "gpu": gpu_info,
        "boot_to_home_ms": boot_elapsed_ms,
        "home_frame": asdict(home_frame) if home_frame else None,
        "settled_frame": asdict(settled_frame) if settled_frame else None,
        "settled_png": str(settled_png) if settled_png and settled_png.is_file() else None,
        "boot_phases": boot_phases,
        "standby_resume": standby_result,
        "frames_timeline": str(out_dir / "frames-timeline.json"),
        "container_logs_tail": container_logs[-2000:],
    }
    (out_dir / "boot-report.json").write_text(json.dumps(report, indent=2) + "\n")
    return report


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepared-dir", type=Path, required=True)
    parser.add_argument("--session-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--image", default=DEFAULT_IMAGE)
    parser.add_argument("--session-id", default="boot01")
    parser.add_argument("--boot-profile", choices=("fast", "full"), default="full")
    parser.add_argument("--boot-timeout", type=float, default=90.0)
    parser.add_argument("--test-standby", action="store_true")
    parser.add_argument("--standby-timeout-ms", type=float, default=5000.0)
    parser.add_argument("--debug-logs", action="store_true")
    parser.add_argument("--udid", default=None)
    parser.add_argument("--min-free-gib", type=int, default=DEFAULT_MIN_FREE_GIB)
    parser.add_argument("--software-ca", action="store_true")
    parser.add_argument("--gpud-bin", type=Path, default=None)
    parser.add_argument("--gpu-backend", choices=("auto", "hardware", "lavapipe"), default="auto")
    parser.add_argument("--vk-icd", default=None)
    parser.add_argument("--metal-target-prog", default="")
    parser.add_argument("--settle-seconds", type=float, default=0.0)
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    report = run_boot_session(
        prepared_dir=args.prepared_dir,
        session_dir=args.session_dir,
        out_dir=args.out_dir,
        engine=args.engine,
        image=args.image,
        session_id=args.session_id,
        boot_profile=args.boot_profile,
        boot_timeout=args.boot_timeout,
        test_standby=args.test_standby,
        standby_timeout_ms=args.standby_timeout_ms,
        debug_logs=args.debug_logs,
        udid=args.udid,
        min_free_gib=args.min_free_gib,
        metal_enabled=not args.software_ca,
        gpud_bin=args.gpud_bin,
        gpu_backend=args.gpu_backend,
        vk_icd=args.vk_icd,
        metal_target_prog=args.metal_target_prog,
        settle_seconds=args.settle_seconds,
    )
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
