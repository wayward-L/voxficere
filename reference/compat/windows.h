// SPDX-License-Identifier: AGPL-3.0-or-later
// 最小 Windows 兼容层：只为把上游 dsp/（AGPLv3）在 Linux 上编成离线参考实现。
// 同时要能被 C 和 C++ 翻译单元包含，所以这里只用 C 头与 static inline。
#ifndef VOXFICERE_WINCOMPAT_H
#define VOXFICERE_WINCOMPAT_H

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <wchar.h>
#include <sys/stat.h>
#include <sys/types.h>

typedef uint8_t BYTE;
typedef uint16_t WORD;
typedef uint32_t DWORD;
typedef int32_t LONG;
typedef uint32_t ULONG;
typedef unsigned int UINT;
typedef int BOOL;
typedef int BOOLEAN;
typedef void *HANDLE;
typedef void *HWND;
typedef void *HINSTANCE;
typedef void *HMODULE;
typedef void *LPVOID;
typedef char *LPSTR;
typedef const char *LPCSTR;
typedef wchar_t WCHAR;
typedef wchar_t *LPWSTR;
typedef const wchar_t *LPCWSTR;
typedef intptr_t LPARAM;
typedef uintptr_t WPARAM;
typedef intptr_t LRESULT;
typedef uint16_t ATOM;
typedef long HRESULT;
typedef const char *LPCTSTR;
typedef void *LPSECURITY_ATTRIBUTES;
typedef struct { long long QuadPart; } LARGE_INTEGER;
typedef struct { DWORD dwLowDateTime; DWORD dwHighDateTime; } FILETIME;
typedef struct { LONG left; LONG top; LONG right; LONG bottom; } RECT;
typedef struct { LONG x; LONG y; } POINT;
typedef struct { HWND hwnd; UINT message; WPARAM wParam; LPARAM lParam; } MSG;

#ifndef TRUE
#define TRUE 1
#endif
#ifndef FALSE
#define FALSE 0
#endif
#ifndef MAX_PATH
#define MAX_PATH 260
#endif
#ifndef __int64
#define __int64 long long
#endif
#ifndef WINAPI
#define WINAPI
#endif
#ifndef CALLBACK
#define CALLBACK
#endif
#ifndef MB_OK
#define MB_OK 0x00000000L
#define MB_OKCANCEL 0x00000001L
#define MB_ICONERROR 0x00000010L
#define MB_ICONWARNING 0x00000030L
#define MB_TASKMODAL 0x00002000L
#endif
#ifndef PT_DECLSPEC
#define PT_DECLSPEC
#endif
#ifndef PT_MAX_PATH_STRLEN
#define PT_MAX_PATH_STRLEN 1024
#endif

/* 上游只在错误路径调用 MessageBox，这里退化成 stderr。 */
static inline int MessageBoxA(HWND hwnd, const char *text, const char *caption, UINT type) {
    (void)hwnd; (void)type;
    fprintf(stderr, "[wincompat] %s: %s\n", caption ? caption : "", text ? text : "");
    return 1;
}
static inline int MessageBoxW(HWND hwnd, const wchar_t *text, const wchar_t *caption, UINT type) {
    (void)hwnd; (void)type;
    fprintf(stderr, "[wincompat] %ls: %ls\n", caption ? caption : L"", text ? text : L"");
    return 1;
}
#ifdef __cplusplus
/* 上游有若干处把宽字符串传给 MessageBoxA，C++ 里用重载兜住。 */
static inline int MessageBoxA(HWND hwnd, const wchar_t *text, const wchar_t *caption, UINT type) {
    (void)hwnd; (void)type;
    fprintf(stderr, "[wincompat] %ls: %ls\n", caption ? caption : L"", text ? text : L"");
    return 1;
}
#endif
#define MessageBox MessageBoxA
#define CreateFile CreateFileA

/* 上游混用两种写法：MSVC 的 swprintf(buf, fmt, ...) 与 C99 的 swprintf(buf, size, fmt, ...)。
   Linux 上只有后者，这里用重载按第二个实参的类型分派，避免逐处改上游代码。 */
#ifdef __cplusplus
#include <string>
#include <cwchar>
#include <cwctype>
/*
 * MSVC 的宽字符 printf 里 %s 表示 wchar_t*、%hs 表示 char*；glibc 正好相反。
 * 上游大量使用 MSVC 语义，所以这里先把格式串翻译成 glibc 语义再交给 vswprintf。
 * 另外上游混用两种 swprintf 原型（带/不带 size），用按第二实参类型分派的重载吸收。
 */
