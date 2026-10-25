// SPDX-License-Identifier: AGPL-3.0-or-later
#pragma once
#include "windows.h"
#include <stdarg.h>
#include <wchar.h>

#ifdef __cplusplus
static inline HRESULT StringCchPrintfW(wchar_t *dest, size_t size, const wchar_t *format, ...) {
    va_list args;
    int written;
    if (dest == NULL || size == 0) { return -1; }
    va_start(args, format);
    written = vswprintf(dest, size, format, args);
    va_end(args);
    return written < 0 ? -1 : 0;
}
static inline HRESULT StringCchPrintfA(char *dest, size_t size, const char *format, ...) {
    va_list args;
    int written;
    if (dest == NULL || size == 0) { return -1; }
    va_start(args, format);
    written = vsnprintf(dest, size, format, args);
    va_end(args);
    return written < 0 ? -1 : 0;
}
#define StringCchPrintf StringCchPrintfW
static inline HRESULT StringCchCopyW(wchar_t *dest, size_t size, const wchar_t *src) {
    if (dest == NULL || size == 0) { return -1; }
    wcsncpy(dest, src, size - 1);
    dest[size - 1] = L'\0';
    return 0;
}
#endif
