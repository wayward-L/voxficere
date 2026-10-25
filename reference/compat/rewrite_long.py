#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""把 DSP 源码里的 `long` 改写成 32 位（幂等）。

Windows 上 `long` 是 32 位，Linux LP64 上是 64 位。ptechDsp / ptComSftDfx
把采样缓冲当作 32 位字数组处理（`long *lp_data`），保留 64 位 long 会让
索引整体翻倍，正常信号被解释成 NaN。因此这里把 `unsigned long` 改成
`uint32_t`、`long` 改成 `int32_t`。

用法： python3 compat/rewrite_long.py
"""
import pathlib
import re

ROOTS = ("dsp-cpp", "ptech-lib")


def main() -> int:
    changed = 0
    for root in ROOTS:
        for path in pathlib.Path(root).rglob("*"):
            if path.suffix not in (".c", ".h", ".cpp"):
                continue
            text = path.read_text(errors="ignore")
            if not re.search(r"\blong\b", text):
                continue
            new = re.sub(r"\bunsigned\s+long\b", "uint32_t", text)
            new = re.sub(r"\blong\b", "int32_t", new)
            if new != text:
                path.write_text(new)
                changed += 1
    print(f"rewritten {changed} file(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