static inline std::wstring vox_msvc_to_glibc_wformat(const wchar_t *format) {
    std::wstring out;

    if (format == NULL) {
        return out;
    }
    for (const wchar_t *cursor = format; *cursor != L'\0'; ++cursor) {
        if (*cursor != L'%') {
            out.push_back(*cursor);
            continue;
        }
        out.push_back(L'%');
        ++cursor;
        if (*cursor == L'%') {
            out.push_back(L'%');
            continue;
        }
        while (*cursor != L'\0' && wcschr(L"-+ #0'", *cursor) != NULL) {
            out.push_back(*cursor);
            ++cursor;
        }
        while (*cursor != L'\0' && iswdigit(*cursor)) {
            out.push_back(*cursor);
            ++cursor;
        }
        if (*cursor == L'.') {
            out.push_back(*cursor);
            ++cursor;
            while (*cursor != L'\0' && iswdigit(*cursor)) {
                out.push_back(*cursor);
                ++cursor;
            }
        }
        if (*cursor == L'h' || *cursor == L'w') {
            wchar_t prefix = *cursor;
            ++cursor;
            if (*cursor == L's') {
                out.push_back(prefix == L'w' ? L'l' : L's');
                out.push_back(L's');
                continue;
            }
            if (*cursor == L'c') {
                out.push_back(prefix == L'w' ? L'l' : L's');
                out.push_back(L'c');
                continue;
            }
            out.push_back(L'h');
            if (*cursor != L'\0') {
                out.push_back(*cursor);
            }
            continue;
        }
        if (*cursor == L'l') {
            out.push_back(L'l');
            ++cursor;
            if (*cursor != L'\0') {
                out.push_back(*cursor);
            }
            continue;
        }
        if (*cursor == L'I') {
            ++cursor;
            if (*cursor == L'6' && cursor[1] == L'4') {
                out.push_back(L'l');
                out.push_back(L'l');
                cursor += 2;
            } else if (*cursor == L'3' && cursor[1] == L'2') {
                cursor += 2;
            }
            if (*cursor != L'\0') {
                out.push_back(*cursor);
            }
            continue;
        }
        if (*cursor == L's') {
            out.append(L"ls");
            continue;
        }
        if (*cursor == L'c') {
            out.append(L"lc");
            continue;
        }
        if (*cursor == L'S') {
            out.push_back(L's');
            continue;
        }
        if (*cursor == L'C') {
            out.push_back(L'c');
            continue;
        }
        if (*cursor != L'\0') {
            out.push_back(*cursor);
        }
    }
    return out;
}

/* 上游最多用 PT_MAX_GENERIC_STRLEN(512) 的缓冲区，legacy 写法按 512 截断。 */
template <typename... Args>
static inline int vox_swprintf(wchar_t *buffer, const wchar_t *format, Args... args) {
    std::wstring converted = vox_msvc_to_glibc_wformat(format);
    return ::swprintf(buffer, (size_t)512, converted.c_str(), args...);
}
template <typename... Args>
static inline int vox_swprintf(wchar_t *buffer, size_t count, const wchar_t *format, Args... args) {
    std::wstring converted = vox_msvc_to_glibc_wformat(format);
    return ::swprintf(buffer, count, converted.c_str(), args...);
}
#define swprintf(...) vox_swprintf(__VA_ARGS__)
#endif

static inline BOOL FreeLibrary(HMODULE module) { (void)module; return 1; }
static inline HMODULE LoadLibraryA(const char *path) { (void)path; return NULL; }
static inline HMODULE LoadLibraryW(const wchar_t *path) { (void)path; return NULL; }
static inline void *GetProcAddress(HMODULE module, const char *name) { (void)module; (void)name; return NULL; }
static inline HMODULE GetModuleHandleA(const char *name) { (void)name; return NULL; }

static inline long _wtol(const wchar_t *text) { return text ? wcstol(text, NULL, 10) : 0L; }
static inline int _wtoi(const wchar_t *text) { return (int)_wtol(text); }
static inline double _wtof(const wchar_t *text) { return text ? wcstod(text, NULL) : 0.0; }
static inline int _stricmp(const char *left, const char *right) { return strcasecmp(left, right); }
static inline int _wcsicmp(const wchar_t *left, const wchar_t *right) { return wcscasecmp(left, right); }

