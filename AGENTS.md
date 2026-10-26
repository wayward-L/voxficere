# AGENTS.md — 开发规范

对人和 agent 同样有效。违反这些规则的门禁由 `cargo xtask ci` 强制。

## 硬规则

1. **分层**：`model`(L0) → `format`,`dsp`,`audio-io`(L1–L2) → `engine`(L4) →
   `automation`(L5) → `ui-egui`(L6) → `apps`。只能向下依赖，`cargo xtask layers` 检查。
2. **不 panic**：workspace 已 `deny(clippy::unwrap_used, expect_used, panic,
   unimplemented, todo, unreachable)`。库代码用 `Result`；错误类型用 `thiserror`，
   边界处用 `anyhow`。测试模块内可 `#[allow(clippy::unwrap_used)]`。
3. **不 unsafe**：workspace `unsafe_code = "forbid"`。真要碰 PipeWire 裸 FFI 时单开
   `voxficere-pw-ffi`，每块标 `SAFETY:` 注释，且必须先在 `docs/decisions.md` 加一条 ADR。
4. **SPDX 头**：每个源文件第一行 `// SPDX-License-Identifier: AGPL-3.0-or-later`。
5. **许可证**：新依赖必须与 AGPL-3.0-or-later 兼容（MIT/Apache-2.0/BSD/ISC/Zlib/OFL
   等）。`cargo xtask licenses` 会拦。
6. **资产登记**：任何拷贝进来的图片/文案/预设/字体，必须在 `ATTRIBUTION.md` 有路径、
   来源、许可证。`cargo xtask assets` 会拦。

## 音频线程规则（RT 安全）

音频线程里**禁止**：堆分配、加锁、日志、`serde` 序列化、文件 IO、`println!`、系统调用。
参数通过不可变快照发布（控制侧构造，音频线程每 quantum 读一次），结构性变更用
预分配状态就地重建。测试用 `assert_no_alloc` 断言零分配。

## DSP 改动规则

- **先有 golden 用例，再改代码**：任何 DSP 改动前，先在 `tests/golden` 里补/确认对拍用例。
- **失败先定性**：对拍失败先判断是 C++ 参考的 bug 还是移植的 bug。
  **禁止直接放宽阈值。**
- 定点模块要求 bit-exact（或 ≤1 LSB），浮点化模块残差 ≤ −120 dBFS。

## 命令规则

- 「一切都是命令」：UI 不是特权客户端，UI 操作与 CLI 操作走同一条控制通道。
- 命令 id 形如 `命名空间.动词`：`dsp.set_effect`、`preset.load`、`device.select`、
  `spectrum.get`、`ui.show`、`app.quit`。
- 参数非法时返回结构化错误（含字段名与期望范围），不允许 panic 或静默截断。

## 提交流程

```sh
cargo xtask ci        # 必须全绿（fmt + clippy + test + e2e + layers + licenses + assets）
cargo xtask e2e       # 私有 PipeWire 实例里的端到端音频测试
```

提交信息用 Conventional Commits；一次提交一件事。文档变更与行为变更分开提交。

## 运行时约定

- 运行时会**接管系统默认输出**（`default.audio.sink = voxficere`），退出时还原；
  崩溃残留由 `$XDG_STATE_HOME/voxficere/state.toml` 记录并在下次启动时修复。
- 排查「没声音」先跑 `voxficere --restore-default`。
- 路由不走 session manager：播放流不带 `AUTOCONNECT`，链路由 `link-factory` 显式
  建立（ADR-0019）。改动这块前先读 `docs/decisions.md`。

## 环境变量 / 路径

- 配置：`$XDG_CONFIG_HOME/voxficere/config.toml`
- 状态：`$XDG_STATE_HOME/voxficere/state.toml`
- 用户预设：`$XDG_DATA_HOME/voxficere/presets/*.vxf`
- 控制 socket：`$XDG_RUNTIME_DIR/voxficere/control.sock`（0600）；
  用 `VOXFICERE_CONTROL_SOCKET=<path>` 可整条覆盖（沙箱/多实例联调/测试用）