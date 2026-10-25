// SPDX-License-Identifier: AGPL-3.0-or-later
// 上游只用 Shlwapi 的 PathFileExists；其余 shell 辅助函数在这里退化实现。
#pragma once
#include "windows.h"
#include <sys/stat.h>

#ifdef __cplusplus
static inline BOOL PathFileExistsW(const wchar_t *path) {
    char narrow[PT_MAX_PATH_STRLEN];
    size_t index = 0;
    const wchar_t *cursor = path;
    struct stat info;
    if (path == NULL) { return 0; }
    for (; *cursor != L'\0' && index + 1 < sizeof(narrow); ++cursor, ++index) { narrow[index] = (char)*cursor; }
    narrow[index] = '\0';
    return stat(narrow, &info) == 0;
}
static inline BOOL PathFileExistsA(const char *path) {
    struct stat info;
    if (path == NULL) { return 0; }
    return stat(path, &info) == 0;
}
#endif
