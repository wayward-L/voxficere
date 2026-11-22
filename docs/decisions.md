# 设计决策记录（ADR）

拷问阶段（17 题）的结论与理由。**改决策请改这里并注明日期，不要只改代码。**

## ADR-0001 产品形态：系统级虚拟声卡

所有应用的音频都经过 voxficere。不做「单应用音效增强器」。
理由：这是 FxSound 的产品语义，也是唯一能兑现「系统级增强」的做法。

## ADR-0002 平台：只做 Linux

用户否决了 Windows + Linux 双一等公民。
连带结论：WASAPI 设备层、注册表、Advanced Installer、闭源驱动、ARM/x86 变体全部出局；
DfxDsp 成为唯一需要移植的核心资产；macOS 出局。
X11 与 Wayland 都要原生适配（见 ADR-0004）。

## ADR-0003 接管方式：进程内虚拟 sink 节点

voxficere 以 PipeWire 客户端身份暴露 `media.class=Audio/Sink` 节点，应用把
voxficere 当成一个输出设备；我们收到各流后处理，再渲染到用户选定的真实 sink。

被否方案：
- `module-null-sink` + 改配置：需要用户配置、破坏「零外部配置」。
- 插在真实设备前做 filter-chain：会架空「输出设备选择」语义。

副作用：`cpal` 不够用（它不能创建虚拟 sink 节点），必须用 `pipewire` crate。

## ADR-0004 进程形态：单进程 egui 应用

引擎内嵌在 GUI 进程里；另有 `--headless` 与 `voxficere-cli` 走同一命令通道；UI 薄到
只读引擎状态。
被否：双进程 daemon（虚拟 sink 生命周期会在崩溃时留下孤儿节点）、DTK/Qt 外壳、纯 daemon。

平台细节：X11 用 `XGrabKey`（`x11rb`）做全局热键；Wayland 走 portal；托盘用 SNI
（`ksni`），两端通用。

## ADR-0005 DSP 移植路线：Rust 重写 + C++ 参考对拍

逐模块重写，同时把上游 C++ 编成离线参考 CLI 做 golden 对拍。
验收：模块级样本对拍，定点模块 bit-exact（或 ≤1 LSB），浮点化模块残差 ≤ −120 dBFS。
Rust 内部全 f32 流水（不保持 int16 定点），对拍点放在模块边界。

可行性依据（已核实）：`dsp/` 共 34,862 行 C/C++，**零 SIMD 内联汇编**
（`_mm_*`/`__asm` 0 命中），跨平台位精确可达；`ptutil/dfxp` 里
`RegOpenKey|CoCreate|CreateFileW|GetModuleHandle|HeapAlloc` 调用数为 **0**，
Windows 依赖只剩 `windows.h` 的 typedef、`MessageBoxA/W`、以及 `File.h` 里的文件函数。
仓库自带 `ptComSftDfx/ComsftwrCPP.cpp` 软件 COM 桩。

## ADR-0006 v1 功能边界：音频面对等，UI 从简

包含：power；5 效果（fidelity/clarity、ambience、surround、dynamic boost、bass，各
0–10）；EQ 5/10/15/20/31 段 + 每段频率 + filter Q + ±12 dB；balance ±20；master gain
±20；volume leveling 0–4；频谱输出；单一主界面；托盘/热键；CLI。
不含：可视化、29 语言、Lite/Full 双皮肤、MCP。全量版本写进 ROADMAP 终态。

## ADR-0007 工程结构：siblings 形状 + 两处偏离

workspace = `crates/*` + `apps/*` + `xtask`，resolver 3，edition 2024，rust-version 1.90，
`cargo xtask ci` 一道门禁。

**偏离一**：不引入 `craft-libs`。pin 外部 git rev 会把 UI 演进绑在别人的节奏上；
v1 直接用 `egui` + 自建 `theme::Tokens`。

**偏离二**：真 L0 只有纯数据 crate。`audio-io` 依赖 PipeWire 绑定，归 L2。
若最终必须碰 `pw-sys`，单开 `voxficere-pw-ffi`（`unsafe_code = "deny"`，每个 block
带 `SAFETY:` 注释），并先加一条 ADR。

分层（`xtask layers` 强制）：`model`(L0) → `format`/`dsp`(L1) → `audio-io`(L2) →
`engine`(L4) → `automation`(L5) → `ui-egui`(L6) → `apps`(L7)。
比初稿调整的一点：`model` 提到 L0，因为它被 `format` 依赖，放着会形成 L2→L1 的反向依赖。

产品显示名：`voxficere`（全小写）。

## ADR-0008 许可证与资产

- workspace license = `AGPL-3.0-or-later`（上游每文件写「version 3 … or any later
  version」），根目录放 AGPLv3 全文，每个 `.rs` 带 SPDX 头。
- **直接复用**上游 SVG 图标、29 语言文案、`.fac` 内置预设（AGPL 允许），逐项登记在
  `ATTRIBUTION.md`；不重画、不重写，把时间留给 DSP 对拍与 PipeWire 图。
- 字体：删掉 Gilroy（商业字体不可分发）；Latin 用 Inter（OFL），CJK/阿/泰走系统字体
  回退（Deepin 自带 Noto CJK），仓库只提交 Inter 与其 OFL 许可证。
- 门禁：`cargo xtask licenses`（AGPL 兼容性）、`cargo xtask assets`（资产登记完整性）。

## ADR-0009 持久化与预设格式

