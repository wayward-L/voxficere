// SPDX-License-Identifier: AGPL-3.0-or-later
// MSVC 专用 CRT 函数的 Linux 替身（宽字符版文件操作、错误串等）。
#ifndef VOXFICERE_CRT_COMPAT_H
#define VOXFICERE_CRT_COMPAT_H

#include "windows.h"
#include <errno.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <time.h>
#include <ctype.h>
#include <locale.h>
#include <wctype.h>
#include <unistd.h>

#ifdef __cplusplus
typedef int errno_t;

static inline const char *vox_narrow(const wchar_t *text, char *buffer, size_t size) {
    size_t index = 0;
    if (text == NULL) {
        if (size > 0) { buffer[0] = '\0'; }
        return buffer;
    }
    for (; *text != L'\0' && index + 1 < size; ++text, ++index) {
        buffer[index] = (char)*text;
    }
    buffer[index] = '\0';
    return buffer;
}

static inline wchar_t *vox_widen(const char *text, wchar_t *buffer, size_t size) {
    size_t index = 0;
    if (text == NULL) {
        if (size > 0) { buffer[0] = L'\0'; }
        return buffer;
    }
    for (; *text != '\0' && index + 1 < size; ++text, ++index) {
        buffer[index] = (wchar_t)(unsigned char)*text;
    }
    buffer[index] = L'\0';
    return buffer;
}

static inline wchar_t *_wcserror(int error) {
    static wchar_t buffer[256];
    return vox_widen(strerror(error), buffer, sizeof(buffer) / sizeof(buffer[0]));
}
static inline wchar_t *_wstrerror(int error) { return _wcserror(error); }

static inline void Sleep(DWORD milliseconds) {
    usleep((useconds_t)milliseconds * 1000u);
}

static inline int _wunlink(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    return unlink(vox_narrow(path, narrow, sizeof(narrow)));
}
static inline int _wrename(const wchar_t *from, const wchar_t *to) {
    char narrow_from[PT_MAX_PATH_STRLEN];
    char narrow_to[PT_MAX_PATH_STRLEN];
    return rename(vox_narrow(from, narrow_from, sizeof(narrow_from)),
                  vox_narrow(to, narrow_to, sizeof(narrow_to)));
}
static inline int _wremove(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    return remove(vox_narrow(path, narrow, sizeof(narrow)));
}
static inline int _waccess(const wchar_t *path, int mode) {
    char narrow[PT_MAX_PATH_STRLEN];
    return access(vox_narrow(path, narrow, sizeof(narrow)), mode);
}
static inline int _wmkdir(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    return mkdir(vox_narrow(path, narrow, sizeof(narrow)), 0777);
}
static inline int _wchdir(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    return chdir(vox_narrow(path, narrow, sizeof(narrow)));
}
static inline wchar_t *_wgetcwd(wchar_t *buffer, int size) {
    char narrow[PT_MAX_PATH_STRLEN];
    if (getcwd(narrow, sizeof(narrow)) == NULL) { return NULL; }
    return vox_widen(narrow, buffer, (size_t)size);
}
/* MSVC 的 `struct _stat64i32 x;` 需要同名 struct tag，用继承把成员带过来。 */
struct _stat64i32 : public stat {};
struct _stati64 : public stat {};
struct _stat32 : public stat {};
#define _MAX_PATH 260
#define _MAX_DRIVE 3
#define _MAX_DIR 256
#define _MAX_FNAME 256
#define _MAX_EXT 256

static inline void _wsplitpath(const wchar_t *path, wchar_t *drive, wchar_t *dir,
                               wchar_t *fname, wchar_t *ext) {
    char narrow[PT_MAX_PATH_STRLEN];
    const char *slash;
    const char *dot;
    char stem[PT_MAX_PATH_STRLEN];
    size_t stem_length = 0;
    if (drive != NULL) { drive[0] = L'\0'; }
    if (dir != NULL) { dir[0] = L'\0'; }
    if (fname != NULL) { fname[0] = L'\0'; }
    if (ext != NULL) { ext[0] = L'\0'; }
    if (path == NULL) { return; }
    vox_narrow(path, narrow, sizeof(narrow));
    slash = strrchr(narrow, '/');
    slash = (slash == NULL) ? strrchr(narrow, '\\') : slash;
    if (slash != NULL) {
        size_t dir_length = (size_t)(slash - narrow) + 1;
        char dir_buffer[PT_MAX_PATH_STRLEN];
        memcpy(dir_buffer, narrow, dir_length);
        dir_buffer[dir_length] = '\0';
        if (dir != NULL) { vox_widen(dir_buffer, dir, _MAX_DIR); }
        slash += 1;
    } else {
        slash = narrow;
    }
    dot = strrchr(slash, '.');
    if (dot != NULL) {
        stem_length = (size_t)(dot - slash);
        if (ext != NULL) { vox_widen(dot, ext, _MAX_EXT); }
    } else {
        stem_length = strlen(slash);
    }
    memcpy(stem, slash, stem_length);
    stem[stem_length] = '\0';
    if (fname != NULL) { vox_widen(stem, fname, _MAX_FNAME); }
}

