# SPDX-License-Identifier: MIT OR Apache-2.0
"""Single-session, all-stop x86-64 Linux debugger. One JSON reply per request, and memory after it."""

import ctypes as c
import json
import os
import platform
import plistlib
import signal
import struct
import sys
from contextlib import suppress
from pathlib import Path

LIBC = c.CDLL(None, use_errno=True)
LIBC.ptrace.restype = c.c_long
PEEKDATA, POKEDATA, CONT, SINGLESTEP = 2, 5, 7, 9
GETREGS, SETREGS, ATTACH, DETACH = 12, 13, 16, 17
SETOPTIONS, GETEVENTMSG, TRACECLONE, EVENT_CLONE = 0x4200, 0x4201, 8, 3
GETSIGINFO, SETSIGINFO = 0x4202, 0x4203
WALL = 0x40000000
MAX_MEMORY = 1024 * 1024
MAX_COMMANDS = 1024 * 1024
MAX_IMAGES = 65536
IMAGE_INFOS = b"__all_image_info"  # the section of dyld with its list for debuggers
LINUX = [
    "r15",
    "r14",
    "r13",
    "r12",
    "rbp",
    "rbx",
    "r11",
    "r10",
    "r9",
    "r8",
    "rax",
    "rcx",
    "rdx",
    "rsi",
    "rdi",
    "orig_rax",
    "rip",
    "cs",
    "eflags",
    "rsp",
    "ss",
    "fs_base",
    "gs_base",
    "ds",
    "es",
    "fs",
    "gs",
]
RSP = [
    "rax",
    "rbx",
    "rcx",
    "rdx",
    "rsi",
    "rdi",
    "rbp",
    "rsp",
    "r8",
    "r9",
    "r10",
    "r11",
    "r12",
    "r13",
    "r14",
    "r15",
    "rip",
    "eflags",
    "cs",
    "ss",
    "ds",
    "es",
    "fs",
    "gs",
]
INDICES = [LINUX.index(name) for name in RSP]
Registers = c.c_ulonglong * len(LINUX)


def trace(op: int, tid: int, addr: int = 0, data: int = 0) -> int:
    c.set_errno(0)
    result = LIBC.ptrace(op, tid, c.c_void_p(addr), c.c_void_p(data))
    if result == -1 and (error := c.get_errno()):
        raise OSError(error, f"ptrace({op}, {tid}): {os.strerror(error)}")
    return result


def _bundle_matches_path(proc: Path, raw: str, bundle: str) -> bool:
    clean = raw.removeprefix("/Volumes/SystemRoot")
    if ".app/" not in clean or not clean.startswith("/"):
        return False
    app = Path(clean.split(".app/")[0] + ".app")
    if app.stem == bundle:
        return True
    with suppress(OSError, plistlib.InvalidFileException, ValueError):
        info = plistlib.loads((proc / "root" / app.relative_to("/") / "Info.plist").read_bytes())
        return info.get("CFBundleIdentifier") == bundle
    return False


def matches(proc: Path, bundle: str) -> bool:
    args = proc.joinpath("cmdline").read_bytes().decode(errors="replace").split("\0")
    if bundle == proc.joinpath("comm").read_text(errors="replace").strip() or bundle in args:
        return True
    for arg in args:
        if _bundle_matches_path(proc, arg, bundle):
            return True
    with suppress(OSError), (proc / "maps").open(errors="replace") as maps:
        for line in maps:
            parts = line.rstrip().split(maxsplit=5)
            if len(parts) == 6 and _bundle_matches_path(proc, parts[5], bundle):
                return True
    return False


def by_guest_pid(pid: int, proc: Path = Path("/proc")) -> int | None:
    """`simctl` names a program by its PID in the simulator, the innermost of its numbers."""
    for status in proc.glob("[0-9]*/status"):
        with suppress(OSError):
            for line in status.read_text(errors="replace").splitlines():
                name, *numbers = line.split() or [""]
                if name == "NSpid:" and len(numbers) > 1 and numbers[-1] == str(pid):
                    return int(status.parent.name)
    return None


def resolve_pid(pid: int | None, bundle_id: str | None) -> int:
    if (pid is not None) == bool(bundle_id):
        raise ValueError("select exactly one pid or bundle id")
    if pid is None and bundle_id:
        found = []
        for proc in Path("/proc").glob("[0-9]*"):
            with suppress(OSError):
                if int(proc.name) != os.getpid() and matches(proc, bundle_id):
                    found.append(int(proc.name))
        if len(found) != 1:
            raise LookupError(f"expected one process for {bundle_id}, found {len(found)}")
        pid = found[0]
    elif pid:
        pid = by_guest_pid(pid) or pid
    if not pid or pid <= 0 or pid == os.getpid() or not Path(f"/proc/{pid}/task").exists():
        raise ProcessLookupError(f"unavailable process {pid}")
    return pid


