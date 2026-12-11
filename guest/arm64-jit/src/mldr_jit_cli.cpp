/* Clean-room CLI runner for mldr-arm64-jit differential verification & diagnostics.
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <sstream>
#include <string>
#include <vector>

namespace {

using namespace Xsim::Arm64Jit;

bool ParseDecimalOrHex(const std::string& s, u64& out) {
    char* end = nullptr;
    out = std::strtoull(s.c_str(), &end, 0);
    return end != s.c_str() && *end == '\0';
}

bool ParseHexBytes(const std::string& hex, std::vector<u8>& out) {
    if (hex.size() % 2 != 0) {
        return false;
    }
    out.clear();
    out.reserve(hex.size() / 2);
    for (std::size_t i = 0; i < hex.size(); i += 2) {
        const std::string byte_str = hex.substr(i, 2);
        char* end = nullptr;
        const unsigned long val = std::strtoul(byte_str.c_str(), &end, 16);
        if (end != byte_str.c_str() + 2) {
            return false;
        }
        out.push_back(static_cast<u8>(val));
    }
    return true;
}

std::string EscapeJson(const std::string& in) {
    std::string out;
    out.reserve(in.size());
    for (char ch : in) {
        if (ch == '\\' || ch == '"') {
            out.push_back('\\');
        }
        out.push_back(ch);
    }
    return out;
}

const char* HaltKindStr(HaltKind k) {
    switch (k) {
    case HaltKind::Completed: return "completed";
    case HaltKind::ExitSyscall: return "exit_syscall";
    case HaltKind::StepLimit: return "step_limit";
    case HaltKind::MemoryFault: return "memory_fault";
    case HaltKind::UnimplementedInstruction: return "unimplemented_instruction";
    case HaltKind::UnsupportedSupervisorCall: return "unsupported_svc";
    case HaltKind::Breakpoint: return "breakpoint";
    }
    return "unknown";
}

void PrintJson(const RunResult& res, const GuestMemory& mem, const std::vector<std::pair<u64, u64>>& dump_ranges) {
    std::cout << "{\n";
    std::cout << "  \"halt_kind\": \"" << HaltKindStr(res.halt_kind) << "\",\n";
    std::cout << "  \"exit_code\": " << res.exit_code << ",\n";
    std::cout << "  \"fault_addr\": " << res.fault_addr << ",\n";
    std::cout << "  \"pc\": " << res.state.pc << ",\n";
    std::cout << "  \"sp\": " << res.state.sp << ",\n";
    std::cout << "  \"nzcv\": " << res.state.nzcv << ",\n";
    std::cout << "  \"fpcr\": " << res.state.fpcr << ",\n";
    std::cout << "  \"fpsr\": " << res.state.fpsr << ",\n";
    std::cout << "  \"tpidrro_el0\": " << res.state.tpidrro_el0 << ",\n";
    std::cout << "  \"x\": [";
    for (std::size_t i = 0; i < 31; ++i) {
        if (i != 0) std::cout << ", ";
        std::cout << res.state.x[i];
    }
    std::cout << "],\n";
    std::cout << "  \"v\": [";
    for (std::size_t i = 0; i < 32; ++i) {
        if (i != 0) std::cout << ", ";
        std::cout << "[" << res.state.v[i][0] << ", " << res.state.v[i][1] << "]";
    }
    std::cout << "],\n";
    std::cout << "  \"stats\": {"
              << "\"steps_executed\": " << res.stats.steps_executed
              << ", \"interp_instructions\": " << res.stats.interp_instructions
              << ", \"jit_blocks_entered\": " << res.stats.jit_blocks_entered
              << ", \"jit_promotions\": " << res.stats.jit_promotions
              << ", \"aot_cache_hits\": " << res.stats.aot_cache_hits
              << ", \"aot_cache_misses\": " << res.stats.aot_cache_misses
              << ", \"aot_cache_writes\": " << res.stats.aot_cache_writes
              << "},\n";
    std::cout << "  \"stdout_hex\": \""
              << ToHex(reinterpret_cast<const u8*>(res.stdout_bytes.data()), res.stdout_bytes.size()) << "\",\n";
    std::cout << "  \"mem_dumps\": {";
    for (std::size_t i = 0; i < dump_ranges.size(); ++i) {
        if (i != 0) std::cout << ", ";
        const auto& [addr, len] = dump_ranges[i];
        std::vector<u8> buf(len, 0);
        mem.ReadBytes(addr, buf.data(), len);
        char key[32]{};
        std::snprintf(key, sizeof(key), "0x%llx", static_cast<unsigned long long>(addr));
        std::cout << "\"" << key << "\": \"" << ToHex(buf.data(), buf.size()) << "\"";
    }
    std::cout << "},\n";
    std::cout << "  \"refusals\": [";
    for (std::size_t i = 0; i < res.refusals.size(); ++i) {
        if (i != 0) std::cout << ", ";
        const auto& r = res.refusals[i];
        std::cout << "{\"pc\": " << r.pc
                  << ", \"opcode\": " << r.opcode
                  << ", \"category\": \"" << EscapeJson(r.category) << "\""
                  << ", \"detail\": \"" << EscapeJson(r.detail) << "\"}";
    }
    std::cout << "]\n";
    std::cout << "}\n";
}

}  // namespace

int main(int argc, char** argv) {
    ExecutionConfig cfg;
    std::string elf_path;
    std::string raw_bin_path;
    u64 code_addr = kDefaultCodeBase;
    std::vector<std::pair<u64, u64>> dump_ranges;
    std::vector<std::pair<u64, std::vector<u8>>> mem_inits;
    bool have_custom_pc = false;
    u64 custom_pc = 0;
    u64 custom_sp = kDefaultStackTop - 256;
    bool have_custom_sp = false;
    std::array<std::pair<bool, u64>, 31> reg_inits{};

    for (int i = 1; i < argc; ++i) {
        const std::string arg = argv[i];
        auto need_val = [&](std::string& val_out) -> bool {
            if (i + 1 >= argc) {
                std::cerr << "missing value for " << arg << "\n";
                return false;
            }
            val_out = argv[++i];
            return true;
        };
        std::string v;
        if (arg == "--elf") {
            if (!need_val(elf_path)) return 2;
        } else if (arg == "--bin") {
            if (!need_val(raw_bin_path)) return 2;
        } else if (arg == "--mode") {
            if (!need_val(v)) return 2;
            if (v == "jit") cfg.mode = ExecutionMode::JitOnly;
            else if (v == "interp") cfg.mode = ExecutionMode::InterpreterOnly;
            else if (v == "tiered") cfg.mode = ExecutionMode::Tiered;
            else { std::cerr << "invalid --mode: " << v << "\n"; return 2; }
        } else if (arg == "--jit-threshold") {
            if (!need_val(v) || !ParseDecimalOrHex(v, cfg.jit_promotion_threshold)) return 2;
        } else if (arg == "--max-steps") {
            if (!need_val(v) || !ParseDecimalOrHex(v, cfg.max_steps)) return 2;
        } else if (arg == "--tpidrro") {
            if (!need_val(v) || !ParseDecimalOrHex(v, cfg.tpidrro_el0)) return 2;
        } else if (arg == "--aot-cache") {
            if (!need_val(cfg.aot_cache_dir)) return 2;
        } else if (arg == "--code-addr") {
            if (!need_val(v) || !ParseDecimalOrHex(v, code_addr)) return 2;
        } else if (arg == "--pc") {
            if (!need_val(v) || !ParseDecimalOrHex(v, custom_pc)) return 2;
            have_custom_pc = true;
        } else if (arg == "--sp") {
            if (!need_val(v) || !ParseDecimalOrHex(v, custom_sp)) return 2;
            have_custom_sp = true;
        } else if (arg == "--reg") {
            if (!need_val(v)) return 2;
            const auto eq = v.find('=');
            if (eq == std::string::npos || v[0] != 'x') return 2;
            const unsigned long idx = std::strtoul(v.substr(1, eq - 1).c_str(), nullptr, 10);
            u64 rval = 0;
            if (idx >= 31 || !ParseDecimalOrHex(v.substr(eq + 1), rval)) return 2;
            reg_inits[idx] = {true, rval};
        } else if (arg == "--mem") {
            if (!need_val(v)) return 2;
            const auto colon = v.find(':');
            u64 maddr = 0;
            std::vector<u8> bytes;
            if (colon == std::string::npos || !ParseDecimalOrHex(v.substr(0, colon), maddr) ||
                !ParseHexBytes(v.substr(colon + 1), bytes)) {
                return 2;
            }
            mem_inits.emplace_back(maddr, std::move(bytes));
        } else if (arg == "--dump-mem") {
            if (!need_val(v)) return 2;
            const auto colon = v.find(':');
            u64 daddr = 0, dlen = 0;
            if (colon == std::string::npos || !ParseDecimalOrHex(v.substr(0, colon), daddr) ||
                !ParseDecimalOrHex(v.substr(colon + 1), dlen)) {
                return 2;
            }
            dump_ranges.emplace_back(daddr, dlen);
        } else if (arg == "--help") {
            std::cout << "Usage: mldr-arm64-jit [--elf PATH | --bin PATH] [--mode jit|interp|tiered] ...\n";
            return 0;
        } else {
            std::cerr << "unknown arg: " << arg << "\n";
            return 2;
        }
    }

    GuestMemory mem;
    GuestState state;
    if (!elf_path.empty()) {
        LoadedElf loaded;
        std::string err;
        if (!LoadAArch64ElfFile(elf_path, mem, loaded, err)) {
            std::cerr << err << "\n";
            return 3;
        }
        state.pc = loaded.entry_pc;
        state.sp = loaded.stack_top - 256;
    } else if (!raw_bin_path.empty()) {
        std::ifstream f(raw_bin_path, std::ios::binary | std::ios::ate);
        if (!f.is_open()) {
            std::cerr << "failed reading --bin " << raw_bin_path << "\n";
            return 3;
        }
        const auto sz = static_cast<std::size_t>(f.tellg());
        f.seekg(0, std::ios::beg);
        std::vector<u8> code(sz);
        f.read(reinterpret_cast<char*>(code.data()), static_cast<std::streamsize>(sz));
        mem.MapRange(code_addr, std::max<u64>(sz, kPageSize));
        mem.WriteBytes(code_addr, code.data(), code.size());
        mem.MapRange(kDefaultStackTop - 64 * 1024, 64 * 1024);
        state.pc = code_addr;
        state.sp = kDefaultStackTop - 256;
    } else {
        std::cerr << "specify --elf PATH or --bin PATH\n";
        return 2;
    }

    if (have_custom_pc) state.pc = custom_pc;
    if (have_custom_sp) state.sp = custom_sp;
    for (std::size_t i = 0; i < 31; ++i) {
        if (reg_inits[i].first) state.x[i] = reg_inits[i].second;
    }
    for (const auto& [maddr, mbytes] : mem_inits) {
        mem.MapRange(maddr, std::max<u64>(mbytes.size(), kPageSize));
        mem.WriteBytes(maddr, mbytes.data(), mbytes.size());
    }
    state.x[30] = kSentinelReturnAddr;

    Arm64ExecutionEngine engine(cfg);
    const RunResult res = engine.Run(mem, state, kSentinelReturnAddr);
    PrintJson(res, mem, dump_ranges);
    return 0;
}
