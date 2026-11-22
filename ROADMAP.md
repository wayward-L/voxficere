# ROADMAP

## 里程碑

### M0 — 骨架（已完成）

工作区、分层门禁、决策记录、许可证与资产登记。

验收：`cargo xtask ci` 全绿。

### M1 — 图打通（已完成）

进程内虚拟 sink 节点（`media.class=Audio/Sink` 的捕获流）+ 播放流在同一个 data-loop
线程里串起来；设备枚举与切换；设备消失时回落默认 sink；崩溃后恢复系统默认输出。

验收（`cargo xtask e2e` 自动化，私有 PipeWire 实例）：

- 应用连到 `voxficere` 并把音频送到目标 sink：`pw-cat` 灌 440 Hz 正弦，
  从 `null-sink` 监听口录回 peak 0.25、RMS ≈ 0.13、440 Hz 为唯一主频；
- `--device <名>` 用 `link-factory` 显式接目标 sink（不依赖 session manager）；
- 目标设备被销毁后 3 秒内重建播放流并接到新的默认设备（`rebuilds` 计数 +1）；
- `kill -9` 后下次启动自动还原默认输出，`--restore-default` 可手动还原。

注意：接管默认输出是产品行为，离开进程时必须还原（ADR-0018/0020）。设备增删的
「事件推送」留到 M3 命令通道一起补。

### M2 — DSP（已完成）

进度：EQ 已移植并 bit-exact，含主增益/平衡/归一化增益级与音量均衡（`cargo xtask stage-eq`，71 组，含 20 秒安静素材）；Maximizer 已移植并 bit-exact（`cargo xtask stage-maximizer`，24 组，覆盖限幅与 wet/dry）；Aural（ambience）已移植并 bit-exact（`cargo xtask stage-aural`，24 组）；Wide（surround）已移植并 bit-exact（`cargo xtask stage-wide`，20 组，V2.0.3 版处理只用中置/侧向分解、延迟线参数是死代码）；四者都进了 CI；Lex（fidelity 的混响）已移植并 bit-exact（`cargo xtask stage-lex`，20 组，立体声全设置）；Dly8（延迟/梳状/乒乓积木）已移植并 bit-exact（`cargo xtask stage-dly8`，24 组）。DFX 的实际 DSP 只有一个函数 `ply0`（`Play32.c`），它内部串联 Aural/Lex/Dly8/Maximizer/Widener——`Play` 链（`ply0`）已拼好并 bit-exact（`cargo xtask stage-play`，32 组，覆盖全开/单模块/耳机/bypass；交叉馈入在上游是死代码，headphone 只走 Dly8）；频谱（10 段固定带通电平表）已移植并 bit-exact（`cargo xtask stage-spectrum`，24 组 × 188 块，逐块完全一致）。**M2 的 DSP 面已全部完成**。

`reference/` 下把上游 `dsp/` 编成离线参考 CLI（`dfx-ref`），再逐模块移植到
`crates/dsp`；`cargo xtask parity` 做模块级对拍。

验收：定点模块 bit-exact（或 ≤1 LSB），浮点化模块残差 ≤ −120 dBFS；5 个效果 + EQ
（5/10/15/20/31 段、每段频率、Q、±12 dB）+ balance + master gain + volume leveling
全部可用。

### M3 — 命令与 CLI（已完成）

进度：效果值映射（UI 0–10 → MIDI → DSP 参数的五张量化表 + `dfxpComm` 组合逻辑 +
bass boost 的参数均衡系数表）已移植并 bit-exact（`cargo xtask stage-mapping`，
640 项量化表 + 1536 项 boost/cut 系数全一致）；映射已接进音频路径——`Processor`（EQ+Play）
跑在 PipeWire 播放回调里，engine 每次状态变化把整份参数经无锁队列 `CommandQueue`
推给音频线程（`cargo xtask e2e` 仍然通过）。控制通道已打通（`$XDG_RUNTIME_DIR/voxficere/control.sock`，JSONL 双工，0600，变更广播
`state.changed`，`app.quit` 收尾；`voxficere --command` 会优先转发给正在运行的实例），
`voxficere-cli` 是同一个协议的真客户端。预设持久化也已接进命令层：`preset.save`/`preset.load`
写读原生 `.vxf`，`preset.import_fac`/`preset.export_fac` 与上游 `.fac` 互通（段数不匹配时
保留当前段数、只搬能对上的前 N 段，见 ADR-0022）。

验收：集成测试覆盖全部命令；状态变更事件可订阅；非法参数返回结构化错误而不 panic。

### M4 — UI（已完成）

进度：

- [x] 控制通道客户端（`voxficere_automation::ControlClient`，超时、结构化错误）
- [x] 引擎状态快照（`status_json` 补 master gain/balance/leveling/EQ 段/设备/统计）
- [x] `dsp.set_eq` 命令（EQ 总开关）
- [x] egui 主界面骨架：顶栏（电源/EQ/预设）、左侧预设列表、中间五个效果滑块 +
      主增益/平衡/电平、右侧 EQ（段数 + 每段频率/增益）