def _format_uuid(raw: bytes) -> str:
    h = raw.hex().upper()
    return f"{h[0:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:32]}"


def image_info(base: int, path: str, commands: bytes, *, header_raw: bytes = b"") -> dict | None:
    slide = 0
    clean_path = path.removeprefix("/Volumes/SystemRoot")
    name = clean_path if clean_path.startswith("/") else ""
    img_uuid: str | None = None
    infos: int | None = None
    segments: list[dict[str, object]] = []
    offset = 0
    while offset + 8 <= len(commands):
        kind, size = struct.unpack_from("<II", commands, offset)
        if size < 8 or offset + size > len(commands):
            return None
        command = commands[offset : offset + size]
        if (kind == 0xD or (kind == 0xE and not name)) and size >= 24:  # LC_ID_DYLIB, LC_ID_DYLINKER
            start = struct.unpack_from("<I", command, 8)[0]
            name = command[start:].split(b"\0", 1)[0].decode(errors="replace") or name
        elif kind == 0x1B and size >= 24:  # LC_UUID
            img_uuid = _format_uuid(command[8:24])
        elif kind == 0x19 and size >= 72:  # LC_SEGMENT_64
            segname = command[8:24].split(b"\0", 1)[0].decode(errors="replace")
            vmaddr, vmsize, fileoff, filesize, maxprot, initprot = struct.unpack_from("<4Q2I", command, 24)
            # In the shared cache, `fileoff` counts from the start of the cache.
            if segname == "__TEXT" or (fileoff == 0 and filesize):
                slide = (base - vmaddr) % (1 << 64)
            for at in range(72, size - 79, 80):
                if command[at : at + 16] == IMAGE_INFOS:
                    infos = struct.unpack_from("<Q", command, at + 32)[0]
            segments.append(
                {
                    "name": segname,
                    "vmaddr": vmaddr,
                    "vmsize": vmsize,
                    "fileoff": fileoff,
                    "filesize": filesize,
                    "maxprot": maxprot,
                    "initprot": initprot,
                }
            )
        offset += size
    if not name:
        return None
    out: dict[str, object] = {"name": name, "base_addr": base, "slide": slide, "segments": segments}
    if img_uuid is not None:
        out["uuid"] = img_uuid
    if infos is not None:
        out["infos"] = (infos + slide) % (1 << 64)
    if len(header_raw) >= 28:
        magic, cputype, cpusubtype, filetype = struct.unpack_from("<4I", header_raw, 0)
        out["mach_header"] = {
            "magic": magic,
            "cputype": cputype,
            "cpusubtype": cpusubtype,
            "filetype": filetype,
        }
    return out


