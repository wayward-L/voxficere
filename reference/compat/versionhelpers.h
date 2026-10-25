// SPDX-License-Identifier: AGPL-3.0-or-later
// 上游只用来判断 Windows 版本；离线参考里恒为“不是目标版本”。
#pragma once
#include "windows.h"

#ifdef __cplusplus
static inline BOOL IsWindowsVersionOrGreater(WORD major, WORD minor, WORD service_pack) {
    (void)major; (void)minor; (void)service_pack;
    return 0;
}
static inline BOOL IsWindows7OrGreater(void) { return 0; }
static inline BOOL IsWindows8OrGreater(void) { return 0; }
static inline BOOL IsWindows10OrGreater(void) { return 0; }
#endif