static inline int QueryPerformanceFrequency(LARGE_INTEGER *freq) {
    if (freq) { freq->QuadPart = 1000000; }
    return 1;
}
static inline int QueryPerformanceCounter(LARGE_INTEGER *counter) {
    if (counter) { counter->QuadPart = 0; }
    return 1;
}

static inline int _wfopen_s(FILE **stream, const wchar_t *path, const wchar_t *mode) {
    char narrow_path[PT_MAX_PATH_STRLEN];
    char narrow_mode[16];
    size_t index = 0;
    const wchar_t *cursor = path;
    if (!stream || !path || !mode) { return 22; }
    for (; cursor && *cursor && index + 1 < sizeof(narrow_path); ++cursor, ++index) {
        narrow_path[index] = (char)*cursor;
    }
    narrow_path[index] = '\0';
    for (cursor = mode, index = 0; *cursor && index + 1 < sizeof(narrow_mode); ++cursor, ++index) {
        narrow_mode[index] = (char)*cursor;
    }
    narrow_mode[index] = '\0';
    *stream = fopen(narrow_path, narrow_mode);
    return *stream ? 0 : 2;
}

#ifdef __cplusplus
/* ---- Win32 文件 API：上游用它读写预设/配置，这里映射到 POSIX stdio ---- */
#define INVALID_HANDLE_VALUE ((HANDLE)(intptr_t)-1)
#define GENERIC_READ 0x80000000L
#define GENERIC_WRITE 0x40000000L
#define FILE_SHARE_READ 0x00000001L
#define FILE_SHARE_WRITE 0x00000002L
#define OPEN_EXISTING 3
#define CREATE_ALWAYS 2
#define OPEN_ALWAYS 4
#define CREATE_NEW 1
#define TRUNCATE_EXISTING 5
#define FILE_ATTRIBUTE_NORMAL 0x00000080L
#define FILE_BEGIN 0
#define FILE_CURRENT 1
#define FILE_END 2
typedef struct { long long Offset; long long OffsetHigh; } OVERLAPPED;
typedef OVERLAPPED *LPOVERLAPPED;

struct VoxFileHandle { FILE *fp; };

