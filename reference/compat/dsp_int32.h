// SPDX-License-Identifier: AGPL-3.0-or-later
/*
 * DSP 层按 Windows 的 32 位 `long` 语义编译。
 *
 * ptechDsp / ptComSftDfx 把采样缓冲当作 32 位字数组处理（`long *lp_data`），
 * Windows 上 long 与 float 同为 4 字节；Linux LP64 上 long 是 8 字节，
 * 索引会整体翻倍，正常信号被解释成 NaN。
 *
 * 办法：把这些文件里的 `long` 改写成 `int32_t`（脚本一次性完成，见 README），
 * 这个头只负责保证 `<stdint.h>` 已包含。
 */
#pragma once

#include <stdint.h>
#include <stddef.h>
