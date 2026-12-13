// =============================================================================
// dlss-memfs — High-throughput O(1) paged in-memory filesystem for WinFsp 2.1.
//
// Designed specifically for continuous 24-hour multi-gigabyte EXR streaming
// between Blender workers and dlss-compositor-cli:
//   - Fixed 4 MiB VirtualAlloc chunks (zero HeapReAlloc / zero O(N^2) memcpy
//     when OpenEXR writes scanline-by-scanline).
//   - Bounded 64 MiB LIFO chunk cache for zero-fault hot reuse; excess chunks
//     are returned straight to Windows via VirtualFree on delete/truncate so
//     long runs never accumulate heap fragmentation or RSS creep.
//   - Per-file SRWLOCK + WinFsp FINE guard strategy so multiple Blender
//     workers and the CLI can read/write different EXR files concurrently.
//   - Optional --parent-pid watchdog so a crashed host never leaves an
//     orphaned RAM drive behind.
//
// Loads winfsp-x64.dll dynamically at runtime (no WinFsp SDK build dependency).
// =============================================================================

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <sddl.h>

#include <algorithm>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwctype>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

namespace {

using NTSTATUS = LONG;

constexpr NTSTATUS kStatusSuccess             = 0x00000000L;
constexpr NTSTATUS kStatusBufferOverflow      = static_cast<NTSTATUS>(0x80000005L);
constexpr NTSTATUS kStatusInvalidParameter    = static_cast<NTSTATUS>(0xC000000DL);
constexpr NTSTATUS kStatusEndOfFile           = static_cast<NTSTATUS>(0xC0000011L);
constexpr NTSTATUS kStatusAccessDenied        = static_cast<NTSTATUS>(0xC0000022L);
constexpr NTSTATUS kStatusObjectNameInvalid   = static_cast<NTSTATUS>(0xC0000033L);
constexpr NTSTATUS kStatusObjectNameNotFound  = static_cast<NTSTATUS>(0xC0000034L);
constexpr NTSTATUS kStatusObjectNameCollision = static_cast<NTSTATUS>(0xC0000035L);
constexpr NTSTATUS kStatusObjectPathNotFound  = static_cast<NTSTATUS>(0xC000003AL);
constexpr NTSTATUS kStatusDiskFull            = static_cast<NTSTATUS>(0xC000007FL);
constexpr NTSTATUS kStatusInsufficientRes     = static_cast<NTSTATUS>(0xC000009AL);
constexpr NTSTATUS kStatusFileIsADirectory    = static_cast<NTSTATUS>(0xC00000BAL);
constexpr NTSTATUS kStatusDirectoryNotEmpty   = static_cast<NTSTATUS>(0xC0000101L);
constexpr NTSTATUS kStatusNotADirectory       = static_cast<NTSTATUS>(0xC0000103L);
constexpr NTSTATUS kStatusCannotDelete        = static_cast<NTSTATUS>(0xC0000121L);

constexpr UINT32 kFileDirectoryFile    = 0x00000001U;
constexpr UINT32 kFileNonDirectoryFile = 0x00000040U;

constexpr ULONG kFspCleanupDelete            = 0x01U;
constexpr ULONG kFspCleanupSetAllocationSize = 0x02U;
constexpr ULONG kFspCleanupSetArchiveBit     = 0x10U;
constexpr ULONG kFspCleanupSetLastAccessTime = 0x20U;
constexpr ULONG kFspCleanupSetLastWriteTime  = 0x40U;
constexpr ULONG kFspCleanupSetChangeTime     = 0x80U;

constexpr UINT32 kGuardStrategyFine = 0;

// -----------------------------------------------------------------------------
// WinFsp 2.1 C ABI structs (exact sizes verified by static_assert)
// -----------------------------------------------------------------------------
#pragma warning(push)
#pragma warning(disable : 4200 4201)

struct FspVolumeParams {
    UINT16 Version;
    UINT16 SectorSize;
    UINT16 SectorsPerAllocationUnit;
    UINT16 MaxComponentLength;
    UINT64 VolumeCreationTime;
    UINT32 VolumeSerialNumber;
    UINT32 TransactTimeout;
    UINT32 IrpTimeout;
    UINT32 IrpCapacity;
    UINT32 FileInfoTimeout;

    UINT32 CaseSensitiveSearch : 1;
    UINT32 CasePreservedNames : 1;
    UINT32 UnicodeOnDisk : 1;
    UINT32 PersistentAcls : 1;
    UINT32 ReparsePoints : 1;
    UINT32 ReparsePointsAccessCheck : 1;
    UINT32 NamedStreams : 1;
    UINT32 HardLinks : 1;
    UINT32 ExtendedAttributes : 1;
    UINT32 ReadOnlyVolume : 1;

    UINT32 PostCleanupWhenModifiedOnly : 1;
    UINT32 PassQueryDirectoryPattern : 1;
    UINT32 AlwaysUseDoubleBuffering : 1;
    UINT32 PassQueryDirectoryFileName : 1;
    UINT32 FlushAndPurgeOnCleanup : 1;
    UINT32 DeviceControl : 1;

    UINT32 UmFileContextIsUserContext2 : 1;
    UINT32 UmFileContextIsFullContext : 1;
    UINT32 UmNoReparsePointsDirCheck : 1;
    UINT32 UmReservedFlags : 5;

    UINT32 AllowOpenInKernelMode : 1;
    UINT32 CasePreservedExtendedAttributes : 1;
    UINT32 WslFeatures : 1;
    UINT32 DirectoryMarkerAsNextOffset : 1;
    UINT32 RejectIrpPriorToTransact0 : 1;
    UINT32 SupportsPosixUnlinkRename : 1;
    UINT32 PostDispositionWhenNecessaryOnly : 1;
    UINT32 KmReservedFlags : 1;

    WCHAR Prefix[192];
    WCHAR FileSystemName[16];