- 原生预设 `.vxf`（TOML，带 schema 版本），`.fac` 仅作导入/导出交换格式，不做原生。
  理由：`.fac` 是 1990 年代定长文本（6 个 Main 值 + 7 个整数 + 每段 EQ 的 CF/Boost-Cut），
  无 schema、写错即静默损坏、没有空间放版本号与元数据。
- 配置 `$XDG_CONFIG_HOME/voxficere/config.toml`；易变状态
  `$XDG_STATE_HOME/voxficere/state.toml`；用户预设 `$XDG_DATA_HOME/voxficere/presets/`。
- 原子写入；文件损坏时回落默认值且**不崩**（有回归测试：故意写坏配置）。
- 上游 `.fac` 不含 balance / master gain / filter Q / volume leveling —— 这些是全局
  设置（原版存 Windows 注册表），不进预设。

行为约定：输出设备消失（拔耳机/切 sink）时回落到系统默认 sink 并弹一次通知，不静默
停止处理。

## ADR-0010 PipeWire 接线、时钟与延迟

单客户端双流：`Audio/Sink` 捕获节点（应用往里渲染）+ `Stream/Output/Audio` 播放流
（`target.object` 指向真实 sink），两条流在**同一个 data-loop 线程**里串联
`processAudio`。虚拟 sink 协商成 f32、采样率跟随真实设备（重采样交给 PipeWire）；
入口只做 S16/S32/F64 → f32。

时钟：真实设备是 driver，我们的 sink 节点是 follower，两侧同 driver → 不漂移，不需要
自适应重采样。延迟目标 10–20 ms（quantum 256 @48 kHz ≈ 5.33 ms），暴露为可调项；
实测稳态延迟 > 30 ms 才考虑服务端模块方案（被否，因为它要装进
`/usr/lib/pipewire-0.3` 并重启守护进程，破坏「单进程、零外部配置」）。

可行性依据：`pw-loopback` 就是用客户端里的 `media.class=Audio/Sink` capture 流装出
虚拟 sink，所以纯 `pipewire` crate 够用，大概率不需要 `pw-sys`。

语义：**不阻止**用户在应用里直接选真实 sink（那是绕过增强，不是错误），但 UI 明确提示，
并在引擎里统计「当前有无流经过我们」。不做「把真实 sink 藏起来」的激进接管。

## ADR-0011 实时线程与参数发布

不可变快照 + 原子发布：控制侧构造 `DspConfig`，音频线程每 quantum 读一次；结构没变
只更新系数（~20 ms 平滑斜坡防 zipper noise），band 数/开关变了就用**预分配**的最大
尺寸状态（31 段 × 8 声道）就地重建，全程零分配零锁。

被否：命令队列（能精确在 quantum 边界应用，但要自己维护积压与失败回报，复杂度高一档）；
mutex + try_lock（会在 RT 线程上随机静音一帧）。

配套：预设切换做 10 ms 交叉淡化；参数拖拽实时生效（不做松手才生效）。RT 安全写进 CI：
音频线程禁止分配/加锁/日志/serde，`assert_no_alloc` 断言。

## ADR-0012 控制通道

Unix domain socket `$XDG_RUNTIME_DIR/voxficere/control.sock`（0600），JSONL 双工：
请求 `{"id":"dsp.set_effect","params":{},"seq":1}`，响应 `{"seq":1,"ok":true,"result":{}}`，
事件 `{"event":"state.changed",...}`（频谱也走通道，按 30–60 Hz 合并推送）。

被否：TCP JSONL（本地无认证的 TCP 端口等于把控制权给同机任意进程）、D-Bus（冗长）。
另留 `--control-tcp <port>` + 强制 token 作为可选项（默认关闭）。

**UI 不是特权客户端**：拖滑块与 CLI 执行 `dsp.set_effect` 走完全相同的路径，状态永远一致，
且「UI 绕过引擎直接改 DSP」在架构上不可能。

`--headless` 无 UI 时，PipeWire 断开重连自动重建图并保持参数。

## ADR-0013 测试与门禁

`cargo xtask ci` 四段：
1. 单元 + golden 对拍（`xtask parity` 调 C++ 参考生成 `*.f32` 样本）。
2. 集成：控制通道发命令，断言引擎状态与预设往返不丢字段。
3. PipeWire 端到端：私有实例（`PIPEWIRE_RUNTIME_DIR` + `module-null-sink`）+
   `voxficere --headless` + `pw-cat` 灌 WAV + 互相关算延迟与幅频。
4. 性能与 RT 安全：criterion 单 quantum 处理 < 预算 20%；`assert_no_alloc`。

缺工具链（如 clang）时**显式失败而不是跳过**。golden 每个样本 ≤ 1 秒、只提交压缩 `f32`
+ SHA-256 清单，仓库不塞大二进制。

## ADR-0014 里程碑顺序

垂直切片优先：M1 图打通（DSP 直通，用 `power=off` 表示直通，不另开 `--passthrough`）
→ M2 DSP → M3 命令与 CLI → M4 UI → M5 预设与交付 → M6 收尾。
理由：DSP 的可行性已被「原实现能在 Linux 编成参考 CLI」证明，是确定性工作；PipeWire
双流的延迟、时钟、设备切换、重连是**未知**，必须最先撞。

## ADR-0015 交付与安装

`.deb` 为主 + AppImage 为辅；不需要 root 运行（PipeWire 是用户会话）。
开机自启默认开，托盘一键关闭（写用户级 `~/.config/autostart` 覆盖，不改系统文件）。
卸载只删自己装的文件，XDG 目录保留并在 README 写明手动清理。
v1 **不做** `systemd --user` 单元：headless 只是调试/CI 模式，不是产品形态。