static inline void _wmakepath(wchar_t *buffer, const wchar_t *drive, const wchar_t *dir,
                              const wchar_t *fname, const wchar_t *ext) {
    char narrow[PT_MAX_PATH_STRLEN];
    size_t length;
    if (buffer == NULL) { return; }
    narrow[0] = '\0';
    if (drive != NULL) { vox_narrow(drive, narrow, sizeof(narrow)); }
    length = strlen(narrow);
    if (dir != NULL) { vox_narrow(dir, narrow + length, sizeof(narrow) - length); }
    length = strlen(narrow);
    if (fname != NULL) { vox_narrow(fname, narrow + length, sizeof(narrow) - length); }
    length = strlen(narrow);
    if (ext != NULL) { vox_narrow(ext, narrow + length, sizeof(narrow) - length); }
    vox_widen(narrow, buffer, PT_MAX_PATH_STRLEN);
}

static inline int _wstat(const wchar_t *path, struct stat *info) {
    char narrow[PT_MAX_PATH_STRLEN];
    return stat(vox_narrow(path, narrow, sizeof(narrow)), info);
}
static inline int _wstat64i32(const wchar_t *path, struct stat *info) {
    return _wstat(path, info);
}
static inline int _wstati64(const wchar_t *path, struct stat *info) {
    return _wstat(path, info);
}
static inline FILE *_wfopen(const wchar_t *path, const wchar_t *mode) {
    char narrow_path[PT_MAX_PATH_STRLEN];
    char narrow_mode[16];
    return fopen(vox_narrow(path, narrow_path, sizeof(narrow_path)),
                 vox_narrow(mode, narrow_mode, sizeof(narrow_mode)));
}
static inline wchar_t *_wcsdup(const wchar_t *text) {
    size_t length;
    wchar_t *copy;
    if (text == NULL) { return NULL; }
    length = wcslen(text) + 1;
    copy = (wchar_t *)malloc(length * sizeof(wchar_t));
    if (copy == NULL) { return NULL; }
    memcpy(copy, text, length * sizeof(wchar_t));
    return copy;
}
static inline int _wcsnicmp(const wchar_t *left, const wchar_t *right, size_t count) {
    return wcsncasecmp(left, right, count);
}
static inline long long _wtoi64(const wchar_t *text) {
    return text ? wcstoll(text, NULL, 10) : 0;
}
static inline __int64 _atoi64(const char *text) {
    return text ? strtoll(text, NULL, 10) : 0;
}
typedef struct { uint32_t Data1; uint16_t Data2; uint16_t Data3; uint8_t Data4[8]; } GUID;
typedef GUID *LPGUID;
#define S_OK 0
#define FORMAT_MESSAGE_FROM_SYSTEM 0x00001000
#define FORMAT_MESSAGE_IGNORE_INSERTS 0x00000200

static inline wchar_t *wcstok_s(wchar_t *text, const wchar_t *delimiters, wchar_t **context) {
    return wcstok(text, delimiters, context);
}
static inline void wcstok_s_compat() {}

#define FormatMessage FormatMessageW

