/* SPDX-License-Identifier: AGPL-3.0-or-later */
#pragma once

#include <wchar.h>

void *vox_reg_root(int which);
void *vox_reg_open(const void *parent, const wchar_t *sub, int create);
void vox_reg_close(void *handle);
int vox_reg_set(void *handle, const wchar_t *name, unsigned long type,
                const unsigned char *data, unsigned long size);
int vox_reg_query(void *handle, const wchar_t *name, unsigned long *type,
                  unsigned char *data, unsigned long *size);
int vox_reg_delete_tree(void *handle, const wchar_t *sub);
int vox_reg_enum(void *handle, unsigned long index, wchar_t *name, unsigned long *name_size);
