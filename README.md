# voxficere

Linux 上的系统级音频增强器。以 PipeWire 客户端的身份向系统暴露一个虚拟输出设备
`voxficere`，所有应用把音频渲染进来，经 DSP 链处理后送往用户选定的真实输出设备。

本项目是 [FxSound](https://github.com/fxsound2/fxsound-app)（Windows，C++/JUCE）的
Linux 重写：保持音频处理对等，UI 与平台接缝完全重做。

## 状态

**M1（音频图打通，手工验证通过）**。虚拟输出设备 `voxficere` 能把系统音频接进来、
经环形缓冲送到选定设备；DSP 还是直通（M2 起移植）。

## 构建

```sh
cargo xtask ci          # fmt + clippy + test + layers + licenses + assets
cargo xtask layers      # 只跑分层检查
cargo run -p voxficere -- --help
```

要求：Rust ≥ 1.90（edition 2024）、Linux、PipeWire ≥ 1.0 + WirePlumber。

```sh
# 运行（会接管系统默认输出，退出时还原）
cargo run -p voxficere -- --device null-sink --duration 10
# 只跑控制命令，不碰音频图
cargo run -p voxficere -- --command '{"id":"app.status"}'
# 万一崩溃残留，手动还原系统默认输出
cargo run -p voxficere -- --restore-default
```

## 排错

- **窗口不出现 / 日志里 `glutin error: [2] BadValue`**：图形栈建不出 GL 上下文
  （无 GPU、远程会话、驱动缺 `DRI` 设备都会这样）。`glxinfo -B` 若也报同样的错，
  就先修图形环境，或 `LIBGL_ALWAYS_SOFTWARE=1 cargo run -p voxficere`。
  窗口打不开时进程不会退出：音频、托盘、热键、控制通道照常工作，
  用 `Ctrl-C` 或 `cargo run -p voxficere-cli -- quit` 收工。
- **托盘没有图标**：需要会话总线 + SNI（Deepin/DDE、KDE 默认都支持）。
  没有时日志会写「托盘服务不可用」，其余功能不受影响。
- **热键没反应**：Wayland 会话下 `XGrabKey` 不成立，日志会写「热键不可用」。
- **退出后系统还是没声音**：`voxficere --restore-default` 把默认输出还原回去。
- **界面里汉字显示成方块**：程序不带 CJK 字体，启动时从系统里找（`fc-match` + 常见路径）。
  没有的话装一个（`sudo apt install fonts-noto-cjk`），或用 `VOXFICERE_FONT=/path/to/font.ttc#0`
  指定；启动日志里的「界面字体 …」会写明实际用了哪个文件。

## 结构

```
crates/model      L0  纯数据：设置、预设、效果、EQ 段、设备
crates/format     L1  .fac 读写（交换格式）、.vxf 原生预设、配置文件、原子写入
crates/dsp        L1  DfxDsp 端口：PEQ / Aural / Wide / Lex / Maximizer / Dly / Play
crates/audio-io   L2  PipeWire 图：虚拟 sink 节点、播放流、设备枚举、格式转换
crates/engine     L4  命令注册表 + 会话 + 持久化（engine.execute(id, params)）
crates/automation L5  控制通道（JSONL）+ 将来的 MCP server
crates/ui-egui    L6  egui 面板、托盘、热键、i18n
apps/voxficere        GUI 入口（含 --headless）
apps/voxficere-cli    脚本/自动化入口
xtask                 layers / ci / licenses / assets / parity（M2）
```

分层由 `cargo xtask layers` 强制，只能向下依赖。

## 文档

- [ROADMAP.md](ROADMAP.md) — 里程碑、非目标、已知风险
- [docs/decisions.md](docs/decisions.md) — 17 条设计决策与理由（ADR）
- [docs/architecture.md](docs/architecture.md) — 数据流、线程模型、命令通道、持久化
- [docs/parity-plan.md](docs/parity-plan.md) — DSP 模块清单与对拍方案
- [AGENTS.md](AGENTS.md) — 开发规范（对人和 agent 同样有效）
- [ATTRIBUTION.md](ATTRIBUTION.md) — 上游资产来源与许可证登记

## 许可证

AGPL-3.0-or-later，见 [LICENSE](LICENSE)。本项目不遵守净室（clean-room）开发原则：
上游 FxSound 的 AGPL 代码与资产被直接参考、移植和复用，来源逐项登记在
[ATTRIBUTION.md](ATTRIBUTION.md)。