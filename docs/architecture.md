# 架构

## 数据流

```
应用 A ─┐
应用 B ─┼─→ [voxficere 虚拟 sink 节点]            (media.class=Audio/Sink, f32)
应用 C ─┘        │  capture 流（data-loop 线程）
                 ↓
            processAudio(f32 流水)
                 ↓
        [播放流 Stream/Output/Audio]  ──target.object──→ [真实 sink：扬声器/耳机/蓝牙]
```

两条流在同一个 data-loop 线程里串联：捕获流每 quantum 收到 N 帧 → 交给 DSP → 写进
播放流。真实设备是 driver，我们的 sink 节点是 follower，因此不漂移、不需要自适应重采样。

## 线程模型

| 线程 | 职责 | 禁止 |
| --- | --- | --- |
| data-loop（RT） | 每 quantum 读一次 `DspConfig` 快照、跑 DSP、拷贝输出 | 分配、加锁、日志、IO、serde |
| 控制线程 | 处理命令、构造新快照并发布、持久化 | 直接触碰音频缓冲 |
| UI 线程（egui） | 订阅事件、渲染、把用户操作变成命令 | 直接调用 DSP |
| 控制通道线程 | 读 JSONL 请求、回写响应与事件 | — |

参数发布：控制侧把整套参数打包成不可变 `DspConfig`，原子发布；音频线程每 quantum 读
一次。结构不变只更新系数（20 ms 平滑）；band 数/开关变化时用预分配状态就地重建。
预设切换做 10 ms 交叉淡化（ADR-0011）。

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
| `spectrum.get` | 频谱数据 |
| `ui.show` / `app.quit` | 生命周期 |

## 控制通道协议

`$XDG_RUNTIME_DIR/voxficere/control.sock`，权限 0600，JSONL 双工。

```jsonc
{"id":"dsp.set_effect","params":{"effect":"bass","value":6.5},"seq":1}
{"seq":1,"ok":true,"result":{"value":6.5}}
{"event":"state.changed","params":{"revision":42}}
{"event":"device.changed","params":{"sink":"alsa_output.pci-0000_00_1f.3.analog-stereo"}}
{"event":"stream.status","params":{"active":2,"latency_ms":11.4,"xruns":0}}
```

事件按 30–60 Hz 合并推送；频谱复用同一条通道。

## 持久化

| 内容 | 路径 | 格式 |
| --- | --- | --- |
| 配置 | `$XDG_CONFIG_HOME/voxficere/config.toml` | TOML，带 `schema` 版本 |
| 易变状态 | `$XDG_STATE_HOME/voxficere/state.toml` | TOML（上次设备、窗口位置、统计） |
| 用户预设 | `$XDG_DATA_HOME/voxficere/presets/*.vxf` | TOML，带 `schema` 版本 |
| 内置预设 | 编译进二进制 | 12 个 Bonus `.fac` 转换后的 `.vxf` |

全部原子写入（临时文件 + rename）；解析失败回落默认值且不崩。

## crate 依赖

```
apps/voxficere      → engine, automation, ui-egui
apps/voxficere-cli  → automation, engine
ui-egui   (L6)      → engine, model
automation(L5)      → engine
engine    (L4)      → model, format, dsp, audio-io
audio-io  (L2)      → model            (+ pipewire，M1)
format    (L1)      → model            (+ serde, toml)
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