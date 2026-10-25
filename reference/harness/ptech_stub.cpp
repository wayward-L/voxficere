// SPDX-License-Identifier: AGPL-3.0-or-later
// 上游 ptech 库里与 Windows 运行时强耦合、但在离线参考里不被调用的少数函数。
#include "operatingSystem.h"

int PT_DECLSPEC operatingSystemIsWow64(int *ip_is_wow64) {
    if (ip_is_wow64 != nullptr) {
        *ip_is_wow64 = IS_FALSE;
    }
    return OKAY;
}