## ADR-0016 v1 非目标与已知风险

非目标见 `ROADMAP.md`（Windows/macOS、29 语言、可视化、MCP、双皮肤、daemon、
Flatpak/玲珑、激进接管、输入链、多 zone、AutoEQ）。
已知风险接受：蓝牙延迟叠加（提供低延迟模式）、用户绕过、PipeWire < 1.0 拒绝启动、
独占式应用不承诺。

## ADR-0017 C++ 参考实现 vendored 进仓库

在 `reference/dsp-cpp/` 固定上游 `dsp/` 副本（保留原始 AGPL 头），配 `wincompat.h`
（typedef + `MessageBoxA/W` → stderr）+ POSIX 版 `File` 实现，CMake 编出 `dfx-ref`
CLI（吃 `.fac` + WAV，吐处理后 WAV）。产品二进制不含它，只被 `xtask parity` 调用。
理由：门禁自包含、可复现，不依赖兄弟仓库还在原地。`xtask parity` 额外校验「参考自身
两次运行 bit-identical」，先把编译器差异钉死。
被否：Wine 跑原 Windows 二进制（依赖闭源驱动与 GUI，数值参考不可靠）、不编 C++ 只照
文档重写（等于放弃对拍）。

## ADR-0018 接管系统默认输出（推翻 ADR-0003 的「不改用户配置」）

Q3 选的是「进程内虚拟 sink」，当时假设应用可以 per-app 选到 `voxficere`。M1 实测：
WirePlumber 0.5 的 `find-defined-target.lua` 只按 `object.serial`（数字）匹配
`target.object`，`pw-cat --target <名字>` 与 `pw_stream_connect(Some(id))` 在本机全部
被忽略，流一律接回默认设备。因此「所有应用音频都经过 voxficere」只能靠**把虚拟 sink
设为系统默认输出**实现。

做法：启动时 `Metadata.set_property(0, "default.audio.sink", {"name":"voxficere"})`，
记下原值；退出写回。代价是这是一个全局可见的状态改变，必须做得可恢复（ADR-0020）。
被否：让用户手动改默认设备（违背 Q1 的产品承诺）、WirePlumber 配置片段（要改系统
文件且 Deepin 有自己的 conffile）。

## ADR-0019 用 link-factory 显式建链路

既然 session manager 的自动连接不可控，路由就自己来：播放流建流时不带
`AUTOCONNECT`（否则默认设备是自己时会成环），拿到两侧端口（`output_FL/FR` →
`playback_FL/FR`）后用 `core.create_object::<pw::link::Link>("link-factory", …)` 建
链路，重建前先 `destroy_object` 拆旧链。端口按名字排 `FL`/`FR`，两侧都齐了才接，
避免单声道。

另注：虚拟 sink 节点的端口叫 `playback_FL/FR`（in）与 `monitor_FL/FR`（out），
应用接进来是 `pw-link <应用>:output_FL voxficere:playback_FL`。

## ADR-0020 崩溃恢复与运行状态文件

`kill -9` 会留下 `default.audio.sink = voxficere`，而节点随进程消失，之后所有新流
都被接到不存在的节点 —— 用户直接静音。因此：

- `$XDG_STATE_HOME/voxficere/state.toml` 记 `schema`、`pid`、`previous_default`；
- 启动时若 `pid` 指向的进程已不存在，先把默认输出还原再接管；
- `--restore-default` 手动还原（不需要启动音频图）；
- 正常退出写回原值并删除状态文件。

还原走 `crates/audio-io/src/restore.rs`：等 `default` 元数据出现（2 秒超时）后写
`default.audio.sink`，并 flush 150 ms，避免进程先退出、请求没发出去。

## ADR-0021 控制通道：本机 Unix socket + JSONL

命令必须走同一条通道（UI/CLI/将来的 MCP），不做"进程内快捷方式"：

- 地址 `$XDG_RUNTIME_DIR/voxficere/control.sock`，权限 **0600**（同用户其它进程也连不上，
  另配 `peer_cred` 校验后再说）；`VOXFICERE_CONTROL_SOCKET` 可整条覆盖，因为沙箱与
  测试里 `$XDG_RUNTIME_DIR` 常常不可写。
- 协议是**一行一个 JSON**，与 M0 的 `automation::handle_line` 完全同一套语义：请求
  `{"id","params","seq"}`、响应 `{"seq","ok","result"|"error"}`、事件
  `{"event","params"}`。
- 一个连接一个线程，进程内只有 `Mutex<Engine>` 一把锁；音频线程只从无锁命令队列取
  命令，永远不碰这里的锁（ADR-0022）。
- 变更类命令成功后会向所有连接广播 `state.changed`（只读命令不广播），UI 因此可以
  只订阅、不轮询。
- `app.quit` 由服务端置停止标志，主循环下一个 tick 退出；socket 文件随进程删除。
- `voxficere --command '<JSON>'` 先尝试连 socket 转发给运行中的实例，连不上才就地执行
  —— 避免"命令行改了设置但 GUI 不知道"的双份状态。

## ADR-0022：`.fac` 只做交换格式，导入时对段数做降级

**背景**：`.fac` 是 1990 年代的定长文本，没有 schema，`valsRead()` 还假定第三行一定是
预设名（注释为空时 `valsSave()` 干脆不写那一行，读回来就整体错位）。

