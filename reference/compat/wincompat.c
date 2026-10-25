/*
 * SPDX-License-Identifier: AGPL-3.0-or-later
 * Windows 允许在同一个 FILE* 上混用 fgets() 与 fgetws()；glibc 明确禁止。
 * 上游的预设读取正是这么写的，所以这里提供按 UTF-8 解码的 fgetws 替代品。
 */
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <wchar.h>

wchar_t *vox_fgetws(wchar_t *ws, int n, FILE *fp)
{
    char buf[8192];
    int i = 0;
    int j = 0;

    if (ws == NULL || n <= 0 || fp == NULL) {
        return NULL;
    }
    if (fgets(buf, (int)sizeof(buf), fp) == NULL) {
        return NULL;
    }
    while (buf[i] != '\0' && j < n - 1) {
        unsigned char c = (unsigned char)buf[i];
        uint32_t cp;
        int len;

        if (c < 0x80u) {
            cp = c;
            len = 1;
        } else if ((c >> 5) == 0x6u) {
            cp = c & 0x1Fu;
            len = 2;
        } else if ((c >> 4) == 0xEu) {
            cp = c & 0x0Fu;
            len = 3;
        } else if ((c >> 3) == 0x1Eu) {
            cp = c & 0x07u;
            len = 4;
        } else {
            cp = 0xFFFDu;
            len = 1;
        }
        for (int k = 1; k < len; k++) {
            if (buf[i + k] == '\0') {
                len = k;
                break;
            }
            cp = (cp << 6) | ((unsigned char)buf[i + k] & 0x3Fu);
        }
        i += len;
        if (cp > 0xFFFFu && j + 2 <= n - 1) {
            cp -= 0x10000u;
            ws[j++] = (wchar_t)(0xD800u + (cp >> 10));
            ws[j++] = (wchar_t)(0xDC00u + (cp & 0x3FFu));
        } else {
            ws[j++] = (wchar_t)cp;
        }
    }
    ws[j] = L'\0';
    return ws;
}
