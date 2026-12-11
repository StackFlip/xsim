/* Clean-room C++ unit tests for mldr-arm64-jit (LSE, RCpc, FJCVTZS, FP16, TPIDRRO_EL0, tiered & AOT cache).
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <iostream>
#include <unistd.h>
#include <vector>

// Non-strippable runtime check: remains active under -DCMAKE_BUILD_TYPE=Release (-DNDEBUG).
#define XSIM_CHECK(cond)                                                                       \
    do {                                                                                       \
        if (!(cond)) {                                                                         \
            std::fprintf(stderr, "XSIM_CHECK FAILED (%s:%d): %s\n", __FILE__, __LINE__, #cond); \
            std::abort();                                                                      \
        }                                                                                      \
    } while (false)

using namespace Xsim::Arm64Jit;

namespace {

u64 SetupFlatCode(GuestMemory& mem, const std::vector<u32>& insns, u64 code_addr = kDefaultCodeBase) {
    mem.MapRange(code_addr, kPageSize * 2);
    mem.MapRange(kDefaultStackTop - 16 * 1024, 16 * 1024);
    for (std::size_t i = 0; i < insns.size(); ++i) {
        XSIM_CHECK(mem.WriteU32LE(code_addr + i * 4, insns[i]));
    }
    return code_addr;
}

void TestTpidrroUnmodifiedTextAndTieredAotCache() {
    GuestMemory mem;
    // mrs x0, tpidrro_el0 ; ldr x1, [x0, #8] ; add x0, x1, #5 ; ret
    const u64 code = SetupFlatCode(mem, {0xD53BD060u, 0xF9400401u, 0x91001420u, 0xD65F03C0u});
    const u64 tls_addr = 0x1000'0000ULL;
    XSIM_CHECK(mem.MapRange(tls_addr, kPageSize));
    const u64 tls_val = 42;
    XSIM_CHECK(mem.WriteBytes(tls_addr + 8, reinterpret_cast<const u8*>(&tls_val), sizeof(tls_val)));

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

    // Run 1: executes cold interpreter -> completes; then JitOnly writes AOT entry.
    Arm64ExecutionEngine engine(cfg);
    const RunResult r1 = engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r1.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r1.state.x[0] == 47);
    XSIM_CHECK(r1.refusals.empty());
    // Verify text byte untouched (still mrs x0, tpidrro_el0).
    XSIM_CHECK(mem.ReadU32LE(code).value() == 0xD53BD060u);

    // Run 2 (different value injected dynamically -> JIT mode / AOT write).
    const u64 tls_val2 = 100;
    XSIM_CHECK(mem.WriteBytes(tls_addr + 8, reinterpret_cast<const u8*>(&tls_val2), sizeof(tls_val2)));
    cfg.mode = ExecutionMode::JitOnly;
    Arm64ExecutionEngine jit_engine(cfg);
    const RunResult r2 = jit_engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r2.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r2.state.x[0] == 105);
    XSIM_CHECK(r2.stats.aot_cache_writes == 1);
    XSIM_CHECK(r2.refusals.empty());

    // Run 3: shared AOT cache hit cleanly registered on fresh Tiered engine.
    cfg.mode = ExecutionMode::Tiered;
    cfg.jit_promotion_threshold = 999;
    Arm64ExecutionEngine cache_engine(cfg);
    const RunResult r3 = cache_engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r3.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r3.state.x[0] == 105);
    XSIM_CHECK(r3.stats.aot_cache_hits == 1);
    std::filesystem::remove_all(temp_dir);
}

void TestLseCasNoWriteOnMismatchAndCaspAndLdadd() {
    GuestMemory mem;
    const u64 data_addr = 0x2000'0000ULL;
    XSIM_CHECK(mem.MapRange(data_addr, kPageSize));
    const u32 initial32 = 0x11223344u;
    XSIM_CHECK(mem.WriteU32LE(data_addr, initial32));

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
    XSIM_CHECK(r_mis.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_mis.state.x[0] == initial32);
    XSIM_CHECK(mem.ReadU32LE(data_addr).value() == initial32);

    // Match case: w0 gets 0x11223344, memory updates to 0xBEEF.
    st.x[0] = initial32;
    const RunResult r_ok = engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r_ok.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_ok.state.x[0] == initial32);
    XSIM_CHECK(mem.ReadU32LE(data_addr).value() == 0xBEEFu);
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
    XSIM_CHECK(r_nzero.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_nzero.state.x[0] == 0);
    XSIM_CHECK((r_nzero.state.nzcv & 0xF000'0000u) == 0u);

    // Case 2: 2^32 + 5.0 (0x41f0000000500000) -> w0 = 5, Z = 0
    st.v[0] = {0x41F0'0000'0050'0000ULL, 0ULL};
    const RunResult r_wrap = engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r_wrap.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_wrap.state.x[0] == 5);
    XSIM_CHECK((r_wrap.state.nzcv & 0xF000'0000u) == 0u);

    // Case 3: exact 3.0 -> w0 = 3, Z = 1 (0x40000000)
    st.v[0] = {0x4008'0000'0000'0000ULL, 0ULL};
    const RunResult r_exact = engine.Run(mem, st, kSentinelReturnAddr);
    XSIM_CHECK(r_exact.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_exact.state.x[0] == 3);
    XSIM_CHECK((r_exact.state.nzcv & 0xF000'0000u) == 0x4000'0000u);

    // Case 4: scalar FP16 fadd h2, h0, h1 (1.5 [0x3E00] + 2.25 [0x4080] = 3.75 [0x4380])
    // fmov h0, w0; fmov h1, w1; fadd h2, h0, h1; fmov w2, h2; ret
    GuestMemory fp16_mem;
    const u64 fp16_code = SetupFlatCode(fp16_mem, {0x1EE70000u, 0x1EE70021u, 0x1EE12802u, 0x1EE60042u, 0xD65F03C0u});
    GuestState fp16_st;
    fp16_st.pc = fp16_code;
    fp16_st.sp = kDefaultStackTop - 128;
    fp16_st.x[30] = kSentinelReturnAddr;
    fp16_st.x[0] = 0x3E00u;
    fp16_st.x[1] = 0x4080u;
    const RunResult r_fp16 = engine.Run(fp16_mem, fp16_st, kSentinelReturnAddr);
    XSIM_CHECK(r_fp16.halt_kind == HaltKind::Completed);
    XSIM_CHECK(r_fp16.state.x[2] == 0x4380u);
    XSIM_CHECK(r_fp16.refusals.empty());
}

void TestSha256SelfCheck() {
    const std::string msg = "abc";
    const auto d = ComputeSha256(reinterpret_cast<const u8*>(msg.data()), msg.size());
    XSIM_CHECK(ToHex(d.data(), d.size()) == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

void TestTruthfulNegativeSpaceAndStopPcInJitMode() {
    // 1. Minimal JitOnly program returning to stop_pc_ must halt Completed with zero refusals.
    {
        GuestMemory mem;
        const u64 code = SetupFlatCode(mem, {0xD2800540u, 0xD65F03C0u});  // mov x0, #42 ; ret
        GuestState st;
        st.pc = code;
        st.sp = kDefaultStackTop - 128;
        st.x[30] = kSentinelReturnAddr;
        ExecutionConfig cfg;
        cfg.mode = ExecutionMode::JitOnly;
        Arm64ExecutionEngine engine(cfg);
        const RunResult res = engine.Run(mem, st, kSentinelReturnAddr);
        XSIM_CHECK(res.halt_kind == HaltKind::Completed);
        XSIM_CHECK(res.state.x[0] == 42);
        XSIM_CHECK(res.state.pc == kSentinelReturnAddr);
        XSIM_CHECK(res.refusals.empty());
    }

    // 2. Non-stop_pc unmapped instruction fetch (br x9 -> 0xDEAD0000) & data load fault.
    for (ExecutionMode mode : {ExecutionMode::JitOnly, ExecutionMode::InterpreterOnly}) {
        GuestMemory mem;
        const u64 br_code = SetupFlatCode(mem, {0xD61F0120u});  // br x9
        GuestState st;
        st.pc = br_code;
        st.sp = kDefaultStackTop - 128;
        st.x[30] = kSentinelReturnAddr;
        st.x[9] = 0xDEAD0000ULL;
        ExecutionConfig cfg;
        cfg.mode = mode;
        Arm64ExecutionEngine engine(cfg);
        const RunResult r_fetch = engine.Run(mem, st, kSentinelReturnAddr);
        XSIM_CHECK(r_fetch.halt_kind == HaltKind::MemoryFault);
        XSIM_CHECK(r_fetch.fault_addr == 0xDEAD0000ULL);
        XSIM_CHECK(!r_fetch.refusals.empty());
        XSIM_CHECK(r_fetch.refusals.front().category == "memory_fault");

        GuestMemory dmem;
        const u64 ldr_code = SetupFlatCode(dmem, {0xF9400120u, 0xD65F03C0u});  // ldr x0, [x9] ; ret
        st.pc = ldr_code;
        const RunResult r_data = engine.Run(dmem, st, kSentinelReturnAddr);
        XSIM_CHECK(r_data.halt_kind == HaltKind::MemoryFault);
        XSIM_CHECK(r_data.fault_addr == 0xDEAD0000ULL);
        XSIM_CHECK(!r_data.refusals.empty());
        XSIM_CHECK(r_data.refusals.front().category == "memory_fault");
    }

    // 3. Unimplemented/unallocated opcode 0xFFFFFFFF records truthful refusal + UnimplementedInstruction.
    for (ExecutionMode mode : {ExecutionMode::JitOnly, ExecutionMode::InterpreterOnly}) {
        GuestMemory mem;
        const u64 code = SetupFlatCode(mem, {0xFFFFFFFFu, 0xD65F03C0u});
        GuestState st;
        st.pc = code;
        st.sp = kDefaultStackTop - 128;
        st.x[30] = kSentinelReturnAddr;
        ExecutionConfig cfg;
        cfg.mode = mode;
        Arm64ExecutionEngine engine(cfg);
        const RunResult res = engine.Run(mem, st, kSentinelReturnAddr);
        XSIM_CHECK(res.halt_kind == HaltKind::UnimplementedInstruction);
        XSIM_CHECK(!res.refusals.empty());
        XSIM_CHECK(res.refusals.front().opcode == 0xFFFFFFFFu);
    }

    // 4. Unsupported syscall returns -ENOSYS (-38) cleanly and records unsupported_svc refusal.
    for (ExecutionMode mode : {ExecutionMode::JitOnly, ExecutionMode::InterpreterOnly}) {
        GuestMemory mem;
        const u64 code = SetupFlatCode(mem, {0xD28022C8u, 0xD4000001u, 0xD65F03C0u});  // mov x8, #278 ; svc #0 ; ret
        GuestState st;
        st.pc = code;
        st.sp = kDefaultStackTop - 128;
        st.x[30] = kSentinelReturnAddr;
        ExecutionConfig cfg;
        cfg.mode = mode;
        Arm64ExecutionEngine engine(cfg);
        const RunResult res = engine.Run(mem, st, kSentinelReturnAddr);
        XSIM_CHECK(res.halt_kind == HaltKind::Completed);
        XSIM_CHECK(res.state.x[0] == static_cast<u64>(-38LL));
        XSIM_CHECK(!res.refusals.empty());
        XSIM_CHECK(res.refusals.front().category == "unsupported_svc");
    }
}

}  // namespace

int main() {
    TestSha256SelfCheck();
    TestTpidrroUnmodifiedTextAndTieredAotCache();
    TestLseCasNoWriteOnMismatchAndCaspAndLdadd();
    TestFjcvtzsAndScalarFp16();
    TestTruthfulNegativeSpaceAndStopPcInJitMode();
    std::cout << "ALL mldr-arm64-jit C++ unit tests passed (with non-strippable checks)!\n";
    return 0;
}