**决定**：voxficere 的原生预设是 `.vxf`（TOML，带 `schema`）；`.fac` 只用于与 FxSound
互通。导入时：
- `Main 0..5` 直接当 MIDI 0..100 读，除以 10 得到模型的 0–10；
- `Integer[0..4]` 是五个效果的开关、`Integer[6]` 是音乐模式，`On/Off Flag` 是 EQ 总开关；
- 每段 `Band N` 的 `CF`/`Boost/Cut` 直接搬；
- **段数不在 5/10/15/20/31 里时不改段数**，保留当前段数并只搬前 N 段——上游的段频率
  是历史遗留网格（10 段是 62.5/115.7/214.3/…/16000），直接替换会让模型校验失败。

**后果**：导入任意历史 `.fac` 都不会失败，也不会悄悄改动用户的段数设置；导出总是写出
当前段数，FxSound 能读，但段数可能与原文件不同。

## ADR-0023：UI 是控制通道的普通客户端，跑在独立线程

**决定**：`voxficere-ui-egui` 只持有 `voxficere_automation::ControlClient`，通过
`$XDG_RUNTIME_DIR/voxficere/control.sock` 发命令、读 `app.status`；窗口在独立线程里
由 `eframe` 驱动，音频图仍留在主线程的 PipeWire main-loop 上。

**理由**：① UI 与 CLI 走同一条路径，界面里能做的每件事都能用 `voxficere-cli` 复现，
不会长出第二条特权路径；② egui 的即时模式渲染会每帧分配，绝不能进 RT 线程，也不想
让它和 `MainLoopRc` 抢主线程；③ 轮询 200 ms 只要走本地 socket，开销可以忽略，等
`state.changed` 订阅做完再改成事件驱动。

**代价**：窗口关闭前 UI 与引擎同进程，UI 线程 panic 会带走整个进程；这一点在 v1 接受
（`voxficere-cli` + `--headless` 仍是可用的无 UI 形态）。X11/Wayland 下 `winit` 要求
事件循环只有一个实例，当前从子线程创建，若某些平台拒绝则改成主线程跑 UI、音频图放
后台线程（接口不变）。

## ADR-0024：控制通道的事件订阅按 `seq` 配对，写用每客户端互斥锁

**决定**：`ControlClient` 拆成「写半边 + 一个读线程」；读线程把每一行解析后经
`mpsc` 交给调用方。`call()` 只接受 `seq` 等于本次请求的那一行，没有 `seq` 但有
`event` 的行进入 `pending`，由 `try_event()`/`next_event()` 消费。服务端把每条连接
注册成 `Arc<Mutex<UnixStream>>`，响应回写与事件广播都在这把锁下完成。

**理由**：① 同一个 socket 上响应与广播交错到达是常态，只读一行会把事件当响应，
请求一旦命中就再也对不上；② 广播线程与响应线程是两个线程，不串行化写会把一行
JSONL 切成两半，客户端解析直接失败（原先 `clients` 甚至从未注册，广播发给了空列表）。

**代价**：每个客户端多一个线程与一把锁；同一时刻一个连接上只能有一个在途请求
（UI/CLI 都是串行调用，够用）。跨连接不需要顺序保证——事件只带命令 id，客户端自己
决定要不要重新拉状态。

## ADR-0025：UI 先用结构化断言护栏，像素快照等有显示会话再补

**决定**：`crates/ui-egui/tests/layout.rs` 用 `egui_kittest`（`eframe` feature）起 headless
harness，跑两帧后按 label 查询节点，断言顶栏/预设/效果/输出/均衡器五块与各滑块都在，
以及没有引擎时出现「未连接」。不引入 `snapshot` feature（需要 GPU 与基线图）。

**理由**：① 沙箱与 CI 都没有显示设备，像素快照跑不起来，基线图也没法评审；② 布局
回归里最常见的是「某块面板被条件分支吞掉 / 控件改名」，结构化断言正好抓得住；③ 等有
X11/Wayland 会话再补 `Harness::snapshot`，测试文件与 harness 构造可以直接复用。

**代价**：断言的是结构不是视觉；样式退化（间距、对比度、截断）抓不到。注意界面每帧
都会 `request_repaint_after`（收事件需要），所以 harness 必须用 `step()` 而不是 `run()`，
否则会撞 `max_steps`。

## ADR-0026：托盘与全局热键放在独立的 `desktop` crate，只产出意图

**决定**：新建 L6 的 `crates/desktop`（`voxficere-desktop`），里面只有两件事：托盘
（`ksni`，SNI）与 X11 全局热键（`x11rb`）。两者都不直接改状态，只往一个
`mpsc::Sender<DesktopAction>` 里发 `ShowWindow` / `TogglePower` / `Quit`；应用线程把它
翻译成 UI 的 `Intent`，再由 UI 走控制通道下命令（与 CLI、界面按钮完全同一条路径）。

**理由**：① 与 ADR-0012 一致——任何入口都不能绕过命令层；② 托盘线程与热键线程都碰不到
引擎与音频线程，省掉同步；③ 沙箱/CI 没有会话总线与 X 服务器时，托盘服务线程自行结束、
热键 `spawn` 返回 `UnsupportedSession`，主程序照常跑（不把可选功能做成启动硬依赖）。

**代价**：热键只覆盖 X11；Wayland 需要 xdg-desktop-portal 的 `GlobalShortcuts`，等有
Wayland 会话时单独做，并在 `HotkeyError::UnsupportedSession` 分支里提示。托盘图标目前用
主题图标名 `audio-volume-high`，自绘图标放 M5 的资产登记里一起做。

## ADR-0027：配置用脏标记 + 2 秒节流落盘，损坏即回落默认

