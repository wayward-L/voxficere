#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# 门禁的统一入口：等价于 `cargo xtask ci`，只在需要时把 CARGO_HOME 指到仓库内的
# `.cargo-home/`。
#
# 为什么需要这一层：有些环境（容器/沙箱、只读的家目录、离线机器）不允许写
# `~/.cargo/registry/src`。而 `cargo xtask ci` 走到 `layers` 步会调 `cargo metadata`，
# 它会为锁文件里尚未解包的 crate 建目录，于是失败在
#
#   failed to unpack package ... Read-only file system (os error 30)
#
# 看起来像代码或依赖问题，其实只是缓存位置不可写。仓库里自带一份已解包的
# `.cargo-home/`（被 .gitignore 忽略，不进版本库），指过去即可。`~/.cargo` 可写时
# 不必用它，所以这里只在 `.cargo-home/registry` 存在且调用方没有显式设置
# CARGO_HOME 时才兜底——显式给出的 CARGO_HOME 永远优先。
#
# 用法：
#   scripts/ci.sh          # 跑全部门禁（= cargo xtask ci）
#   scripts/ci.sh e2e      # 其余 xtask 子命令原样透传
#   CARGO_HOME=/opt/cargo scripts/ci.sh

set -eu

cd "$(dirname "$0")/.."

if [ -d .cargo-home/registry ] && [ -z "${CARGO_HOME:-}" ]; then
    CARGO_HOME="$PWD/.cargo-home"
    export CARGO_HOME
fi

if [ "$#" -eq 0 ]; then
    set -- ci
fi

exec cargo xtask "$@"