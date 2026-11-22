# 架构

## 数据流

```
应用 A ─┐
应用 B ─┼─→ [voxficere 虚拟 sink 节点]            (media.class=Audio/Sink, f32)
应用 C ─┘        │  capture 流（data-loop 线程）
                 ↓
            processAudio(f32 流水)
                 ↓
        [播放流 Stream/Output/Audio] ──link-factory 显式链路──→ [真实 sink：扬声器/耳机/蓝牙]
```

两条流在同一个 data-loop 线程里串联：捕获流每 quantum 收到 N 帧 → 交给 DSP → 写进
播放流。真实设备是 driver，我们的 sink 节点是 follower，因此不漂移、不需要自适应重采样。

`target.object` / `pw_stream_connect(id)` 在本机（Deepin 25 + WirePlumber 0.5）会被
忽略，流一律被接回默认设备，所以链路由我们自己用 `link-factory` 建、自己拆（ADR-0019）。

## 默认输出接管

系统默认输出必须指向 `voxficere`，否则没有任何应用会把音频送进来（per-app 选择在
本机不成立，见 ADR-0018）。启动时写 `default.audio.sink` 元数据并记下原值；正常退出
写回原值。崩溃时原值记在 `$XDG_STATE_HOME/voxficere/state.toml`（含 pid），下次启动
发现 pid 已死就先还原，也可以 `voxficere --restore-default` 手动还原。

## 线程模型

| 线程 | 职责 | 禁止 |
| --- | --- | --- |
| **主线程** | egui 窗口（glutin 要求）、接 `SIGINT`/`SIGTERM`、等音频线程退出 | 直接碰音频缓冲 |
| `main`（后台） | PipeWire 主循环：registry 事件、设备/链路重建、默认输出接管 | 阻塞音频线程 |
| data-loop（RT） | 每 quantum 读一次 `DspConfig` 快照、跑 DSP、拷贝输出 | 分配、加锁、日志、IO、serde |
| 控制通道线程 | 读 JSONL 请求、回写响应与事件 | — |
| 落盘线程 | 每 2 秒看一次脏标记，写 `config.toml` | — |
| 托盘线程 | SNI 服务（ksni） | — |
| 热键线程 | X11 `XGrabKey` 抓键，产生桌面动作 | — |

窗口必须开在主线程：glutin 在别的线程建 GL 上下文会 `BadValue` 失败。所以
**PipeWire 主循环在名字为 `main` 的后台线程上跑**（pipewire-rs 的
`assert_main_thread()` 会断言这个线程名），音频线程只做环形缓冲搬运，不参与路由决策。

`SIGINT`/`SIGTERM` 由主线程用 `signal-hook` 接住并置 `stop`：PipeWire 的 `add_signal_local`
只保证跑主循环的线程收得到，主线程若没注册就会被默认动作杀掉，进程来不及把系统默认输出
还原回去（实测 `kill -TERM` 会留下指向已消失节点的默认 sink）。

参数发布：控制侧（engine）把整份设置翻译成 `DspCommand` 序列，投进无锁 SPSC 队列
`CommandQueue`（`crates/dsp/src/command.rs`，每命令 4 个 `AtomicU32` 字、容量 256、
满则丢）。音频线程在处理每个 quantum 之前 `pop()` 干净队列并逐条 `Processor::apply()`，
全程零锁、零分配。`Processor`（`crates/dsp/src/processor.rs`）持有 `GraphicEq` + `Play`
+ `Effects`，是音频线程独享的处理流水。

不变量：命令丢失不会造成危险状态——engine 只在下一次状态变化时重推整份设置；`Processor`
内部状态始终是「最后成功应用的命令」的结果。

## 命令注册表

`engine.execute(id, params) -> Result<Value, CommandError>`。注册表是唯一真相：
UI、CLI、控制通道、将来的 MCP 都是它的客户端。