static inline HANDLE CreateFileW(const wchar_t *path, DWORD access, DWORD share, void *sec,
                                 DWORD disposition, DWORD flags, HANDLE template_file) {
    char narrow[PT_MAX_PATH_STRLEN];
    size_t index = 0;
    const wchar_t *cursor = path;
    FILE *fp;
    struct VoxFileHandle *handle;
    const char *mode = "rb";
    (void)share; (void)sec; (void)flags; (void)template_file;
    if (path == NULL) { return INVALID_HANDLE_VALUE; }
    for (; cursor != NULL && *cursor != L'\0' && index + 1 < sizeof(narrow); ++cursor, ++index) {
        narrow[index] = (char)*cursor;
    }
    narrow[index] = '\0';
    if ((access & GENERIC_WRITE) != 0) {
        mode = (disposition == OPEN_EXISTING) ? "r+b" : "w+b";
    }
    fp = fopen(narrow, mode);
    if (fp == NULL) { return INVALID_HANDLE_VALUE; }
    handle = (struct VoxFileHandle *)malloc(sizeof(struct VoxFileHandle));
    if (handle == NULL) { fclose(fp); return INVALID_HANDLE_VALUE; }
    handle->fp = fp;
    return (HANDLE)handle;
}
static inline HANDLE CreateFileA(const char *path, DWORD access, DWORD share, void *sec,
                                 DWORD disposition, DWORD flags, HANDLE template_file) {
    wchar_t wide[PT_MAX_PATH_STRLEN];
    size_t index = 0;
    const char *cursor = path;
    if (path == NULL) { return INVALID_HANDLE_VALUE; }
    for (; cursor != NULL && *cursor != '\0' && index + 1 < PT_MAX_PATH_STRLEN; ++cursor, ++index) {
        wide[index] = (wchar_t)(unsigned char)*cursor;
    }
    wide[index] = L'\0';
    return CreateFileW(wide, access, share, sec, disposition, flags, template_file);
}
static inline BOOL CloseHandle(HANDLE handle) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0; }
    fclose(vox->fp);
    free(vox);
    return 1;
}
static inline BOOL ReadFile(HANDLE handle, void *buffer, DWORD to_read, DWORD *read, LPOVERLAPPED overlapped) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    size_t got;
    (void)overlapped;
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0; }
    got = fread(buffer, 1, to_read, vox->fp);
    if (read != NULL) { *read = (DWORD)got; }
    return 1;
}
static inline BOOL WriteFile(HANDLE handle, const void *buffer, DWORD to_write, DWORD *written, LPOVERLAPPED overlapped) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    size_t put;
    (void)overlapped;
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0; }
    put = fwrite(buffer, 1, to_write, vox->fp);
    if (written != NULL) { *written = (DWORD)put; }
    return put == to_write;
}
static inline DWORD SetFilePointer(HANDLE handle, LONG distance, LONG *high, DWORD method) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    int origin = SEEK_SET;
    (void)high;
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0xFFFFFFFFu; }
    if (method == FILE_CURRENT) { origin = SEEK_CUR; }
    else if (method == FILE_END) { origin = SEEK_END; }
    fseek(vox->fp, (long)distance, origin);
    return (DWORD)ftell(vox->fp);
}
static inline DWORD GetFileSize(HANDLE handle, DWORD *high) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    long current;
    long size;
    if (high != NULL) { *high = 0; }
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0xFFFFFFFFu; }
    current = ftell(vox->fp);
    fseek(vox->fp, 0, SEEK_END);
    size = ftell(vox->fp);
    fseek(vox->fp, current, SEEK_SET);
    return (DWORD)size;
}
static inline BOOL FlushFileBuffers(HANDLE handle) {
    struct VoxFileHandle *vox = (struct VoxFileHandle *)handle;
    if (vox == NULL || vox == (struct VoxFileHandle *)-1) { return 0; }
    fflush(vox->fp);
    return 1;
}
static inline BOOL GetFileTime(HANDLE handle, FILETIME *creation, FILETIME *access, FILETIME *write) {
    (void)handle;
    if (creation != NULL) { creation->dwLowDateTime = 0; creation->dwHighDateTime = 0; }
    if (access != NULL) { access->dwLowDateTime = 0; access->dwHighDateTime = 0; }
    if (write != NULL) { write->dwLowDateTime = 0; write->dwHighDateTime = 0; }
    return 1;
}
static inline BOOL SetFileTime(HANDLE handle, const FILETIME *creation, const FILETIME *access, const FILETIME *write) {
    (void)handle; (void)creation; (void)access; (void)write;
    return 1;
}
static inline DWORD GetLastError(void) { return 0; }
static inline void SetLastError(DWORD error) { (void)error; }
static inline BOOL DeleteFileW(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    size_t index = 0;
    const wchar_t *cursor = path;
    if (path == NULL) { return 0; }
    for (; *cursor != L'\0' && index + 1 < sizeof(narrow); ++cursor, ++index) { narrow[index] = (char)*cursor; }
    narrow[index] = '\0';
    return remove(narrow) == 0;
}
static inline BOOL CopyFileW(const wchar_t *from, const wchar_t *to, BOOL fail_if_exists) {
    (void)from; (void)to; (void)fail_if_exists;
    return 1;
}
static inline BOOL MoveFileW(const wchar_t *from, const wchar_t *to) {
    (void)from; (void)to;
    return 1;
}
static inline BOOL CreateDirectoryW(const wchar_t *path, void *sec) {
    char narrow[PT_MAX_PATH_STRLEN];
    size_t index = 0;
    const wchar_t *cursor = path;
    (void)sec;
    if (path == NULL) { return 0; }
    for (; *cursor != L'\0' && index + 1 < sizeof(narrow); ++cursor, ++index) { narrow[index] = (char)*cursor; }
    narrow[index] = '\0';
    return mkdir(narrow, 0777) == 0;
}
#endif  /* __cplusplus */


#include "crt_compat.h"

/* Windows 允许在字节流上混用 fgetws()；glibc 不允许，改用 UTF-8 解码实现。 */
#ifdef __cplusplus
extern "C" {
#endif
wchar_t *vox_fgetws(wchar_t *ws, int n, FILE *fp);
#ifdef __cplusplus
}
#endif
#define fgetws vox_fgetws

#endif