**背景**：M5 需要「设置持久化」，且验收要求「损坏配置不崩且回落默认」。控制通道与
UI 都是潜在写入方，逐条命令写盘会让每条 `dsp.set_*` 都碰一次磁盘（音频参数的拖拽
是高频操作）。

**决定**：

- 配置内容只有「用户意图」：效果档位、EQ、主增益/平衡/音量均衡、`power`、输出设备。
  运行状态（上次接管的默认 sink、pid、统计）留在 `state.toml`，由 M1 的崩溃恢复逻辑
  独占，两者不混（混在一起会让「崩溃恢复」和「用户设置」互相破坏）。
- `Engine` 只记 `dirty`：`update()` 成功改状态就置位，不自己写盘。
- 写盘时机有两个：控制通道的命令处理完之后、以及应用主循环里每 2 秒一次的落盘线程；
  退出前再补一次。写入沿用 `atomic_write`（临时文件 + rename），不会留下半截文件。
- 读取永不失败：文件不存在 → `ConfigSource::Fresh`（默认值）；解析失败、schema 不认、
  字段越界 → `ConfigSource::Recovered(原因)` + 默认值。`--command` 这条一次性路径也会
  读配置，否则 `voxficere --command` 看到的状态和常驻实例不一致。
- `#[serde(deny_unknown_fields)]`：多出来的字段直接判为损坏，而不是静默忽略——静默忽略
  会让人以为设置生效了。

**被否的方案**：每次命令都同步写盘（拖拽时 IO 抖动）；用文件 mtime 判断是否需要写
（跨秒精度不够，且 `atomic_write` 会刷新 mtime）；把配置塞进 `state.toml`（见上）。

## ADR-0028：界面文案编进二进制，语言是「用户意图」存进 config.toml

**决定**：文案放 `assets/strings/{zh_CN,en_US}.toml`，用 `include_str!` 编进
`voxficere-ui-egui`，运行时零文件依赖；语言按 `VOXFICERE_LANG` → `LC_ALL` →
`LC_MESSAGES` → `LANG` 探测，认不出来回落英文（上游 FxSound 默认英文）。用户在界面里
改语言走 `ui.set_language` 命令，由引擎写进 `config.toml` 的 `[ui] language`。

**为什么**：① 装到系统里之后「文案文件丢了就满屏空白」是最常见的发行事故，编进二进制
可以彻底避免；② 语言跨会话要记住，但它不影响声音，所以和其它界面偏好一起进
`[ui]` 段，而不是塞进 `Settings`（`Settings` 的每个字段都会翻译成 DSP 命令）；
③ 引擎是配置文件的唯一写者，UI 仍然只发命令（「一切都是命令」）。

**代价**：改文案要重新编译；`assets` 门禁按文件路径登记，所以两个 toml 必须各自在
`ATTRIBUTION.md` 有一行。中英文案都是本项目自写（用词参考上游 `Resources/Strings/`
的对应词条），不整包拷贝上游 29 语言。

## ADR-0029：开箱默认 = Fidelity 5.0、其余效果关闭、EQ 关

**决定**：`Settings::default()` 就是「出厂预设」——Fidelity 5.0、Ambience/Surround/
Dynamic Boost/Bass 全 0.0、EQ 关、主增益/平衡/音量均衡 0 dB、处理开启。配置目录为空时
直接用它并立刻落盘，所以「首次启动」只会发生一次。

**为什么**：上游把默认预设存在 `General.fac`（`Settings.cpp` 的默认值写的是
`preset = "General"`），但那个文件**不在开源仓库里**（安装包才带），所以既无法照抄，
也不能假装它不存在——按 FxSound 首次启动后界面上显示的数值复刻是最接近的选择：
界面上 Fidelity 是 50（上游内部用 0–100 的 MIDI 刻度），我们的模型用 0–10，因此 5.0。

**被否的选项**：① 保持全 0——那样开箱后所有效果都不工作，用户会以为软件坏了；
② 默认套用某个内置 Bonus 预设（如「Ballad」）——那是音色风格，不是「未调整」状态。

**代价**：`Settings::default()` 不再等于「数学上中性」。DSP 层的 `Effects::default()`
仍是全 0（中性），两个默认值分工明确：`Settings` 是产品默认，`Effects` 是算法默认。

## ADR-0030：用 `cargo xtask package` 出 `.deb`，不引入外部打包工具

**决定**：`cargo xtask package` 自己组一棵 staging 树（`target/package/voxficere_<ver>_amd64/`），
写 `DEBIAN/control` 后调 `dpkg-deb --build --root-owner-group` 出包。内容只有四类文件：
`usr/bin/{voxficere,voxficere-cli}`、`usr/share/applications/voxficere.desktop`、
`usr/share/icons/hicolor/scalable/apps/voxficere.svg`、
`usr/share/doc/voxficere/{copyright,changelog.Debian}`。

**为什么不用 cargo-deb / debcargo / 自写 ar+tar**：cargo-deb 要多一个构建期依赖、且把包内容
分散到 `Cargo.toml` 的 metadata 里；`dpkg-deb` 是 Debian 系自带工具（已装），控制文件是我们自己
拼的纯文本，测试可以只测字符串而不用真的打包。

**依赖怎么定**：`Depends` 取 `readelf -d` 里真正出现的 NEEDED（`libc6, libgcc-s1, libdbus-1-3,
libpipewire-0.3-0`）；X11/Wayland 相关库由 winit 运行时 `dlopen`，不是硬依赖，放进 `Recommends`。