static inline int wsprintf(wchar_t *buffer, const wchar_t *format, ...) {
    va_list args;
    int written;
    va_start(args, format);
    written = vswprintf(buffer, (size_t)PT_MAX_PATH_STRLEN, format, args);
    va_end(args);
    return written;
}
static inline DWORD FormatMessageW(DWORD flags, const void *source, DWORD message_id,
                                   DWORD language_id, wchar_t *buffer, DWORD size, va_list *args) {
    (void)flags; (void)source; (void)language_id; (void)args;
    if (buffer == NULL || size == 0) { return 0; }
    swprintf(buffer, L"error %lu", (unsigned long)message_id);
    return (DWORD)wcslen(buffer);
}
static inline HRESULT CoCreateGuid(GUID *guid) {
    static uint32_t counter = 0x9e3779b9u;
    if (guid == NULL) { return -1; }
    counter = counter * 1664525u + 1013904223u;
    memset(guid, 0, sizeof(*guid));
    guid->Data1 = counter;
    guid->Data2 = (uint16_t)(counter >> 16);
    guid->Data3 = (uint16_t)(counter >> 8);
    for (size_t index = 0; index < 8; ++index) {
        counter = counter * 1664525u + 1013904223u;
        guid->Data4[index] = (uint8_t)(counter >> 24);
    }
    return 0;
}
typedef void *HKEY;
typedef HKEY *PHKEY;
typedef DWORD *LPDWORD;
typedef const void *LPCVOID;
#define HKEY_CLASSES_ROOT ((HKEY)vox_reg_root(0))
#define HKEY_CURRENT_USER ((HKEY)vox_reg_root(1))
#define HKEY_LOCAL_MACHINE ((HKEY)vox_reg_root(2))
#define HKEY_USERS ((HKEY)vox_reg_root(3))
#define KEY_QUERY_VALUE 0x0001
#define KEY_SET_VALUE 0x0002
#define KEY_READ 0x00020019
#define KEY_WRITE 0x00020006
#define KEY_ALL_ACCESS 0x000F003F
#define REG_SZ 1
#define REG_EXPAND_SZ 2
#define REG_BINARY 3
#define REG_DWORD 4
#define REG_MULTI_SZ 7
typedef DWORD REGSAM;
#define KEY_WOW64_64KEY 0x0100
#define KEY_WOW64_32KEY 0x0200
typedef long long LONGLONG;
typedef unsigned long long ULONGLONG;
#define DELETE 0x00010000L
#define REG_OPTION_NON_VOLATILE 0L
#define ERROR_BADKEY 1010L
#define KEY_ENUMERATE_SUB_KEYS 0x0008
#ifndef CONST
#define CONST const
#endif
typedef uint8_t *LPBYTE;

static inline int lstrlenW(const wchar_t *text) { return text ? (int)wcslen(text) : 0; }
static inline int lstrlenA(const char *text) { return text ? (int)strlen(text) : 0; }
static inline wchar_t *lstrcpyW(wchar_t *dest, const wchar_t *src) { return wcscpy(dest, src); }
static inline int lstrcmpW(const wchar_t *left, const wchar_t *right) { return wcscmp(left, right); }
static inline int lstrcmpiW(const wchar_t *left, const wchar_t *right) { return wcscasecmp(left, right); }

#define ERROR_SUCCESS 0L
#define ERROR_FILE_NOT_FOUND 2L
#define ERROR_NO_MORE_ITEMS 259L

/* 离线参考不需要真的写注册表：读一律当作“不存在”，写当作成功。 */
extern "C" {
void *vox_reg_root(int which);
void *vox_reg_open(const void *parent, const wchar_t *sub, int create);
void vox_reg_close(void *handle);
int vox_reg_set(void *handle, const wchar_t *name, unsigned long type,
                const unsigned char *data, unsigned long size);
int vox_reg_query(void *handle, const wchar_t *name, unsigned long *type,
                  unsigned char *data, unsigned long *size);
int vox_reg_delete_tree(void *handle, const wchar_t *sub);
int vox_reg_enum(void *handle, unsigned long index, wchar_t *name, unsigned long *name_size);
}