    // V1 extension fields
    UINT32 VolumeInfoTimeoutValid : 1;
    UINT32 DirInfoTimeoutValid : 1;
    UINT32 SecurityTimeoutValid : 1;
    UINT32 StreamInfoTimeoutValid : 1;
    UINT32 EaTimeoutValid : 1;
    UINT32 KmAdditionalReservedFlags : 27;
    UINT32 VolumeInfoTimeout;
    UINT32 DirInfoTimeout;
    UINT32 SecurityTimeout;
    UINT32 StreamInfoTimeout;
    UINT32 EaTimeout;
    UINT32 FsextControlCode;
    UINT32 Reserved32[1];
    UINT64 Reserved64[2];
};
static_assert(sizeof(FspVolumeParams) == 504, "FspVolumeParams ABI mismatch");

struct FspVolumeInfo {
    UINT64 TotalSize;
    UINT64 FreeSize;
    UINT16 VolumeLabelLength;
    WCHAR VolumeLabel[32];
};
static_assert(sizeof(FspVolumeInfo) == 88, "FspVolumeInfo ABI mismatch");

struct FspFileInfo {
    UINT32 FileAttributes;
    UINT32 ReparseTag;
    UINT64 AllocationSize;
    UINT64 FileSize;
    UINT64 CreationTime;
    UINT64 LastAccessTime;
    UINT64 LastWriteTime;
    UINT64 ChangeTime;
    UINT64 IndexNumber;
    UINT32 HardLinks;
    UINT32 EaSize;
};
static_assert(sizeof(FspFileInfo) == 72, "FspFileInfo ABI mismatch");

struct FspDirInfo {
    UINT16 Size;
    FspFileInfo FileInfo;
    union {
        UINT64 NextOffset;
        UINT8 Padding[24];
    };
    WCHAR FileNameBuf[];
};
static_assert(sizeof(FspDirInfo) == 104, "FspDirInfo ABI mismatch");

#pragma warning(pop)

struct FspFileSystem {
    UINT16 Version;
    PVOID UserContext;
    // Remaining fields are owned and managed internally by winfsp-x64.dll.
};

struct FspFileSystemInterface {
    NTSTATUS (*GetVolumeInfo)(FspFileSystem*, FspVolumeInfo*);
    NTSTATUS (*SetVolumeLabel)(FspFileSystem*, PWSTR, FspVolumeInfo*);
    NTSTATUS (*GetSecurityByName)(FspFileSystem*, PWSTR, PUINT32, PSECURITY_DESCRIPTOR, SIZE_T*);
    NTSTATUS (*Create)(FspFileSystem*, PWSTR, UINT32, UINT32, UINT32, PSECURITY_DESCRIPTOR,
                       UINT64, PVOID*, FspFileInfo*);
    NTSTATUS (*Open)(FspFileSystem*, PWSTR, UINT32, UINT32, PVOID*, FspFileInfo*);
    NTSTATUS (*Overwrite)(FspFileSystem*, PVOID, UINT32, BOOLEAN, UINT64, FspFileInfo*);
    VOID (*Cleanup)(FspFileSystem*, PVOID, PWSTR, ULONG);
    VOID (*Close)(FspFileSystem*, PVOID);
    NTSTATUS (*Read)(FspFileSystem*, PVOID, PVOID, UINT64, ULONG, PULONG);
    NTSTATUS (*Write)(FspFileSystem*, PVOID, PVOID, UINT64, ULONG, BOOLEAN, BOOLEAN,
                      PULONG, FspFileInfo*);
    NTSTATUS (*Flush)(FspFileSystem*, PVOID, FspFileInfo*);
    NTSTATUS (*GetFileInfo)(FspFileSystem*, PVOID, FspFileInfo*);
    NTSTATUS (*SetBasicInfo)(FspFileSystem*, PVOID, UINT32, UINT64, UINT64, UINT64, UINT64,
                             FspFileInfo*);
    NTSTATUS (*SetFileSize)(FspFileSystem*, PVOID, UINT64, BOOLEAN, FspFileInfo*);
    NTSTATUS (*CanDelete)(FspFileSystem*, PVOID, PWSTR);
    NTSTATUS (*Rename)(FspFileSystem*, PVOID, PWSTR, PWSTR, BOOLEAN);
    NTSTATUS (*GetSecurity)(FspFileSystem*, PVOID, PSECURITY_DESCRIPTOR, SIZE_T*);
    NTSTATUS (*SetSecurity)(FspFileSystem*, PVOID, SECURITY_INFORMATION, PSECURITY_DESCRIPTOR);
    NTSTATUS (*ReadDirectory)(FspFileSystem*, PVOID, PWSTR, PWSTR, PVOID, ULONG, PULONG);
    PVOID ResolveReparsePoints;
    PVOID GetReparsePoint;
    PVOID SetReparsePoint;
    PVOID DeleteReparsePoint;
    PVOID GetStreamInfo;
    NTSTATUS (*GetDirInfoByName)(FspFileSystem*, PVOID, PWSTR, FspDirInfo*);
    PVOID Control;
    PVOID SetDelete;
    PVOID CreateEx;
    PVOID OverwriteEx;
    PVOID GetEa;
    PVOID SetEa;
    PVOID Obsolete0;
    VOID (*DispatcherStopped)(FspFileSystem*, BOOLEAN);
    PVOID Reserved[31];
};
static_assert(sizeof(FspFileSystemInterface) == 64 * sizeof(PVOID),
              "FspFileSystemInterface ABI mismatch");

struct WinFspApi {
    HMODULE dll = nullptr;
    NTSTATUS (*FileSystemCreate)(PWSTR, const FspVolumeParams*, const FspFileSystemInterface*,
                                 FspFileSystem**) = nullptr;
    VOID (*FileSystemDelete)(FspFileSystem*) = nullptr;
    NTSTATUS (*FileSystemSetMountPoint)(FspFileSystem*, PWSTR) = nullptr;
    VOID (*FileSystemRemoveMountPoint)(FspFileSystem*) = nullptr;
    NTSTATUS (*FileSystemStartDispatcher)(FspFileSystem*, ULONG) = nullptr;
    VOID (*FileSystemStopDispatcher)(FspFileSystem*) = nullptr;
    VOID (*FileSystemSetOperationGuardStrategyF)(FspFileSystem*, UINT32) = nullptr;
    BOOLEAN (*FileSystemAddDirInfo)(FspDirInfo*, PVOID, ULONG, PULONG) = nullptr;
    NTSTATUS (*SetSecurityDescriptor)(PSECURITY_DESCRIPTOR, SECURITY_INFORMATION,
                                      PSECURITY_DESCRIPTOR, PSECURITY_DESCRIPTOR*) = nullptr;
    VOID (*DeleteSecurityDescriptor)(PSECURITY_DESCRIPTOR, NTSTATUS (*)()) = nullptr;

    bool load() {
        const wchar_t* candidates[] = {
            L"winfsp-x64.dll",
            L"C:\\Program Files (x86)\\WinFsp\\bin\\winfsp-x64.dll",
            L"C:\\Program Files\\WinFsp\\bin\\winfsp-x64.dll",
        };
        for (const wchar_t* p : candidates) {
            dll = LoadLibraryW(p);
            if (dll) break;
        }
        if (!dll) return false;
        auto sym = [this](const char* name, auto& fn) -> bool {
            fn = reinterpret_cast<std::remove_reference_t<decltype(fn)>>(
                GetProcAddress(dll, name));
            return fn != nullptr;
        };
        return sym("FspFileSystemCreate", FileSystemCreate)
            && sym("FspFileSystemDelete", FileSystemDelete)
            && sym("FspFileSystemSetMountPoint", FileSystemSetMountPoint)
            && sym("FspFileSystemRemoveMountPoint", FileSystemRemoveMountPoint)
            && sym("FspFileSystemStartDispatcher", FileSystemStartDispatcher)
            && sym("FspFileSystemStopDispatcher", FileSystemStopDispatcher)
            && sym("FspFileSystemSetOperationGuardStrategyF", FileSystemSetOperationGuardStrategyF)
            && sym("FspFileSystemAddDirInfo", FileSystemAddDirInfo)
            && sym("FspSetSecurityDescriptor", SetSecurityDescriptor)
            && sym("FspDeleteSecurityDescriptor", DeleteSecurityDescriptor);
    }
};

WinFspApi g_fsp;
HANDLE g_stopEvent = nullptr;

// -----------------------------------------------------------------------------
// 4 MiB VirtualAlloc chunk pool — zero heap fragmentation, zero O(N^2) realloc
// -----------------------------------------------------------------------------
constexpr uint64_t kChunkShift = 22;
constexpr uint64_t kChunkSize  = 1ULL << kChunkShift;  // 4 MiB
constexpr uint64_t kChunkMask  = kChunkSize - 1;
constexpr size_t   kMaxPooledChunks = 16;              // 64 MiB hot reuse cap

class ChunkPool {
public:
    ~ChunkPool() {
        std::lock_guard<std::mutex> lock(m_mu);
        for (uint8_t* ptr : m_free) {
            VirtualFree(ptr, 0, MEM_RELEASE);
        }
        m_free.clear();
    }

