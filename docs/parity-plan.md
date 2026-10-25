# DSP 移植与对拍方案（M2）

## 上游规模

`dsp/` 共 34,862 行 C/C++。

| 目录 | 行数 | 作用 | 移植策略 |
| --- | --- | --- | --- |
| `ptechDsp/Peq`（Peq8、Peq832、`peq_num.h`） | ~ | 参数均衡器（定点） | 逐样本 bit-exact |
| `ptechDsp/Aural`（Aural0、Aural032） | ~ | 立体声扩展 / 串扰消除 | 定点 → f32，残差 ≤ −120 dBFS |
| `ptechDsp/wide`（Wide16、Wide32） | ~ | 声场宽度 | 同上 |
| `ptechDsp/Lex`（Lex16、Lex32） | ~ | 混响/环境 | 同上 |
| `ptechDsp/Maximizer`（Maxi16、Maxi32） | ~ | 动态提升 | 同上 |
| `ptechDsp/Dly8`（Dly8、Dly32） | ~ | 延迟线 | bit-exact |
| `ptechDsp/Play`（Play16、Play32） | ~ | 主播放链 | 组合链，整体对拍 |
| `ptutil/dfxp` | 6,830 | DfxDsp 的会话/参数/预设层 | 手写成 Rust 结构 |
| `ptutil/VALS` | 3,671 | 参数索引表 | 生成 `const` 表 |
| `ptutil/PRELST` | 484 | 预设列表 | 换成 `.vxf` + 目录扫描 |
| `ptutil/Filt`、`SOS`、`PWAV`、`Qnt`、`include` | ~ | 滤波器设计、SOS、WAV、量化、头文件 | 按需移植 |
| `ptComSftDfx` | 2,202 | 软件 COM 桩 | 不移植（不需要） |
| `DfxDsp*.cpp`（dsp 根） | 2,024 | 公共 API | 手写成 `crates/dsp` 对外 API |

## 顺序

1. **Peq**（EQ 是所有预设的基础，且是纯定点 → 最容易做到 bit-exact）。
2. **Maximizer / Dly8**（动态与延迟线）。
3. **Aural / Wide / Lex**（空间类，误差容忍度稍高）。
4. **Play 链**（把上面几块按上游顺序串起来，整体对拍）。
5. 频谱（`dfxpSpectrum`）。

## 参考实现

`reference/dsp-cpp/` = 上游 `dsp/` 的固定副本（AGPL 头保留）。
`reference/wincompat.h` 提供：

- Windows 基础 typedef（`DWORD`/`HANDLE`/`wchar_t` 相关）；
- `MessageBoxA/W` → `fprintf(stderr, ...)`；
- POSIX 版 `File` 实现（替代 `ptutil/include/File.h` 的 Win32 文件函数）。

CMake 编出 `dfx-ref`：

```
dfx-ref --preset <file.fac> --input <in.wav> --output <out.wav> [--bps 16|24|32] [--nch N] [--srate N]
```

## golden 生成

- 素材：正弦扫频、粉噪、瞬态脉冲、满幅方波、静音、10 段 EQ 全开的音乐片段（各 ≤ 1 秒）。
- 每个用例：`(预设, 输入, 参数快照) → 输出 f32`。
- 存 `tests/golden/<module>/<case>.f32`（压缩）+ `manifest.json`（SHA-256、参数、上游 commit）。
- `cargo xtask parity`：先跑两次 `dfx-ref` 断言 bit-identical（钉死编译器差异），再跑 Rust
  实现逐样本比对。

## 判据

| 类别 | 判据 |
| --- | --- |
| 定点模块（Peq、Dly） | bit-exact；允许配置为 ≤ 1 LSB |
| 浮点化模块（Aural/Wide/Lex/Maximizer） | 残差 ≤ −120 dBFS |
| 整体链 | 同上有余量；不允许出现 NaN/Inf/削波伪影 |

失败处理：先定性是参考的 bug 还是移植的 bug，**禁止直接放宽阈值**（`AGENTS.md`）。

## Rust 侧形状

```rust
pub trait Stage {
    fn prepare(&mut self, fmt: SignalFormat);
    fn process(&mut self, io: &mut AudioBlock<'_>);
}
```

`AudioBlock` 是 `&mut [f32]` 的 planar 视图；所有状态预分配，`process` 零分配
（`assert_no_alloc` 断言）。上游 int16 定点在 Rust 内部统一 f32，对拍点放在模块边界。