**安装后**：不装 udev 规则、不装 systemd 单元、不需要 root 运行；卸载只删上述文件。开机自启走
用户级 `~/.config/autostart`（另见 ADR-0031）。

**代价**：只支持 Debian 系；仓库里没有签名与仓库托管，`.deb` 是「下载后 `apt install ./x.deb`」
的交付物；`ci` 只跑 `package::check()`（校验 control/桌面文件的关键字段 + 资产登记），真的出包
要手动 `cargo xtask package`。

## ADR-0031：GUI 占主线程，PipeWire 主循环退到名为 `main` 的后台线程

**决定**：有窗口模式下，`egui`/`eframe` 在主线程上跑，`AudioGraph` 在后台线程上跑，
线程名必须叫 `main`；`SIGINT`/`SIGTERM` 由主线程用 `signal-hook` 注册。

**为什么**：早期把音频循环放主线程、UI 放后台线程，winit 的 `any_thread` 放行之后
glutin 仍然在建 GL 上下文时失败（`glutin error: [2] BadValue`），窗口永远不出现。
反过来把 UI 挪回主线程后窗口系统正常。另一方面 pipewire-rs 的
`assert_main_thread()` 直接 `assert_eq!(thread::current().name(), Some("main"))`，
跑主循环的线程不叫 `main` 就 panic，所以后台线程借这个名字。

**代价**：主线程不再直接持有 `AudioGraph`，设备统计与托盘勾选状态要经 `Arc<Mutex<Engine>>`
轮询；窗口打不开时进程继续无窗口运行（音频、托盘、热键、控制通道照常），用
Ctrl-C 或 `voxficere-cli app.quit` 退出。

**另一个踩到的坑**：主线程没注册信号处理时，`SIGTERM` 按默认动作立刻杀进程，
`release_default` 来不及跑，系统默认输出会停在已经消失的 `voxficere` 节点上。

## ADR-0032：界面字体——拉丁随二进制，汉字用系统字体并在首帧后校验

**决定**：界面字体由 `crates/ui-egui/src/fonts.rs` 在启动时装配：`FontDefinitions::default()`
（egui 自带拉丁 + emoji）之上追加一个系统汉字字体作为后备面；候选顺序是
`VOXFICERE_FONT` → `fc-match -f "%{file}#%{index}" "sans-serif:lang=zh-cn"` → 内置路径表
（Noto CJK `.ttc`/`.otf`、思源黑体、文泉驿、Droid Sans Fallback）。`.ttc` 用 `#面索引` 指定面，
`FontData { index }` 交给 epaint 的 `skrifa::FontRef::from_index` 解析。

**为什么**：egui 内置字体只有拉丁与 emoji，汉字全是方块。把 Noto CJK 打进二进制要多几十 MB，
且 OFL 字体随 AGPL 二进制分发要额外附带许可证与保留字体名（ADR-0008 的取舍）。Linux 桌面
（Deepin/DDE 默认装 `fonts-noto-cjk`）本来就有汉字字体，用系统的最省事、也符合「不重复分发」。

**只查文件存在是不够的**：`.ttc` 的第 0 面可能是日文/韩文面，某些「中文字体」也不含全角标点。
所以在第一帧之后用 `Context::fonts_mut(|f| f.has_glyphs(SAMPLE))` 实测 `SAMPLE = "中文测试，。"`，
缺字就 `eprintln!` 提示装 `fonts-noto-cjk` 或设 `VOXFICERE_FONT`。校验必须在 `Context::run`
之后（之前 egui 会 panic：`No fonts available until first call to Context::run()`），所以放在
`VoxficereApp::check_fonts`，只跑一次。

**代价**：字体外观随系统变（不同发行版字形/字重不同），没有「确定性截图」；CI 里有一个
「系统有汉字字体就断言装上且覆盖汉字」的回归测试，精简系统上会打印跳过而不是失败。

## ADR-0033：内置直通预设 `Default`（原始音频）

**决定**：`voxficere-format` 内置一个不出现在 `.fac` 里的预设 `Default`，语义是
「原始音频、不做任何处理」：`power = false`、五个效果全 0、EQ 关且各段增益归零、
master gain / balance / volume leveling 全 0 dB；`output_device` 不由预设携带。
`preset.load` 解析顺序是「用户预设文件 → 内置 `Default` → 12 个 Bonus `.fac`」，
名字大小写不敏感。

**为什么不新增 `bypass` 字段**：`power = false` 在本仓已经是「直通」的官方定义
（`Settings::power` 的注释、`Processor::process` 里的提前返回、`--power off` 的
参考实现对拍都是它）。再开一个 `bypass` 会引入两个表达同一件事的开关，还要定义
两者冲突时的优先级。所以直通预设只是「一组参数值」，不是新机制。

**为什么不改出厂默认**：出厂值仍是 ADR-0029 的 Fidelity 5.0（对齐 FxSound 首次
启动的界面状态）。`Default` 是给「想听原始声音」的人一个一键入口，不是默认行为。

**代价**：`Default` 与 12 个 Bonus 预设不同源（不是 `.fac` 原文），所以它多一条
Rust 侧构造逻辑；命中它时 `preset.load` 返回的 `name` 固定是 `Default`（用户传入
的其他大小写不回声）。另外用户如果自己把预设存成 `default.vxf`，文件优先 —— 这是
故意的，避免内置名字占住用户的名字空间。

## ADR-0034：播放侧交给 session manager 路由；`--device` 权威；采集流常驻处理