    uint8_t* acquire() {
        {
            std::lock_guard<std::mutex> lock(m_mu);
            if (!m_free.empty()) {
                uint8_t* ptr = m_free.back();
                m_free.pop_back();
                m_liveBytes.fetch_add(kChunkSize, std::memory_order_relaxed);
                return ptr;
            }
        }
        auto* ptr = static_cast<uint8_t*>(
            VirtualAlloc(nullptr, kChunkSize, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
        if (ptr) {
            m_liveBytes.fetch_add(kChunkSize, std::memory_order_relaxed);
        }
        return ptr;
    }

    void release(uint8_t* ptr) {
        if (!ptr) return;
        m_liveBytes.fetch_sub(kChunkSize, std::memory_order_relaxed);
        {
            std::lock_guard<std::mutex> lock(m_mu);
            if (m_free.size() < kMaxPooledChunks) {
                m_free.push_back(ptr);
                return;
            }
        }
        VirtualFree(ptr, 0, MEM_RELEASE);
    }

    uint64_t liveBytes() const {
        return m_liveBytes.load(std::memory_order_relaxed);
    }

private:
    std::mutex m_mu;
    std::vector<uint8_t*> m_free;
    std::atomic<uint64_t> m_liveBytes{0};
};

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------
uint64_t nowFileTime() {
    FILETIME ft{};
    GetSystemTimeAsFileTime(&ft);
    return (static_cast<uint64_t>(ft.dwHighDateTime) << 32) | ft.dwLowDateTime;
}

uint64_t alignUp4k(uint64_t v) {
    return (v + 4095ULL) & ~4095ULL;
}

std::wstring toLowerKey(std::wstring_view s) {
    std::wstring out;
    out.reserve(s.size());
    for (wchar_t c : s) {
        if (c >= L'A' && c <= L'Z') {
            out.push_back(static_cast<wchar_t>(c + (L'a' - L'A')));
        } else {
            out.push_back(static_cast<wchar_t>(std::towlower(c)));
        }
    }
    return out;
}

std::wstring stripTrailingSlash(std::wstring_view path) {
    while (path.size() > 1 && path.back() == L'\\') {
        path.remove_suffix(1);
    }
    if (path.empty()) return L"\\";
    return std::wstring(path);
}

bool splitParentChild(std::wstring_view cleanPath, std::wstring& parent, std::wstring& child) {
    if (cleanPath.size() <= 1 || cleanPath[0] != L'\\') return false;
    const size_t pos = cleanPath.rfind(L'\\');
    if (pos == std::wstring_view::npos) return false;
    parent = (pos == 0) ? L"\\" : std::wstring(cleanPath.substr(0, pos));
    child = std::wstring(cleanPath.substr(pos + 1));
    return !child.empty();
}

struct SrwSharedGuard {
    SRWLOCK* lock;
    explicit SrwSharedGuard(SRWLOCK* l) : lock(l) { AcquireSRWLockShared(lock); }
    ~SrwSharedGuard() { ReleaseSRWLockShared(lock); }
};

struct SrwExclusiveGuard {
    SRWLOCK* lock;
    explicit SrwExclusiveGuard(SRWLOCK* l) : lock(l) { AcquireSRWLockExclusive(lock); }
    ~SrwExclusiveGuard() { ReleaseSRWLockExclusive(lock); }
};

// -----------------------------------------------------------------------------
// Filesystem node & volume
// -----------------------------------------------------------------------------
struct MemFs;

struct FileNode {
    MemFs* fs = nullptr;
    std::atomic<uint32_t> refCount{1};
    bool isDir = false;
    bool linked = false;

    std::wstring fullPath;     // Case-preserved full path, e.g. "\dlss\0042.exr"
    std::wstring pathKey;      // Lowercased fullPath
    std::wstring name;         // Case-preserved leaf name, e.g. "0042.exr"
    std::wstring nameKey;      // Lowercased leaf name
    FileNode* parent = nullptr;

    SRWLOCK dataLock = SRWLOCK_INIT;
    uint32_t fileAttributes = FILE_ATTRIBUTE_ARCHIVE;
    uint64_t fileSize = 0;
    uint64_t creationTime = 0;
    uint64_t lastAccessTime = 0;
    uint64_t lastWriteTime = 0;
    uint64_t changeTime = 0;
    uint64_t indexNumber = 0;

    std::vector<uint8_t> securityDesc;

    // Regular file storage: 4 MiB paged chunks.
    std::vector<uint8_t*> chunks;

    // Directory storage: sorted by lowercased child name for O(log N) ReadDirectory pagination.
    std::map<std::wstring, FileNode*> children;

    void addRef() {
        refCount.fetch_add(1, std::memory_order_relaxed);
    }

    void release();
    void freeAllChunksLocked();
    bool ensureChunksLocked(uint64_t requiredBytes);
    void shrinkChunksLocked(uint64_t keepBytes);
    void zeroRangeLocked(uint64_t start, uint64_t end);
    void fillInfoLocked(FspFileInfo* info) const;
};

struct MemFs {
    ChunkPool pool;
    SRWLOCK nsLock = SRWLOCK_INIT;
    std::unordered_map<std::wstring, FileNode*> nodes;
    FileNode* root = nullptr;
    std::atomic<uint64_t> nextIndex{1};
    uint64_t maxVolumeBytes = 64ULL * 1024 * 1024 * 1024;
    uint64_t maxFileBytes   = 8ULL * 1024 * 1024 * 1024;
    std::wstring volumeLabel = L"DLSS Cache";
    std::vector<uint8_t> defaultSd;

    bool init() {
        PSECURITY_DESCRIPTOR sd = nullptr;
        ULONG sdLen = 0;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
                L"O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)",
                SDDL_REVISION_1, &sd, &sdLen)) {
            return false;
        }
        defaultSd.resize(sdLen);
        std::memcpy(defaultSd.data(), sd, sdLen);
        LocalFree(sd);

        const uint64_t now = nowFileTime();
        root = new FileNode{};
        root->fs = this;
        root->isDir = true;
        root->linked = true;
        root->fullPath = L"\\";
        root->pathKey = L"\\";
        root->name = L"\\";
        root->nameKey = L"\\";
        root->parent = root;
        root->fileAttributes = FILE_ATTRIBUTE_DIRECTORY;
        root->creationTime = root->lastAccessTime = root->lastWriteTime = root->changeTime = now;
        root->indexNumber = nextIndex.fetch_add(1, std::memory_order_relaxed);
        root->securityDesc = defaultSd;
        nodes.emplace(root->pathKey, root);
        return true;
    }

