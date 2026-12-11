/* Clean-room ARMv8.0-v8.3 cold interpreter tier for low-frequency / startup execution.
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <algorithm>
#include <cstring>
#include <vector>

#include "dynarmic/common/fp/fpcr.h"
#include "dynarmic/common/fp/fpsr.h"
#include "dynarmic/common/fp/op/FP16Arith.h"

namespace Xsim::Arm64Jit {
namespace {

u32 Bits(u32 insn, unsigned lo, unsigned hi) {
    const unsigned width = hi - lo + 1u;
    const u32 mask = width == 32u ? 0xFFFF'FFFFu : ((1u << width) - 1u);
    return (insn >> lo) & mask;
}

s64 SignExtend64(u64 val, unsigned width) {
    const u64 shift = 64u - width;
    return static_cast<s64>(val << shift) >> shift;
}

u64 ReadRegOrZero(const GuestState& st, unsigned r) {
    return (r == 31u) ? 0ULL : st.x[r];
}

u64 ReadRegOrSp(const GuestState& st, unsigned r) {
    return (r == 31u) ? st.sp : st.x[r];
}

void WriteRegOrZero(GuestState& st, unsigned r, u64 val, bool is64) {
    if (r == 31u) {
        return;
    }
    st.x[r] = is64 ? val : static_cast<u64>(static_cast<u32>(val));
}

void WriteRegOrSp(GuestState& st, unsigned r, u64 val, bool is64) {
    const u64 masked = is64 ? val : static_cast<u64>(static_cast<u32>(val));
    if (r == 31u) {
        st.sp = masked;
    } else {
        st.x[r] = masked;
    }
}

bool EvalCond(u32 nzcv, u32 cond) {
    const bool n = ((nzcv >> 31) & 1u) != 0;
    const bool z = ((nzcv >> 30) & 1u) != 0;
    const bool c = ((nzcv >> 29) & 1u) != 0;
    const bool v = ((nzcv >> 28) & 1u) != 0;
    bool res = false;
    switch (cond & 0xEu) {
    case 0x0: res = z; break;
    case 0x2: res = c; break;
    case 0x4: res = n; break;
    case 0x6: res = v; break;
    case 0x8: res = c && !z; break;
    case 0xA: res = (n == v); break;
    case 0xC: res = (n == v) && !z; break;
    case 0xE: res = true; break;
    default: break;
    }
    return ((cond & 1u) != 0 && (cond & 0xEu) != 0xEu) ? !res : res;
}

u32 AddWithFlags(u64 a, u64 b, u64 carry_in, bool is64, u64& out) {
    const unsigned width = is64 ? 64u : 32u;
    const u64 mask = is64 ? ~0ULL : 0xFFFF'FFFFULL;
    const u64 ua = a & mask;
    const u64 ub = b & mask;
    const u64 cin = carry_in & 1u;
    const u64 low_sum = (ua + ub) & mask;
    out = (low_sum + cin) & mask;
    bool c = false;
    if (is64) {
        c = (ua + ub < ua) || (low_sum + cin < low_sum);
    } else {
        c = (ua + ub + cin) > 0xFFFF'FFFFULL;
    }
    const bool sa = ((ua >> (width - 1)) & 1u) != 0;
    const bool sb = ((ub >> (width - 1)) & 1u) != 0;
    const bool sr = ((out >> (width - 1)) & 1u) != 0;
    const bool v = (sa == sb) && (sr != sa);
    const bool n = sr;
    const bool z = (out == 0);
    return (n ? (1u << 31) : 0u) | (z ? (1u << 30) : 0u) | (c ? (1u << 29) : 0u) | (v ? (1u << 28) : 0u);
}

bool DecodeBitMask64(u32 N, u32 imms, u32 immr, bool is64, u64& out_mask) {
    const unsigned len_bits = (N << 6) | (~imms & 0x3Fu);
    int len = -1;
    for (int i = 6; i >= 0; --i) {
        if ((len_bits >> i) & 1u) {
            len = i;
            break;
        }
    }
    if (len < 1) {
        return false;
    }
    const unsigned esize = 1u << len;
    const unsigned levels = esize - 1u;
    const unsigned S = imms & levels;
    const unsigned R = immr & levels;
    if (S == levels) {
        return false;
    }
    const u64 welem = (S + 1u == 64u) ? ~0ULL : ((1ULL << (S + 1u)) - 1ULL);
    u64 wmask = (R == 0) ? welem : (((welem >> R) | (welem << (esize - R))) & ((esize == 64u) ? ~0ULL : ((1ULL << esize) - 1ULL)));
    u64 full = 0;
    for (unsigned off = 0; off < 64u; off += esize) {
        full |= (wmask << off);
    }
    out_mask = is64 ? full : (full & 0xFFFF'FFFFULL);
    return true;
}

template<typename T>
T ApplyAtomicRmwOp(T old_val, T arg, u32 op_bits) {
    using SignedT = std::make_signed_t<T>;
    switch (op_bits) {
    case 0b00000: return static_cast<T>(old_val + arg);
    case 0b00100: return static_cast<T>(old_val & static_cast<T>(~arg));
    case 0b01000: return static_cast<T>(old_val ^ arg);
    case 0b01100: return static_cast<T>(old_val | arg);
    case 0b10000: return static_cast<SignedT>(old_val) > static_cast<SignedT>(arg) ? old_val : arg;
    case 0b10100: return static_cast<SignedT>(old_val) < static_cast<SignedT>(arg) ? old_val : arg;
    case 0b11000: return old_val > arg ? old_val : arg;
    case 0b11100: return old_val < arg ? old_val : arg;
    case 0b00001:  // unused
    default: return arg;
    }
}

template<typename T>
bool ExecCasTyped(GuestMemory& mem, u64 addr, T cmp, T desired, T& old_out) {
    for (;;) {
        const auto cur = mem.AtomicLoad<T>(addr);
        if (!cur) {
            return false;
        }
        T expected = *cur;
        if (expected != cmp) {
            old_out = expected;
            return true;
        }
        if (mem.AtomicCompareExchange<T>(addr, expected, desired)) {
            old_out = cmp;
            return true;
        }
    }
}

template<typename T>
bool ExecRmwTyped(GuestMemory& mem, u64 addr, T arg, u32 opc, T& old_out) {
    for (;;) {
        const auto cur = mem.AtomicLoad<T>(addr);
        if (!cur) {
            return false;
        }
        T expected = *cur;
        const T desired = (opc == 0b100000) ? arg : ApplyAtomicRmwOp<T>(expected, arg, opc);
        if (mem.AtomicCompareExchange<T>(addr, expected, desired)) {
            old_out = expected;
            return true;
        }
    }
}

}  // namespace

ColdInterpreter::StepResult ColdInterpreter::StepOne(GuestState& st, GuestMemory& mem) {
    const auto fetch = mem.ReadU32LE(st.pc);
    if (!fetch) {
        return {StepOutcome::Fault, st.pc, "memory_fault", "unmapped instruction fetch"};
    }
    const u32 insn = *fetch;
    const u64 next_pc = st.pc + 4ULL;

    // 1. Hints / NOP / Barriers
    if (insn == 0xD503'201Fu || (insn & 0xFFFF'F01Fu) == 0xD503'201Fu || (insn & 0xFFFF'F0FFu) == 0xD503'30BFu ||
        (insn & 0xFFFF'F0FFu) == 0xD503'309Fu || (insn & 0xFFFF'F0FFu) == 0xD503'30DFu) {
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 2. SVC / BRK
    if ((insn & 0xFFE0'001Fu) == 0xD400'0001u) {
        st.pc = next_pc;
        return {StepOutcome::SupervisorCall, Bits(insn, 5, 20), "", ""};
    }
    if ((insn & 0xFFE0'001Fu) == 0xD420'0000u) {
        st.pc = next_pc;
        return {StepOutcome::Breakpoint, Bits(insn, 5, 20), "", ""};
    }

    // 3. MRS / MSR for TPIDRRO_EL0 / TPIDR_EL0 / NZCV / FPSR / FPCR
    // Bits [20:5] encode o0(1):op1(3):CRn(4):CRm(4):op2(3), shifted from [19:5] with bit20=1 -> op0=3 is 0b11_op1_...
    if ((insn & 0xFFF0'0000u) == 0xD530'0000u) {  // MRS Xt, sysreg
        const u32 rt = Bits(insn, 0, 4);
        const u32 enc = Bits(insn, 5, 20);
        switch (enc) {
        case 0xDE83u:  // TPIDRRO_EL0: 3,3,13,0,3 -> 0xD53BD060
            WriteRegOrZero(st, rt, st.tpidrro_el0, true);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        case 0xDE82u:  // TPIDR_EL0: 3,3,13,0,2 -> 0xD53BD040
            WriteRegOrZero(st, rt, st.tpidr_el0, true);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        case 0xDA10u:  // NZCV: 3,3,4,2,0 -> 0xD53B4200
            WriteRegOrZero(st, rt, st.nzcv, true);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        case 0xDA20u:  // FPCR: 3,3,4,4,0 -> 0xD53B4400
            WriteRegOrZero(st, rt, st.fpcr, true);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        case 0xDA21u:  // FPSR: 3,3,4,4,1 -> 0xD53B4420
            WriteRegOrZero(st, rt, st.fpsr, true);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        default:
            break;
        }
    }
    if ((insn & 0xFFF0'0000u) == 0xD510'0000u) {  // MSR sysreg, Xt
        const u32 enc = Bits(insn, 5, 20);
        const u32 rt = Bits(insn, 0, 4);
        const u64 val = ReadRegOrZero(st, rt);
        if (enc == 0xDE82u) {
            st.tpidr_el0 = val;
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
        if (enc == 0xDA10u) {
            st.nzcv = static_cast<u32>(val) & 0xF000'0000u;
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
        if (enc == 0xDA20u) {
            st.fpcr = static_cast<u32>(val);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
        if (enc == 0xDA21u) {
            st.fpsr = static_cast<u32>(val);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
    }

    // 4. Branches: B, BL, B.cond, CBZ/CBNZ, TBZ/TBNZ, BR/BLR/RET
    if ((insn & 0x7C00'0000u) == 0x1400'0000u) {  // B / BL
        const bool link = Bits(insn, 31, 31) != 0;
        const s64 imm = SignExtend64(Bits(insn, 0, 25), 26) << 2;
        if (link) {
            st.x[30] = next_pc;
        }
        st.pc = static_cast<u64>(static_cast<s64>(st.pc) + imm);
        return {StepOutcome::Stepped, 0, "", ""};
    }
    if ((insn & 0xFF00'0010u) == 0x5400'0000u) {  // B.cond
        const s64 imm = SignExtend64(Bits(insn, 5, 23), 19) << 2;
        st.pc = EvalCond(st.nzcv, Bits(insn, 0, 3)) ? static_cast<u64>(static_cast<s64>(st.pc) + imm) : next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }
    if ((insn & 0x7E00'0000u) == 0x3400'0000u) {  // CBZ / CBNZ
        const bool is64 = Bits(insn, 31, 31) != 0;
        const bool nz = Bits(insn, 24, 24) != 0;
        const s64 imm = SignExtend64(Bits(insn, 5, 23), 19) << 2;
        const u64 val = ReadRegOrZero(st, Bits(insn, 0, 4)) & (is64 ? ~0ULL : 0xFFFF'FFFFULL);
        const bool take = nz ? (val != 0) : (val == 0);
        st.pc = take ? static_cast<u64>(static_cast<s64>(st.pc) + imm) : next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }
    if ((insn & 0x7E00'0000u) == 0x3600'0000u) {  // TBZ / TBNZ
        const u32 bit = (Bits(insn, 31, 31) << 5) | Bits(insn, 19, 23);
        const bool nz = Bits(insn, 24, 24) != 0;
        const s64 imm = SignExtend64(Bits(insn, 5, 18), 14) << 2;
        const bool is_set = ((ReadRegOrZero(st, Bits(insn, 0, 4)) >> bit) & 1ULL) != 0;
        st.pc = (nz ? is_set : !is_set) ? static_cast<u64>(static_cast<s64>(st.pc) + imm) : next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }
    if ((insn & 0xFEFF'FC1Fu) == 0xD61F'0000u || (insn & 0xFFFF'FC1Fu) == 0xD65F'0000u) {  // BR/BLR/RET
        const u32 op = Bits(insn, 21, 22);
        const u64 target = ReadRegOrZero(st, Bits(insn, 5, 9));
        if (op == 0b01u) {
            st.x[30] = next_pc;
        }
        st.pc = target;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 5. ADR / ADRP
    if ((insn & 0x1F00'0000u) == 0x1000'0000u) {
        const bool page = Bits(insn, 31, 31) != 0;
        const s64 imm21 = SignExtend64((static_cast<u64>(Bits(insn, 5, 23)) << 2) | Bits(insn, 29, 30), 21);
        const u64 base = page ? (st.pc & ~0xFFFULL) : st.pc;
        const s64 off = page ? (imm21 << 12) : imm21;
        WriteRegOrZero(st, Bits(insn, 0, 4), static_cast<u64>(static_cast<s64>(base) + off), true);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 6. MOVZ / MOVN / MOVK
    if ((insn & 0x1F80'0000u) == 0x1280'0000u) {
        const bool is64 = Bits(insn, 31, 31) != 0;
        const u32 opc = Bits(insn, 29, 30);
        const u32 hw = Bits(insn, 21, 22);
        if (!is64 && hw >= 2) {
            return {StepOutcome::Unimplemented, insn, "decode", "invalid 32-bit MOV shift"};
        }
        const u32 rd = Bits(insn, 0, 4);
        const u64 imm16 = Bits(insn, 5, 20);
        const u32 shift = hw * 16u;
        u64 res = 0;
        if (opc == 0b00u) {  // MOVN
            res = ~(imm16 << shift);
        } else if (opc == 0b10u) {  // MOVZ
            res = imm16 << shift;
        } else if (opc == 0b11u) {  // MOVK
            res = (ReadRegOrZero(st, rd) & ~(0xFFFFULL << shift)) | (imm16 << shift);
        } else {
            return {StepOutcome::PromoteToJit, insn, "", ""};
        }
        WriteRegOrZero(st, rd, res, is64);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 7. ADD / ADDS / SUB / SUBS (immediate)
    if ((insn & 0x1F80'0000u) == 0x1100'0000u) {
        const bool is64 = Bits(insn, 31, 31) != 0;
        const bool sub = Bits(insn, 30, 30) != 0;
        const bool set_flags = Bits(insn, 29, 29) != 0;
        const u64 imm = static_cast<u64>(Bits(insn, 10, 21)) << (Bits(insn, 22, 22) ? 12u : 0u);
        const u32 rn = Bits(insn, 5, 9);
        const u32 rd = Bits(insn, 0, 4);
        const u64 lhs = ReadRegOrSp(st, rn);
        const u64 rhs = sub ? ~imm : imm;
        u64 res = 0;
        const u32 flags = AddWithFlags(lhs, rhs, sub ? 1ULL : 0ULL, is64, res);
        if (set_flags) {
            st.nzcv = flags;
            WriteRegOrZero(st, rd, res, is64);
        } else {
            WriteRegOrSp(st, rd, res, is64);
        }
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 8. ADD / ADDS / SUB / SUBS (shifted register)
    if ((insn & 0x1F20'0000u) == 0x0B00'0000u) {
        const bool is64 = Bits(insn, 31, 31) != 0;
        const bool sub = Bits(insn, 30, 30) != 0;
        const bool set_flags = Bits(insn, 29, 29) != 0;
        const u32 shift_type = Bits(insn, 22, 23);
        const u32 shift_amt = Bits(insn, 10, 15);
        if (shift_type == 0b11u || (!is64 && shift_amt >= 32u)) {
            return {StepOutcome::PromoteToJit, insn, "", ""};
        }
        const u64 mask = is64 ? ~0ULL : 0xFFFF'FFFFULL;
        const u64 rm_val = ReadRegOrZero(st, Bits(insn, 16, 20)) & mask;
        u64 op2 = rm_val;
        if (shift_amt != 0) {
            if (shift_type == 0u) op2 = (rm_val << shift_amt) & mask;
            else if (shift_type == 1u) op2 = rm_val >> shift_amt;
            else op2 = static_cast<u64>(SignExtend64(rm_val, is64 ? 64u : 32u) >> shift_amt) & mask;
        }
        const u64 rn_val = ReadRegOrZero(st, Bits(insn, 5, 9));
        u64 res = 0;
        const u32 flags = AddWithFlags(rn_val, sub ? ~op2 : op2, sub ? 1ULL : 0ULL, is64, res);
        if (set_flags) {
            st.nzcv = flags;
        }
        WriteRegOrZero(st, Bits(insn, 0, 4), res, is64);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 9. Logical immediate (AND/ORR/EOR/ANDS)
    if ((insn & 0x1F80'0000u) == 0x1200'0000u) {
        const bool is64 = Bits(insn, 31, 31) != 0;
        const u32 opc = Bits(insn, 29, 30);
        u64 imm = 0;
        if (!DecodeBitMask64(Bits(insn, 22, 22), Bits(insn, 10, 15), Bits(insn, 16, 21), is64, imm)) {
            return {StepOutcome::PromoteToJit, insn, "", ""};
        }
        const u64 rn_val = ReadRegOrZero(st, Bits(insn, 5, 9)) & (is64 ? ~0ULL : 0xFFFF'FFFFULL);
        u64 res = 0;
        switch (opc) {
        case 0b00u: res = rn_val & imm; break;
        case 0b01u: res = rn_val | imm; break;
        case 0b10u: res = rn_val ^ imm; break;
        case 0b11u: {
            res = rn_val & imm;
            const bool n = ((res >> (is64 ? 63u : 31u)) & 1ULL) != 0;
            st.nzcv = (n ? (1u << 31) : 0u) | (res == 0 ? (1u << 30) : 0u);
            WriteRegOrZero(st, Bits(insn, 0, 4), res, is64);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
        }
        WriteRegOrSp(st, Bits(insn, 0, 4), res, is64);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 9a. Logical shifted register (AND/BIC/ORR/ORN/EOR/EON/ANDS/BICS; includes MOV Xd, Xm)
    if ((insn & 0x1F00'0000u) == 0x0A00'0000u) {
        const bool is64 = Bits(insn, 31, 31) != 0;
        const u32 opc = Bits(insn, 29, 30);
        const u32 shift_type = Bits(insn, 22, 23);
        const bool invert = Bits(insn, 21, 21) != 0;
        const u32 shift_amt = Bits(insn, 10, 15);
        if (!is64 && shift_amt >= 32u) {
            return {StepOutcome::PromoteToJit, insn, "", ""};
        }
        const unsigned width = is64 ? 64u : 32u;
        const u64 mask = is64 ? ~0ULL : 0xFFFF'FFFFULL;
        const u64 rm_val = ReadRegOrZero(st, Bits(insn, 16, 20)) & mask;
        u64 op2 = rm_val;
        if (shift_amt != 0) {
            if (shift_type == 0u) op2 = (rm_val << shift_amt) & mask;
            else if (shift_type == 1u) op2 = rm_val >> shift_amt;
            else if (shift_type == 2u) op2 = static_cast<u64>(SignExtend64(rm_val, width) >> shift_amt) & mask;
            else op2 = ((rm_val >> shift_amt) | (rm_val << (width - shift_amt))) & mask;
        }
        if (invert) {
            op2 = (~op2) & mask;
        }
        const u64 rn_val = ReadRegOrZero(st, Bits(insn, 5, 9)) & mask;
        u64 res = 0;
        switch (opc) {
        case 0b00u: res = rn_val & op2; break;
        case 0b01u: res = rn_val | op2; break;
        case 0b10u: res = rn_val ^ op2; break;
        case 0b11u: {
            res = rn_val & op2;
            const bool n = ((res >> (width - 1u)) & 1ULL) != 0;
            st.nzcv = (n ? (1u << 31) : 0u) | (res == 0 ? (1u << 30) : 0u);
            break;
        }
        }
        WriteRegOrZero(st, Bits(insn, 0, 4), res, is64);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 9b. FMOV Dd, Xn (0x9E670000) / CSEL (0x1A800000) / LDR (literal) / LDR/STR (imm) / LDP/STP
    if ((insn & 0xFFFF'FC00u) == 0x9E67'0000u) {  // FMOV Dd, Xn
        st.v[Bits(insn, 0, 4)][0] = ReadRegOrZero(st, Bits(insn, 5, 9));
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }
    if ((insn & 0x7FE0'0C00u) == 0x1A80'0000u) {  // CSEL / CSINC / CSINV / CSNEG (minimal CSEL opc2=0)
        const bool is64 = Bits(insn, 31, 31) != 0;
        const u32 cond = Bits(insn, 12, 15);
        const bool op = Bits(insn, 30, 30) != 0;
        const u32 o2 = Bits(insn, 10, 11);
        if (!op && o2 == 0) {
            const u64 src1 = ReadRegOrZero(st, Bits(insn, 5, 9));
            const u64 src2 = ReadRegOrZero(st, Bits(insn, 16, 20));
            WriteRegOrZero(st, Bits(insn, 0, 4), EvalCond(st.nzcv, cond) ? src1 : src2, is64);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
    }
    if ((insn & 0x3F00'0000u) == 0x1800'0000u) {  // LDR (literal, integer)
        const u32 opc = Bits(insn, 30, 31);
        const s64 off = SignExtend64(Bits(insn, 5, 23), 19) << 2;
        const u64 addr = static_cast<u64>(static_cast<s64>(st.pc) + off);
        const u32 rt = Bits(insn, 0, 4);
        if (opc == 0u || opc == 1u) {
            const std::size_t nbytes = (opc == 1u) ? 8 : 4;
            u64 v = 0;
            if (!mem.ReadBytes(addr, reinterpret_cast<u8*>(&v), nbytes)) {
                return {StepOutcome::Fault, addr, "memory_fault", "LDR literal fault"};
            }
            WriteRegOrZero(st, rt, v, opc == 1u);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
    }
    if ((insn & 0x3E00'0000u) == 0x2800'0000u && Bits(insn, 26, 26) == 0u) {  // LDP/STP gen
        const u32 opc = Bits(insn, 30, 31);
        const u32 mode = Bits(insn, 23, 25);  // 001=post, 010=signed-off, 011=pre
        const bool is_load = Bits(insn, 22, 22) != 0;
        const u32 rn = Bits(insn, 5, 9);
        const u32 rt = Bits(insn, 0, 4);
        const u32 rt2 = Bits(insn, 10, 14);
        if ((opc == 0u || opc == 2u) && (mode == 1u || mode == 2u || mode == 3u)) {
            const bool is64 = (opc == 2u);
            const std::size_t esz = is64 ? 8 : 4;
            const s64 imm = SignExtend64(Bits(insn, 15, 21), 7) * static_cast<s64>(esz);
            const u64 base = ReadRegOrSp(st, rn);
            const u64 addr = (mode == 1u) ? base : static_cast<u64>(static_cast<s64>(base) + imm);
            if (is_load) {
                u64 v1 = 0, v2 = 0;
                if (!mem.ReadBytes(addr, reinterpret_cast<u8*>(&v1), esz) ||
                    !mem.ReadBytes(addr + esz, reinterpret_cast<u8*>(&v2), esz)) {
                    return {StepOutcome::Fault, addr, "memory_fault", "LDP fault"};
                }
                WriteRegOrZero(st, rt, v1, is64);
                WriteRegOrZero(st, rt2, v2, is64);
            } else {
                const u64 v1 = ReadRegOrZero(st, rt);
                const u64 v2 = ReadRegOrZero(st, rt2);
                if (!mem.WriteBytes(addr, reinterpret_cast<const u8*>(&v1), esz) ||
                    !mem.WriteBytes(addr + esz, reinterpret_cast<const u8*>(&v2), esz)) {
                    return {StepOutcome::Fault, addr, "memory_fault", "STP fault"};
                }
            }
            if (mode == 1u || mode == 3u) {
                WriteRegOrSp(st, rn, static_cast<u64>(static_cast<s64>(base) + imm), true);
            }
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
    }
    if ((insn & 0x3B00'0000u) == 0x3900'0000u || (insn & 0x3B20'0400u) == 0x3800'0400u) {
        // STR/LDR unsigned-imm (0x39...) or pre/post (0x38...01/11)
        const bool is_uimm = (insn & 0x3B00'0000u) == 0x3900'0000u;
        const u32 size = Bits(insn, 30, 31);
        const u32 opc = Bits(insn, 22, 23);
        const u32 rn = Bits(insn, 5, 9);
        const u32 rt = Bits(insn, 0, 4);
        if (opc <= 1u) {
            const bool is_load = (opc == 1u);
            const std::size_t nbytes = 1ULL << size;
            const u64 base = ReadRegOrSp(st, rn);
            u64 addr = base;
            bool wback = false;
            bool postindex = false;
            s64 imm9 = 0;
            if (is_uimm) {
                addr = base + (static_cast<u64>(Bits(insn, 10, 21)) << size);
            } else {
                imm9 = SignExtend64(Bits(insn, 12, 20), 9);
                postindex = Bits(insn, 11, 11) == 0u;
                wback = true;
                if (!postindex) {
                    addr = static_cast<u64>(static_cast<s64>(base) + imm9);
                }
            }
            if (is_load) {
                u64 v = 0;
                if (!mem.ReadBytes(addr, reinterpret_cast<u8*>(&v), nbytes)) {
                    return {StepOutcome::Fault, addr, "memory_fault", "LDR imm fault"};
                }
                WriteRegOrZero(st, rt, v, size == 3u);
            } else {
                const u64 v = ReadRegOrZero(st, rt);
                if (!mem.WriteBytes(addr, reinterpret_cast<const u8*>(&v), nbytes)) {
                    return {StepOutcome::Fault, addr, "memory_fault", "STR imm fault"};
                }
            }
            if (wback) {
                WriteRegOrSp(st, rn, static_cast<u64>(static_cast<s64>(base) + imm9), true);
            }
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
    }

    // 10. ARMv8.3 FJCVTZS Wd, Dn
    if ((insn & 0xFFFF'FC00u) == 0x1E7E'0000u) {
        const u32 vn = Bits(insn, 5, 9);
        const u32 rd = Bits(insn, 0, 4);
        Dynarmic::FP::FPSR fpsr_exc{st.fpsr};
        const u64 packed = Dynarmic::FP::FPToFixedJS_F64_S32(st.v[vn][0], Dynarmic::FP::FPCR{st.fpcr}, fpsr_exc);
        st.fpsr = fpsr_exc.Value();
        WriteRegOrZero(st, rd, packed & 0xFFFF'FFFFULL, false);
        st.nzcv = static_cast<u32>(packed >> 32);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // 11. LSE CAS / CASP & LD<OP> / SWP / LDAPR
    if ((insn & 0xBFA0'7C00u) == 0x0820'7C00u || (insn & 0x3FA0'7C00u) == 0x08A0'7C00u) {
        const u32 size = Bits(insn, 30, 31);
        const u32 rs = Bits(insn, 16, 20);
        const u32 rn = Bits(insn, 5, 9);
        const u32 rt = Bits(insn, 0, 4);
        const u64 addr = ReadRegOrSp(st, rn);
        if ((insn & 0xBFA0'7C00u) == 0x0820'7C00u) {  // CASP
            const bool sz64 = Bits(insn, 30, 30) != 0;
            if ((rs & 1u) || (rt & 1u)) {
                return {StepOutcome::Unimplemented, insn, "decode", "unallocated odd CASP reg"};
            }
            if (!sz64) {
                const u64 cmp = (ReadRegOrZero(st, rs) & 0xFFFF'FFFFULL) | (ReadRegOrZero(st, rs + 1) << 32);
                const u64 des = (ReadRegOrZero(st, rt) & 0xFFFF'FFFFULL) | (ReadRegOrZero(st, rt + 1) << 32);
                u64 old_v = 0;
                if (!ExecCasTyped<u64>(mem, addr, cmp, des, old_v)) {
                    return {StepOutcome::Fault, addr, "memory_fault", "CASP fault"};
                }
                WriteRegOrZero(st, rs, old_v & 0xFFFF'FFFFULL, false);
                WriteRegOrZero(st, rs + 1, old_v >> 32, false);
            } else {
                const Vector128 cmp{ReadRegOrZero(st, rs), ReadRegOrZero(st, rs + 1)};
                const Vector128 des{ReadRegOrZero(st, rt), ReadRegOrZero(st, rt + 1)};
                Vector128 expected = cmp;
                for (;;) {
                    const auto cur = mem.AtomicLoad128(addr);
                    if (!cur) {
                        return {StepOutcome::Fault, addr, "memory_fault", "CASP128 fault"};
                    }
                    expected = *cur;
                    if (expected != cmp) {
                        WriteRegOrZero(st, rs, expected[0], true);
                        WriteRegOrZero(st, rs + 1, expected[1], true);
                        break;
                    }
                    if (mem.AtomicCompareExchange128(addr, expected, des)) {
                        WriteRegOrZero(st, rs, cmp[0], true);
                        WriteRegOrZero(st, rs + 1, cmp[1], true);
                        break;
                    }
                }
            }
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }
        // Scalar CASB / CASH / CAS
        bool ok = true;
        u64 old_v = 0;
        if (size == 0) {
            u8 o = 0;
            ok = ExecCasTyped<u8>(mem, addr, static_cast<u8>(ReadRegOrZero(st, rs)), static_cast<u8>(ReadRegOrZero(st, rt)), o);
            old_v = o;
        } else if (size == 1) {
            u16 o = 0;
            ok = ExecCasTyped<u16>(mem, addr, static_cast<u16>(ReadRegOrZero(st, rs)), static_cast<u16>(ReadRegOrZero(st, rt)), o);
            old_v = o;
        } else if (size == 2) {
            u32 o = 0;
            ok = ExecCasTyped<u32>(mem, addr, static_cast<u32>(ReadRegOrZero(st, rs)), static_cast<u32>(ReadRegOrZero(st, rt)), o);
            old_v = o;
        } else {
            ok = ExecCasTyped<u64>(mem, addr, ReadRegOrZero(st, rs), ReadRegOrZero(st, rt), old_v);
        }
        if (!ok) {
            return {StepOutcome::Fault, addr, "memory_fault", "CAS fault"};
        }
        WriteRegOrZero(st, rs, old_v, size == 3);
        st.pc = next_pc;
        return {StepOutcome::Stepped, 0, "", ""};
    }

    // LDAPR / LD<OP> / SWP
    if ((insn & 0x3F20'0C00u) == 0x3820'0000u) {
        const u32 size = Bits(insn, 30, 31);
        const u32 rs = Bits(insn, 16, 20);
        const u32 o3_opc = Bits(insn, 10, 15);
        const u32 rn = Bits(insn, 5, 9);
        const u32 rt = Bits(insn, 0, 4);
        const u64 addr = ReadRegOrSp(st, rn);

        if (Bits(insn, 10, 23) == 0b10111111110000u) {  // LDAPR*
            u64 v = 0;
            const std::size_t nbytes = 1ULL << size;
            if (!mem.ReadBytes(addr, reinterpret_cast<u8*>(&v), nbytes)) {
                return {StepOutcome::Fault, addr, "memory_fault", "LDAPR fault"};
            }
            WriteRegOrZero(st, rt, v, size == 3);
            st.pc = next_pc;
            return {StepOutcome::Stepped, 0, "", ""};
        }

        if ((o3_opc & 0b000011u) == 0u && ((o3_opc >> 2) <= 8u)) {
            const u32 atomic_sel = Bits(insn, 10, 15);
            const u32 norm_opc = (atomic_sel == 0b100000u) ? 0b100000u : (atomic_sel & 0b011100u);
            if (atomic_sel == 0b100000u || (atomic_sel & 0b100011u) == 0u) {
                bool ok = true;
                u64 old_v = 0;
                if (size == 0) {
                    u8 o = 0;
                    ok = ExecRmwTyped<u8>(mem, addr, static_cast<u8>(ReadRegOrZero(st, rs)), norm_opc, o);
                    old_v = o;
                } else if (size == 1) {
                    u16 o = 0;
                    ok = ExecRmwTyped<u16>(mem, addr, static_cast<u16>(ReadRegOrZero(st, rs)), norm_opc, o);
                    old_v = o;
                } else if (size == 2) {
                    u32 o = 0;
                    ok = ExecRmwTyped<u32>(mem, addr, static_cast<u32>(ReadRegOrZero(st, rs)), norm_opc, o);
                    old_v = o;
                } else {
                    ok = ExecRmwTyped<u64>(mem, addr, ReadRegOrZero(st, rs), norm_opc, old_v);
                }
                if (!ok) {
                    return {StepOutcome::Fault, addr, "memory_fault", "LSE RMW fault"};
                }
                WriteRegOrZero(st, rt, old_v, size == 3);
                st.pc = next_pc;
                return {StepOutcome::Stepped, 0, "", ""};
            }
        }
    }

    // Fallback: promote to Dynarmic JIT in Tiered mode (all SIMD/FP16/FMA/LDAPUR/complex ALU/LDP/STP).
    return {StepOutcome::PromoteToJit, insn, "cold_fallback", "requires JIT promotion"};
}

}  // namespace Xsim::Arm64Jit
