/*
 * SPDX-License-Identifier: AGPL-3.0-or-later
 * 内存版注册表：Windows 上 DFX 把 EQ/效果设置持久化到注册表，
 * 离线参考里只需要“写进去能读回来”，所以用进程内的键值存储实现。
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#include "wincompat_reg.h"

struct vox_reg_value {
    char *name;
    unsigned long type;
    unsigned char *data;
    unsigned long size;
    struct vox_reg_value *next;
};

struct vox_reg_key {
    char *path;
    struct vox_reg_value *values;
};

struct vox_hkey {
    char *path;
};

static struct vox_reg_key *g_keys = NULL;
static size_t g_key_count = 0;

static char *vox_strdup_utf8(const wchar_t *text)
{
    size_t needed;
    char *out;

    if (text == NULL) {
        return NULL;
    }
    needed = wcstombs(NULL, text, 0);
    if (needed == (size_t)-1) {
        return NULL;
    }
    out = (char *)malloc(needed + 1);
    if (out == NULL) {
        return NULL;
    }
    wcstombs(out, text, needed + 1);
    return out;
}

static char *vox_join(const char *parent, const char *child)
{
    size_t parent_len = parent != NULL ? strlen(parent) : 0;
    size_t child_len = child != NULL ? strlen(child) : 0;
    char *out = (char *)malloc(parent_len + child_len + 2);

    if (out == NULL) {
        return NULL;
    }
    if (parent_len > 0) {
        memcpy(out, parent, parent_len);
    }
    if (child_len > 0) {
        out[parent_len] = '\\';
        memcpy(out + parent_len + 1, child, child_len);
        out[parent_len + 1 + child_len] = '\0';
    } else {
        out[parent_len] = '\0';
    }
    return out;
}

static struct vox_reg_key *vox_find_key(const char *path, int create)
{
    size_t i;

    if (path == NULL) {
        return NULL;
    }
    for (i = 0; i < g_key_count; i++) {
        if (strcmp(g_keys[i].path, path) == 0) {
            return &g_keys[i];
        }
    }
    if (!create) {
        return NULL;
    }
    g_keys = (struct vox_reg_key *)realloc(g_keys, (g_key_count + 1) * sizeof(*g_keys));
    if (g_keys == NULL) {
        return NULL;
    }
    memset(&g_keys[g_key_count], 0, sizeof(*g_keys));
    g_keys[g_key_count].path = strdup(path);
    return &g_keys[g_key_count++];
}

static void *g_roots[4];

void *vox_reg_root(int which)
{
    static const char *names[4] = { "HKEY_CLASSES_ROOT", "HKEY_CURRENT_USER",
                                    "HKEY_LOCAL_MACHINE", "HKEY_USERS" };
    if (which < 0 || which > 3) {
        return NULL;
    }
    if (g_roots[which] == NULL) {
        struct vox_hkey *handle = (struct vox_hkey *)malloc(sizeof(*handle));
        if (handle == NULL) {
            return NULL;
        }
        handle->path = strdup(names[which]);
        g_roots[which] = handle;
    }
    return g_roots[which];
}

void *vox_reg_open(const void *parent, const wchar_t *sub, int create)
{
    struct vox_hkey *handle;
    char *parent_path = parent != NULL ? ((const struct vox_hkey *)parent)->path : "";
    char *sub_path = sub != NULL ? vox_strdup_utf8(sub) : NULL;
    char *full = vox_join(parent_path, sub_path);

    free(sub_path);
    if (full == NULL) {
        return NULL;
    }
    if (vox_find_key(full, create) == NULL) {
        free(full);
        return NULL;
    }
    handle = (struct vox_hkey *)malloc(sizeof(*handle));
    if (handle == NULL) {
        free(full);
        return NULL;
    }
    handle->path = full;
    return handle;
}

void vox_reg_close(void *handle)
{
    struct vox_hkey *key = (struct vox_hkey *)handle;

    if (key != NULL) {
        free(key->path);
        free(key);
    }
}

static struct vox_reg_value *vox_find_value(struct vox_reg_key *key, const char *name)
{
    struct vox_reg_value *value;

    if (key == NULL) {
        return NULL;
    }
    for (value = key->values; value != NULL; value = value->next) {
        if (strcmp(value->name, name != NULL ? name : "") == 0) {
            return value;
        }
    }
    return NULL;
}

int vox_reg_set(void *handle, const wchar_t *name, unsigned long type,
                const unsigned char *data, unsigned long size)
{
    struct vox_hkey *key = (struct vox_hkey *)handle;
    struct vox_reg_key *entry;
    struct vox_reg_value *value;
    char *name_utf8;

    if (key == NULL) {
        return 0;
    }
    entry = vox_find_key(key->path, 1);
    if (entry == NULL) {
        return 1;
    }
    name_utf8 = name != NULL ? vox_strdup_utf8(name) : strdup("");
    value = vox_find_value(entry, name_utf8);
    if (value == NULL) {
        value = (struct vox_reg_value *)calloc(1, sizeof(*value));
        if (value == NULL) {
            free(name_utf8);
            return 1;
        }
        value->name = name_utf8;
        value->next = entry->values;
        entry->values = value;
    } else {
        free(name_utf8);
    }
    free(value->data);
    value->data = size > 0 ? (unsigned char *)malloc(size) : NULL;
    if (size > 0 && value->data != NULL) {
        memcpy(value->data, data, size);
    }
    value->size = size;
    value->type = type;
    return 0;
}

int vox_reg_query(void *handle, const wchar_t *name, unsigned long *type,
                  unsigned char *data, unsigned long *size)
{
    struct vox_hkey *key = (struct vox_hkey *)handle;
    struct vox_reg_key *entry;
    struct vox_reg_value *value;
    char *name_utf8;
    unsigned long capacity;
    unsigned long copy_size;

    if (key == NULL || size == NULL) {
        return 2;
    }
    entry = vox_find_key(key->path, 0);
    name_utf8 = name != NULL ? vox_strdup_utf8(name) : strdup("");
    value = vox_find_value(entry, name_utf8);
    free(name_utf8);
    if (value == NULL) {
        return 2;
    }
    if (type != NULL) {
        *type = value->type;
    }
    capacity = *size;
    *size = value->size;
    if (data == NULL) {
        return 0;
    }
    copy_size = value->size < capacity ? value->size : capacity;
    if (copy_size > 0) {
        memcpy(data, value->data, copy_size);
    }
    return 0;
}

int vox_reg_delete_tree(void *handle, const wchar_t *sub)
{
    struct vox_hkey *key = (struct vox_hkey *)handle;
    char *sub_path = sub != NULL ? vox_strdup_utf8(sub) : NULL;
    char *full = vox_join(key != NULL ? key->path : "", sub_path);
    size_t i;

    free(sub_path);
    if (full == NULL) {
        return 0;
    }
    for (i = 0; i < g_key_count; i++) {
        if (strncmp(g_keys[i].path, full, strlen(full)) == 0) {
            struct vox_reg_value *value = g_keys[i].values;
            while (value != NULL) {
                struct vox_reg_value *next = value->next;
                free(value->name);
                free(value->data);
                free(value);
                value = next;
            }
            g_keys[i].values = NULL;
        }
    }
    free(full);
    return 0;
}

int vox_reg_enum(void *handle, unsigned long index, wchar_t *name, unsigned long *name_size)
{
    struct vox_hkey *key = (struct vox_hkey *)handle;
    char *prefix;
    size_t prefix_len;
    size_t i;
    unsigned long count = 0;

    if (key == NULL || name_size == NULL) {
        return 259;
    }
    prefix = key->path;
    prefix_len = strlen(prefix);
    for (i = 0; i < g_key_count; i++) {
        const char *path = g_keys[i].path;
        if (strncmp(path, prefix, prefix_len) != 0 || strcmp(path, prefix) == 0) {
            continue;
        }
        if (path[prefix_len] != '\\' || strchr(path + prefix_len + 1, '\\') != NULL) {
            continue;
        }
        if (count++ != index) {
            continue;
        }
        {
            size_t wide_len = mbstowcs(NULL, path + prefix_len + 1, 0);
            size_t copy_len = wide_len < *name_size ? wide_len : *name_size;
            mbstowcs(name, path + prefix_len + 1, copy_len);
            name[copy_len] = L'\0';
            *name_size = (unsigned long)(copy_len + 1);
        }
        return 0;
    }
    return 259;
}
