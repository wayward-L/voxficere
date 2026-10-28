# ATTRIBUTION

本项目以 AGPL-3.0-or-later 发布，并且**不遵守净室开发原则**：上游 FxSound 的 AGPL
代码与资产被直接参考、移植、复用。下表逐项登记。新增任何拷贝进来的文件都必须在这里
加一行，否则 `cargo xtask assets` 失败。

## 上游代码

| 路径 | 来源 | 许可证 | 说明 |
| --- | --- | --- | --- |
| `reference/dsp-cpp/` | fxsound2/fxsound-app `dsp/` | AGPL-3.0-or-later | 上游 DSP 的固定副本，仅用于离线对拍参考（M2 引入） |
| `crates/dsp/` | 上述代码的 Rust 移植 | AGPL-3.0-or-later | 逐模块重写，算法与常数表一致 |

上游版权声明：FxSound LLC（权利继受人）；原始 DSP 内核源自 Power Technology
（1994–1997），部分文件仅保留旧版权头，整棵 `dsp/` 由仓库 LICENSE 覆盖为 AGPLv3。

## 上游资产

| 路径 | 来源 | 许可证 | 说明 |
| --- | --- | --- | --- |
| `assets/icons/` | fxsound-app `fxsound/Images/` | AGPL-3.0-or-later | SVG 图标（M4 引入） |
| `assets/strings/zh_CN.toml` | 本项目自写（界面文案参考 fxsound-app `Resources/Strings/FxSound.zh-CN.txt` 的用词） | AGPL-3.0-or-later | 简体中文界面文案 |
| `assets/strings/en_US.toml` | 本项目自写 | AGPL-3.0-or-later | 英文界面文案 |
| `assets/presets/bonus/70's.fac` | fxsound-app `Resources/Presets/Bonus/70's.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/80's.fac` | fxsound-app `Resources/Presets/Bonus/80's.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Alternative Rock.fac` | fxsound-app `Resources/Presets/Bonus/Alternative Rock.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Classic Rock.fac` | fxsound-app `Resources/Presets/Bonus/Classic Rock.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Classical.fac` | fxsound-app `Resources/Presets/Bonus/Classical.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Jazz.fac` | fxsound-app `Resources/Presets/Bonus/Jazz.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Metal.fac` | fxsound-app `Resources/Presets/Bonus/Metal.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Modern Country.fac` | fxsound-app `Resources/Presets/Bonus/Modern Country.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Modern Rock.fac` | fxsound-app `Resources/Presets/Bonus/Modern Rock.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Pop.fac` | fxsound-app `Resources/Presets/Bonus/Pop.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/R&B.fac` | fxsound-app `Resources/Presets/Bonus/R&B.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |
| `assets/presets/bonus/Trap.fac` | fxsound-app `Resources/Presets/Bonus/Trap.fac` | AGPL-3.0-or-later | 内置预设，`include_str!` 编进 `voxficere-format` |

## 字体

| 路径 | 来源 | 许可证 |
| --- | --- | --- |
| `assets/fonts/Inter-*.ttf` + `OFL.txt` | Inter (rsms/inter) | SIL OFL 1.1 |

**已移除**：上游 `fxsound/Fonts/Gilroy-{Regular,Semibold,Bold}.ttf` 为商业字体，不可
随 AGPL 分发，本项目不包含。CJK/阿拉伯/泰文依赖系统字体回退（Deepin 自带 Noto CJK），
不提交进仓库。

## 未使用的上游组件

- JUCE 6.1.6（GUI 框架）——不移植，改用 egui。
- `audiopassthru/`（WASAPI 设备层）——不移植，改用 PipeWire。
- `Installer/Drivers/*`（闭源 dfx11/13/14 驱动二进制，无源码）——不复用；本项目用
  PipeWire 客户端实现虚拟 sink，不需要内核驱动。
- `fxmcp/`（Go 写的 MCP server）——不移植，M6 用 Rust 重写。

## 依赖许可证

所有第三方 crate 必须与 AGPL-3.0-or-later 兼容，由 `cargo xtask licenses` 检查。
- `assets/package/voxficere.desktop` — 本仓库自写（无上游来源），AGPL-3.0-or-later
- `assets/package/voxficere.svg` — 本仓库自写（几何图形绘制，无上游来源），AGPL-3.0-or-later