**背景**：用户报告两个问题 —— 运行中切换输出设备后处理失效、切回原设备仍失效；
用板载扬声器时出现「像音频编解码错误」的卡顿爆音，外置 USB 声卡正常。

**决定一：播放流不再自建链路，改用 `target.object = <object.serial>` + `AUTOCONNECT`。**
`link-factory` 自建 link 要求两端端口都存在，而真实 sink 空闲时 `state=suspended`、
端口根本没被创建（`pw-link` 报「没有那个文件或目录」），手动建链必然失败。
WirePlumber 的 `find-defined-target` 只认 `object.serial`（不是设备名、也不是 node
id），所以属性里写 serial，session manager 会把流连过去并顺带唤醒 sink。

**决定二：带 `node.dont-move = true`。** 我们接管 `default.audio.sink` 之后，「新的
默认设备」就是我们自己 —— 不加这个属性，session manager 会把播放流搬到虚拟 sink
上形成自环，结果是「处理过但没有声音」。注意它只挡手动搬流，不挡 follow-default
策略，所以 serial 必须显式给出。

**决定三：`--device` 优先于持久化配置；选中设备消失时回落并提示。**
`config.toml` 里的 `output_device` 是「上次用的」，命令行是「这次要用的」，后者必须赢；
否则第一个 tick 就会把播放流重建到配置里的旧设备上（实测被 `null-sink` 压过）。
设备拔掉后名字还留在配置里会让「想要 ≠ 当前」每 tick 成立，从而反复重建播放流 ——
这正是持续卡顿的来源，所以 `reconcile_output_device()` 会把它回落成「跟随系统默认」
并打印一行提示，等用户重新选择。

**决定四：采集流加 `node.always-process=true` / `node.pause-on-idle=false`。**
播放流是 TRIGGER 驱动的（只由采集回调触发，保证两端节拍一致）。但采集流在没有客户端
写入时会被 PipeWire 挂起，于是播放流跟着停、硬件链路反复中断 —— 每次启停一声咔哒，
板载模拟输出尤其明显。让采集流常驻处理（静音时也产出零样本）后，实测没有客户端、
以及播放停止 6 秒后，两个流都保持 `running`。

**代价**：播放流不再自建链路，路由完全依赖 session manager 的 target 语义（换成别的
session manager 需重新验证）；采集流常驻意味着闲置时也占一个 data-loop 周期（约
170 µs/次，可忽略）与一点功耗；`reconcile_output_device` 只比对设备名，设备改名会
被当作「消失」并回落成跟随默认（这是保守选择）。

**未验证**：沙箱没有 `/dev/snd`，爆音只能靠真机听感验收。`pw-top` 的 ALSA `ERR`
计数在「不经 voxficere 直连板载、同样反复启停」时也是 10，因此它无法区分「我们引入的
爆音」与「板载自身的启停噪声」，不能作为判据。

## ADR-0035：图形界面按 FxSound 视觉复刻；能力缺口诚实降级

**背景**：应用的功能与命令协议已对齐 FxSound，但界面一直是工具型布局，与参考
实现差距明显。用户要求复刻 `/home/Superior/JetBrains/CLionProjects/fxsound-app`
的图形界面：布局、控件层级、视觉样式与关键交互一致，同时不破坏 voxficere 的
分层（UI 薄客户端、一切经命令通道）。

**决定一：以 FxSound 的 JUCE 源码为唯一视觉依据，不凭截图猜。** 主视图按
`FxProView` 的固定几何重建（内容 1040 宽：预设/设备双下拉框 470×40、左侧
控制面板 168×257、EQ 面板 776×257）；主题取 `FxTheme` 暗色（窗口 `#181818`、
面板 `#0f0f0f`、文字 `#b1b1b1`、玫红强调 `#e33250` 系）。五个效果滑块、
高级 EQ 控制（段数 5/10/15/20/31、Master Gain ±20 步进 2、Volume Leveling
0–4 步进 0.5、Balance ±20、Restore Defaults）、EQ 垂直滑块 ±12 dB 与
对数频率旋钮、右键复位、Alt 拖动高亮、汉堡菜单、600×510 三页设置窗口，
均按上游源码的尺寸与行为实现。

**决定二：不复制任何上游资产。** 商业字体 Gilroy 禁止引入（ATTRIBUTION.md
既有约束不变）；SVG 图标（电源、菜单、翻转箭头等）用 egui painter 手绘线条
重画，而不是拷贝 SVG 或引入 SVG 渲染依赖 —— 手绘成本低于新增 `egui_extras`/
`resvg` 依赖链的许可证与包体成本，且线条图标没有可保护的独创表达。

**决定三：能力缺口诚实降级，不做摆设控件。**
- Filter Q：DSP 内部支持但模型/快照/命令层没有 `filter_q` 字段与
  `dsp.set_filter_q`，界面显示该滑块但禁用，悬停说明原因；等命令契约补齐后启用。
- 实时频谱：没有 `spectrum.get` 命令，不伪造频谱动画；频谱区域留待 M6
  （已补齐，见 ADR-0036）。
- 设置页只放有真实持久化/命令支撑的项（输出设备、语言、自启）；上游的音色
  切换、快捷键、通知等偏好没有对应字段，不画假开关。
- 未连接时 EQ 按模型默认 10 段（增益 0）画骨架，拖动仍走命令通道，失败在
  顶栏报错 —— 布局不塌陷，也不假装已生效。

