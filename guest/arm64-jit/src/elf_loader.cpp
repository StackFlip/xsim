/* Clean-room sparse paged GuestMemory & ELF64 AArch64 static PT_LOAD loader.
 * SPDX-License-Identifier: 0BSD
 */

#include "mldr_arm64_jit.h"

#include <algorithm>
#include <cstring>
#include <fstream>
#include <vector>

namespace Xsim::Arm64Jit {
namespace {

constexpr u16 kElfTypeExec = 2;
constexpr u16 kElfTypeDyn = 3;
constexpr u16 kElfMachineAArch64 = 183;
constexpr u32 kPtLoad = 1;
constexpr u64 kDefaultPieBase = 0x0000'0000'0040'0000ULL;

struct Elf64Ehdr {
    u8 e_ident[16];
    u16 e_type;
    u16 e_machine;
    u32 e_version;
    u64 e_entry;
    u64 e_phoff;
    u64 e_shoff;
    u32 e_flags;
    u16 e_ehsize;
    u16 e_phentsize;
    u16 e_phnum;
    u16 e_shentsize;
    u16 e_shnum;
    u16 e_shstrndx;
};

struct Elf64Phdr {
    u32 p_type;
    u32 p_flags;
    u64 p_offset;
    u64 p_vaddr;
    u64 p_paddr;
    u64 p_filesz;
    u64 p_memsz;
    u64 p_align;
};

static_assert(sizeof(Elf64Ehdr) == 64);
static_assert(sizeof(Elf64Phdr) == 56);

u64 PageAlignDown(u64 addr) { return addr & ~(kPageSize - 1ULL); }

}  // namespace

const GuestMemory::Page* GuestMemory::FindPageLocked(u64 page_base) const {
    const auto it = pages_.find(page_base);
    return it == pages_.end() ? nullptr : it->second.get();
}

GuestMemory::Page* GuestMemory::FindPageMutableLocked(u64 page_base) {
    const auto it = pages_.find(page_base);
    return it == pages_.end() ? nullptr : it->second.get();
}

bool GuestMemory::MapRange(u64 vaddr, u64 size, u32 perms) {
    if (size == 0) {
        return true;
    }
    const u64 start_page = PageAlignDown(vaddr);
    const u64 end_addr = vaddr + size;
    if (end_addr < vaddr) {
        return false;
    }
    std::lock_guard lock(mu_);
    for (u64 pg = start_page; pg < end_addr; pg += kPageSize) {
        auto& slot = pages_[pg];
        if (!slot) {
            slot = std::make_shared<Page>();
            slot->perms = perms;
        } else {
            slot->perms |= perms;
        }
        if (pg > (~u64{0}) - kPageSize) {
            break;
        }
    }
    return true;
}

bool GuestMemory::WriteBytes(u64 vaddr, const u8* src, std::size_t len) {
    if (len == 0) {
        return true;
    }
    std::lock_guard lock(mu_);
    std::size_t done = 0;
    while (done < len) {
        const u64 cur = vaddr + done;
        const u64 pg_base = PageAlignDown(cur);
        const std::size_t pg_off = static_cast<std::size_t>(cur - pg_base);
        Page* page = FindPageMutableLocked(pg_base);
        if (!page) {
            return false;
        }
        const std::size_t chunk = std::min(len - done, static_cast<std::size_t>(kPageSize - pg_off));
        std::memcpy(page->bytes.data() + pg_off, src + done, chunk);
        done += chunk;
    }
    return true;
}

bool GuestMemory::ReadBytes(u64 vaddr, u8* dst, std::size_t len) const {
    if (len == 0) {
        return true;
    }
    std::lock_guard lock(mu_);
    std::size_t done = 0;
    while (done < len) {
        const u64 cur = vaddr + done;
        const u64 pg_base = PageAlignDown(cur);
        const std::size_t pg_off = static_cast<std::size_t>(cur - pg_base);
        const Page* page = FindPageLocked(pg_base);
        if (!page) {
            return false;
        }
        const std::size_t chunk = std::min(len - done, static_cast<std::size_t>(kPageSize - pg_off));
        std::memcpy(dst + done, page->bytes.data() + pg_off, chunk);
        done += chunk;
    }
    return true;
}

bool GuestMemory::WriteU32LE(u64 vaddr, u32 value) {
    u8 raw[4]{};
    std::memcpy(raw, &value, 4);
    return WriteBytes(vaddr, raw, 4);
}

std::optional<u32> GuestMemory::ReadU32LE(u64 vaddr) const {
    u8 raw[4]{};
    if (!ReadBytes(vaddr, raw, 4)) {
        return std::nullopt;
    }
    u32 val = 0;
    std::memcpy(&val, raw, 4);
    return val;
}

template<typename T>
std::optional<T> GuestMemory::AtomicLoad(u64 vaddr) const {
    const u64 pg_base = PageAlignDown(vaddr);
    const std::size_t pg_off = static_cast<std::size_t>(vaddr - pg_base);
    if (pg_off + sizeof(T) <= kPageSize && (vaddr % sizeof(T)) == 0) {
        std::shared_ptr<Page> page;
        {
            std::lock_guard lock(mu_);
            const auto it = pages_.find(pg_base);
            if (it == pages_.end()) {
                return std::nullopt;
            }
            page = it->second;
        }
        std::atomic_ref<T> slot(*reinterpret_cast<T*>(page->bytes.data() + pg_off));
        return slot.load(std::memory_order_seq_cst);
    }
    T val{};
    if (!ReadBytes(vaddr, reinterpret_cast<u8*>(&val), sizeof(T))) {
        return std::nullopt;
    }
    return val;
}

template<typename T>
bool GuestMemory::AtomicStore(u64 vaddr, T value) {
    const u64 pg_base = PageAlignDown(vaddr);
    const std::size_t pg_off = static_cast<std::size_t>(vaddr - pg_base);
    if (pg_off + sizeof(T) <= kPageSize && (vaddr % sizeof(T)) == 0) {
        std::shared_ptr<Page> page;
        {
            std::lock_guard lock(mu_);
            const auto it = pages_.find(pg_base);
            if (it == pages_.end()) {
                return false;
            }
            page = it->second;
        }
        std::atomic_ref<T> slot(*reinterpret_cast<T*>(page->bytes.data() + pg_off));
        slot.store(value, std::memory_order_seq_cst);
        return true;
    }
    return WriteBytes(vaddr, reinterpret_cast<const u8*>(&value), sizeof(T));
}

template<typename T>
bool GuestMemory::AtomicCompareExchange(u64 vaddr, T& expected, T desired) {
    const u64 pg_base = PageAlignDown(vaddr);
    const std::size_t pg_off = static_cast<std::size_t>(vaddr - pg_base);
    if (pg_off + sizeof(T) <= kPageSize && (vaddr % sizeof(T)) == 0) {
        std::shared_ptr<Page> page;
        {
            std::lock_guard lock(mu_);
            const auto it = pages_.find(pg_base);
            if (it == pages_.end()) {
                return false;
            }
            page = it->second;
        }
        std::atomic_ref<T> slot(*reinterpret_cast<T*>(page->bytes.data() + pg_off));
        return slot.compare_exchange_strong(expected, desired, std::memory_order_seq_cst);
    }
    std::lock_guard lock(mu_);
    T cur{};
    const auto it = pages_.find(pg_base);
    if (it == pages_.end()) {
        return false;
    }
    if (pg_off + sizeof(T) <= kPageSize) {
        std::memcpy(&cur, it->second->bytes.data() + pg_off, sizeof(T));
        if (cur == expected) {
            std::memcpy(it->second->bytes.data() + pg_off, &desired, sizeof(T));
            return true;
        }
        expected = cur;
        return false;
    }
    // Cross-page fallback
    for (std::size_t i = 0; i < sizeof(T); ++i) {
        const u64 p = PageAlignDown(vaddr + i);
        const std::size_t o = static_cast<std::size_t>((vaddr + i) - p) & (kPageSize - 1ULL);
        const auto pit = pages_.find(p);
        if (pit == pages_.end()) {
            return false;
        }
        reinterpret_cast<u8*>(&cur)[i] = pit->second->bytes[o];
    }
    if (cur != expected) {
        expected = cur;
        return false;
    }
    for (std::size_t i = 0; i < sizeof(T); ++i) {
        const u64 p = PageAlignDown(vaddr + i);
        const std::size_t o = static_cast<std::size_t>((vaddr + i) - p) & (kPageSize - 1ULL);
        pages_[p]->bytes[o] = reinterpret_cast<const u8*>(&desired)[i];
    }
    return true;
}

template std::optional<u8> GuestMemory::AtomicLoad<u8>(u64) const;
template std::optional<u16> GuestMemory::AtomicLoad<u16>(u64) const;
template std::optional<u32> GuestMemory::AtomicLoad<u32>(u64) const;
template std::optional<u64> GuestMemory::AtomicLoad<u64>(u64) const;

template bool GuestMemory::AtomicStore<u8>(u64, u8);
template bool GuestMemory::AtomicStore<u16>(u64, u16);
template bool GuestMemory::AtomicStore<u32>(u64, u32);
template bool GuestMemory::AtomicStore<u64>(u64, u64);

template bool GuestMemory::AtomicCompareExchange<u8>(u64, u8&, u8);
template bool GuestMemory::AtomicCompareExchange<u16>(u64, u16&, u16);
template bool GuestMemory::AtomicCompareExchange<u32>(u64, u32&, u32);
template bool GuestMemory::AtomicCompareExchange<u64>(u64, u64&, u64);

std::optional<Vector128> GuestMemory::AtomicLoad128(u64 vaddr) const {
    std::lock_guard lock(mu_);
    const u64 pg_base = PageAlignDown(vaddr);
    const std::size_t pg_off = static_cast<std::size_t>(vaddr - pg_base);
    Vector128 out{};
    if (pg_off + 16 <= kPageSize) {
        const Page* page = FindPageLocked(pg_base);
        if (!page) {
            return std::nullopt;
        }
        std::memcpy(out.data(), page->bytes.data() + pg_off, 16);
        return out;
    }
    for (std::size_t i = 0; i < 16; ++i) {
        const u64 p = PageAlignDown(vaddr + i);
        const std::size_t o = static_cast<std::size_t>((vaddr + i) - p);
        const Page* page = FindPageLocked(p);
        if (!page) {
            return std::nullopt;
        }
        reinterpret_cast<u8*>(out.data())[i] = page->bytes[o];
    }
    return out;
}

bool GuestMemory::AtomicCompareExchange128(u64 vaddr, Vector128& expected, Vector128 desired) {
    std::lock_guard lock(mu_);
    Vector128 cur{};
    for (std::size_t i = 0; i < 16; ++i) {
        const u64 p = PageAlignDown(vaddr + i);
        const std::size_t o = static_cast<std::size_t>((vaddr + i) - p);
        const Page* page = FindPageLocked(p);
        if (!page) {
            return false;
        }
        reinterpret_cast<u8*>(cur.data())[i] = page->bytes[o];
    }
    if (cur != expected) {
        expected = cur;
        return false;
    }
    for (std::size_t i = 0; i < 16; ++i) {
        const u64 p = PageAlignDown(vaddr + i);
        const std::size_t o = static_cast<std::size_t>((vaddr + i) - p);
        Page* page = FindPageMutableLocked(p);
        page->bytes[o] = reinterpret_cast<const u8*>(desired.data())[i];
    }
    return true;
}

std::optional<u32> GuestMemory::PermissionsAt(u64 vaddr) const {
    std::lock_guard lock(mu_);
    const Page* page = FindPageLocked(PageAlignDown(vaddr));
    return page ? std::optional<u32>(page->perms) : std::nullopt;
}

std::vector<u8> GuestMemory::ComputeSha256Page(u64 page_vaddr) const {
    std::lock_guard lock(mu_);
    const Page* page = FindPageLocked(PageAlignDown(page_vaddr));
    if (!page) {
        return {};
    }
    const auto digest = ComputeSha256(page->bytes.data(), kPageSize);
    return std::vector<u8>(digest.begin(), digest.end());
}

std::string GuestMemory::HexSha256MemoryDigest(const std::vector<std::pair<u64, u64>>& ranges) const {
    std::vector<u8> concat;
    for (const auto& [addr, size] : ranges) {
        const std::size_t off = concat.size();
        concat.resize(off + size);
        if (!ReadBytes(addr, concat.data() + off, size)) {
            return "";
        }
    }
    const auto digest = ComputeSha256(concat.data(), concat.size());
    return ToHex(digest.data(), digest.size());
}

bool LoadAArch64ElfFile(const std::string& path, GuestMemory& mem, LoadedElf& out, std::string& error_out) {
    std::ifstream file(path, std::ios::binary | std::ios::ate);
    if (!file.is_open()) {
        error_out = "failed to open ELF file: " + path;
        return false;
    }
    const auto fsize = static_cast<std::size_t>(file.tellg());
    file.seekg(0, std::ios::beg);
    if (fsize < sizeof(Elf64Ehdr)) {
        error_out = "file smaller than ELF64 header";
        return false;
    }
    std::vector<u8> raw(fsize);
    if (!file.read(reinterpret_cast<char*>(raw.data()), static_cast<std::streamsize>(fsize))) {
        error_out = "failed reading ELF file";
        return false;
    }
    Elf64Ehdr eh{};
    std::memcpy(&eh, raw.data(), sizeof(eh));
    if (eh.e_ident[0] != 0x7Fu || eh.e_ident[1] != 'E' || eh.e_ident[2] != 'L' || eh.e_ident[3] != 'F' ||
        eh.e_ident[4] != 2 || eh.e_ident[5] != 1) {
        error_out = "not an ELF64 little-endian binary";
        return false;
    }
    if (eh.e_machine != kElfMachineAArch64 || (eh.e_type != kElfTypeExec && eh.e_type != kElfTypeDyn)) {
        error_out = "not an EM_AARCH64 ET_EXEC/ET_DYN ELF binary";
        return false;
    }
    if (eh.e_phoff + static_cast<u64>(eh.e_phnum) * eh.e_phentsize > raw.size()) {
        error_out = "truncated ELF program header table";
        return false;
    }
    const u64 load_bias = (eh.e_type == kElfTypeDyn) ? kDefaultPieBase : 0ULL;
    out.entry_pc = eh.e_entry + load_bias;
    out.mapped_ranges.clear();

    for (u16 i = 0; i < eh.e_phnum; ++i) {
        Elf64Phdr ph{};
        std::memcpy(&ph, raw.data() + eh.e_phoff + static_cast<u64>(i) * eh.e_phentsize, sizeof(ph));
        if (ph.p_type != kPtLoad || ph.p_memsz == 0) {
            continue;
        }
        if (ph.p_offset + ph.p_filesz > raw.size() || ph.p_filesz > ph.p_memsz) {
            error_out = "invalid ELF PT_LOAD segment bounds";
            return false;
        }
        u32 perms = 0;
        if ((ph.p_flags & 4u) != 0) perms |= GuestMemory::kPermRead;
        if ((ph.p_flags & 2u) != 0) perms |= GuestMemory::kPermWrite;
        if ((ph.p_flags & 1u) != 0) perms |= GuestMemory::kPermExec;
        const u64 vaddr = ph.p_vaddr + load_bias;
        if (!mem.MapRange(vaddr, ph.p_memsz, perms)) {
            error_out = "failed mapping PT_LOAD segment";
            return false;
        }
        if (ph.p_filesz > 0 && !mem.WriteBytes(vaddr, raw.data() + ph.p_offset, ph.p_filesz)) {
            error_out = "failed copying PT_LOAD bytes";
            return false;
        }
        out.mapped_ranges.emplace_back(vaddr, ph.p_memsz);
    }

    // Map initial 64 KiB guest stack at kDefaultStackTop - 64 KiB .. kDefaultStackTop.
    constexpr u64 kStackSize = 64 * 1024;
    mem.MapRange(kDefaultStackTop - kStackSize, kStackSize, GuestMemory::kPermRead | GuestMemory::kPermWrite);
    out.stack_top = kDefaultStackTop;
    return true;
}

}  // namespace Xsim::Arm64Jit
