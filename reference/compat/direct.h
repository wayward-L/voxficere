// SPDX-License-Identifier: AGPL-3.0-or-later
#pragma once
#include <sys/stat.h>
#include <unistd.h>
inline int _chdir(const char *path) { return chdir(path); }
inline int _mkdir(const char *path) { return mkdir(path, 0777); }