**决定四：所有交互仍走统一命令通道。** 界面重写不改协议：效果/增益/平衡/
均衡/段数/设备/预设/导入导出/语言/自启/退出全部映射到既有命令
（`dsp.set_*`、`device.select`、`preset.*`、`ui.set_language`、`app.autostart`、
`app.quit`），不新增绕过引擎的特权路径；视图切换（效果 ⇄ 高级）是纯界面状态，
不发命令。

**代价**：`FxMainWindow` 的自绘无边框窗口、系统托盘徽标、浅色主题、捐助按钮
没有复刻（egui 原生标题栏更稳，浅色主题等有真实需求再说）；31 段时频率旋钮
按上游行为隐藏。布局测试改成无障碍标签断言，仍不做像素快照（需要显示会话
与基线图，维持既有取舍）。

## ADR-0036：十段频谱走无锁发布槽；UI 只在窗口可见时按 30 Hz 轮询

**背景**：`crates/dsp` 的 `Spectrum` 早已与上游 bit-exact（`cargo xtask
stage-spectrum`，24 组 × 188 块），但读数进不了控制侧——音频线程不能分配、
不能加锁、不能写日志，UI 也不能直接摸音频线程的对象。ADR-0035 把「实时频谱」
留成了能力缺口，M6 负责补上。

**决定一：`Arc<SpectrumBands>`，内部是十个 `AtomicU32` 存 f32 位模式。**
写端是播放回调（每量子 `Relaxed` store），读端是引擎与 UI（`Relaxed` load）。
不追求十段属于同一帧：它们本就在 40 ms 的刷新点成组产生，读到相邻两帧混排也
只是 40 ms 的显示差异；换成 seqlock 会给音频线程加一次重试循环，不值得。
非有限值统一写 0——宁可少一根柱子，也不让 NaN 把整块面板画成空白。

**决定二：`spectrum.get` 是只读命令，不进 `revision`，不进广播。**
它被 UI 以约 30 Hz 轮询；若每次成功都广播 `state.changed`，事件通道会被灌满，
而它本来就不改变任何状态，因此列入 `automation::server` 的 `READ_ONLY`。
没有音频图时返回十段全零 + `available:false`，**不报错**：`--command` 模式、
headless 只跑命令、图启动失败都是正常状态，UI 用 `available` 决定画柱子还是留空。

**决定三：只有窗口真的在画时才轮询。** `logic()` 在窗口隐藏/最小化时也会跑，
隐藏时按 30 Hz 发命令纯属浪费。用「上一帧 `ui()` 有没有被调用」当开关
（`painted_last_frame`，`ui()` 置位、`logic()` 消费），同时把重绘节奏在
33 ms 与 250 ms 之间切换。

**决定四：柱子画在 EQ 面板最底层。** 网格与响应曲线压在上面，颜色用低透明度
强调色（`#e33250` @ 64/255），不挡可编辑的滑块；面板关电源时降到禁用色。
频谱固定十段、与 EQ 段数无关（上游同样如此），所以 5 段或 31 段 EQ 下柱子
宽度不变。

**代价**：读数是「尽力而为」的瞬时值，不保证十段同帧；窗口可见时每 33 ms 一次
socket 往返（本地 Unix socket，成本可忽略）；窗口被遮挡但仍被判为「在画」时
轮询会继续——要精确到遮挡级别需要接 viewport 可见性事件，等有实际耗电反馈再说。

## ADR-0037：MCP server 是独立进程，只做控制通道的协议转接

**背景**：M6 要一个 MCP server，让 Claude Desktop 之类的客户端能用自然语言驱动
voxficere。MCP 的标准接法是客户端用 stdio 拉起一个 server 子进程；问题于是变成
「这个子进程和现有进程是什么关系」。

**决定：独立二进制 `voxficere-mcp`，只做协议转接。** 它说 MCP（stdio 上的行分隔
JSON-RPC），把每次工具调用原样转发成 `control.sock` 上的一条既有命令，不自带引擎、
不碰音频线程、不新增特权路径。工具与命令一一对应（`get_status` → `app.status`、
`set_effect` → `dsp.set_effect`……），参数结构就是命令参数结构，校验仍然只在引擎里
做一份。

**为什么不内嵌进 `voxficere`**：MCP 客户端把 server 子进程当成自己管理的工具进程，
随时会杀掉或重启它。内嵌意味着「杀掉一个 MCP 工具」会连带停掉音频处理链、托盘与
默认输出接管（还得走一遍还原），两件事不该绑在一起。独立进程还有两个好处：实例没
启动时它仍能回答 `initialize` 与 `tools/list`（工具表是静态元数据），只在真正
`tools/call` 时才懒连接；连接失败能给出「voxficere 没在跑」的明确错误，而不是让客户端
看到一个连启动都失败的 server。

**协议版本**：支持 `2024-11-05` / `2025-03-26` / `2025-06-18`，客户端请求其中之一就
原样回显，其他版本回 `2025-06-18` 由客户端决定是否继续。`initialize` 与 `tools/*` 的
形状在这三个修订之间没有变化，所以不需要分支；更晚的修订本仓无法离线核实，不声称支持。

**不做**（M6 范围内）：resources/prompts/sampling、进度通知、把 `state.changed` 推给
客户端。这些需要长连接与双向流语义，等有真实客户端需求再说。

**代价**：多一个二进制（进 `.deb`，`package.rs` 的 `BINARIES` 要同步）；工具 schema 与
命令参数是两份描述，存在漂移风险——缓解手段是参数**原样转发**、MCP 层不做二次校验，
漂移的表现只会是「客户端填错，引擎回结构化错误」，不会出现两套不一致的成功语义。