static inline LONG RegOpenKeyExW(HKEY key, const wchar_t *sub, DWORD options, DWORD access, HKEY *result) {
    void *handle;
    (void)options; (void)access;
    handle = vox_reg_open(key, sub, 0);
    if (result != NULL) { *result = (HKEY)handle; }
    return handle != NULL ? ERROR_SUCCESS : ERROR_FILE_NOT_FOUND;
}
static inline LONG RegOpenKeyExA(HKEY key, const char *sub, DWORD options, DWORD access, HKEY *result) {
    (void)key; (void)sub; (void)options; (void)access;
    if (result != NULL) { *result = NULL; }
    return ERROR_FILE_NOT_FOUND;
}
static inline LONG RegCreateKeyExW(HKEY key, const wchar_t *sub, DWORD reserved, wchar_t *class_name,
                                   DWORD options, DWORD access, void *security, HKEY *result,
                                   unsigned long *disposition) {
    void *handle;
    (void)reserved; (void)class_name; (void)options; (void)access; (void)security;
    handle = vox_reg_open(key, sub, 1);
    if (result != NULL) { *result = (HKEY)handle; }
    if (disposition != NULL) { *disposition = handle != NULL ? 1u : 0u; }
    return handle != NULL ? ERROR_SUCCESS : ERROR_FILE_NOT_FOUND;
}
static inline LONG RegCreateKeyExW(HKEY key, const wchar_t *sub, DWORD reserved, wchar_t *class_name,
                                   DWORD options, DWORD access, void *security, HKEY *result,
                                   DWORD *disposition) {
    unsigned long wide_disposition = 0;
    LONG status = RegCreateKeyExW(key, sub, reserved, class_name, options, access, security,
                                  result, &wide_disposition);
    if (disposition != NULL) { *disposition = (DWORD)wide_disposition; }
    return status;
}
static inline LONG RegQueryValueExW(HKEY key, const wchar_t *name, DWORD *reserved, DWORD *type,
                                    unsigned char *data, unsigned long *size) {
    unsigned long wide_type = type != NULL ? (unsigned long)*type : 0UL;
    int status;
    (void)reserved;
    status = vox_reg_query(key, name, &wide_type, data, size);
    if (type != NULL) { *type = (DWORD)wide_type; }
    return status == 0 ? ERROR_SUCCESS : ERROR_FILE_NOT_FOUND;
}
static inline LONG RegQueryValueExW(HKEY key, const wchar_t *name, DWORD *reserved, DWORD *type,
                                    unsigned char *data, DWORD *size) {
    unsigned long wide_size = size != NULL ? (unsigned long)*size : 0UL;
    LONG status = RegQueryValueExW(key, name, reserved, type, data, &wide_size);
    if (size != NULL) { *size = (DWORD)wide_size; }
    return status;
}
static inline LONG RegSetValueExW(HKEY key, const wchar_t *name, DWORD reserved, DWORD type,
                                  const BYTE *data, DWORD size) {
    (void)reserved;
    return vox_reg_set(key, name, type, data, size) == 0 ? ERROR_SUCCESS : ERROR_BADKEY;
}
static inline LONG RegCloseKey(HKEY key) { vox_reg_close(key); return ERROR_SUCCESS; }
static inline LONG RegDeleteKeyW(HKEY key, const wchar_t *sub) { return vox_reg_delete_tree(key, sub) == 0 ? ERROR_SUCCESS : ERROR_BADKEY; }
static inline LONG RegEnumKeyExW(HKEY key, DWORD index, wchar_t *name, DWORD *name_size, DWORD *reserved,
                                 wchar_t *class_name, DWORD *class_size, FILETIME *last_write) {
    unsigned long wide_size;
    int status;
    (void)reserved; (void)class_name; (void)class_size; (void)last_write;
    if (name_size == NULL) { return ERROR_NO_MORE_ITEMS; }
    wide_size = (unsigned long)*name_size;
    status = vox_reg_enum(key, index, name, &wide_size);
    *name_size = (DWORD)wide_size;
    return status == 0 ? ERROR_SUCCESS : ERROR_NO_MORE_ITEMS;
}

#define CP_ACP 0
#define CP_UTF8 65001
#define MB_PRECOMPOSED 0x00000001
#define LOCALE_SYSTEM_DEFAULT 0x0800
#define LOCALE_USER_DEFAULT 0x0400
#define LOCALE_NOUSEROVERRIDE 0x80000000

static inline int MultiByteToWideChar(unsigned int code_page, DWORD flags, const char *input,
                                      int input_length, wchar_t *output, int output_length) {
    (void)code_page; (void)flags;
    if (input == NULL) { return 0; }
    if (input_length < 0) { input_length = (int)strlen(input) + 1; }
    if (output == NULL || output_length == 0) { return input_length; }
    int written = (int)mbstowcs(output, input, (size_t)output_length);
    if (written < 0) { return 0; }
    /* MSVC 在这里把结尾的 NUL 也算进返回值，glibc 的 mbstowcs 不写 NUL。 */
    if (written < output_length) {
        output[written] = L'\0';
        return written + 1;
    }
    return written;
}
static inline int WideCharToMultiByte(unsigned int code_page, DWORD flags, const wchar_t *input,
                                      int input_length, char *output, int output_length,
                                      const char *default_char, BOOL *used_default) {
    (void)code_page; (void)flags; (void)default_char;
    if (used_default != NULL) { *used_default = 0; }
    if (input == NULL) { return 0; }
    if (input_length < 0) { input_length = (int)wcslen(input) + 1; }
    if (output == NULL || output_length == 0) { return input_length; }
    int written = (int)wcstombs(output, input, (size_t)output_length);
    if (written < 0) { return 0; }
    if (written < output_length) {
        output[written] = '\0';
        return written + 1;
    }
    return written;
}
static inline DWORD GetUserDefaultLCID(void) { return LOCALE_SYSTEM_DEFAULT; }
static inline int GetLocaleInfoW(DWORD locale, DWORD flags, wchar_t *buffer, int size) {
    (void)locale; (void)flags;
    if (buffer != NULL && size > 0) { buffer[0] = L'\0'; }
    return 0;
}