class PtraceTarget:
    def __init__(self, pid: int):
        self.pid = pid
        self.proc = Path(f"/proc/{pid}")
        self.threads: set[int] = set()
        self.running: set[int] = set()
        self.breakpoints: dict[int, bytes] = {}
        self.pending_stop: set[int] = set()
        self.newborn: set[int] = set()
        # Signals with their siginfo: the last one that stopped each thread, and those each thread still has to get.
        self.last_signal: dict[int, tuple[int, bytes]] = {}
        self.undelivered: dict[int, list[tuple[int, bytes]]] = {}
        self.exit_code = 0
        self.term_signal = 0
        self.waking = False
        self.dyld: dict | None = None

    def attach(self):
        if platform.machine() != "x86_64":
            raise OSError("live debugging requires Linux x86_64")
        # An app that waits for its debugger (`simctl launch --wait-for-debugger`) has stopped itself.
        asleep = (self.proc / "stat").read_text().rpartition(")")[2].split()[0] == "T"
        try:
            # Stop all writers before installing any breakpoint. A disappearing
            # or constantly changing thread group must not spin indefinitely.
            for _ in range(32):
                tids = {int(p.name) for p in (self.proc / "task").iterdir()} - self.threads
                if not tids:
                    break
                for tid in sorted(tids):
                    try:
                        trace(ATTACH, tid)
                    except ProcessLookupError:
                        continue
                    self.threads.add(tid)
                    if self.wait(tid):
                        trace(SETOPTIONS, tid, data=TRACECLONE)
            else:
                raise OSError("thread group did not stabilize")
            if self.pid not in self.threads or self.registers(self.pid)[18] != 0x33:
                raise OSError("expected a live x86_64 thread group leader")
            if asleep:
                # From here on only the debugger holds it. Otherwise it would stop again after the debugger leaves.
                self.waking = True
                os.kill(self.pid, signal.SIGCONT)
        except BaseException:
            self.detach()
            raise

    def registers(self, tid: int) -> list[int]:
        if tid not in self.threads:
            raise LookupError("unknown thread")
        regs = Registers()
        trace(GETREGS, tid, data=c.addressof(regs))
        return [regs[i] for i in INDICES]

    def set_registers(self, tid: int, values: list[int]):
        if tid not in self.threads or len(values) != len(RSP):
            raise ValueError("invalid register write")
        regs = Registers()
        trace(GETREGS, tid, data=c.addressof(regs))
        for i, value in zip(INDICES, values, strict=True):
            regs[i] = value
        trace(SETREGS, tid, data=c.addressof(regs))

    def memory(self, addr: int, length: int, write: bytes | None = None) -> bytes:
        if not 0 <= length <= MAX_MEMORY or addr < 0 or addr + length > 1 << 63:
            raise ValueError("invalid memory range")
        if length == 0:
            return b""
        try:
            with (self.proc / "mem").open("r+b" if write is not None else "rb", buffering=0) as mem:
                if write is None:
                    data = os.pread(mem.fileno(), length, addr)
                    if data:
                        return data
                elif os.pwrite(mem.fileno(), write, addr) == length:
                    return write
        except OSError:
            pass  # Some kernels restrict forced writes to executable pages.
        data = bytearray()
        tid = next(iter(self.threads))
        for pos in range(addr & ~7, addr + length, 8):
            try:
                raw_word = trace(PEEKDATA, tid, pos)
            except OSError:
                if write is None and data:
                    break
                raise
            word = bytearray(struct.pack("<q", raw_word))
            start, end = max(0, addr - pos), min(8, addr + length - pos)
            if write is not None:
                word[start:end] = write[len(data) : len(data) + end - start]
                trace(POKEDATA, tid, pos, int.from_bytes(word, "little"))
            data.extend(word[start:end])
        return bytes(data)

    def write(self, addr: int, data: bytes):
        patched = bytearray(data)
        for bp in self.breakpoints:
            if addr <= bp < addr + len(data):
                patched[bp - addr] = 0xCC
        self.memory(addr, len(data), bytes(patched))
        for bp in self.breakpoints:
            if addr <= bp < addr + len(data):
                self.breakpoints[bp] = bytes([data[bp - addr]])

    def block(self, addr: int, size: int) -> bytes:
        return b"".join(self.memory(addr + pos, min(size - pos, MAX_MEMORY)) for pos in range(0, size, MAX_MEMORY))

    def text(self, addr: int) -> str:
        with suppress(OSError, ValueError):
            raw = self.memory(addr, 1024).split(b"\0", 1)[0]
            return raw.decode(errors="replace").removeprefix("/Volumes/SystemRoot")
        return ""

    def image(self, base: int, path: str, room: int = MAX_COMMANDS) -> dict | None:
        with suppress(OSError, ValueError, struct.error):
            header = self.memory(base, 32)
            magic, _, _, _, _, size = struct.unpack_from("<6I", header)
            if magic == 0xFEEDFACF and size <= min(MAX_COMMANDS, room):
                return image_info(base, path, self.block(base + 32, size), header_raw=header)
        return None

    def mapped_images(self) -> list[dict]:
        result = []
        with (self.proc / "maps").open(errors="replace") as maps:
            for line in maps:
                region, perms, _, _, _, *path = line.rstrip().split(maxsplit=5)
                base, end = (int(v, 16) for v in region.split("-"))
                if perms[0] != "r" or end > 1 << 63:
                    continue
                if image := self.image(base, "".join(path), end - base - 32):
                    result.append(image)
        return result

    def image_infos(self) -> int | None:
        """The address of dyld's own `dyld_all_image_infos`."""
        if self.dyld is None:
            self.dyld = next((image for image in self.mapped_images() if "infos" in image), None)
        return self.dyld["infos"] if self.dyld else None

    def loaded(self) -> dict[int, int]:
        """What dyld has loaded: the address of each image and of its path. Empty before dyld wrote its list."""
        if (infos := self.image_infos()) is None or not self.dyld:
            return {}
        with suppress(OSError, ValueError, struct.error):
            count, array = struct.unpack("<4xIQ", self.memory(infos, 16))
            if array and count <= MAX_IMAGES:
                entries = struct.iter_unpack("<3Q", self.block(array, count * 24))
                return {base: path for base, path, _ in entries} | {self.dyld["base_addr"]: 0}
        return {}

    def images(self, addresses: list[int] | None = None) -> list[dict]:
        if not (loaded := self.loaded()):
            return [img for img in self.mapped_images() if addresses is None or img["base_addr"] in addresses]
        dyld, result = self.dyld or {}, []
        for base in loaded if addresses is None else addresses:
            path = dyld["name"] if base == dyld.get("base_addr") else self.text(loaded.get(base, 0))
            if image := self.image(base, path):
                image["name"] = path or image["name"]
                result.append(image)
        return result

    def insert_bp(self, addr: int):
        if addr not in self.breakpoints:
            saved = self.memory(addr, 1)
            self.memory(addr, 1, b"\xcc")
            self.breakpoints[addr] = saved

    def remove_bp(self, addr: int):
        if addr in self.breakpoints:
            self.memory(addr, 1, self.breakpoints[addr])
            del self.breakpoints[addr]

    def wait(self, tid: int, *, nonblocking: bool = False, stepping: bool = False) -> tuple[int, int] | None:
        tid, status = os.waitpid(tid, WALL | (os.WNOHANG if nonblocking else 0))
        if not tid:
            return None
        self.running.discard(tid)
        if not os.WIFSTOPPED(status):
            self.threads.discard(tid)
            self.pending_stop.discard(tid)
            self.undelivered.pop(tid, None)
            if tid == self.pid:
                self.term_signal = os.WTERMSIG(status) if os.WIFSIGNALED(status) else 0
                self.exit_code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else 0
            return None
        sig = os.WSTOPSIG(status)
        # waitpid(-1) can report the new thread's initial stop before its
        # creator's clone event. Never wait for that same stop twice.
        if tid not in self.threads:
            self.newborn.add(tid)
            return None
        if status >> 16 == EVENT_CLONE:
            new = c.c_ulong()
            trace(GETEVENTMSG, tid, data=c.addressof(new))
            self.threads.add(new.value)
            if new.value in self.newborn:
                self.newborn.remove(new.value)
            else:
                self.wait(new.value)
            return tid, 0
        if sig == signal.SIGSTOP and tid in self.pending_stop:
            self.pending_stop.remove(tid)
            return tid, 0
        if sig == signal.SIGCONT and self.waking:
            self.waking = False
            return tid, 0
        info = c.create_string_buffer(128)
        with suppress(OSError):  # Killed meanwhile, or stopped already when the debugger came.
            trace(GETSIGINFO, tid, data=c.addressof(info))
        # The server of the guest interrupts a thread with a real-time signal and waits for its answer. No program for
        # iOS knows these, so the thread gets them when it goes on.
        if sig >= signal.SIGRTMIN:
            self.undelivered.setdefault(tid, []).append((sig, info.raw))
            return tid, 0
        self.last_signal[tid] = sig, info.raw
        if sig == signal.SIGTRAP and not stepping and self.breakpoints:
            regs = self.registers(tid)
            if regs[16] - 1 in self.breakpoints:
                regs[16] -= 1
                self.set_registers(tid, regs)
        return tid, sig

    def stop(self, tid: int):
        # One that is still on its way is enough. Another one could arrive when nobody expects it.
        if tid not in self.pending_stop and LIBC.tgkill(self.pid, tid, signal.SIGSTOP) == 0:
            self.pending_stop.add(tid)

    def halt(self):
        for tid in self.running.copy():
            self.stop(tid)
            self.wait(tid)

    def run(self, tid: int, op: int):
        sig, waiting = 0, self.undelivered.get(tid)
        if op != SINGLESTEP and waiting:  # A step would end in the handler.
            sig, info = waiting.pop(0)
            # Linux makes up a siginfo unless the current one is for this signal.
            buffer = c.create_string_buffer(info, 128)
            trace(SETSIGINFO, tid, data=c.addressof(buffer))
            if waiting:
                self.stop(tid)  # Linux takes one signal at a time. The next one goes on from this stop.
        trace(op, tid, data=sig)
        self.running.add(tid)

    def step(self, tid: int) -> tuple[int, int] | None:
        pc = self.registers(tid)[16]
        saved = self.breakpoints.get(pc)
        if saved:
            self.memory(pc, 1, saved)
        try:
            while tid in self.threads:
                self.run(tid, SINGLESTEP)
                stop = self.wait(tid, stepping=True)
                if stop and stop[1]:
                    return stop
        finally:
            if saved and self.threads:
                self.memory(pc, 1, b"\xcc")
        return None

    def resume(self, tid: int, single: bool, only: bool, deliver: int = 0) -> dict | None:
        if tid not in self.threads:
            raise LookupError("unknown thread")
        if deliver:
            sig, info = self.last_signal.get(tid, (0, b""))
            if sig != deliver:
                info = struct.pack("<3i", deliver, 0, 0)  # As kill() sends it.
            self.undelivered.setdefault(tid, []).insert(0, (deliver, info))
        if single:
            return self.stopped(self.step(tid))
        selected = {tid} if only else self.threads.copy()
        for thread in selected:
            if self.breakpoints and self.registers(thread)[16] in self.breakpoints:
                stop = self.step(thread)
                if not stop or stop[1] != signal.SIGTRAP:
                    return self.stopped(stop)
        for thread in selected:
            self.run(thread, CONT)
        return None

    def stopped(self, stop: tuple[int, int] | None) -> dict:
        self.halt()
        if not self.threads:
            return {"exit": self.exit_code, "signal": self.term_signal}
        tid, sig = stop or (min(self.threads), signal.SIGTRAP)
        return {"tid": tid, "signal": sig, "threads": sorted(self.threads)}

    def poll(self) -> dict | None:
        while self.running:
            before = self.threads.copy()
            stop = self.wait(-1, nonblocking=True)
            if not stop:
                if before == self.threads:
                    return None
                continue
            if stop[1]:
                return self.stopped(stop)
            for tid in self.threads - before | {stop[0]}:
                self.run(tid, CONT)
        return self.stopped(None)

    def detach(self, kill: bool = False):
        self.halt()
        if self.threads:
            for addr in list(self.breakpoints):
                self.remove_bp(addr)
            if kill:
                os.kill(self.pid, signal.SIGKILL)
            for tid in self.threads.copy():
                # A stop that was sent but not taken would stop the program for good, and a detach takes one signal.
                while not kill and (tid in self.pending_stop or len(self.undelivered.get(tid, ())) > 1):
                    self.run(tid, CONT)
                    self.wait(tid)
                if tid in self.threads:
                    with suppress(ProcessLookupError):
                        self.run(tid, DETACH)
                    self.running.discard(tid)
                    self.threads.discard(tid)

    def request(self, req: dict):
        match req["op"]:
            case "regs":
                return self.registers(req["tid"])
            case "set_regs":
                self.set_registers(req["tid"], req["values"])
            case "read":
                return self.memory(req["addr"], req["length"])
            case "write":
                self.write(req["addr"], bytes.fromhex(req["data"]))
            case "images":
                return self.images(req.get("addresses"))
            case "image_addresses":
                return list(self.loaded()) or [image["base_addr"] for image in self.mapped_images()]
            case "image_infos":
                return self.image_infos()
            case "insert_bp":
                self.insert_bp(req["addr"])
            case "remove_bp":
                self.remove_bp(req["addr"])
            case "resume":
                return self.resume(req["tid"], req["single"], req["only"], req.get("deliver", 0))
            case "poll":
                return self.poll()
            case "interrupt":
                return self.stopped((min(self.threads), signal.SIGINT))
            case "detach" | "kill":
                self.detach(req["op"] == "kill")
            case _:
                raise ValueError("unknown debugger operation")


def reply(result):
    """One line. Memory follows it as it is: a debugger reads hundreds of megabytes when it looks up names."""
    memory = result if isinstance(result, bytes) else b""
    line = json.dumps({"bytes": len(memory)} if isinstance(result, bytes) else {"result": result})
    sys.stdout.buffer.write(line.encode() + b"\n" + memory)
    sys.stdout.buffer.flush()


def main():
    target = None
    try:
        for line in sys.stdin:
            try:
                req = json.loads(line)
                if target is None:
                    if req["op"] != "attach":
                        raise ValueError("expected attach")
                    target = PtraceTarget(resolve_pid(req.get("pid"), req.get("bundle_id")))
                    target.attach()
                    result = {"pid": target.pid, "threads": sorted(target.threads)}
                else:
                    result = target.request(req)
                reply(result)
                if not target.threads:
                    break
            except (OSError, ValueError, LookupError, TypeError) as error:
                print(json.dumps({"error": str(error)}), flush=True)
                if not target or not target.threads:
                    break
    finally:
        if target:
            target.detach()


if __name__ == "__main__":
    main()
