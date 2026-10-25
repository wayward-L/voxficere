// SPDX-License-Identifier: AGPL-3.0-or-later
// 上游用 SHGetFolderPath 找 ProgramData 目录；离线参考用显式路径，直接失败。
#pragma once
#include "windows.h"
#define CSIDL_COMMON_APPDATA 0x0023
#define CSIDL_APPDATA 0x001a
#define CSIDL_PERSONAL 0x0005
#define SHGFP_TYPE_CURRENT 0
inline HRESULT SHGetFolderPathA(HWND, int, HANDLE, DWORD, LPSTR path) {
    if (path) path[0] = '\0';
    return -1;
}
inline HRESULT SHGetFolderPathW(HWND, int, HANDLE, DWORD, LPWSTR path) {
    if (path) path[0] = L'\0';
    return -1;
}
