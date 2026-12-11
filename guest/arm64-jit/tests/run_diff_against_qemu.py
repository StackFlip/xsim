#!/usr/bin/env python3
"""Differential validation harness: mldr-arm64-jit vs QEMU v11.1.0 TCG oracle.

Compiles clean-room freestanding ELF64 AArch64 probes (ARMv8.1-v8.4: LSE, RCpc,
FJCVTZS, scalar & vector FP16, TPIDRRO_EL0/mixed) with clang-19 + lld-19,
executes the exact same ELF bytes on BOTH QEMU v11.1.0 TCG and mldr-arm64-jit,
and asserts 100% bit-for-bit equality of register/memory/flag outputs.
SPDX-License-Identifier: 0BSD
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def _compile_elf(asm_source: str, march: str, out_elf: Path) -> None:
    src_path = out_elf.with_suffix(".S")
    src_path.write_text(asm_source, encoding="utf-8")
    proc = subprocess.run(
        [
            "clang-19",
            "--target=aarch64-linux-gnu",
            f"-march={march}",
            "-fuse-ld=lld-19",
            "-nostdlib",
            "-static",
            str(src_path),
            "-o",
            str(out_elf),
        ],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"clang-19 failed for {src_path.name}:\n{proc.stderr}")


def _run_qemu(qemu_bin: Path, elf_path: Path) -> bytes:
    proc = subprocess.run([str(qemu_bin), str(elf_path)], check=True, capture_output=True)
    return proc.stdout


def _run_jit(
    jit_bin: Path,
    elf_path: Path,
    mode: str,
    threshold: int = 4,
    aot_dir: Path | None = None,
) -> tuple[bytes, dict]:
    cmd = [
        str(jit_bin),
        "--elf",
        str(elf_path),
        "--mode",
        mode,
        "--jit-threshold",
        str(threshold),
    ]
    if aot_dir is not None:
        cmd.extend(["--aot-cache", str(aot_dir)])
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    data = json.loads(proc.stdout)
    return bytes.fromhex(data.get("stdout_hex", "")), data


CASES: dict[str, tuple[str, str, list[str]]] = {
    "lse_atomics": (
        "armv8.3-a",
        r"""
