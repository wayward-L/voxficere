#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""为 Windows 大小写不敏感的 include 生成别名目录。

上游 dsp/ 在 Windows 上编译，include 里的大小写与磁盘上的文件名不一定一致
（例如 `C_Play.h` / `Windows.h` / `prelst.h`）。Linux 区分大小写，所以在构建
目录里按实际 include token 建符号链接，配合 -I 使用。
"""

import os
import re
import sys

ROOTS = [os.path.join(os.path.dirname(os.path.abspath(__file__)), name) for name in ("dsp-cpp", "ptech-lib")]
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "build", "casefix")
COMPAT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "compat")


def collect_headers():
    headers = {}
    for root in ROOTS:
        for dirpath, _, files in os.walk(root):
            for name in files:
                if name.lower().endswith((".h", ".hpp")):
                    headers.setdefault(name.lower(), os.path.join(dirpath, name))
    for dirpath, _, files in os.walk(COMPAT):
        for name in files:
            if name.lower().endswith((".h", ".hpp")):
                headers.setdefault(name.lower(), os.path.join(dirpath, name))
    return headers


def collect_tokens():
    tokens = set()
    pattern = re.compile(r'\s*#\s*include\s*[<"]([^">]+)[">]')
    for root in ROOTS:
        for dirpath, _, files in os.walk(root):
            for name in files:
                if not name.lower().endswith((".c", ".cpp", ".h")):
                    continue
                with open(os.path.join(dirpath, name), encoding="utf-8", errors="ignore") as handle:
                    for line in handle:
                        match = pattern.match(line)
                        if match:
                            tokens.add(match.group(1))
    return tokens


def main():
    os.makedirs(OUT, exist_ok=True)
    for entry in os.listdir(OUT):
        path = os.path.join(OUT, entry)
        if os.path.islink(path):
            os.unlink(path)
    headers = collect_headers()
    created = 0
    unresolved = []
    for token in sorted(collect_tokens()):
        name = token.split("/")[-1]
        target = headers.get(name.lower())
        if target is None:
            unresolved.append(token)
            continue
        link = os.path.join(OUT, token.replace("/", "_"))
        if os.path.lexists(link):
            continue
        os.symlink(os.path.abspath(target), link)
        created += 1
    windows = os.path.join(COMPAT, "windows.h")
    for alias in ("Windows.h", "WINDOWS.H"):
        link = os.path.join(OUT, alias)
        if not os.path.lexists(link):
            os.symlink(windows, link)
            created += 1
    print(f"casefix: {created} 个别名")
    if unresolved:
        print("未解析的 include（预期为空或全部为 DSP 目标专用）:", ", ".join(sorted(unresolved)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
