// SPDX-License-Identifier: AGPL-3.0-or-later
// MSVC 调试分配头，Linux 上退化为空实现。
#pragma once
#ifndef _CRTDBG_MAP_ALLOC
#endif
#define _CrtSetDbgFlag(x) ((void)0)
#define _CRTDBG_ALLOC_MEM_DF 0
#define _CRTDBG_LEAK_CHECK_DF 0
