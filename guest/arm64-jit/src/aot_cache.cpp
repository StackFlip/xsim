/* Clean-room FIPS 180-4 SHA-256 & shared-page AOT translation cache.
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <array>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <sstream>
#include <string>

#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

namespace Xsim::Arm64Jit {
namespace {

constexpr std::array<u32, 64> kSha256K = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u, 0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu, 0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u, 0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u, 0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u, 0x90beffau,  0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
};

u32 RotR(u32 v, u32 n) { return (v >> n) | (v << (32u - n)); }

void ProcessBlock(const u8 block[64], std::array<u32, 8>& state) {
    u32 w[64]{};
    for (size_t i = 0; i < 16; ++i) {
        w[i] = (static_cast<u32>(block[i * 4 + 0]) << 24) |
               (static_cast<u32>(block[i * 4 + 1]) << 16) |
               (static_cast<u32>(block[i * 4 + 2]) << 8) |
               static_cast<u32>(block[i * 4 + 3]);
    }
    for (size_t i = 16; i < 64; ++i) {
        const u32 s0 = RotR(w[i - 15], 7) ^ RotR(w[i - 15], 18) ^ (w[i - 15] >> 3);
        const u32 s1 = RotR(w[i - 2], 17) ^ RotR(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    u32 a = state[0], b = state[1], c = state[2], d = state[3];
    u32 e = state[4], f = state[5], g = state[6], h = state[7];
    for (size_t i = 0; i < 64; ++i) {
        const u32 S1 = RotR(e, 6) ^ RotR(e, 11) ^ RotR(e, 25);
        const u32 ch = (e & f) ^ ((~e) & g);
        const u32 temp1 = h + S1 + ch + kSha256K[i] + w[i];
        const u32 S0 = RotR(a, 2) ^ RotR(a, 13) ^ RotR(a, 22);
        const u32 maj = (a & b) ^ (a & c) ^ (b & c);
        const u32 temp2 = S0 + maj;
        h = g;
        g = f;
        f = e;
        e = d + temp1;
        d = c;
        c = b;
        b = a;
        a = temp1 + temp2;
    }
    state[0] += a;
    state[1] += b;
    state[2] += c;
    state[3] += d;
    state[4] += e;
    state[5] += f;
    state[6] += g;
    state[7] += h;
}

bool IsHex64(const std::string& s) {
    if (s.size() != 64) {
        return false;
    }
    for (unsigned char ch : s) {
        const bool ok = (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f');
        if (!ok) {
            return false;
        }
    }
    return true;
}

}  // namespace

std::array<u8, 32> ComputeSha256(const u8* data, std::size_t len) {
    std::array<u32, 8> state = {
        0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
        0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
    };
    std::array<u8, 64> buf{};
    size_t idx = 0;
    for (size_t i = 0; i < len; ++i) {
        buf[idx++] = data[i];
        if (idx == 64) {
            ProcessBlock(buf.data(), state);
            idx = 0;
        }
    }
    buf[idx++] = 0x80u;
    if (idx > 56) {
        while (idx < 64) {
            buf[idx++] = 0;
        }
        ProcessBlock(buf.data(), state);
        idx = 0;
    }
    while (idx < 56) {
        buf[idx++] = 0;
    }
    const u64 bit_len = static_cast<u64>(len) * 8ULL;
    for (int i = 0; i < 8; ++i) {
        buf[56 + i] = static_cast<u8>((bit_len >> ((7 - i) * 8)) & 0xFFu);
    }
    ProcessBlock(buf.data(), state);

    std::array<u8, 32> out{};
    for (size_t i = 0; i < 8; ++i) {
        out[i * 4 + 0] = static_cast<u8>((state[i] >> 24) & 0xFFu);
        out[i * 4 + 1] = static_cast<u8>((state[i] >> 16) & 0xFFu);
        out[i * 4 + 2] = static_cast<u8>((state[i] >> 8) & 0xFFu);
        out[i * 4 + 3] = static_cast<u8>(state[i] & 0xFFu);
    }
    return out;
}

std::string ToHex(const u8* data, std::size_t len) {
    static constexpr char kHex[] = "0123456789abcdef";
    std::string out;
    out.reserve(len * 2);
    for (std::size_t i = 0; i < len; ++i) {
        out.push_back(kHex[(data[i] >> 4) & 0xFu]);
        out.push_back(kHex[data[i] & 0xFu]);
    }
    return out;
}

SharedAotCache::SharedAotCache(std::string cache_dir)
    : cache_dir_(std::move(cache_dir)) {}

std::optional<SharedAotCache::Entry> SharedAotCache::LookupPageEntry(
    const std::string& page_sha256, u64 entry_offset) const {
    if (!Enabled() || !IsHex64(page_sha256)) {
        return std::nullopt;
    }
    const std::filesystem::path fpath =
        std::filesystem::path(cache_dir_) / "pages" / (page_sha256 + ".xsim_aot");
    std::ifstream in(fpath);
    if (!in.is_open()) {
        return std::nullopt;
    }
    std::string line;
    while (std::getline(in, line)) {
        std::istringstream iss(line);
        std::string magic;
        std::string hash;
        u64 offset = 0;
        u32 insns = 0;
        u32 flags = 0;
        u64 ts = 0;
        if (!(iss >> magic >> hash >> std::hex >> offset >> insns >> flags >> std::dec >> ts)) {
            continue;
        }
        if (magic == "XSIMAOT1" && hash == page_sha256 && offset == entry_offset) {
            return Entry{hash, offset, insns, flags, ts};
        }
    }
    return std::nullopt;
}

bool SharedAotCache::StorePageEntry(const Entry& entry) const {
    if (!Enabled() || !IsHex64(entry.page_sha256)) {
        return false;
    }
    std::error_code ec;
    const std::filesystem::path dir = std::filesystem::path(cache_dir_) / "pages";
    std::filesystem::create_directories(dir, ec);
    if (ec) {
        return false;
    }
    const std::filesystem::path final_path = dir / (entry.page_sha256 + ".xsim_aot");
    const auto now = static_cast<u64>(
        std::chrono::duration_cast<std::chrono::seconds>(
            std::chrono::system_clock::now().time_since_epoch())
            .count());

    std::string existing_lines;
    {
        std::ifstream in(final_path);
        std::string line;
        while (std::getline(in, line)) {
            std::istringstream iss(line);
            std::string magic;
            std::string hash;
            u64 off = 0;
            if ((iss >> magic >> hash >> std::hex >> off) &&
                magic == "XSIMAOT1" && hash == entry.page_sha256 && off == entry.entry_offset) {
                continue;
            }
            if (!line.empty()) {
                existing_lines += line;
                existing_lines.push_back('\n');
            }
        }
    }

    char row[256]{};
    std::snprintf(
        row,
        sizeof(row),
        "XSIMAOT1 %s %llx %x %x %llu\n",
        entry.page_sha256.c_str(),
        static_cast<unsigned long long>(entry.entry_offset),
        entry.instruction_count,
        entry.isa_flags,
        static_cast<unsigned long long>(entry.created_epoch_sec != 0 ? entry.created_epoch_sec : now));

    const std::filesystem::path tmp_path =
        dir / (entry.page_sha256 + ".tmp." + std::to_string(::getpid()));
    const int fd = ::open(tmp_path.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0644);
    if (fd < 0) {
        return false;
    }
    const std::string full = existing_lines + row;
    const ssize_t written = ::write(fd, full.data(), full.size());
    ::close(fd);
    if (written < 0 || static_cast<std::size_t>(written) != full.size()) {
        std::filesystem::remove(tmp_path, ec);
        return false;
    }
    std::filesystem::rename(tmp_path, final_path, ec);
    return !ec;
}

}  // namespace Xsim::Arm64Jit