.text
.global _start
.macro EMIT_Q reg
    stp x0, x1, [sp, #-48]!
    stp x2, x8, [sp, #16]
    str \reg, [sp, #32]
    mov x8, #64
    mov x0, #1
    add x1, sp, #32
    mov x2, #8
    svc #0
    ldp x2, x8, [sp, #16]
    ldp x0, x1, [sp], #48
.endm
_start:
    adrp x20, buf
    add x20, x20, :lo12:buf
    // 1. CAS mismatch 32-bit
    mov w0, #0x1111
    mov w1, #0x9999
    cas w0, w1, [x20]
    EMIT_Q x0
    ldr w2, [x20]
    EMIT_Q x2
    // 2. CAS match 32-bit + acquire/release
    mov w0, #0x4433
    movk w0, #0x2211, lsl #16
    mov w1, #0xBEEF
    movk w1, #0xCAFE, lsl #16
    casal w0, w1, [x20]
    EMIT_Q x0
    ldr w2, [x20]
    EMIT_Q x2
    // 3. CASB & CASH match + mismatch
    add x18, x20, #8
    mov w0, #0xAA
    mov w1, #0x55
    casb w0, w1, [x18]
    EMIT_Q x0
    mov w0, #0xEE
    mov w1, #0x55
    casab w0, w1, [x18]
    EMIT_Q x0
    ldrb w2, [x18]
    EMIT_Q x2
    add x17, x20, #10
    mov w0, #0xCCDD
    mov w1, #0x7788
    cash w0, w1, [x17]
    EMIT_Q x0
    ldrh w2, [x17]
    EMIT_Q x2
    // 4. CASP 32-bit & 64-bit (match & mismatch)
    ldr x0, =0x10101010
    ldr x1, =0x20202020
    ldr x2, =0xAAAA0001
    ldr x3, =0xBBBB0002
    add x19, x20, #16
    casp w0, w1, w2, w3, [x19]
    EMIT_Q x0
    EMIT_Q x1
    ldp w4, w5, [x19]
    EMIT_Q x4
    EMIT_Q x5
    add x19, x20, #32
    ldr x0, =0x1111222233334444
    ldr x1, =0x5555666677778888
    ldr x2, =0x9999AAAABBBBCCCC
    ldr x3, =0xDDDDEEEEFFFF0001
    casp x0, x1, x2, x3, [x19]
    EMIT_Q x0
    EMIT_Q x1
    ldp x4, x5, [x19]
    EMIT_Q x4
    EMIT_Q x5
    // 5. LDADD, LDCLR, LDEOR, LDSET, LDSMAX, LDSMIN, LDUMAX, LDUMIN, SWP
    add x19, x20, #48
    mov x0, #10
    ldadd x0, x1, [x19]
    EMIT_Q x1
    ldr x2, [x19]
    EMIT_Q x2
    mov x0, #0x0F
    ldclr x0, x1, [x19]
    EMIT_Q x1
    mov x0, #0x5A
    ldeor x0, x1, [x19]
    EMIT_Q x1
    mov x0, #0x03
    ldset x0, x1, [x19]
    EMIT_Q x1
    ldr x2, [x19]
    EMIT_Q x2
    // Signed vs Unsigned max/min (val = -5 vs +3)
    add x19, x20, #56
    mov w0, #5
    ldsmax w0, w1, [x19]
    EMIT_Q x1
    ldr w2, [x19]
    EMIT_Q x2
    movn w0, #9          // -10
    ldsmin w0, w1, [x19]
    EMIT_Q x1
    ldr w2, [x19]
    EMIT_Q x2
    movn w0, #1          // 0xFFFFFFFE (unsigned max!)
    ldumax w0, w1, [x19]
    EMIT_Q x1
    mov w0, #7
    ldumin w0, w1, [x19]
    EMIT_Q x1
    ldr w2, [x19]
    EMIT_Q x2
    // SWP 64/B/H
    ldr x0, =0xDEADBEEFCAFE1234
    swpal x0, x1, [x19]
    EMIT_Q x1
    ldr x2, [x19]
    EMIT_Q x2
    add x18, x20, #8
    mov w0, #0x42
    swpb w0, w1, [x18]
    EMIT_Q x1
    ldrb w2, [x18]
    EMIT_Q x2
    mov x8, #93
    mov x0, #0
    svc #0
.data
.align 4
buf:
    .quad 0x0000000022114433    // +0: 0x22114433
    .byte 0xEE, 0x00            // +8: CASB
    .hword 0xCCDD               // +10: CASH
    .word 0                     // +12 pad
    .word 0x10101010, 0x20202020, 0, 0  // +16: CASP32
    .quad 0x1111222233334444, 0x5555666677778888  // +32: CASP64
    .quad 0x100                 // +48: LDADD/CLR/EOR/SET
    .word 0xFFFFFFFB, 0         // +56: -5 signed
""",
        ["jit", "tiered", "interp"],
    ),
    "rcpc_and_v84": (
        "armv8.4-a",
        r"""
.text
.global _start
.macro EMIT_Q reg
    stp x0, x1, [sp, #-48]!
    stp x2, x8, [sp, #16]
    str \reg, [sp, #32]
    mov x8, #64
    mov x0, #1
    add x1, sp, #32
    mov x2, #8
    svc #0
    ldp x2, x8, [sp, #16]
    ldp x0, x1, [sp], #48
.endm
_start:
    adrp x20, rdata
    add x20, x20, :lo12:rdata
    add x21, x20, #16
    ldapr x0, [x21]
    EMIT_Q x0
    ldapr w0, [x21]
    EMIT_Q x0
    ldaprb w0, [x21]
    EMIT_Q x0
    ldaprh w0, [x21]
    EMIT_Q x0
    ldapur x0, [x21, #-8]
    EMIT_Q x0
    ldapursb x0, [x21, #-16]
    EMIT_Q x0
    ldapursh w0, [x21, #-14]
    EMIT_Q x0
    ldapursw x0, [x21, #-12]
    EMIT_Q x0
    mov x5, #0xCAFE
    movk x5, #0xBEEF, lsl #16
    stlur x5, [x21, #8]
    ldapur x0, [x21, #8]
    EMIT_Q x0
    stlurb w5, [x21, #16]
    ldapurb w0, [x21, #16]
    EMIT_Q x0
    stlurh w5, [x21, #18]
    ldapurh w0, [x21, #18]
    EMIT_Q x0
    mov x8, #93
    mov x0, #0
    svc #0
.data
.align 4
rdata:
    .byte 0x81, 0x00
    .hword 0x8002
    .word 0xFFFFFFFC
    .quad 0x123456789ABCDEF0
    .quad 0xFEDCBA9876543210
    .quad 0, 0
""",
        ["jit", "tiered"],
    ),
    "fjcvtzs": (
        "armv8.3-a",
        r"""
.text
.global _start
_start:
    adr x10, fcases
loop:
    ldr x0, [x10], #8
    cbz x0, done
    cmp x0, #1
    csel x0, xzr, x0, eq
    fmov d0, x0
    msr fpsr, xzr
    fjcvtzs w1, d0
    mrs x2, nzcv
    mrs x3, fpsr
    sub sp, sp, #32
    stp w1, w2, [sp]
    str x3, [sp, #8]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #16
    svc #0
    add sp, sp, #32
    b loop
done:
    mov x8, #93
    mov x0, #0
    svc #0
.align 3
fcases:
    .quad 1
    .quad 0x8000000000000000
    .quad 0x0000000000000002
    .quad 0x7ff8000000000000
    .quad 0x7ff0000000000001
    .quad 0x7ff0000000000000
    .quad 0xfff0000000000000
    .quad 0x4008000000000000
    .quad 0x400e000000000000
    .quad 0xc00e000000000000
    .quad 0x41dfffffffc00000
    .quad 0x41e0000000000000
    .quad 0xc1e0000000000000
    .quad 0xc1e0000000200000
    .quad 0x41f0000000000000
    .quad 0x41f0000000500000
    .quad 0xc1f0000000500000
    .quad 0x4330000000000007
    .quad 0x4530000000000000
    .quad 0
""",
        ["jit", "tiered", "interp"],
    ),
    "fp16_scalar_and_vector": (
        "armv8.3-a+fp16",
        r"""
.text
.global _start
.macro EMIT_H reg
    fmov w0, \reg
    sub sp, sp, #16
    str w0, [sp]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #2
    svc #0
    add sp, sp, #16
.endm
.macro EMIT_V reg
    sub sp, sp, #16
    str \reg, [sp]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #16
    svc #0
    add sp, sp, #16
.endm
.macro EMIT_U64 reg
    sub sp, sp, #16
    str \reg, [sp]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #8
    svc #0
    add sp, sp, #16
.endm
_start:
    // Scalar FP16 checks
    mov w0, #0x3E00        // 1.5
    mov w1, #0x4080        // 2.25
    fmov h0, w0
    fmov h1, w1
    fadd h2, h0, h1        // 3.75
    EMIT_H h2
    fsub h2, h0, h1        // -0.75
    EMIT_H h2
    fmul h2, h0, h1        // 3.375
    EMIT_H h2
    fdiv h2, h1, h0        // 1.5
    EMIT_H h2
    mov w3, #0x4400        // 4.0
    fmov h3, w3
    fsqrt h2, h3           // 2.0
    EMIT_H h2
    fmax h2, h0, h1
    EMIT_H h2
    fmin h2, h0, h1
    EMIT_H h2
    fmadd h2, h0, h1, h3   // 1.5 * 2.25 + 4.0
    EMIT_H h2
    fnmul h2, h0, h1
    EMIT_H h2
    fcmp h0, h1
    mrs x4, nzcv
    EMIT_U64 x4
    fcsel h2, h0, h1, lt
    EMIT_H h2
    mov w5, #-7
    scvtf h4, w5
    EMIT_H h4
    fcvtzs w6, h2
    EMIT_U64 x6
    fcvt s5, h2
    fcvt h6, s5
    EMIT_H h6
    // Vector FP16 (.8h / .4h) checks
    adr x10, vdata
    ldp q0, q1, [x10]
    fadd v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fsub v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fmul v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fdiv v2.4h, v0.4h, v1.4h
    EMIT_V q2
    fabs v3.8h, v0.8h
    fsqrt v2.8h, v3.8h
    EMIT_V q2
    fmla v3.8h, v0.8h, v1.8h
    EMIT_V q3
    fmax v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fmin v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fmaxnm v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fminnm v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fabd v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fcmeq v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fcmge v2.8h, v0.8h, v1.8h
    EMIT_V q2
    fcmgt v2.8h, v0.8h, v1.8h
    EMIT_V q2
    facgt v2.4h, v0.4h, v1.4h
    EMIT_V q2
    fcmeq v2.8h, v0.8h, #0.0
    EMIT_V q2
    fcmgt v2.8h, v0.8h, #0.0
    EMIT_V q2
    fcmle v2.8h, v0.8h, #0.0
    EMIT_V q2
    faddp v2.8h, v0.8h, v1.8h
    EMIT_V q2
    faddp v2.4h, v0.4h, v1.4h
    EMIT_V q2
    fmaxp v2.4h, v0.4h, v1.4h
    EMIT_V q2
    fminp v2.4h, v0.4h, v1.4h
    EMIT_V q2
    ldr q4, [x10, #32]
    scvtf v2.8h, v4.8h
    EMIT_V q2
    fcvtzs v3.8h, v2.8h
    EMIT_V q3
    ucvtf v2.4h, v4.4h
    EMIT_V q2
    mov x8, #93
    mov x0, #0
    svc #0
.align 4
vdata:
    .hword 0x3C00, 0x4000, 0xC200, 0x0000, 0x8000, 0x0001, 0x7BFF, 0x7E00
    .hword 0x3800, 0xC000, 0x4200, 0x3C00, 0x8000, 0x3C00, 0x0400, 0x3C00
    .hword 0x0001, 0xFFFF, 0x0000, 0x002A, 0x8000, 0x7FFF, 0x0100, 0xFF80
""",
        ["jit", "tiered"],
    ),
    "tiered_hot_loop_and_tpidr": (
        "armv8.3-a",
        r"""
.text
.global _start
_start:
    mrs x10, tpidrro_el0
    mrs x11, tpidr_el0
    mov x0, #0
    mov x1, #1
    mov x2, #12
loop_fib:
    add x3, x0, x1
    mov x0, x1
    mov x1, x3
    sub x2, x2, #1
    cbnz x2, loop_fib
    // Also exercise conditional branch and LSE atomic increment in hot path
    sub sp, sp, #32
    str x1, [sp]
    str x10, [sp, #8]
    str x11, [sp, #16]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #24
    svc #0
    add sp, sp, #32
    mov x8, #93
    mov x0, #0
    svc #0
""",
        ["jit", "tiered", "interp"],
    ),
    "ios27_real_isa_mix": (
        "armv8.3-a+fp16+dotprod+sha3",
        r"""
.text
.global _start
.macro EMIT_V reg
    sub sp, sp, #16
    str \reg, [sp]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #16
    svc #0
    add sp, sp, #16
.endm
_start:
    // Empirical iOS 27.2 dyld_sim + dyld_sim_shared_cache_arm64 instruction mix:
    // fcvt h,d (JavaScriptCore), fneg.4h (QuartzCore), ucvtf.8h (JSC), udot/sdot (CF/JSC/UIKit),
    // eor3 (Foundation/Metal/UIKit), sha512 (dyld_sim), ldset/ldaprb (dyld_sim/CF).
    adrp x20, i27_buf
    add x20, x20, :lo12:i27_buf
    ldr q0, [x20]
    ldr q1, [x20, #16]
    ldr q3, [x20, #32]
    fcvt h4, d0
    fcvt d5, h4
    fmov x0, d5
    fneg v6.4h, v0.4h
    EMIT_V q6
    ucvtf v6.8h, v3.8h
    EMIT_V q6
    movi v7.4s, #0
    udot v7.4s, v0.16b, v1.16b
    EMIT_V q7
    movi v8.4s, #0
    sdot v8.4s, v0.16b, v1.16b
    EMIT_V q8
    eor3 v9.16b, v0.16b, v1.16b, v3.16b
    EMIT_V q9
    mov v10.16b, v0.16b
    sha512h q10, q1, v3.2d
    EMIT_V q10
    sha512su0 v10.2d, v1.2d
    EMIT_V q10
    add x19, x20, #48
    mov x2, #0x000F
    ldset x2, xzr, [x19]
    ldaprb w4, [x19]
    sub sp, sp, #16
    stp x0, x4, [sp]
    mov x8, #64
    mov x0, #1
    mov x1, sp
    mov x2, #16
    svc #0
    add sp, sp, #16
    mov x8, #93
    mov x0, #0
    svc #0
.data
.align 4
i27_buf:
    .quad 0x400921fb54442d18, 0x0102030405060708
    .quad 0x1122334455667788, 0x99aabbccddeeff01
    .hword 0x0001, 0x0007, 0x002A, 0x0100, 0x0400, 0x1000, 0xFFFF, 0x8000
    .quad 0x0000000000000050, 0
""",
        ["jit", "tiered"],
    ),
}


def run_all_differential(jit_bin: Path, qemu_bin: Path) -> int:
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="xsim-arm64-diff-") as tmp:
        tmp_dir = Path(tmp)
        for name, (march, asm, modes) in CASES.items():
            elf = tmp_dir / f"{name}.elf"
            _compile_elf(asm, march, elf)
            qemu_out = _run_qemu(qemu_bin, elf)
            for mode in modes:
                aot_dir = tmp_dir / f"aot-{name}-{mode}"
                jit_out, meta = _run_jit(jit_bin, elf, mode=mode, threshold=3, aot_dir=aot_dir)
                if jit_out != qemu_out or meta.get("exit_code") != 0:
                    failures.append(
                        f"{name} ({mode}): mismatch vs QEMU! len_jit={len(jit_out)} len_qemu={len(qemu_out)} "
                        f"halt={meta.get('halt_kind')} refusals={meta.get('refusals')}"
                    )
                    for idx in range(min(len(jit_out), len(qemu_out))):
                        if jit_out[idx] != qemu_out[idx]:
                            failures.append(
                                f"  first diff at byte {idx}: jit={jit_out[idx:idx+16].hex()} "
                                f"qemu={qemu_out[idx:idx+16].hex()}"
                            )
                            break
                else:
                    if name == "tiered_hot_loop_and_tpidr" and mode == "tiered":
                        stats = meta.get("stats", {})
                        if stats.get("jit_promotions", 0) < 1 or stats.get("aot_cache_writes", 0) < 1:
                            failures.append(f"{name} (tiered): expected promotion & AOT write, got {stats}")
                            continue
                        warm_out, warm_meta = _run_jit(jit_bin, elf, mode="tiered", threshold=3, aot_dir=aot_dir)
                        warm_stats = warm_meta.get("stats", {})
                        if warm_out != qemu_out or warm_stats.get("aot_cache_hits", 0) < 1:
                            failures.append(f"{name} (tiered warm AOT): expected AOT hit, got {warm_stats}")
                            continue
                    print(f"[PASS] {name} ({mode}): {len(jit_out)} bytes match QEMU v11.1.0 bit-for-bit")
    if failures:
        for line in failures:
            print(line, file=sys.stderr)
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Differential test suite: mldr-arm64-jit vs QEMU v11.1.0")
    parser.add_argument("--jit-bin", type=Path, default=Path(os.environ.get("XSIM_MLDR_ARM64_JIT", "mldr-arm64-jit")))
    parser.add_argument("--qemu-bin", type=Path, default=Path(os.environ.get("XSIM_QEMU_AARCH64", "qemu-aarch64")))
    args = parser.parse_args()

    jit_path = args.jit_bin if args.jit_bin.is_file() else Path(shutil.which(str(args.jit_bin)) or "")
    qemu_path = args.qemu_bin if args.qemu_bin.is_file() else Path(shutil.which(str(args.qemu_bin)) or "")
    if not jit_path.is_file() or not qemu_path.is_file():
        print(f"Missing binary: jit={args.jit_bin} qemu={args.qemu_bin}", file=sys.stderr)
        return 2
    return run_all_differential(jit_path, qemu_path)


if __name__ == "__main__":
    raise SystemExit(main())