| id | 说明 |
| --- | --- |
| `dsp.set_power` | 总开关（off 即直通） |
| `dsp.set_effect` | 5 个效果，0–10 |
| `dsp.set_eq_band` | 段号 + 频率 + boost/cut |
| `dsp.set_num_bands` | 5/10/15/20/31 |
| `dsp.set_filter_q` / `dsp.set_master_gain` / `dsp.set_balance` / `dsp.set_leveling` | 全局参数 |
| `preset.list` / `preset.load` / `preset.save` / `preset.import_fac` / `preset.export_fac` | 预设 |
| `device.list` / `device.select` | 输出设备 |
| `stream.status` | 有无流经过我们、延迟估计、xrun 计数 |
| `spectrum.get` | 十段频谱电平（0..1）+ `available`；无音频图时全零（ADR-0036） |
| `ui.show` / `ui.set_language` / `app.quit` | 生命周期与界面语言（`[ui] language`） |
| `app.autostart` | 写/删 `~/.config/autostart/voxficere.desktop`（ADR-0031） |

## 控制通道协议

`$XDG_RUNTIME_DIR/voxficere/control.sock`，权限 0600，JSONL 双工。

```jsonc
{"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":1}
{"seq":1,"ok":true,"result":{"value":6.5}}
{"event":"state.changed","params":{"revision":42}}
{"event":"device.changed","params":{"sink":"alsa_output.pci-0000_00_1f.3.analog-stereo"}}
{"event":"stream.status","params":{"active":2,"latency_ms":11.4,"xruns":0}}
```

事件是「变更即推」（`state.changed` 只带命令 id，不携带状态）。频谱走**拉**：
UI 在窗口可见时以约 30 Hz 调 `spectrum.get`，读的是音频线程发布的无锁槽位，
不经过事件通道（ADR-0036）。

## MCP server

`voxficere-mcp` 是独立进程（ADR-0037）：客户端用 stdio 拉起它，它把 MCP 的
`tools/call` 原样转成上面那张命令表里的一条，经 `control.sock` 送回引擎。

```jsonc
// 客户端配置
{ "mcpServers": { "voxficere": { "command": "voxficere-mcp" } } }

// 入站（客户端 → server）
{"jsonrpc":"2.0","id":2,"method":"tools/call",
 "params":{"name":"set_effect","arguments":{"effect":"bass","value":6}}}
// 出站：结果包成 MCP 的 content，工具失败用 isError 而不是 JSON-RPC error
{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"…"}],"isError":false}}
```

21 个工具与 21 条命令一一对应，参数结构完全相同；`initialize` 回显客户端请求的
`2024-11-05`/`2025-03-26`/`2025-06-18`，其余版本回最新的已知修订。stdout 只走协议，
诊断一律 stderr。

## 持久化

| 内容 | 路径 | 格式 |
| --- | --- | --- |
| 配置 | `$XDG_CONFIG_HOME/voxficere/config.toml` | TOML，带 `schema` 版本；只存用户意图，损坏即回落默认（ADR-0027） |
| 易变状态 | `$XDG_STATE_HOME/voxficere/state.toml` | TOML（上次设备、窗口位置、统计） |
| 用户预设 | `$XDG_DATA_HOME/voxficere/presets/*.vxf` | TOML，带 `schema` 版本 |
| 内置预设 | 编译进二进制 | 12 个 Bonus `.fac` 转换后的 `.vxf` |

全部原子写入（临时文件 + rename）；解析失败回落默认值且不崩。

## crate 依赖

```
apps/voxficere      → engine, automation, ui-egui, desktop, audio-io
apps/voxficere-cli  → format, engine
apps/voxficere-mcp  → automation（只有 `mcp` 模块，不碰引擎）
ui-egui   (L6)      → automation, model
desktop   (L6)      → automation（只产出意图）
automation(L5)      → engine, format   （socket 服务端、客户端与 MCP）
engine    (L4)      → model, format, dsp, audio-io
audio-io  (L2)      → dsp              (+ pipewire)
format    (L1)      → model            (+ serde, toml)
dsp       (L1)      → —                （零外部依赖，可离线对拍）
dsp       (L1)      → —                (纯数值，无 IO)
model     (L0)      → serde
```

`cargo xtask layers` 从 `cargo metadata` 读取依赖并强制只能向下。

## 不变量

1. UI 与 CLI 走完全相同的命令路径（架构上不可能绕过引擎）。
2. DSP 不依赖任何 IO，可在测试里独立对拍。
3. 音频线程零分配、零锁、零日志。
4. 任何文件损坏都不导致崩溃。
5. 设备消失自动回落，不静默停止。
6. 进程退出（含异常退出后的下次启动）必须把系统默认输出还原，绝不把用户留在无声状态。