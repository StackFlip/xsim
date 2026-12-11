# iOS 27.2 (`24B8117`) ARM64 Simulator Runtime ISA & Binary Scan

This document records the clean-room, read-only `apfs-fuse` and Mach-O inventory
findings from Apple's unmodified `ios_27.2_arm64_24B8117.dmg` runtime image
(SHA-256 `74d6fe0b3a20e0b8239cb3c73a5baaa7e83562bc550c99152b43a29b5569e49b`,
8,315,434,484 bytes). All measurements come directly from `runtime/scan_ios27_arm64.py`
and `llvm-objdump-19` disassembly of the runtime binaries and `dyld_sim_shared_cache_arm64`.

## 1. Runtime Identity & Architecture Split

| Metric | Measured Value |
| --- | --- |
| Product / Version / Build | `iPhone OS` `27.2` (`24B8117`) |
| BuildID / SystemImageID | `39112EDC-CCB3-11F1-BB83-5CBECD93ECB2` / `85DC75E8-17FB-4FF6-A334-F23CB1FBEF3C` |
| Standalone Mach-O files scanned | `2,064` (full `RuntimeRoot` binary walk) |
| Embedded `dyld_sim_shared_cache_arm64` dylibs | `1,789` (subcaches `dyld_sim_shared_cache_arm64` + `.01`) |
| `x86_64` slices present | `0` (`x86_64_present = false`, `arm64_only = true`) |
| Standalone slice counts | `arm64`: `2,067` (`ARM64_ALL`: `2,064`, `ARM64_ALL(12)`: `3`), `arm64e`: `3` |
| Shared-cache embedded dylib subtypes | `1,789 / 1,789` pure `arm64` (`CPU_SUBTYPE_ARM64_ALL = 0`, `ptrauth_abi = 0`) |
| Non-16 KiB aligned ARM64 slices | `0` (`non_16k_aligned_arm64_slices = []`) |

### Analysis of the 3 `arm64e` Slices

Out of all `2,064` standalone Mach-O files and `1,789` shared-cache dylibs, **zero**
iOS guest binaries use `arm64e` or Pointer Authentication ABI (`ptrauth_abi != 0`).
The only `3` `arm64e` slices are macOS (`minos = 11.0.0`) host-side universal fat binaries:

1. `usr/lib/system/host/liblaunch_sim.dylib` (`ARM64_ALL`, `ARM64E` `ptrauth_abi=128`, `ARM64_ALL(12)` `ptrauth_abi=128`)
2. `usr/sbin/iokitsimd` (`ARM64_ALL`, `ARM64E` `ptrauth_abi=128`, `ARM64_ALL(12)` `ptrauth_abi=128`)
3. `sbin/launchd_sim_trampoline` (`ARM64_ALL`, `ARM64E` `ptrauth_abi=128`, `ARM64_ALL(12)` `ptrauth_abi=128`)

Every one of those three fat binaries ships a clean `arm64` `ARM64_ALL` (`ptrauth_abi = 0`) slice alongside its macOS `arm64e` slice, and core Linux simulator runtime execution replaces host macOS bridges natively.

## 2. Core On-Disk Priority Binaries & `TPIDRRO_EL0`

- **`usr/lib/dyld_sim`** (`76,125` instructions, `ARM64_ALL`, `ptrauth_abi = 0`, `minos/sdk = 27.2.0`):
  - `lse`: `16` (e.g., `ldset xzr, x8, [x8]`, `ldadd x8, x8, [x9]`)
  - `rcpc`: `3` (e.g., `ldapr x9, [x8]`)
  - `sha512`: `40` (`sha512h.2d`, `sha512h2.2d`, `sha512su0.2d`, `sha512su1.2d`)
  - `mte`: `10` (`irg x22, x22, x8` — guarded dynamically by `tbz w9, #0x0` capability check)
  - `sysreg_mrs`: `2` — both `TPIDRRO_EL0` in `_os_unfair_lock_assert_owner` (`mrs x8, TPIDRRO_EL0; and x8, x8, #0xfffffffffff8; ldr w8, [x8, #0x18]`), confirming zero-patch Cell 3 `SIGSEGV` and Cell 4 JIT `TPIDRRO_EL0` contracts directly against real iOS 27.2.
  - `pauth`: `0`, `bti`: `0`
- **`sbin/launchd_sim`** (`66,637` instructions, `ARM64_ALL`, `ptrauth_abi = 0`, `minos/sdk = 27.2.0`):
  - `lse`: `4`, `rcpc`: `3`, `pauth`: `0`, `bti`: `0`
- **`System/Library/CoreServices/SpringBoard.app/SpringBoard`**:
  - Small executable stub (`4` bytes `__text`) branching into `SpringBoard.framework` in `dyld_sim_shared_cache_arm64`.