typedef struct { uint16_t wYear, wMonth, wDayOfWeek, wDay, wHour, wMinute, wSecond, wMilliseconds; } SYSTEMTIME;
typedef SYSTEMTIME *LPSYSTEMTIME;
typedef FILETIME *LPFILETIME;
typedef struct { long Bias; long StandardBias; long DaylightBias; SYSTEMTIME StandardDate; SYSTEMTIME DaylightDate; } TIME_ZONE_INFORMATION;
typedef TIME_ZONE_INFORMATION *LPTIME_ZONE_INFORMATION;

static inline long CompareFileTime(const FILETIME *left, const FILETIME *right) {
    uint64_t a = ((uint64_t)left->dwHighDateTime << 32) | left->dwLowDateTime;
    uint64_t b = ((uint64_t)right->dwHighDateTime << 32) | right->dwLowDateTime;
    if (a < b) { return -1; }
    return a > b ? 1 : 0;
}
static inline void vox_filetime_from_time_t(time_t seconds, FILETIME *out) {
    uint64_t ticks = (uint64_t)(seconds + 11644473600LL) * 10000000ULL;
    out->dwLowDateTime = (DWORD)(ticks & 0xFFFFFFFFu);
    out->dwHighDateTime = (DWORD)(ticks >> 32);
}
static inline time_t vox_time_t_from_filetime(const FILETIME *in) {
    uint64_t ticks = ((uint64_t)in->dwHighDateTime << 32) | in->dwLowDateTime;
    return (time_t)(ticks / 10000000ULL) - 11644473600LL;
}
static inline void vox_systemtime_from_tm(const struct tm &value, SYSTEMTIME *out) {
    out->wYear = (uint16_t)(value.tm_year + 1900);
    out->wMonth = (uint16_t)(value.tm_mon + 1);
    out->wDayOfWeek = (uint16_t)value.tm_wday;
    out->wDay = (uint16_t)value.tm_mday;
    out->wHour = (uint16_t)value.tm_hour;
    out->wMinute = (uint16_t)value.tm_min;
    out->wSecond = (uint16_t)value.tm_sec;
    out->wMilliseconds = 0;
}
static inline void GetSystemTime(SYSTEMTIME *out) {
    time_t now = time(NULL);
    struct tm value;
    gmtime_r(&now, &value);
    vox_systemtime_from_tm(value, out);
}
static inline void GetLocalTime(SYSTEMTIME *out) {
    time_t now = time(NULL);
    struct tm value;
    localtime_r(&now, &value);
    vox_systemtime_from_tm(value, out);
}
static inline void GetSystemTimeAsFileTime(FILETIME *out) {
    vox_filetime_from_time_t(time(NULL), out);
}
static inline BOOL FileTimeToSystemTime(const FILETIME *file_time, SYSTEMTIME *out) {
    time_t seconds = vox_time_t_from_filetime(file_time);
    struct tm value;
    gmtime_r(&seconds, &value);
    vox_systemtime_from_tm(value, out);
    return 1;
}
static inline BOOL SystemTimeToFileTime(const SYSTEMTIME *in, FILETIME *out) {
    struct tm value;
    memset(&value, 0, sizeof(value));
    value.tm_year = (int)in->wYear - 1900;
    value.tm_mon = (int)in->wMonth - 1;
    value.tm_mday = (int)in->wDay;
    value.tm_hour = (int)in->wHour;
    value.tm_min = (int)in->wMinute;
    value.tm_sec = (int)in->wSecond;
    vox_filetime_from_time_t(timegm(&value), out);
    return 1;
}
static inline BOOL SystemTimeToTzSpecificLocalTime(const TIME_ZONE_INFORMATION *zone, const SYSTEMTIME *in, SYSTEMTIME *out) {
    (void)zone;
    *out = *in;
    return 1;
}
static inline BOOL LocalFileTimeToFileTime(const FILETIME *in, FILETIME *out) {
    *out = *in;
    return 1;
}
static inline DWORD GetTimeZoneInformation(TIME_ZONE_INFORMATION *out) {
    if (out != NULL) { memset(out, 0, sizeof(*out)); }
    return 0;
}

