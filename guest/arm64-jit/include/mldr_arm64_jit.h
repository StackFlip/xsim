/* Clean-room x86_64 -> ARM64 user-mode execution runtime (mldr-arm64-jit).
 * Built directly over upstream 0BSD dynarmic (a4660158) with ZERO in-memory Apple text patching.
 * SPDX-License-Identifier: 0BSD
 */

#pragma once

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

namespace Xsim::Arm64Jit {

using u8 = std::uint8_t;
using u16 = std::uint16_t;
using u32 = std::uint32_t;
using u64 = std::uint64_t;
using Vector128 = std::array<u64, 2>;

inline constexpr u64 kPageSize = 4096;
inline constexpr u64 kDefaultCodeBase = 0x0000'0000'0040'0000ULL;
inline constexpr u64 kDefaultStackTop = 0x0000'7FFF'FF00'0000ULL;
inline constexpr u64 kSentinelReturnAddr = 0x0000'DEAD'BEEF'0000ULL;

enum class ExecutionMode : u8 {
    JitOnly = 0,
    InterpreterOnly = 1,
    Tiered = 2,
};

enum class HaltKind : u8 {
    Completed = 0,
    ExitSyscall = 1,
    StepLimit = 2,
    MemoryFault = 3,
    UnimplementedInstruction = 4,
    UnsupportedSupervisorCall = 5,
    Breakpoint = 6,
};

struct RefusalRecord {
    u64 pc = 0;
    u32 opcode = 0;
    std::string category;
    std::string detail;
};

struct ExecutionConfig {
    ExecutionMode mode = ExecutionMode::Tiered;
    u64 jit_promotion_threshold = 4;
    u64 max_steps = 2'000'000;
    u64 tpidrro_el0 = 0;
    u64 tpidr_el0 = 0;
    std::string aot_cache_dir;
    bool strict_refusals = true;
};

struct GuestState {
    std::array<u64, 31> x{};
    u64 sp = 0;
    u64 pc = 0;
    u32 nzcv = 0;
    u32 fpcr = 0;
    u32 fpsr = 0;
    u64 tpidrro_el0 = 0;
    u64 tpidr_el0 = 0;
    std::array<Vector128, 32> v{};
};

struct ExecutionStats {
    u64 steps_executed = 0;
    u64 interp_instructions = 0;
    u64 jit_blocks_entered = 0;
    u64 jit_promotions = 0;
    u64 aot_cache_hits = 0;
    u64 aot_cache_misses = 0;
    u64 aot_cache_writes = 0;
};

struct RunResult {
    HaltKind halt_kind = HaltKind::Completed;
    int exit_code = 0;
    u64 fault_addr = 0;
    GuestState state{};
    ExecutionStats stats{};
    std::string stdout_bytes{};
    std::vector<RefusalRecord> refusals{};
};

/// Clean-room 4 KiB-paged sparse guest address space supporting safe atomic ops across threads.
class GuestMemory {
public:
    static constexpr u32 kPermRead = 1U << 0;
    static constexpr u32 kPermWrite = 1U << 1;
    static constexpr u32 kPermExec = 1U << 2;

    bool MapRange(u64 vaddr, u64 size, u32 perms = kPermRead | kPermWrite | kPermExec);
    bool WriteBytes(u64 vaddr, const u8* src, std::size_t len);
    bool ReadBytes(u64 vaddr, u8* dst, std::size_t len) const;

    bool WriteU32LE(u64 vaddr, u32 value);
    std::optional<u32> ReadU32LE(u64 vaddr) const;

    template<typename T>
    std::optional<T> AtomicLoad(u64 vaddr) const;

    template<typename T>
    bool AtomicStore(u64 vaddr, T value);

    template<typename T>
    bool AtomicCompareExchange(u64 vaddr, T& expected, T desired);

    std::optional<Vector128> AtomicLoad128(u64 vaddr) const;
    bool AtomicCompareExchange128(u64 vaddr, Vector128& expected, Vector128 desired);

    std::optional<u32> PermissionsAt(u64 vaddr) const;
    std::vector<u8> ComputeSha256Page(u64 page_vaddr) const;
    std::string HexSha256MemoryDigest(const std::vector<std::pair<u64, u64>>& ranges) const;

private:
    struct alignas(16) Page {
        std::array<u8, kPageSize> bytes{};
        u32 perms = kPermRead | kPermWrite | kPermExec;
    };

    const Page* FindPageLocked(u64 page_base) const;
    Page* FindPageMutableLocked(u64 page_base);

    mutable std::mutex mu_;
    std::unordered_map<u64, std::shared_ptr<Page>> pages_;
};

/// Clean-room SHA-256 helper (used for shared-page AOT translation cache keys and memory verification).
std::array<u8, 32> ComputeSha256(const u8* data, std::size_t len);
std::string ToHex(const u8* data, std::size_t len);

/// Shared-page AOT translation cache keyed by SHA-256 of immutable guest code pages.
class SharedAotCache {
public:
    struct Entry {
        std::string page_sha256;
        u64 entry_offset = 0;
        u32 instruction_count = 0;
        u32 isa_flags = 0;
        u64 created_epoch_sec = 0;
    };

    explicit SharedAotCache(std::string cache_dir);

    bool Enabled() const noexcept { return !cache_dir_.empty(); }
    std::optional<Entry> LookupPageEntry(const std::string& page_sha256, u64 entry_offset) const;
    bool StorePageEntry(const Entry& entry) const;

private:
    std::string cache_dir_;
};

/// ELF64 EM_AARCH64 static PT_LOAD loader for running clang-19 differential binaries unchanged.
struct LoadedElf {
    u64 entry_pc = 0;
    u64 stack_top = kDefaultStackTop;
    std::vector<std::pair<u64, u64>> mapped_ranges;
};

bool LoadAArch64ElfFile(const std::string& path, GuestMemory& mem, LoadedElf& out, std::string& error_out);

/// Clean-room ARMv8.0-v8.3 cold interpreter tier for low-frequency / startup paths before JIT promotion.
class ColdInterpreter {
public:
    enum class StepOutcome : u8 {
        Stepped = 0,
        PromoteToJit = 1,
        SupervisorCall = 2,
        Returned = 3,
        Fault = 4,
        Unimplemented = 5,
        Breakpoint = 6,
    };

    struct StepResult {
        StepOutcome outcome = StepOutcome::Stepped;
        u64 detail_value = 0;
        std::string category;
        std::string detail;
    };

    static StepResult StepOne(GuestState& state, GuestMemory& mem);
};

/// Combined tiered/JIT/interpreter ARM64 execution host backed by patched 0BSD dynarmic.
class Arm64ExecutionEngine {
public:
    explicit Arm64ExecutionEngine(ExecutionConfig config);

    RunResult Run(GuestMemory& mem, GuestState initial_state, u64 stop_pc = kSentinelReturnAddr);

private:
    ExecutionConfig config_;
    SharedAotCache aot_cache_;
};

}  // namespace Xsim::Arm64Jit