    ~MemFs() {
        SrwExclusiveGuard g(&nsLock);
        for (auto& [k, node] : nodes) {
            node->linked = false;
            node->children.clear();
            node->release();
        }
        nodes.clear();
        root = nullptr;
    }

    FileNode* findLocked(const std::wstring& key) const {
        auto it = nodes.find(key);
        return it == nodes.end() ? nullptr : it->second;
    }

    NTSTATUS lookupMissingStatusLocked(std::wstring_view cleanPath) const {
        std::wstring parent, child;
        if (!splitParentChild(cleanPath, parent, child)) {
            return kStatusObjectNameNotFound;
        }
        FileNode* p = findLocked(toLowerKey(parent));
        if (!p) return kStatusObjectPathNotFound;
        if (!p->isDir) return kStatusNotADirectory;
        return kStatusObjectNameNotFound;
    }
};

void FileNode::freeAllChunksLocked() {
    for (uint8_t* ptr : chunks) {
        fs->pool.release(ptr);
    }
    chunks.clear();
}

void FileNode::release() {
    if (refCount.fetch_sub(1, std::memory_order_acq_rel) == 1) {
        freeAllChunksLocked();
        delete this;
    }
}

bool FileNode::ensureChunksLocked(uint64_t requiredBytes) {
    const size_t needed = requiredBytes == 0
        ? 0
        : static_cast<size_t>((requiredBytes - 1) >> kChunkShift) + 1;
    while (chunks.size() < needed) {
        uint8_t* ptr = fs->pool.acquire();
        if (!ptr) return false;
        chunks.push_back(ptr);
    }
    return true;
}

void FileNode::shrinkChunksLocked(uint64_t keepBytes) {
    const size_t needed = keepBytes == 0
        ? 0
        : static_cast<size_t>((keepBytes - 1) >> kChunkShift) + 1;
    while (chunks.size() > needed) {
        fs->pool.release(chunks.back());
        chunks.pop_back();
    }
}

void FileNode::zeroRangeLocked(uint64_t start, uint64_t end) {
    if (start >= end) return;
    uint64_t pos = start;
    while (pos < end) {
        const size_t idx = static_cast<size_t>(pos >> kChunkShift);
        const uint64_t off = pos & kChunkMask;
        const uint64_t step = std::min(end - pos, kChunkSize - off);
        if (idx < chunks.size() && chunks[idx]) {
            std::memset(chunks[idx] + off, 0, static_cast<size_t>(step));
        }
        pos += step;
    }
}

void FileNode::fillInfoLocked(FspFileInfo* info) const {
    if (!info) return;
    info->FileAttributes = fileAttributes;
    info->ReparseTag = 0;
    info->AllocationSize = isDir ? 0 : alignUp4k(fileSize);
    info->FileSize = isDir ? 0 : fileSize;
    info->CreationTime = creationTime;
    info->LastAccessTime = lastAccessTime;
    info->LastWriteTime = lastWriteTime;
    info->ChangeTime = changeTime;
    info->IndexNumber = indexNumber;
    info->HardLinks = 0;
    info->EaSize = 0;
}

MemFs* getFs(FspFileSystem* f) {
    return static_cast<MemFs*>(f->UserContext);
}

// -----------------------------------------------------------------------------
// WinFsp callbacks
// -----------------------------------------------------------------------------
NTSTATUS opGetVolumeInfo(FspFileSystem* f, FspVolumeInfo* vol) {
    MemFs* fs = getFs(f);
    const uint64_t used = fs->pool.liveBytes();
    vol->TotalSize = fs->maxVolumeBytes;
    vol->FreeSize = used < fs->maxVolumeBytes ? (fs->maxVolumeBytes - used) : 0;
    const size_t chars = std::min<size_t>(fs->volumeLabel.size(), 32);
    vol->VolumeLabelLength = static_cast<UINT16>(chars * sizeof(WCHAR));
    std::memcpy(vol->VolumeLabel, fs->volumeLabel.data(), vol->VolumeLabelLength);
    return kStatusSuccess;
}

NTSTATUS opSetVolumeLabel(FspFileSystem* f, PWSTR label, FspVolumeInfo* vol) {
    MemFs* fs = getFs(f);
    {
        SrwExclusiveGuard g(&fs->nsLock);
        fs->volumeLabel = label ? std::wstring(label) : L"";
        if (fs->volumeLabel.size() > 32) fs->volumeLabel.resize(32);
    }
    return opGetVolumeInfo(f, vol);
}

NTSTATUS opGetSecurityByName(FspFileSystem* f, PWSTR fileName, PUINT32 pAttrs,
                             PSECURITY_DESCRIPTOR sd, SIZE_T* pSdSize) {
    MemFs* fs = getFs(f);
    const std::wstring clean = stripTrailingSlash(fileName ? fileName : L"\\");
    const std::wstring key = toLowerKey(clean);

    SrwSharedGuard g(&fs->nsLock);
    FileNode* node = fs->findLocked(key);
    if (!node) {
        return fs->lookupMissingStatusLocked(clean);
    }
    SrwSharedGuard dg(&node->dataLock);
    if (pAttrs) *pAttrs = node->fileAttributes;
    if (pSdSize) {
        const SIZE_T needed = node->securityDesc.size();
        if (*pSdSize < needed) {
            *pSdSize = needed;
            return kStatusBufferOverflow;
        }
        if (sd && needed > 0) {
            std::memcpy(sd, node->securityDesc.data(), needed);
        }
        *pSdSize = needed;
    }
    return kStatusSuccess;
}

NTSTATUS opCreate(FspFileSystem* f, PWSTR fileName, UINT32 createOptions, UINT32 /*grantedAccess*/,
                  UINT32 fileAttributes, PSECURITY_DESCRIPTOR sd, UINT64 allocationSize,
                  PVOID* pFileContext, FspFileInfo* fileInfo) {
    MemFs* fs = getFs(f);
    const std::wstring clean = stripTrailingSlash(fileName ? fileName : L"");
    std::wstring parentPath, childName;
    if (!splitParentChild(clean, parentPath, childName)) {
        return kStatusObjectNameInvalid;
    }
    const std::wstring key = toLowerKey(clean);
    const std::wstring parentKey = toLowerKey(parentPath);
    const std::wstring childKey = toLowerKey(childName);

    const bool isDir = (createOptions & kFileDirectoryFile) != 0;
    if (!isDir && allocationSize > fs->maxFileBytes) {
        return kStatusDiskFull;
    }

    SrwExclusiveGuard g(&fs->nsLock);
    if (fs->findLocked(key) != nullptr) {
        return kStatusObjectNameCollision;
    }
    FileNode* parent = fs->findLocked(parentKey);
    if (!parent) return kStatusObjectPathNotFound;
    if (!parent->isDir) return kStatusNotADirectory;

    const uint64_t now = nowFileTime();
    auto* node = new FileNode{};
    node->fs = fs;
    node->isDir = isDir;
    node->linked = true;
    node->fullPath = clean;
    node->pathKey = key;
    node->name = childName;
    node->nameKey = childKey;
    node->parent = parent;
    node->indexNumber = fs->nextIndex.fetch_add(1, std::memory_order_relaxed);
    node->creationTime = node->lastAccessTime = node->lastWriteTime = node->changeTime = now;

    if (isDir) {
        node->fileAttributes = (fileAttributes & ~FILE_ATTRIBUTE_NORMAL) | FILE_ATTRIBUTE_DIRECTORY;
    } else {
        uint32_t attrs = fileAttributes & ~FILE_ATTRIBUTE_DIRECTORY;
        if (attrs == 0 || attrs == FILE_ATTRIBUTE_NORMAL) attrs = FILE_ATTRIBUTE_ARCHIVE;
        node->fileAttributes = attrs;
    }

    if (sd && IsValidSecurityDescriptor(sd)) {
        const DWORD len = GetSecurityDescriptorLength(sd);
        node->securityDesc.resize(len);
        std::memcpy(node->securityDesc.data(), sd, len);
    } else {
        node->securityDesc = fs->defaultSd;
    }

    if (!isDir && allocationSize > 0) {
        if (!node->ensureChunksLocked(allocationSize)) {
            node->release();
            return kStatusInsufficientRes;
        }
    }

    // Namespace owns 1 ref; caller handle (FileContext) owns 1 ref.
    node->addRef();
    fs->nodes.emplace(node->pathKey, node);
    parent->children.emplace(node->nameKey, node);
    parent->lastWriteTime = parent->changeTime = now;

    *pFileContext = node;
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opOpen(FspFileSystem* f, PWSTR fileName, UINT32 createOptions, UINT32 /*grantedAccess*/,
                PVOID* pFileContext, FspFileInfo* fileInfo) {
    MemFs* fs = getFs(f);
    const std::wstring clean = stripTrailingSlash(fileName ? fileName : L"\\");
    const std::wstring key = toLowerKey(clean);

    SrwSharedGuard g(&fs->nsLock);
    FileNode* node = fs->findLocked(key);
    if (!node) {
        return fs->lookupMissingStatusLocked(clean);
    }
    if ((createOptions & kFileDirectoryFile) && !node->isDir) {
        return kStatusNotADirectory;
    }
    if ((createOptions & kFileNonDirectoryFile) && node->isDir) {
        return kStatusFileIsADirectory;
    }
    node->addRef();
    *pFileContext = node;
    SrwSharedGuard dg(&node->dataLock);
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opOverwrite(FspFileSystem* /*f*/, PVOID fileCtx, UINT32 fileAttributes,
                     BOOLEAN replaceAttrs, UINT64 allocationSize, FspFileInfo* fileInfo) {
    auto* node = static_cast<FileNode*>(fileCtx);
    if (node->isDir) return kStatusInvalidParameter;

    SrwExclusiveGuard dg(&node->dataLock);
    if (allocationSize > node->fs->maxFileBytes) {
        return kStatusDiskFull;
    }
    node->fileSize = 0;
    node->shrinkChunksLocked(allocationSize);
    if (allocationSize > 0 && !node->ensureChunksLocked(allocationSize)) {
        return kStatusInsufficientRes;
    }
    uint32_t attrs = fileAttributes & ~FILE_ATTRIBUTE_DIRECTORY;
    if (replaceAttrs) {
        node->fileAttributes = attrs ? (attrs | FILE_ATTRIBUTE_ARCHIVE) : FILE_ATTRIBUTE_ARCHIVE;
    } else {
        node->fileAttributes = (node->fileAttributes | attrs | FILE_ATTRIBUTE_ARCHIVE)
                             & ~FILE_ATTRIBUTE_DIRECTORY;
    }
    const uint64_t now = nowFileTime();
    node->lastAccessTime = node->lastWriteTime = node->changeTime = now;
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

VOID opCleanup(FspFileSystem* f, PVOID fileCtx, PWSTR /*fileName*/, ULONG flags) {
    MemFs* fs = getFs(f);
    auto* node = static_cast<FileNode*>(fileCtx);
    const uint64_t now = nowFileTime();

    if (flags & (kFspCleanupSetArchiveBit | kFspCleanupSetLastAccessTime
                 | kFspCleanupSetLastWriteTime | kFspCleanupSetChangeTime
                 | kFspCleanupSetAllocationSize)) {
        SrwExclusiveGuard dg(&node->dataLock);
        if (flags & kFspCleanupSetArchiveBit) {
            node->fileAttributes |= FILE_ATTRIBUTE_ARCHIVE;
        }
        if (flags & kFspCleanupSetLastAccessTime) node->lastAccessTime = now;
        if (flags & kFspCleanupSetLastWriteTime)  node->lastWriteTime = now;
        if (flags & kFspCleanupSetChangeTime)     node->changeTime = now;
        if ((flags & kFspCleanupSetAllocationSize) && !node->isDir) {
            node->shrinkChunksLocked(node->fileSize);
        }
    }

    if (flags & kFspCleanupDelete) {
        FileNode* releaseNode = nullptr;
        {
            SrwExclusiveGuard g(&fs->nsLock);
            if (node->linked && node != fs->root) {
                if (node->isDir && !node->children.empty()) {
                    return;
                }
                if (node->parent) {
                    node->parent->children.erase(node->nameKey);
                    node->parent->lastWriteTime = node->parent->changeTime = now;
                }
                fs->nodes.erase(node->pathKey);
                node->linked = false;
                releaseNode = node;
            }
        }
        if (releaseNode) {
            releaseNode->release();
        }
    }
}

VOID opClose(FspFileSystem* /*f*/, PVOID fileCtx) {
    auto* node = static_cast<FileNode*>(fileCtx);
    node->release();
}

NTSTATUS opRead(FspFileSystem* /*f*/, PVOID fileCtx, PVOID buffer, UINT64 offset,
                ULONG length, PULONG pBytesTransferred) {
    auto* node = static_cast<FileNode*>(fileCtx);
    *pBytesTransferred = 0;
    if (node->isDir) return kStatusFileIsADirectory;

    SrwSharedGuard dg(&node->dataLock);
    if (offset >= node->fileSize) {
        return kStatusEndOfFile;
    }
    const uint64_t avail = node->fileSize - offset;
    const uint64_t toRead = std::min<uint64_t>(length, avail);
    auto* dst = static_cast<uint8_t*>(buffer);
    uint64_t pos = offset;
    uint64_t remaining = toRead;

    while (remaining > 0) {
        const size_t idx = static_cast<size_t>(pos >> kChunkShift);
        const uint64_t off = pos & kChunkMask;
        const uint64_t step = std::min(remaining, kChunkSize - off);
        if (idx < node->chunks.size() && node->chunks[idx]) {
            std::memcpy(dst, node->chunks[idx] + off, static_cast<size_t>(step));
        } else {
            std::memset(dst, 0, static_cast<size_t>(step));
        }
        dst += step;
        pos += step;
        remaining -= step;
    }
    *pBytesTransferred = static_cast<ULONG>(toRead);
    return kStatusSuccess;
}

NTSTATUS opWrite(FspFileSystem* /*f*/, PVOID fileCtx, PVOID buffer, UINT64 offset,
                 ULONG length, BOOLEAN writeToEndOfFile, BOOLEAN constrainedIo,
                 PULONG pBytesTransferred, FspFileInfo* fileInfo) {
    auto* node = static_cast<FileNode*>(fileCtx);
    *pBytesTransferred = 0;
    if (node->isDir) return kStatusFileIsADirectory;

    SrwExclusiveGuard dg(&node->dataLock);
    if (writeToEndOfFile) {
        offset = node->fileSize;
    }
    if (constrainedIo) {
        if (offset >= node->fileSize) {
            node->fillInfoLocked(fileInfo);
            return kStatusSuccess;
        }
        if (offset + length > node->fileSize) {
            length = static_cast<ULONG>(node->fileSize - offset);
        }
    }
    const uint64_t endOffset = offset + length;
    if (endOffset > node->fs->maxFileBytes) {
        return kStatusDiskFull;
    }
    if (endOffset > 0 && !node->ensureChunksLocked(endOffset)) {
        return kStatusInsufficientRes;
    }
    if (offset > node->fileSize) {
        node->zeroRangeLocked(node->fileSize, offset);
    }

    const auto* src = static_cast<const uint8_t*>(buffer);
    uint64_t pos = offset;
    uint64_t remaining = length;
    while (remaining > 0) {
        const size_t idx = static_cast<size_t>(pos >> kChunkShift);
        const uint64_t off = pos & kChunkMask;
        const uint64_t step = std::min(remaining, kChunkSize - off);
        std::memcpy(node->chunks[idx] + off, src, static_cast<size_t>(step));
        src += step;
        pos += step;
        remaining -= step;
    }

    if (endOffset > node->fileSize) {
        node->fileSize = endOffset;
    }
    const uint64_t now = nowFileTime();
    node->lastWriteTime = node->changeTime = now;
    node->fileAttributes |= FILE_ATTRIBUTE_ARCHIVE;

    *pBytesTransferred = length;
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opFlush(FspFileSystem* /*f*/, PVOID fileCtx, FspFileInfo* fileInfo) {
    if (fileCtx) {
        auto* node = static_cast<FileNode*>(fileCtx);
        SrwSharedGuard dg(&node->dataLock);
        node->fillInfoLocked(fileInfo);
    }
    return kStatusSuccess;
}

NTSTATUS opGetFileInfo(FspFileSystem* /*f*/, PVOID fileCtx, FspFileInfo* fileInfo) {
    auto* node = static_cast<FileNode*>(fileCtx);
    SrwSharedGuard dg(&node->dataLock);
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opSetBasicInfo(FspFileSystem* /*f*/, PVOID fileCtx, UINT32 fileAttributes,
                        UINT64 creationTime, UINT64 lastAccessTime,
                        UINT64 lastWriteTime, UINT64 changeTime,
                        FspFileInfo* fileInfo) {
    auto* node = static_cast<FileNode*>(fileCtx);
    SrwExclusiveGuard dg(&node->dataLock);
    if (fileAttributes != INVALID_FILE_ATTRIBUTES) {
        if (node->isDir) {
            node->fileAttributes = (fileAttributes & ~FILE_ATTRIBUTE_NORMAL) | FILE_ATTRIBUTE_DIRECTORY;
        } else {
            uint32_t attrs = fileAttributes & ~FILE_ATTRIBUTE_DIRECTORY;
            node->fileAttributes = attrs ? attrs : FILE_ATTRIBUTE_ARCHIVE;
        }
    }
    if (creationTime != 0)   node->creationTime = creationTime;
    if (lastAccessTime != 0) node->lastAccessTime = lastAccessTime;
    if (lastWriteTime != 0)  node->lastWriteTime = lastWriteTime;
    if (changeTime != 0)     node->changeTime = changeTime;
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opSetFileSize(FspFileSystem* /*f*/, PVOID fileCtx, UINT64 newSize,
                       BOOLEAN setAllocationSize, FspFileInfo* fileInfo) {
    auto* node = static_cast<FileNode*>(fileCtx);
    if (node->isDir) return kStatusFileIsADirectory;

    SrwExclusiveGuard dg(&node->dataLock);
    if (newSize > node->fs->maxFileBytes) {
        return kStatusDiskFull;
    }
    if (setAllocationSize) {
        if (newSize < node->fileSize) {
            node->fileSize = newSize;
            node->shrinkChunksLocked(newSize);
        } else if (newSize > 0) {
            if (!node->ensureChunksLocked(newSize)) {
                return kStatusInsufficientRes;
            }
        } else {
            node->shrinkChunksLocked(0);
        }
    } else {
        if (newSize > node->fileSize) {
            if (!node->ensureChunksLocked(newSize)) {
                return kStatusInsufficientRes;
            }
            node->zeroRangeLocked(node->fileSize, newSize);
            node->fileSize = newSize;
        } else if (newSize < node->fileSize) {
            node->fileSize = newSize;
            node->shrinkChunksLocked(newSize);
        }
    }
    const uint64_t now = nowFileTime();
    node->lastWriteTime = node->changeTime = now;
    node->fillInfoLocked(fileInfo);
    return kStatusSuccess;
}

NTSTATUS opCanDelete(FspFileSystem* f, PVOID fileCtx, PWSTR /*fileName*/) {
    MemFs* fs = getFs(f);
    auto* node = static_cast<FileNode*>(fileCtx);
    SrwSharedGuard g(&fs->nsLock);
    if (node == fs->root) return kStatusCannotDelete;
    if (node->isDir && !node->children.empty()) {
        return kStatusDirectoryNotEmpty;
    }
    return kStatusSuccess;
}

void rekeySubtreeLocked(MemFs* fs, FileNode* dir) {
    for (auto& [ck, child] : dir->children) {
        fs->nodes.erase(child->pathKey);
        child->fullPath = (dir->fullPath == L"\\")
            ? (L"\\" + child->name)
            : (dir->fullPath + L"\\" + child->name);
        child->pathKey = toLowerKey(child->fullPath);
        fs->nodes.emplace(child->pathKey, child);
        if (child->isDir) {
            rekeySubtreeLocked(fs, child);
        }
    }
}

NTSTATUS opRename(FspFileSystem* f, PVOID fileCtx, PWSTR /*fileName*/, PWSTR newFileName,
                  BOOLEAN replaceIfExists) {
    MemFs* fs = getFs(f);
    auto* src = static_cast<FileNode*>(fileCtx);
    const std::wstring dstClean = stripTrailingSlash(newFileName ? newFileName : L"");
    std::wstring dstParentPath, dstChildName;
    if (!splitParentChild(dstClean, dstParentPath, dstChildName)) {
        return kStatusObjectNameInvalid;
    }
    const std::wstring dstKey = toLowerKey(dstClean);
    const std::wstring dstParentKey = toLowerKey(dstParentPath);
    const std::wstring dstChildKey = toLowerKey(dstChildName);

    FileNode* replacedNode = nullptr;
    {
        SrwExclusiveGuard g(&fs->nsLock);
        if (!src->linked || src == fs->root) return kStatusAccessDenied;

        FileNode* dstParent = fs->findLocked(dstParentKey);
        if (!dstParent) return kStatusObjectPathNotFound;
        if (!dstParent->isDir) return kStatusNotADirectory;

        // Prevent moving a directory into itself.
        if (src->isDir) {
            for (FileNode* cur = dstParent; cur != nullptr; cur = cur->parent) {
                if (cur == src) return kStatusInvalidParameter;
                if (cur == fs->root) break;
            }
        }

        if (dstKey == src->pathKey) {
            // Case-only rename in the same directory.
            src->name = dstChildName;
            src->fullPath = dstClean;
            if (src->isDir) rekeySubtreeLocked(fs, src);
            return kStatusSuccess;
        }

        FileNode* existing = fs->findLocked(dstKey);
        if (existing) {
            if (!replaceIfExists) return kStatusObjectNameCollision;
            if (existing->isDir) return kStatusAccessDenied;
            if (existing->parent) {
                existing->parent->children.erase(existing->nameKey);
            }
            fs->nodes.erase(existing->pathKey);
            existing->linked = false;
            replacedNode = existing;
        }

        const uint64_t now = nowFileTime();
        if (src->parent) {
            src->parent->children.erase(src->nameKey);
            src->parent->lastWriteTime = src->parent->changeTime = now;
        }
        fs->nodes.erase(src->pathKey);

        src->parent = dstParent;
        src->name = dstChildName;
        src->nameKey = dstChildKey;
        src->fullPath = dstClean;
        src->pathKey = dstKey;
        src->changeTime = now;

        fs->nodes.emplace(src->pathKey, src);
        dstParent->children.emplace(src->nameKey, src);
        dstParent->lastWriteTime = dstParent->changeTime = now;

        if (src->isDir) {
            rekeySubtreeLocked(fs, src);
        }
    }

    if (replacedNode) {
        replacedNode->release();
    }
    return kStatusSuccess;
}

NTSTATUS opGetSecurity(FspFileSystem* /*f*/, PVOID fileCtx,
                       PSECURITY_DESCRIPTOR sd, SIZE_T* pSdSize) {
    auto* node = static_cast<FileNode*>(fileCtx);
    SrwSharedGuard dg(&node->dataLock);
    const SIZE_T needed = node->securityDesc.size();
    if (*pSdSize < needed) {
        *pSdSize = needed;
        return kStatusBufferOverflow;
    }
    if (sd && needed > 0) {
        std::memcpy(sd, node->securityDesc.data(), needed);
    }
    *pSdSize = needed;
    return kStatusSuccess;
}

NTSTATUS opSetSecurity(FspFileSystem* /*f*/, PVOID fileCtx,
                       SECURITY_INFORMATION secInfo, PSECURITY_DESCRIPTOR modSd) {
    auto* node = static_cast<FileNode*>(fileCtx);
    SrwExclusiveGuard dg(&node->dataLock);
    PSECURITY_DESCRIPTOR newSd = nullptr;
    const NTSTATUS st = g_fsp.SetSecurityDescriptor(
        node->securityDesc.data(), secInfo, modSd, &newSd);
    if (st < 0) return st;
    if (newSd) {
        const DWORD len = GetSecurityDescriptorLength(newSd);
        node->securityDesc.resize(len);
        std::memcpy(node->securityDesc.data(), newSd, len);
        g_fsp.DeleteSecurityDescriptor(
            newSd, reinterpret_cast<NTSTATUS (*)()>(g_fsp.SetSecurityDescriptor));
    }
    return kStatusSuccess;
}

bool emitDirEntry(FileNode* node, std::wstring_view displayName,
                  PVOID buffer, ULONG length, PULONG pBytesTransferred) {
    alignas(8) uint8_t raw[sizeof(FspDirInfo) + 260 * sizeof(WCHAR)]{};
    auto* info = reinterpret_cast<FspDirInfo*>(raw);
    const size_t chars = std::min<size_t>(displayName.size(), 255);
    const size_t nameBytes = chars * sizeof(WCHAR);
    info->Size = static_cast<UINT16>(sizeof(FspDirInfo) + nameBytes);
    {
        SrwSharedGuard dg(&node->dataLock);
        node->fillInfoLocked(&info->FileInfo);
    }
    std::memcpy(info->FileNameBuf, displayName.data(), nameBytes);
    return g_fsp.FileSystemAddDirInfo(info, buffer, length, pBytesTransferred) != FALSE;
}

NTSTATUS opReadDirectory(FspFileSystem* f, PVOID fileCtx, PWSTR /*pattern*/, PWSTR marker,
                         PVOID buffer, ULONG length, PULONG pBytesTransferred) {
    MemFs* fs = getFs(f);
    auto* dir = static_cast<FileNode*>(fileCtx);
    *pBytesTransferred = 0;

    SrwSharedGuard g(&fs->nsLock);
    if (!dir->isDir) return kStatusNotADirectory;

    const bool isRoot = (dir == fs->root);
    bool emitDot = !isRoot && (marker == nullptr);
    bool emitDotDot = !isRoot && (marker == nullptr || std::wcscmp(marker, L".") == 0);

    if (emitDot) {
        if (!emitDirEntry(dir, L".", buffer, length, pBytesTransferred)) {
            return kStatusSuccess;
        }
    }
    if (emitDotDot) {
        FileNode* parent = dir->parent ? dir->parent : fs->root;
        if (!emitDirEntry(parent, L"..", buffer, length, pBytesTransferred)) {
            return kStatusSuccess;
        }
    }

    auto it = dir->children.begin();
    if (marker != nullptr && std::wcscmp(marker, L".") != 0 && std::wcscmp(marker, L"..") != 0) {
        it = dir->children.upper_bound(toLowerKey(marker));
    }
    for (; it != dir->children.end(); ++it) {
        FileNode* child = it->second;
        if (!emitDirEntry(child, child->name, buffer, length, pBytesTransferred)) {
            return kStatusSuccess;
        }
    }

    g_fsp.FileSystemAddDirInfo(nullptr, buffer, length, pBytesTransferred);
    return kStatusSuccess;
}

NTSTATUS opGetDirInfoByName(FspFileSystem* f, PVOID parentCtx, PWSTR fileName,
                            FspDirInfo* dirInfo) {
    MemFs* fs = getFs(f);
    auto* parent = static_cast<FileNode*>(parentCtx);
    const std::wstring childKey = toLowerKey(fileName ? fileName : L"");

    SrwSharedGuard g(&fs->nsLock);
    if (!parent->isDir) return kStatusNotADirectory;
    auto it = parent->children.find(childKey);
    if (it == parent->children.end()) {
        return kStatusObjectNameNotFound;
    }
    FileNode* child = it->second;
    const size_t chars = std::min<size_t>(child->name.size(), 255);
    const size_t nameBytes = chars * sizeof(WCHAR);
    dirInfo->Size = static_cast<UINT16>(sizeof(FspDirInfo) + nameBytes);
    {
        SrwSharedGuard dg(&child->dataLock);
        child->fillInfoLocked(&dirInfo->FileInfo);
    }
    std::memcpy(dirInfo->FileNameBuf, child->name.data(), nameBytes);
    return kStatusSuccess;
}

VOID opDispatcherStopped(FspFileSystem* /*f*/, BOOLEAN /*normally*/) {
    if (g_stopEvent) SetEvent(g_stopEvent);
}

BOOL WINAPI consoleCtrlHandler(DWORD /*ctrlType*/) {
    if (g_stopEvent) SetEvent(g_stopEvent);
    return TRUE;
}

DWORD WINAPI parentWatchThread(LPVOID param) {
    const DWORD parentPid = static_cast<DWORD>(reinterpret_cast<uintptr_t>(param));
    HANDLE h = OpenProcess(SYNCHRONIZE, FALSE, parentPid);
    if (h) {
        WaitForSingleObject(h, INFINITE);
        CloseHandle(h);
    }
    if (g_stopEvent) SetEvent(g_stopEvent);
    return 0;
}

}  // namespace

int wmain(int argc, wchar_t** argv) {
    std::wstring mountPoint;
    uint64_t maxVolumeBytes = 64ULL * 1024 * 1024 * 1024;
    uint64_t maxFileBytes   = 8ULL * 1024 * 1024 * 1024;
    DWORD parentPid = 0;

    for (int i = 1; i < argc; ++i) {
        const std::wstring arg = argv[i];
        if ((arg == L"-m" || arg == L"--mount") && i + 1 < argc) {
            mountPoint = argv[++i];
        } else if ((arg == L"-s" || arg == L"--max-file-size") && i + 1 < argc) {
            maxFileBytes = std::wcstoull(argv[++i], nullptr, 10);
            if (maxFileBytes < 64ULL * 1024 * 1024) maxFileBytes = 64ULL * 1024 * 1024;
        } else if (arg == L"--volume-size" && i + 1 < argc) {
            maxVolumeBytes = std::wcstoull(argv[++i], nullptr, 10);
        } else if (arg == L"--parent-pid" && i + 1 < argc) {
            parentPid = static_cast<DWORD>(std::wcstoul(argv[++i], nullptr, 10));
        }
    }

    if (mountPoint.empty()) {
        std::fwprintf(stderr, L"usage: dlss-memfs -m X: [--parent-pid PID] [-s MAX_FILE_BYTES]\n");
        return 2;
    }

    if (!g_fsp.load()) {
        std::fwprintf(stderr, L"dlss-memfs: failed to load winfsp-x64.dll\n");
        return 3;
    }

    g_stopEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    SetConsoleCtrlHandler(consoleCtrlHandler, TRUE);

    if (parentPid != 0) {
        HANDLE th = CreateThread(
            nullptr, 0, parentWatchThread,
            reinterpret_cast<LPVOID>(static_cast<uintptr_t>(parentPid)), 0, nullptr);
        if (th) CloseHandle(th);
    }

    auto memfs = std::make_unique<MemFs>();
    memfs->maxFileBytes = maxFileBytes;
    memfs->maxVolumeBytes = std::max(maxVolumeBytes, maxFileBytes);
    if (!memfs->init()) {
        std::fwprintf(stderr, L"dlss-memfs: failed to initialize security descriptor\n");
        return 4;
    }

    FspVolumeParams params{};
    params.Version = sizeof(FspVolumeParams);
    params.SectorSize = 4096;
    params.SectorsPerAllocationUnit = 1;
    params.MaxComponentLength = 255;
    params.VolumeCreationTime = nowFileTime();
    params.VolumeSerialNumber = 0x444C5353U;
    params.FileInfoTimeout = 1000;
    params.CasePreservedNames = 1;
    params.UnicodeOnDisk = 1;
    params.PersistentAcls = 0;
    params.PostCleanupWhenModifiedOnly = 1;
    params.PassQueryDirectoryFileName = 1;
    params.FlushAndPurgeOnCleanup = 0;
    std::wcsncpy(params.FileSystemName, L"NTFS", 15);

    FspFileSystemInterface iface{};
    iface.GetVolumeInfo     = opGetVolumeInfo;
    iface.SetVolumeLabel    = opSetVolumeLabel;
    iface.GetSecurityByName = opGetSecurityByName;
    iface.Create            = opCreate;
    iface.Open              = opOpen;
    iface.Overwrite         = opOverwrite;
    iface.Cleanup           = opCleanup;
    iface.Close             = opClose;
    iface.Read              = opRead;
    iface.Write             = opWrite;
    iface.Flush             = opFlush;
    iface.GetFileInfo       = opGetFileInfo;
    iface.SetBasicInfo      = opSetBasicInfo;
    iface.SetFileSize       = opSetFileSize;
    iface.CanDelete         = opCanDelete;
    iface.Rename            = opRename;
    iface.GetSecurity       = opGetSecurity;
    iface.SetSecurity       = opSetSecurity;
    iface.ReadDirectory     = opReadDirectory;
    iface.GetDirInfoByName  = opGetDirInfoByName;
    iface.DispatcherStopped = opDispatcherStopped;

    wchar_t deviceName[] = L"WinFsp.Disk";
    FspFileSystem* fs = nullptr;
    NTSTATUS st = g_fsp.FileSystemCreate(deviceName, &params, &iface, &fs);
    if (st < 0 || !fs) {
        std::fwprintf(stderr, L"dlss-memfs: FspFileSystemCreate failed (0x%08X)\n",
                      static_cast<unsigned>(st));
        return 5;
    }
    fs->UserContext = memfs.get();
    g_fsp.FileSystemSetOperationGuardStrategyF(fs, kGuardStrategyFine);

    std::vector<wchar_t> mpBuf(mountPoint.begin(), mountPoint.end());
    mpBuf.push_back(L'\0');
    st = g_fsp.FileSystemSetMountPoint(fs, mpBuf.data());
    if (st < 0) {
        std::fwprintf(stderr, L"dlss-memfs: FspFileSystemSetMountPoint(%ls) failed (0x%08X)\n",
                      mountPoint.c_str(), static_cast<unsigned>(st));
        g_fsp.FileSystemDelete(fs);
        return 6;
    }

    st = g_fsp.FileSystemStartDispatcher(fs, 0);
    if (st < 0) {
        std::fwprintf(stderr, L"dlss-memfs: FspFileSystemStartDispatcher failed (0x%08X)\n",
                      static_cast<unsigned>(st));
        g_fsp.FileSystemRemoveMountPoint(fs);
        g_fsp.FileSystemDelete(fs);
        return 7;
    }

    WaitForSingleObject(g_stopEvent, INFINITE);

    g_fsp.FileSystemStopDispatcher(fs);
    g_fsp.FileSystemRemoveMountPoint(fs);
    g_fsp.FileSystemDelete(fs);
    memfs.reset();
    CloseHandle(g_stopEvent);
    return 0;
}