static inline int GetDateFormatW(DWORD locale, DWORD flags, const SYSTEMTIME *date,
                                 const wchar_t *format, wchar_t *buffer, int size) {
    struct tm value;
    (void)locale; (void)flags;
    if (buffer == NULL || size <= 0) { return 0; }
    memset(&value, 0, sizeof(value));
    if (date != NULL) {
        value.tm_year = (int)date->wYear - 1900;
        value.tm_mon = (int)date->wMonth - 1;
        value.tm_mday = (int)date->wDay;
        value.tm_hour = (int)date->wHour;
        value.tm_min = (int)date->wMinute;
        value.tm_sec = (int)date->wSecond;
    }
    wcsftime(buffer, (size_t)size, (format != NULL && format[0] != L'\0') ? format : L"%m/%d/%Y", &value);
    return (int)wcslen(buffer) + 1;
}
static inline int GetTimeFormatW(DWORD locale, DWORD flags, const SYSTEMTIME *time_value,
                                 const wchar_t *format, wchar_t *buffer, int size) {
    struct tm value;
    (void)locale; (void)flags;
    if (buffer == NULL || size <= 0) { return 0; }
    memset(&value, 0, sizeof(value));
    if (time_value != NULL) {
        value.tm_year = (int)time_value->wYear - 1900;
        value.tm_mon = (int)time_value->wMonth - 1;
        value.tm_mday = (int)time_value->wDay;
        value.tm_hour = (int)time_value->wHour;
        value.tm_min = (int)time_value->wMinute;
        value.tm_sec = (int)time_value->wSecond;
    }
    wcsftime(buffer, (size_t)size, (format != NULL && format[0] != L'\0') ? format : L"%H:%M:%S", &value);
    return (int)wcslen(buffer) + 1;
}

static inline int StringFromGUID2(GUID guid, wchar_t *buffer, int size) {
    if (buffer == NULL || size < 39) { return 0; }
    return swprintf(buffer, L"{%08X-%04X-%04X-%02X%02X-%02X%02X%02X%02X%02X%02X}",
                    (unsigned)guid.Data1, (unsigned)guid.Data2, (unsigned)guid.Data3,
                    (unsigned)guid.Data4[0], (unsigned)guid.Data4[1],
                    (unsigned)guid.Data4[2], (unsigned)guid.Data4[3],
                    (unsigned)guid.Data4[4], (unsigned)guid.Data4[5],
                    (unsigned)guid.Data4[6], (unsigned)guid.Data4[7]) + 1;
}

static inline int swprintf_s(wchar_t *buffer, size_t count, const wchar_t *format, ...) {
    va_list args;
    int written;
    va_start(args, format);
    written = vswprintf(buffer, count, format, args);
    va_end(args);
    return written;
}
static inline int _snwprintf(wchar_t *buffer, size_t count, const wchar_t *format, ...) {
    va_list args;
    int written;
    va_start(args, format);
    written = vswprintf(buffer, count, format, args);
    va_end(args);
    return written;
}
static inline int _swprintf(wchar_t *buffer, const wchar_t *format, ...) {
    va_list args;
    int written;
    va_start(args, format);
    written = vswprintf(buffer, (size_t)PT_MAX_PATH_STRLEN, format, args);
    va_end(args);
    return written;
}
static inline char *_fullpath(char *buffer, const char *path, size_t size) {
    if (realpath(path, buffer) == NULL) { return NULL; }
    (void)size;
    return buffer;
}
static inline wchar_t *_wfullpath(wchar_t *buffer, const wchar_t *path, size_t size) {
    char narrow_path[PT_MAX_PATH_STRLEN];
    char narrow_full[PT_MAX_PATH_STRLEN];
    if (realpath(vox_narrow(path, narrow_path, sizeof(narrow_path)), narrow_full) == NULL) { return NULL; }
    return vox_widen(narrow_full, buffer, size);
}
#endif  /* __cplusplus */

#endif