- [x] 托盘（ksni / SNI：显示主界面、启用处理、退出，勾选跟随引擎电源）
- [x] 全局热键（X11 `x11rb`，默认 `Ctrl+Alt+M`；连 NumLock/CapsLock 变体一起 grab）
- [x] 事件订阅（`state.changed` 推送；UI 收到事件立刻刷新，2 秒轮询只作兜底）
- [x] `egui_kittest` 布局护栏（结构断言：面板/五个效果滑块/输出滑块/预设按钮/未连接提示）

主界面走的是与 CLI 完全相同的 Unix socket 命令通道，UI 线程没有特权（ADR-0023）。

验收：UI 里做的每一件事都能用 CLI 复现；X11 与 Wayland 会话下都能起托盘和热键；
`egui_kittest` 布局快照通过。

### M5 — 预设与交付（已完成）

进度：

- [x] 内置 12 个 Bonus 预设（`assets/presets/bonus/*.fac` 原文经 `include_str!`
      编进 `voxficere-format`；`preset.list` 返回 `builtin`，`preset.load` 找不到
      用户预耗时回落到内置同名预设，大小写不敏感）
- [x] 设置持久化（`config.toml` 走脏标记 + 2 秒节流 + 退出补写；损坏回落默认，
      见 ADR-0027）
- [x] 首次启动套用默认预设（`Settings::default()` 即出厂预设：Fidelity 5.0、其余
      效果 0、EQ 关，见 ADR-0029；配置为空时套用它并立刻落盘）
- [x] 内置直通预设 `Default`（原始音频、完全不做处理：`power = false` + 全部参数
      归零，见 ADR-0033；`preset.list` 里排在 `builtin` 首位，用户同名预设文件优先）
- [x] 中英文案（`assets/strings/{zh_CN,en_US}.toml` 编进二进制；按 `VOXFICERE_LANG` →
      `LC_ALL` → `LANG` 探测；界面可切换，`ui.set_language` 把选择写进
      `config.toml` 的 `[ui] language`，见 ADR-0028）
- [x] `.deb` 打包（`cargo xtask package`：staging 树 + `dpkg-deb --root-owner-group`，见
      ADR-0030）
- [x] 开机自启（用户级 `~/.config/autostart/voxficere.desktop`，`app.autostart` 命令 +
      顶栏开关，见 ADR-0031）

验收：预设往返不丢字段；损坏配置不崩且回落默认；`.deb` 安装/卸载干净。

### M6 — 收尾（未开始）

- [x] MCP server（独立 `voxficere-mcp` 进程，21 个工具与命令一一对应，ADR-0037）
- [x] 频谱可视化（`spectrum.get` 命令 + EQ 面板背景十段柱，见 ADR-0036）
- [ ] 29 语言（v1 只中英，文案见 `assets/strings/`）
- [ ] Flatpak/玲珑评估（结论要写进 ADR，不要只留在讨论里）

验收：四项各自有可复现的验证方式，且 `cargo xtask ci` 保持全绿。

## 非目标（v1 不做）

| 不做 | 理由 |
| --- | --- |
| Windows / macOS | 只做 Linux |
| 29 语言（v1 只中英） | 文案可复用，翻译校对是体力活 |
| 可视化频谱窗 | 频谱数据照常输出，画图留 M6 |
| MCP server | 命令通道先行，MCP 是薄壳 |
| Lite/Full 双皮肤 | 单一主题 |
| daemon / systemd 单元 | 单进程，生命周期可预测 |
| Flatpak / 玲珑 | 沙箱与原生 PipeWire 客户端冲突 |
| 藏掉真实 sink | 不做激进接管 |
| 麦克风/输入链处理 | 输出链产品 |
| 多 zone 同时输出 | 一次只驱动一个真实 sink |
| AutoEQ / 房间校正 / 录音导出 | 非目标 |

## 已知风险（接受，不消灭）

1. **蓝牙/A2DP 延迟叠加**：两跳 link 加上蓝牙本身延迟可能造成音画不同步。缓解：
   UI 提供「低延迟模式」（quantum 128）。
2. **用户绕过**：应用直接选真实 sink 就绕过增强；不阻止，UI 提示并统计当前有无流。
3. **PipeWire 版本**：要求 ≥ 1.0；低版本拒绝启动并给出明确错误。
4. **独占式应用**（部分 Wine/Proton 走 ALSA 直通）：不受我们控制，不承诺。
5. **板载模拟输出的启停噪声**：流一停一启时 ALSA 链路会被打断，板载扬声器容易听出
   咔哒；已用 `node.always-process` 让采集流常驻来消除我们这一侧的中断（ADR-0034），
   硬件本身的噪声不承诺。