# voxficere

Linux 上的系统级音频增强器。以 PipeWire 客户端的身份向系统暴露一个虚拟输出设备
`voxficere`，所有应用把音频渲染进来，经 DSP 链处理后送往用户选定的真实输出设备。

本项目是 [FxSound](https://github.com/fxsound2/fxsound-app)（Windows，C++/JUCE）的
Linux 重写：保持音频处理对等，UI 与平台接缝完全重做。

## 状态

**M0–M5 已完成**，`cargo xtask ci` 全绿。虚拟输出设备 `voxficere` 接管系统默认输出，
DSP 链与 C++ 参考逐样本一致（EQ 5/10/15/20/31 段、五个效果、主增益/平衡/音量均衡），
21 条命令经控制通道暴露，egui 主界面与托盘/热键都走同一条通道，预设与设置会持久化，
`.deb` 打包与开机自启已接通。M6 进行中：频谱可视化（`spectrum.get` + EQ 面板十段柱）
与 MCP server（独立 `voxficere-mcp`，21 个工具）已完成，剩下多语言与 Flatpak/玲珑评估，
范围与验收见 [ROADMAP.md](ROADMAP.md)。

## 构建

```sh
scripts/ci.sh           # 全部门禁：fmt + clippy + test + parity/stage-* + e2e + layers + licenses + assets + package 检查
cargo xtask ci          # 同上；~/.cargo 只读时改用上一行（原因见下）
cargo xtask layers      # 只跑分层检查
cargo run -p voxficere -- --help
```

要求：Rust ≥ 1.90（edition 2024）、Linux、PipeWire ≥ 1.0 + WirePlumber。

系统依赖（缺了门禁会显式失败而不是静默跳过）：

- `libpipewire-0.3-dev` —— `crates/audio-io` 的 pkg-config 探测；
- `libdbus-1-dev` —— 托盘 `ksni` 链接的 `libdbus-sys`；
- `cmake` + `g++` —— 把 `reference/` 的上游 DSP 编成 `dfx-ref` 做对拍；
- `dpkg-deb` —— `cargo xtask package` 出 `.deb`。

`scripts/ci.sh` 只在 `~/.cargo/registry/src` 不可写（容器、沙箱、只读家目录）时，把
`CARGO_HOME` 兜底指到仓库内的 `.cargo-home/`：否则 `cargo metadata` 无法解包锁文件里的
crate，`layers` 步会报 `Read-only file system (os error 30)`——看着像依赖坏了，其实是
缓存位置不可写。显式设置的 `CARGO_HOME` 永远优先。

```sh
# 运行（会接管系统默认输出，退出时还原）
cargo run -p voxficere -- --device null-sink --duration 10
# 只跑控制命令，不碰音频图
cargo run -p voxficere -- --command '{"id":"app.status"}'
# 万一崩溃残留，手动还原系统默认输出
cargo run -p voxficere -- --restore-default
```

## MCP（可选）

`voxficere-mcp` 是一个 MCP server：客户端用 stdio 拉起它，它把工具调用转成控制通道
命令。它不内嵌进主进程，也不会替你启动 voxficere——实例没跑时 `initialize` 与
`tools/list` 照常工作，`tools/call` 会回「voxficere 没在跑」。

```jsonc
// MCP 客户端配置（Claude Desktop 等）
{ "mcpServers": { "voxficere": { "command": "voxficere-mcp" } } }
```

21 个工具与 21 条命令一一对应（`get_status`、`set_effect`、`load_preset`、
`get_spectrum`……），参数结构就是命令参数结构。决策与代价见
[docs/decisions.md](docs/decisions.md) 的 ADR-0037。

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
crates/automation L5  控制通道（JSONL）+ MCP 适配（stdio JSON-RPC）
crates/desktop    L6  托盘（SNI）与 X11 全局热键，只产出意图、不碰引擎
crates/ui-egui    L6  egui 面板与 i18n（经控制通道驱动引擎，无特权）
apps/voxficere        GUI 入口（含 --headless）
apps/voxficere-cli    脚本/自动化入口
apps/voxficere-mcp    MCP server（独立进程，客户端用 stdio 拉起）
scripts/ci.sh         门禁入口（只读 ~/.cargo 时兜底用 .cargo-home）
xtask                 layers / ci / licenses / assets / parity / e2e / package + 9 个 stage-*
```

分层由 `cargo xtask layers` 强制，只能向下依赖。

## 文档

- [ROADMAP.md](ROADMAP.md) — 里程碑、非目标、已知风险
- [docs/decisions.md](docs/decisions.md) — 37 条设计决策与理由（ADR，注意推翻关系）
- [docs/architecture.md](docs/architecture.md) — 数据流、线程模型、命令通道、持久化
- [docs/parity-plan.md](docs/parity-plan.md) — DSP 模块清单与对拍方案
- [AGENTS.md](AGENTS.md) — 开发规范（对人和 agent 同样有效）
- [ATTRIBUTION.md](ATTRIBUTION.md) — 上游资产来源与许可证登记

## 许可证

AGPL-3.0-or-later，见 [LICENSE](LICENSE)。本项目不遵守净室（clean-room）开发原则：
上游 FxSound 的 AGPL 代码与资产被直接参考、移植和复用，来源逐项登记在
[ATTRIBUTION.md](ATTRIBUTION.md)。