## 3. Shared Cache (`dyld_sim_shared_cache_arm64` + `.01`)

`dyld_sim_shared_cache_arm64` (`2,039,136,256` bytes, magic `dyld_v1   arm64`) and
`dyld_sim_shared_cache_arm64.01` (`1,724,612,608` bytes) store all `1,789` framework and
system dylib images (`__TEXT` mapping `0x1c0000000`, `1.64 GiB`). Disassembling `__TEXT,__text`
across core embedded dylibs yields:

| Embedded Dylib | `__text` KiB | LSE | RCpc | FJCVTZS | FP16 (Scalar / Vector) | DotProd | SHA3 (`EOR3`) | MTE | PAuth / BTI |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `/usr/lib/libobjc.A.dylib` | `167` | `62` | `27` | `0` | `0 / 0` | `0` | `0` | `0` | `0 / 0` |
| `/usr/lib/system/libdispatch.dylib` | `238` | `671` | `9` | `0` | `0 / 0` | `0` | `0` | `0` | `0 / 0` |
| `/usr/lib/system/libsystem_malloc.dylib` | `259` | `97` | `9` | `0` | `0 / 0` | `0` | `0` | `143` | `0 / 0` |
| `/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation` | `1,854` | `285` | `7` | `0` | `0 / 0` | `2` | `0` | `0` | `0 / 0` |
| `/System/Library/Frameworks/Foundation.framework/Foundation` | `11,246` | `416` | `0` | `0` | `3 / 0` | `0` | `1` | `0` | `0 / 0` |
| `/System/Library/Frameworks/QuartzCore.framework/QuartzCore` | `3,014` | `2,155` | `82` | `0` | `618 / 57` | `0` | `0` | `0` | `0 / 0` |
| `/System/Library/Frameworks/Metal.framework/Metal` | `1,429` | `268` | `26` | `0` | `7 / 0` | `0` | `1` | `0` | `0 / 0` |
| `/System/Library/Frameworks/JavaScriptCore.framework/JavaScriptCore` | `26,823` | `42,484` | `2,539` | `901` | `489 / 318` | `137` | `7` | `0` | `0 / 0` |
| `/System/Library/PrivateFrameworks/UIKitCore.framework/UIKitCore` | `25,880` | `136` | `18` | `0` | `0 / 0` | `10` | `5` | `0` | `0 / 0` |

Representative disassembled instructions observed directly in the shared cache include
`ldset w9, w8, [x8]` (`libobjc`), `ldaprb w8, [x8]` (`CoreFoundation`), `ldapr w9, [x9]`
and `fneg v30.4h, v29.4h` (`QuartzCore`), `fcvt h0, d0`, `ucvtf v0.8h, v0.8h`,
`fjcvtzs w8, d8`, `udot v17.4s, v1.16b, v5.16b`, and `mrs x8, CNTVCT_EL0` (`JavaScriptCore`),
and `eor3` (`Foundation`, `UIKitCore`).

## 4. Compatibility Conclusions for Cell 3 and Cell 4

1. **No `arm64e`, PAuth, or BTI blocker on iOS 27.2 guest execution:** Core userland (`dyld_sim`, `launchd_sim`, and all `1,789` shared-cache dylibs) targets baseline `arm64` (`ARM64_ALL`, `ptrauth_abi = 0`) with `0` `PAuth` and `0` `BTI` instructions observed.
2. **Strict `16 KiB` Mach-O segment alignment everywhere:** `0` non-`16 KiB`-aligned ARM64 Mach-O segments exist across `2,064` scanned files, matching `mldr_get_macho_page_size()` (`16 KiB` floor) and `xsim-core` `PageSizePolicy`.
3. **ARMv8.1–v8.4 ISA requirements confirmed live:**
   - `LSE` atomics (`LDSET`, `LDADD`, `CAS`, `SWP`), `RCpc` (`LDAPR*`), `FJCVTZS`, scalar+vector `FP16` (`FCVT h,d`, `FNEG.4h`, `UCVTF.8h`), `DotProd` (`UDOT`/`SDOT`), `SHA512`, and `SHA3` (`EOR3`) are all exercised in iOS 27.2 system code and verified differentially in `guest/arm64-jit` against `QEMU v11.1.0` (`run_diff_against_qemu.py`).
   - `MTE` instructions (`IRG`, `LDG`) appear in `dyld_sim` (`10`) and `libsystem_malloc.dylib` (`143`) behind runtime CPU capability guards (`tbz` / commpage checks), so exposing `MTE = 0` keeps them safely off-path; if encountered unguarded, `mldr-arm64-jit` halts truthfully via `RefusalRecord`.
   - `JavaScriptCore` also contains `150` implementation-defined `MRS` words (`S3_6_C15_C1_5`, `S3_4_C15_C2_7`) probed alongside `CNTVCT_EL0` / `CNTFRQ_EL0`.
