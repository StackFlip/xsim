/* Clean-room Dynarmic A64 host runtime with tiered cold-interpreter + shared-page AOT cache.
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <cstring>
#include <unordered_map>

#include "dynarmic/interface/A64/a64.h"
#include "dynarmic/interface/A64/config.h"
#include "dynarmic/interface/exclusive_monitor.h"

namespace Xsim::Arm64Jit {
namespace {

constexpr u32 kLinuxSyscallWrite = 64;
constexpr u32 kLinuxSyscallExit = 93;
constexpr u32 kLinuxSyscallExitGroup = 94;

class JitUserCallbacks final : public Dynarmic::A64::UserCallbacks {
public:
    JitUserCallbacks(GuestMemory& mem, u64 stop_pc, u64 max_steps, std::vector<RefusalRecord>& refusals)
        : mem_(mem), stop_pc_(stop_pc), ticks_remaining_(max_steps), max_steps_(max_steps), refusals_(refusals) {}

    Dynarmic::A64::Jit* jit = nullptr;
    bool completed_hit = false;
    bool memory_faulted = false;
    u64 fault_addr = 0;
    bool exit_requested = false;
    int exit_code = 0;
    bool unimplemented_hit = false;
    bool breakpoint_hit = false;
    std::string stdout_capture;

    std::optional<u32> MemoryReadCode(Dynarmic::VAddr vaddr) override {
        if (vaddr == stop_pc_) {
            // Leave HaltExecution until ExceptionRaised(stop_pc_, NoExecuteFault) executes at runtime,
            // because MemoryReadCode can be invoked speculatively at translation time.
            return std::nullopt;
        }
        return mem_.ReadU32LE(vaddr);
    }

    u8 MemoryRead8(Dynarmic::VAddr vaddr) override { return ReadTyped<u8>(vaddr); }
    u16 MemoryRead16(Dynarmic::VAddr vaddr) override { return ReadTyped<u16>(vaddr); }
    u32 MemoryRead32(Dynarmic::VAddr vaddr) override { return ReadTyped<u32>(vaddr); }
    u64 MemoryRead64(Dynarmic::VAddr vaddr) override { return ReadTyped<u64>(vaddr); }
    Dynarmic::Vector MemoryRead128(Dynarmic::VAddr vaddr) override {
        const auto val = mem_.AtomicLoad128(vaddr);
        if (!val) {
            TriggerFault(vaddr);
            return {};
        }
        return *val;
    }

    void MemoryWrite8(Dynarmic::VAddr vaddr, u8 value) override { WriteTyped<u8>(vaddr, value); }
    void MemoryWrite16(Dynarmic::VAddr vaddr, u16 value) override { WriteTyped<u16>(vaddr, value); }
    void MemoryWrite32(Dynarmic::VAddr vaddr, u32 value) override { WriteTyped<u32>(vaddr, value); }
    void MemoryWrite64(Dynarmic::VAddr vaddr, u64 value) override { WriteTyped<u64>(vaddr, value); }
    void MemoryWrite128(Dynarmic::VAddr vaddr, Dynarmic::Vector value) override {
        Vector128 v{};
        std::memcpy(v.data(), value.data(), 16);
        if (!mem_.WriteBytes(vaddr, reinterpret_cast<const u8*>(v.data()), 16)) {
            TriggerFault(vaddr);
        }
    }

    bool MemoryWriteExclusive8(Dynarmic::VAddr vaddr, u8 value, u8 expected) override {
        return mem_.AtomicCompareExchange<u8>(vaddr, expected, value);
    }
    bool MemoryWriteExclusive16(Dynarmic::VAddr vaddr, u16 value, u16 expected) override {
        return mem_.AtomicCompareExchange<u16>(vaddr, expected, value);
    }
    bool MemoryWriteExclusive32(Dynarmic::VAddr vaddr, u32 value, u32 expected) override {
        return mem_.AtomicCompareExchange<u32>(vaddr, expected, value);
    }
    bool MemoryWriteExclusive64(Dynarmic::VAddr vaddr, u64 value, u64 expected) override {
        return mem_.AtomicCompareExchange<u64>(vaddr, expected, value);
    }
    bool MemoryWriteExclusive128(Dynarmic::VAddr vaddr, Dynarmic::Vector value, Dynarmic::Vector expected) override {
        Vector128 exp{expected[0], expected[1]};
        Vector128 des{value[0], value[1]};
        return mem_.AtomicCompareExchange128(vaddr, exp, des);
    }

    void InterpreterFallback(Dynarmic::VAddr pc, std::size_t num_instructions) override {
        (void)num_instructions;
        const u32 opcode = mem_.ReadU32LE(pc).value_or(0);
        refusals_.push_back({pc, opcode, "unimplemented_instruction", "A64 opcode not translated in JIT or cold interpreter"});
        unimplemented_hit = true;
        if (jit) {
            jit->HaltExecution(Dynarmic::HaltReason::UserDefined3);
        }
    }

    void CallSVC(u32 swi) override {
        if (!jit) {
            return;
        }
        const u64 sysnum = jit->GetRegister(8);
        if (sysnum == kLinuxSyscallExit || sysnum == kLinuxSyscallExitGroup) {
            exit_requested = true;
            exit_code = static_cast<int>(jit->GetRegister(0) & 0xFFu);
            jit->HaltExecution(Dynarmic::HaltReason::UserDefined2);
            return;
        }
        if (sysnum == kLinuxSyscallWrite && jit->GetRegister(0) == 1) {
            const u64 buf = jit->GetRegister(1);
            const u64 len = std::min<u64>(jit->GetRegister(2), 65536ULL);
            std::string tmp(len, '\0');
            if (mem_.ReadBytes(buf, reinterpret_cast<u8*>(tmp.data()), len)) {
                stdout_capture += tmp;
                jit->SetRegister(0, len);
            } else {
                jit->SetRegister(0, static_cast<u64>(-14LL));
            }
            return;
        }
        const u64 pc = jit->GetPC();
        refusals_.push_back({pc, swi, "unsupported_svc", "unimplemented supervisor syscall " + std::to_string(sysnum)});
        jit->SetRegister(0, static_cast<u64>(-38LL));  // -ENOSYS (Rule 2 truthful error)
    }

    void ExceptionRaised(Dynarmic::VAddr pc, Dynarmic::A64::Exception exception) override {
        const u32 opcode = mem_.ReadU32LE(pc).value_or(0);
        if (exception == Dynarmic::A64::Exception::Yield ||
            exception == Dynarmic::A64::Exception::SendEvent ||
            exception == Dynarmic::A64::Exception::SendEventLocal ||
            exception == Dynarmic::A64::Exception::WaitForEvent ||
            exception == Dynarmic::A64::Exception::WaitForInterrupt) {
            return;
        }
        if (exception == Dynarmic::A64::Exception::NoExecuteFault) {
            if (pc == stop_pc_) {
                completed_hit = true;
                if (jit) {
                    jit->SetPC(stop_pc_);
                    jit->HaltExecution(Dynarmic::HaltReason::UserDefined1);
                }
                return;
            }
            if (jit) {
                jit->SetPC(pc);
            }
            TriggerFault(pc, "unmapped instruction fetch");
            return;
        }
        if (exception == Dynarmic::A64::Exception::Breakpoint) {
            breakpoint_hit = true;
            if (jit) {
                jit->HaltExecution(Dynarmic::HaltReason::UserDefined4);
            }
            return;
        }
        refusals_.push_back({pc, opcode, "exception", "unimplemented or reserved A64 exception"});
        unimplemented_hit = true;
        if (jit) {
            jit->SetPC(pc);
            jit->HaltExecution(Dynarmic::HaltReason::UserDefined3);
        }
    }

    void AddTicks(u64 ticks) override {
        ticks_remaining_ = (ticks >= ticks_remaining_) ? 0 : (ticks_remaining_ - ticks);
        steps_accounted_ += ticks;
    }

    u64 GetTicksRemaining() override {
        return ticks_remaining_;
    }

    u64 GetCNTPCT() override {
        return steps_accounted_;
    }

    u64 StepsAccounted() const noexcept { return steps_accounted_; }

private:
    template<typename T>
    T ReadTyped(Dynarmic::VAddr vaddr) {
        const auto val = mem_.AtomicLoad<T>(vaddr);
        if (!val) {
            TriggerFault(vaddr);
            return T{};
        }
        return *val;
    }

    template<typename T>
    void WriteTyped(Dynarmic::VAddr vaddr, T value) {
        if (!mem_.AtomicStore<T>(vaddr, value)) {
            TriggerFault(vaddr);
        }
    }

    void TriggerFault(Dynarmic::VAddr vaddr, const char* detail = "unmapped memory access") {
        if (!memory_faulted) {
            memory_faulted = true;
            fault_addr = vaddr;
            refusals_.push_back({vaddr, 0, "memory_fault", detail});
        }
        if (jit) {
            jit->HaltExecution(Dynarmic::HaltReason::MemoryAbort);
        }
    }

    GuestMemory& mem_;
    u64 stop_pc_;
    u64 ticks_remaining_;
    u64 steps_accounted_ = 0;
    u64 max_steps_;
    std::vector<RefusalRecord>& refusals_;
};

void SyncStateToJit(const GuestState& st, Dynarmic::A64::Jit& jit) {
    jit.SetRegisters(st.x);
    jit.SetSP(st.sp);
    jit.SetPC(st.pc);
    jit.SetPstate(st.nzcv);
    jit.SetFpcr(st.fpcr);
    jit.SetFpsr(st.fpsr);
    for (std::size_t i = 0; i < 32; ++i) {
        jit.SetVector(i, Dynarmic::Vector{st.v[i][0], st.v[i][1]});
    }
}

void SyncJitToState(Dynarmic::A64::Jit& jit, GuestState& st) {
    st.x = jit.GetRegisters();
    st.sp = jit.GetSP();
    st.pc = jit.GetPC();
    st.nzcv = jit.GetPstate();
    st.fpcr = jit.GetFpcr();
    st.fpsr = jit.GetFpsr();
    const auto vecs = jit.GetVectors();
    for (std::size_t i = 0; i < 32; ++i) {
        st.v[i] = Vector128{vecs[i][0], vecs[i][1]};
    }
}

}  // namespace

Arm64ExecutionEngine::Arm64ExecutionEngine(ExecutionConfig config)
    : config_(std::move(config)), aot_cache_(config_.aot_cache_dir) {}

RunResult Arm64ExecutionEngine::Run(GuestMemory& mem, GuestState state, u64 stop_pc) {
    RunResult out{};
    if (config_.tpidrro_el0 != 0) {
        state.tpidrro_el0 = config_.tpidrro_el0;
    }
    if (config_.tpidr_el0 != 0) {
        state.tpidr_el0 = config_.tpidr_el0;
    }

    std::unordered_map<u64, u64> pc_hits;
    std::unordered_map<u64, std::string> page_hashes;

    const auto page_sha_for = [&](u64 pc) -> std::string {
        const u64 page_base = pc & ~(kPageSize - 1ULL);
        const auto it = page_hashes.find(page_base);
        if (it != page_hashes.end()) {
            return it->second;
        }
        const auto raw = mem.ComputeSha256Page(page_base);
        const std::string hex = raw.empty() ? std::string() : ToHex(raw.data(), raw.size());
        page_hashes.emplace(page_base, hex);
        return hex;
    };

    // Tiered startup / InterpreterOnly execution loop
    while (out.stats.steps_executed < config_.max_steps) {
        if (state.pc == stop_pc) {
            out.halt_kind = HaltKind::Completed;
            out.state = state;
            return out;
        }

        bool should_jit = (config_.mode == ExecutionMode::JitOnly);
        if (!should_jit && config_.mode == ExecutionMode::Tiered) {
            const u64 hits = ++pc_hits[state.pc];
            const std::string sha = page_sha_for(state.pc);
            const u64 off = state.pc & (kPageSize - 1ULL);
            if (!sha.empty() && aot_cache_.Enabled()) {
                if (aot_cache_.LookupPageEntry(sha, off)) {
                    out.stats.aot_cache_hits++;
                    should_jit = true;
                } else if (hits >= config_.jit_promotion_threshold) {
                    out.stats.aot_cache_misses++;
                    should_jit = true;
                }
            } else if (hits >= config_.jit_promotion_threshold) {
                should_jit = true;
            }
        }

        if (should_jit) {
            break;
        }

        const u64 cur_pc = state.pc;
        const auto step = ColdInterpreter::StepOne(state, mem);
        if (step.outcome == ColdInterpreter::StepOutcome::Stepped) {
            out.stats.interp_instructions++;
            out.stats.steps_executed++;
            continue;
        }
        if (step.outcome == ColdInterpreter::StepOutcome::PromoteToJit) {
            if (config_.mode == ExecutionMode::InterpreterOnly) {
                out.halt_kind = HaltKind::UnimplementedInstruction;
                out.refusals.push_back({cur_pc, mem.ReadU32LE(cur_pc).value_or(0), "interpreter_unsupported", step.detail});
                out.state = state;
                return out;
            }
            break;
        }
        if (step.outcome == ColdInterpreter::StepOutcome::SupervisorCall) {
            out.stats.interp_instructions++;
            out.stats.steps_executed++;
            if (state.x[8] == kLinuxSyscallExit || state.x[8] == kLinuxSyscallExitGroup) {
                out.halt_kind = HaltKind::ExitSyscall;
                out.exit_code = static_cast<int>(state.x[0] & 0xFFu);
                out.state = state;
                return out;
            }
            if (state.x[8] == kLinuxSyscallWrite && state.x[0] == 1) {
                const u64 buf = state.x[1];
                const u64 len = std::min<u64>(state.x[2], 65536ULL);
                std::string tmp(len, '\0');
                if (mem.ReadBytes(buf, reinterpret_cast<u8*>(tmp.data()), len)) {
                    out.stdout_bytes += tmp;
                    state.x[0] = len;
                } else {
                    state.x[0] = static_cast<u64>(-14LL);
                }
                continue;
            }
            out.refusals.push_back({cur_pc, static_cast<u32>(step.detail_value), "unsupported_svc",
                                    "cold interpreter syscall " + std::to_string(state.x[8])});
            state.x[0] = static_cast<u64>(-38LL);
            continue;
        }
        if (step.outcome == ColdInterpreter::StepOutcome::Breakpoint) {
            out.halt_kind = HaltKind::Breakpoint;
            out.state = state;
            return out;
        }
        if (step.outcome == ColdInterpreter::StepOutcome::Fault) {
            out.halt_kind = HaltKind::MemoryFault;
            out.fault_addr = step.detail_value;
            out.refusals.push_back({step.detail_value, mem.ReadU32LE(cur_pc).value_or(0), step.category, step.detail});
            out.state = state;
            return out;
        }
        out.halt_kind = HaltKind::UnimplementedInstruction;
        out.refusals.push_back({cur_pc, mem.ReadU32LE(cur_pc).value_or(0), step.category, step.detail});
        out.state = state;
        return out;
    }

    if (out.stats.steps_executed >= config_.max_steps) {
        out.halt_kind = HaltKind::StepLimit;
        out.state = state;
        return out;
    }

    // Promote into Dynarmic x86_64 JIT tier (TPIDRRO_EL0 & TPIDR_EL0 injected with zero text patching).
    out.stats.jit_promotions++;
    if (aot_cache_.Enabled()) {
        const std::string sha = page_sha_for(state.pc);
        if (!sha.empty() && aot_cache_.StorePageEntry({sha, state.pc & (kPageSize - 1ULL), 1, 0x7u, 0})) {
            out.stats.aot_cache_writes++;
        }
    }

    Dynarmic::ExclusiveMonitor monitor(1);
    const u64 remaining = config_.max_steps - out.stats.steps_executed;
    JitUserCallbacks cb(mem, stop_pc, remaining, out.refusals);

    Dynarmic::A64::UserConfig jconf;
    jconf.callbacks = &cb;
    jconf.global_monitor = &monitor;
    jconf.processor_id = 0;
    jconf.tpidrro_el0 = &state.tpidrro_el0;
    jconf.tpidr_el0 = &state.tpidr_el0;
    jconf.enable_cycle_counting = true;
    jconf.check_halt_on_memory_access = true;
    jconf.wall_clock_cntpct = true;
    jconf.dczid_el0 = 4;  // 64-byte cache line
    jconf.ctr_el0 = 0x8444'8004u;

    Dynarmic::A64::Jit jit(jconf);
    cb.jit = &jit;
    SyncStateToJit(state, jit);

    const Dynarmic::HaltReason hr = jit.Run();
    out.stats.jit_blocks_entered++;
    out.stats.steps_executed += cb.StepsAccounted();
    out.stdout_bytes += cb.stdout_capture;
    SyncJitToState(jit, state);
    out.state = state;

    if (cb.exit_requested || Dynarmic::Has(hr, Dynarmic::HaltReason::UserDefined2)) {
        out.halt_kind = HaltKind::ExitSyscall;
        out.exit_code = cb.exit_code;
    } else if (cb.completed_hit || state.pc == stop_pc || Dynarmic::Has(hr, Dynarmic::HaltReason::UserDefined1)) {
        out.halt_kind = HaltKind::Completed;
    } else if (cb.memory_faulted || Dynarmic::Has(hr, Dynarmic::HaltReason::MemoryAbort)) {
        out.halt_kind = HaltKind::MemoryFault;
        out.fault_addr = cb.fault_addr;
    } else if (cb.unimplemented_hit || Dynarmic::Has(hr, Dynarmic::HaltReason::UserDefined3)) {
        out.halt_kind = HaltKind::UnimplementedInstruction;
    } else if (cb.breakpoint_hit || Dynarmic::Has(hr, Dynarmic::HaltReason::UserDefined4)) {
        out.halt_kind = HaltKind::Breakpoint;
    } else if (Dynarmic::Has(hr, Dynarmic::HaltReason::Step)) {
        out.halt_kind = HaltKind::StepLimit;
    } else {
        out.halt_kind = HaltKind::Completed;
    }
    return out;
}

}  // namespace Xsim::Arm64Jit
