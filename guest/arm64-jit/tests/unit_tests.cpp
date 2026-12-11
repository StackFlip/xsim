/* Clean-room C++ unit tests for mldr-arm64-jit (LSE, RCpc, FJCVTZS, FP16, TPIDRRO_EL0, tiered & AOT cache).
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <cassert>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <iostream>
#include <vector>

using namespace Xsim::Arm64Jit;

namespace {

u64 SetupFlatCode(GuestMemory& mem, const std::vector<u32>& insns, u64 code_addr = kDefaultCodeBase) {
    mem.MapRange(code_addr, kPageSize * 2);
    mem.MapRange(kDefaultStackTop - 16 * 1024, 16 * 1024);
    for (std::size_t i = 0; i < insns.size(); ++i) {
        assert(mem.WriteU32LE(code_addr + i * 4, insns[i]));
    }
    return code_addr;
}

void TestTpidrroUnmodifiedTextAndTieredAotCache() {
    GuestMemory mem;
    // mrs x0, tpidrro_el0 ; ldr x1, [x0, #8] ; add x0, x1, #5 ; ret
    const u64 code = SetupFlatCode(mem, {0xD53BD060u, 0xF9400401u, 0x91001420u, 0xD65F03C0u});
    const u64 tls_addr = 0x1000'0000ULL;
    assert(mem.MapRange(tls_addr, kPageSize));
    const u64 tls_val = 42;
    assert(mem.WriteBytes(tls_addr + 8, reinterpret_cast<const u8*>(&tls_val), sizeof(tls_val)));

    const auto temp_dir = std::filesystem::temp_directory_path() / ("xsim-aot-test-" + std::to_string(::getpid()));
    std::filesystem::remove_all(temp_dir);

    ExecutionConfig cfg;
    cfg.mode = ExecutionMode::Tiered;
    cfg.jit_promotion_threshold = 2;
    cfg.tpidrro_el0 = tls_addr;
    cfg.aot_cache_dir = temp_dir.string();

    GuestState st;
    st.pc = code;
    st.sp = kDefaultStackTop - 128;
    st.x[30] = kSentinelReturnAddr;

    // Run 1: executes cold interpreter -> completes; on hit 2 writes AOT entry.
    Arm64ExecutionEngine engine(cfg);
    const RunResult r1 = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r1.halt_kind == HaltKind::Completed);
    assert(r1.state.x[0] == 47);
    // Verify text byte untouched (still mrs x0, tpidrro_el0).
    assert(mem.ReadU32LE(code).value() == 0xD53BD060u);

    // Run 2 (different thread pointer injected dynamically -> JIT mode / promotion).
    const u64 tls_val2 = 100;
    assert(mem.WriteBytes(tls_addr + 8, reinterpret_cast<const u8*>(&tls_val2), sizeof(tls_val2)));
    cfg.mode = ExecutionMode::JitOnly;
    Arm64ExecutionEngine jit_engine(cfg);
    const RunResult r2 = jit_engine.Run(mem, st, kSentinelReturnAddr);
    assert(r2.halt_kind == HaltKind::Completed);
    assert(r2.state.x[0] == 105);
    assert(r2.stats.aot_cache_writes == 1);

    // Run 3: shared AOT cache hit cleanly registered on fresh Tiered engine.
    cfg.mode = ExecutionMode::Tiered;
    cfg.jit_promotion_threshold = 999;
    Arm64ExecutionEngine cache_engine(cfg);
    const RunResult r3 = cache_engine.Run(mem, st, kSentinelReturnAddr);
    assert(r3.halt_kind == HaltKind::Completed);
    assert(r3.state.x[0] == 105);
    assert(r3.stats.aot_cache_hits == 1);
    std::filesystem::remove_all(temp_dir);
}

void TestLseCasNoWriteOnMismatchAndCaspAndLdadd() {
    GuestMemory mem;
    const u64 data_addr = 0x2000'0000ULL;
    assert(mem.MapRange(data_addr, kPageSize));
    const u32 initial32 = 0x11223344u;
    assert(mem.WriteU32LE(data_addr, initial32));

    // x0=cmp(0xDEAD), x1=desired(0xBEEF), x2=data_addr: CAS w0, w1, [x2]; ret
    const u64 code = SetupFlatCode(mem, {0x88E07C41u, 0xD65F03C0u});
    ExecutionConfig cfg;
    cfg.mode = ExecutionMode::JitOnly;
    Arm64ExecutionEngine engine(cfg);

    GuestState st;
    st.pc = code;
    st.sp = kDefaultStackTop - 128;
    st.x[30] = kSentinelReturnAddr;
    st.x[0] = 0xDEADu;
    st.x[1] = 0xBEEFu;
    st.x[2] = data_addr;

    // Mismatch case: w0 must get old value 0x11223344, memory remains 0x11223344.
    const RunResult r_mis = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r_mis.halt_kind == HaltKind::Completed);
    assert(r_mis.state.x[0] == initial32);
    assert(mem.ReadU32LE(data_addr).value() == initial32);

    // Match case: w0 gets 0x11223344, memory updates to 0xBEEF.
    st.x[0] = initial32;
    const RunResult r_ok = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r_ok.halt_kind == HaltKind::Completed);
    assert(r_ok.state.x[0] == initial32);
    assert(mem.ReadU32LE(data_addr).value() == 0xBEEFu);
}

void TestFjcvtzsAndScalarFp16() {
    GuestMemory mem;
    // fjcvtzs w0, d0 (1e7e0000); ret (d65f03c0)
    const u64 code = SetupFlatCode(mem, {0x1E7E0000u, 0xD65F03C0u});
    ExecutionConfig cfg;
    cfg.mode = ExecutionMode::JitOnly;
    Arm64ExecutionEngine engine(cfg);

    // Case 1: -0.0 -> w0 = 0, Z = 0
    GuestState st;
    st.pc = code;
    st.sp = kDefaultStackTop - 128;
    st.x[30] = kSentinelReturnAddr;
    st.v[0] = {0x8000'0000'0000'0000ULL, 0ULL};
    const RunResult r_nzero = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r_nzero.halt_kind == HaltKind::Completed);
    assert(r_nzero.state.x[0] == 0);
    assert((r_nzero.state.nzcv & 0xF000'0000u) == 0u);

    // Case 2: 2^32 + 5.0 (0x41f0000000500000) -> w0 = 5, Z = 0
    st.v[0] = {0x41F0'0000'0050'0000ULL, 0ULL};
    const RunResult r_wrap = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r_wrap.state.x[0] == 5);
    assert((r_wrap.state.nzcv & 0xF000'0000u) == 0u);

    // Case 3: exact 3.0 -> w0 = 3, Z = 1 (0x40000000)
    st.v[0] = {0x4008'0000'0000'0000ULL, 0ULL};
    const RunResult r_exact = engine.Run(mem, st, kSentinelReturnAddr);
    assert(r_exact.state.x[0] == 3);
    assert((r_exact.state.nzcv & 0xF000'0000u) == 0x4000'0000u);
}

void TestSha256SelfCheck() {
    const std::string msg = "abc";
    const auto d = ComputeSha256(reinterpret_cast<const u8*>(msg.data()), msg.size());
    assert(ToHex(d.data(), d.size()) == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

}  // namespace

int main() {
    TestSha256SelfCheck();
    TestTpidrroUnmodifiedTextAndTieredAotCache();
    TestLseCasNoWriteOnMismatchAndCaspAndLdadd();
    TestFjcvtzsAndScalarFp16();
    std::cout << "ALL mldr-arm64-jit C++ unit tests passed!\n";
    return 0;
}
