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
## 进度：EQ（Peq / GraphicEq）已对拍通过

EQ 是第一个移植完成的模块，`crates/dsp/src/eq.rs` 与 C++ 参考在 36 组用例上
**逐样本 bit-identical**（残差 `-inf`）。方法固定下来，后续模块照此办理：

1. 参考侧加模块级入口：`dfx-ref --stage <name> --float ...`，只调那一块，不经过整链。
2. Rust 侧读同一份 WAV（先把夹具量化成它的实际输入），同参数处理，逐样本比对。
3. `cargo xtask stage-eq` 跑 36 组（6 种设置 × 4 种输入），门限 −120 dBFS，已接入 `cargo xtask ci`。

移植中踩到、且必须记住的上游细节：

- 5/10/15/20/31 段走**固定频率表**，不是指数间距。10 段是历史遗留网格
  62.5/115.734/214.311/396.85/734.867/1360.79/2519.84/4666.12/8640.48/16000 Hz
  （既有预设是按它做的），Q≈1.5993；只有其它段数才用 `20 Hz..20 kHz` 指数间距。
- Q 由 `(max/min)^(1/(n-1))` 得到：`Q = sqrt(r)/(r-1) * Q_multiplier`，下限 1.0。
- `realtype` 与 `biqdRealtype` **都是 float**（`codedefs.h:150`、`filt.h:24`），
  只有 `tan/sqrt/pow/atan2/asin` 走 double 再截断回 float。Rust 侧必须逐句复刻这个
  精度顺序（包括 `sqrt(2.0)` 先落 float、`1.0f/a0` 是 float 除法），否则残差停在
  −95…−115 dBFS，看得见但过不了门限。
- 段号是 **1 基**（C API），Rust 侧 0 基，测试驱动里要 +1。
- 参数解析用 `strcmp` 精确匹配：`--eq` 是 `--eq-band` 的前缀，`starts_with` 会吞参数。

### 增益级（master gain / balance / normalization）

EQ 的处理链不只有双二阶段，`sosProcessBuffer` 尾部还有一级增益与「归一化」：

- `rp_out[k] = out * master_gain * balance_left`（右声道同理），`master_gain = 10^(dB/20)`。
- `balance_db > 0` 压左声道（`balance_left = 10^(-dB/20)`），`< 0` 压右声道。
- normalization：只有当 `target_rms != 1.0` 且双声道时才跑。按本 buffer 的 RMS 求
  `target_gain = target_rms / current_rms`，钳在 `[0.01, 1.0]`（**只衰减，不提升**），
  再做单极平滑：`target_gain` 更大时 `alpha = 0.0005 + |diff|*0.001`（慢起音），
  更小时 `alpha = 1.0`（立刻释放），最后 **`alpha` 一律再与 0.5 取小**。
  所以第一个 buffer 只走一半，需要几个 buffer 才收敛。

这两个细节都容易写错：平滑上限 0.5 会让「一次就到位」的直觉失效；`10^(dB/20)` 必须用
`f32::powf`（等价 glibc `powf`，与参考逐位一致），用 f64 算再截断会留 1 ULP 残差
（−142 dBFS，虽然过门限但不再是 bit-exact）。

`cargo xtask stage-eq` 现在覆盖 17 种设置 × 4 种输入 + 3 个 20 秒长用例 = **71 组**，
全部 bit-identical。

### 音量均衡（volume leveling）

上游 `applyVolumeLeveling()` 是一套自适应 AGC，不是压限器。移植时最容易先入为主的两点：

- **它只抬不压**：`desired_gain` 的下限恒为 `max(quiet_gain_floor, 1.0)`，安静素材被抬高，
  响素材不会因为"太响"被压下去——只有峰值超过 `effective_ceiling` 时才按
  `ceiling / peak` 收一刀，而 `ceiling ≤ 1.0`。所以拿响素材测"增益应小于 1"会永远失败。
- **安静提升要等 10 秒**：`quiet_activation_score` 由「连续安静时长 - 10 s」再除以 2 s 斜坡
  得到，1 秒的测试音永远走不到 boost 分支。为此对拍单独喂一段 20 秒、0.02 幅度的 440 Hz
  弱信号（`render_quiet_long()`）。

其余结构（按 `SosProcess.cpp` 顺序照抄）：侧链 120 Hz 一阶高通算 RMS/峰值；三段一阶低通
（180/1200/4500 Hz）算 low/body/presence/air 能量并折算 `tonality_db`（±7 dB → −1..1 的
闷/亮分数，平滑 0.08）；headroom 分数（+1 顶到 ceiling，−1 余量充足）调制
`effective_target_rms` 与 `effective_ceiling`；6 点功率滑动平均 + 梯度预测（±0.15 钳位、
方向反或幅度不足 0.35 倍则判预测失败、退回平均值）；起音 `0.10`、释放按 gap 阈值在
`0.02/0.05` 间选并对闷/亮做 0.55–1.20 的缩放；单 buffer 跌幅不小于
`0.8912509381337456`（10^(−1 dB/20)）；输出逐样本线性插值增益、按 `effective_ceiling` 硬钳；
1 秒峰值桶滚成 30 秒窗口，用于「安静但有峰值」时缓慢抬高 `quiet_gain_floor`；
`headroom_score` 的时间常数 60 秒、alpha 钳在 0.0005–0.05。

`GraphicEqSetVolumeLeveling(db)` 的映射：`control = clamp(db, 0, 4)`，
`target_rms = control / 4 * 0.5`（`kVolumeLevelingMaxControlValue` / `MaxTargetRms`）。

### Maximizer

上游 `Maxi32.c` 是**自适应限幅器**：`level` 用单极点低通估输入功率，`sqrt(level)*gain_boost`
超过 `target_level` 就把 boost 收到 `target_level/sqrt_level`（下限 1.06），再把信号乘
`gain_boost * max_output` 写进 33 样本环形延迟，读出的旧样本按包络 `env` 归一化后送出。

移植时踩到的三个坑：

- **`level`/`a0`/`filt_gain` 在上游是 `double`，其余状态是 `float`**（`c_max.h` 里那段注释
  写着「Trying double versions to see if normalization problem goes away」）。按 float 写会
  在数万样本后整体漂移，残差只到 −102 dBFS。
- **系数要先落 float 再升回 double**：上游写 `s->a0 = (realtype)d_tmp;`（`realtype` =
  float），即 double 字段里装的是 float 量化的值。直接存 double 的 `d_tmp` 会让 a0 差
  1 ULP（0.99998691 vs 0.99998689），累积 48000 样本后电平估计差 5e-4，残差反而掉到
  −78 dBFS。这一条是本次花了最久的地方。
- **`max_abs` 只在包络更新里更新**，不在写延迟的路径上；斜坡模式（`ramp_count != 0`）与
  稳态模式（`env = env*release_time_beta + 1e-24`）的分支顺序必须照抄——先抬
  `env = max(env, |dly_out|)`，再判断新峰值，最后 `env += delta`。

`cargo xtask stage-maximizer` 覆盖 4 种设置（默认/target 0.5/target 0.2/wet-dry 0.5）
× 6 种输入（440 Hz、80 Hz、积分响正弦、极弱正弦、多音、噪声）= **24 组**，全部 bit-identical。

### Aural（ambience）

上游 `Auralp32.c` 是最小的一块效果：二阶高通取出高频分量 → 乘 `aural_drive` →
`sin()` 出奇次谐波、半波整流出偶次谐波 → 叠加回原信号 → `out*wet + dry*in`。

移植要点：

- **系数是 44.1 kHz 标定的固定值**（`gain=0.788950`、`a1=1.53285`、`a0=-0.622949`，
  默认 `drive=1.76993`、`odd=1.5`、`even=0.0`）。上游 init 不随采样率重算，DfxDsp 靠
  内部重采样到 44.1 kHz 来规避，所以这里也照抄固定值，不做频率重算。
- **`sin` 是 double**：`(realtype)sin(filtH)` 先按 double 算再截回 float；写成
  `f32::sin` 会留 1 ULP 级差异。
- 输入侧有 `+1e-30` 偏置（上游为了避免零输入时 CPU 负载变化），照抄。
- 单声道时上游把 `in2` 置 0 再走 wet/dry，右输出因此是 `dry*0`，不是 `wet*左`。

`cargo xtask stage-aural` 覆盖 6 种设置（默认/drive 0.5/drive 4.0/只开偶次/混合
wet-dry/纯 dry）× 4 种输入 = **24 组**，全部 bit-identical。

### Wide（surround）

上游 `Wide32.c` 的处理函数打的是 "Theremino V2.0.3 - SURROUND SIMPLIFIED AND
IMPROVED" 旗号：**init 里那套延迟线 / 色散参数（`dispersion_l/r`、`center_gain`、
`center_depth`、`a1/a0`）在这一版处理里完全没被用到**，实际算法只有中置/侧向分解：

```
mono = (in1 + in2) * 0.5
side = in - mono
out  = mono * (1 - 0.3*intensity) + side * (1 + 3.0*intensity)
```

移植要点：

- 两个增益在**循环外**用 double 算再落 float（`1 + 3.0 * intensity`、`1 - 0.3 *
  intensity`），逐样本只做 float 乘加；改成 f32 提前算会在 intensity=0.5 时差 1 ULP。
- 模块**无内部状态**，也不调 `kerWetDry`；`bypass_flag` 直接输出原始输入。
- 单声道分支：上游先把 `in2` 置 0（于是 `mono = in1*0.5`），再把 `out1/out2` 各乘 0.5。
- 参考侧要给 `dspsWideInit` 传一块 `DSPS_SOFT_MEM_WIDE_LENGTH` 大小的 memory 缓冲区：
  init 会把 `dly_start_l/r/mono` 指进去并清零，传 `nullptr` 直接 segfault（Wide 的处理
  虽然不用这些指针，但 init 会写）。

`cargo xtask stage-wide` 覆盖 5 种设置（默认/intensity 0/0.5/1.0/bypass）× 4 种输入
（双声道不同频率、双声道相同、多音、噪声）= **20 组**，全部 bit-identical。

### 链路真相：`ply0` 就是 Play32

DFX 只注册**一个** DSP 函数（`DFXP_DSP_FUNCTION_NAME = "ply0"`，见
`ptutil/dfxp/u_dfxp.h:72`），也就是 `ptechDsp/Play/Play32/Play32.c`。它内部按参数决定
是否依次调用 `dspsAuralProcess32` / `dspsLexReverbProcess32` / `dspsDly8Process32` /
`dspsMaximizerProcess32`。所以 Aural/Wide/Lex/Dly8 这些「独立模块」正是这条链的组成
部件，模块级对拍既是移植验证，也是后续拼 `Play` 链的积木。

参考实现的调试开关（环境变量，默认关）：

- `VOXFICERE_EQ_TRACE=1`：`sosProcessBuffer` 打印每段 `on/b0/b1/a2`。
- `VOXFICERE_DFX_TRACE=1`：`DfxDspPrivate::processAudio` 打印输出非零样本数。

### Lex（fidelity 的混响）

`ptechDsp/Lex/Lex32/Lex32.c`（699 行）是 Schroeder/Freeverb 血统的混响：前延迟 →
一阶带宽低通 → 4 段晶格全通 → 晶格衰减扩散 5 + 4 抽头延迟 → 阻尼 → 晶格 6 + D2 →
晶格 7 + D3 → 阻尼 → 晶格 8 + D4，最后 `*0.3` 再 `kerWetDry`。所有缓冲区在同一块
`master` 环形内存里，指针逐段前进、每段单独回绕。

移植要点（每一条都是踩出来的）：

- **延迟长度必须用 double 常量**。上游宏是 `(60.5/1000.0)` 这种 double 表达式，而
  `r_roomsize = roomsize * sample_rate` 是 float。若 Rust 侧先把常量存成 f32 再乘
  （`0.0605f32 * 48000 = 2903.99998`）会得到 2903，而上游是 2904（`0.0605 * 48000 =
  2904.0000000000005`）。一个样本的偏差就让整条网络错位——立体声残差从 `-inf`
  变成 −24 dBFS，且只有持续信号才看得出来。
- 晶格 5/7 的「长度」是 float、抽头是 `(int32_t)lat5_dly_len_l` 截断值；非调制
  分支不读插值后的第二个样本。
- `lat1`/`lat2` 两段共用 `lat1_coeff`，`lat3`/`lat4` 两段共用 `lat3_coeff`；
  `lat6`/`lat8` 的系数是 `lat6_coeff`（0.5），不是它们自己的名字。
- 晶格 5/7 与 D1/D3 里 `next_out` 的读写顺序（先取旧值、再读、最后写）不能重排；
  `lat4` 和 D2/D4 段按上游注释**不更新** `next_out`。
- 非立体声（`stereo_in_flag = 0`）在 `dutio.h` 里是 `in1 = in2 = 单声道样本`、
  输出 `(out1 + out2)` 写回**一个** float。用参考实现对比单声道必须喂 1 声道 WAV
  （harness 目前按立体声交错传缓冲，参考侧非立体声会改缓冲步进，属 harness 语义
  差异，因此 `stage-lex` 只对拍立体声；单声道语义由 `lex.rs` 的单元测试守住）。
- 房间大小改变会重建整块 layout，必须重算 `master` 长度并清零。

`cargo xtask stage-lex` 覆盖 5 种设置（默认/纯干声/小房间 0.5 衰减 0.7/大房间 1.5
衰减 0.8/明亮带宽 0.9 阻尼 0.1 前延迟 64）× 4 种输入 = **20 组**，全部 bit-identical。

### Dly8（延迟/梳状/乒乓积木）

`ptechDsp/Dly32/Dly832/dly8p32.c`（585 行）是 8 条延迟线：每条 `DSPS_SOFT_MEM_DELAY_LENGTH
/ 8 = 32768` 个样本，共用一块连续内存，写指针在每条线内循环。每个抽头读自己那条线里
`delay[j]` 个样本之前的值，把 `in + feedback[j] * 读到的值` 写回当前槽位；**先读后写**
不能颠倒。偶数抽头取左声道、奇数取右声道，输出是 `Σ (tap * gain[j]) * pan_l/r[j]`。

移植要点：

- **抽头延迟在参数区里是 `int32` 字，不是 float**。参考侧 harness 一开始用 `float*`
  写 `params[20 + j] = 2400.0f`，位模式变成 1159073792，`ptr0 - 那个值` 直接落到映射区
  之外 → 段错误。必须用 `int32_t *params_int` 写。
- **上游把指针短的比较写成了 `(int32_t)` 强转**（`#ifndef DSP_TARGET` 的 PC 分支）：
  `if ((int32_t)rp_MACRO < (int32_t)delay0_start) rp += line_len;`。32 位 DSP 上没事，
  64 位 Linux 上截断到低 32 位后回绕判断会失效，`ptr0` 靠前、延迟较大时读指针落在数组
  之前 → 段错误。`reference/compat` 里用脚本把这批强转全部改成 `(intptr_t)`（涉及
  `ptutil/include/kerdelay.h`、`ptechDsp/Dly8/Dly8p.c`、`ptechDsp/Dly32/Dly832/dly8p32.c`、
  `ptechDsp/Lex/Lex32/{Lex32.c,Lex32loc.c}`、`ptechDsp/Lex/Lex16/Lex16.c`），改完 Lex 的
  对拍仍然 bit-identical。
- 指针回绕在样本循环开头做一次（`if (ptr0 >= delay1_start) ptr0 = delay0_start;`），
  每条线的读指针回绕后还要检查是否越过下一条线的起点，越界就夹到本线起点。
- 延迟以**样本数**计，模块本身不随采样率重算；调用方（DFX 的 `dfxpComm`）负责把毫秒
  换算成样本。未定义 `DSPSOFT_32_BIT` 时 `dspsDly8Process` 走的是 16 位定点版本，我们
  不编它。

`cargo xtask stage-dly8` 覆盖 6 种设置（纯干声/单抽头 50 ms/带 0.5 反馈/乒乓左右分声像/
三抽头混合/干湿 0.6:0.4）× 4 种输入 = **24 组**，全部 bit-identical。

## Play 链（`ply0`）

DFX 在 DSP 里只注册**一个**处理函数 `ply0`（`reference/dsp-cpp/ptechDsp/Play/Play32/Play32.c`，
1208 行）。它不是"五个独立效果"，而是把积木串成一条固定顺序的链：

```
bypass_on → 人声消除（默认关） → Aural → Lex → Wide → bass biquad
          → headphone（Dly8） → Maximizer（永远执行）
```

子模块共享一块参数区，第 i 块地址 = `params + i * 2 * DSPS_MAX_NUM_PARAMS`，内存与状态
同理按 `DSPS_SOFT_MEM_<X>_LENGTH` / `DSPS_NUM_STATE_VARS` 递增；立体声标志写进每块参数区
的第 4 个字（`DSP_PLAY_STEREO_MODE_INDEX`）。

移植要点：

- **改 Lex 的 roomsize 之后必须重建布局**。`dspsPlayInit` 在初始化时按当时的 roomsize
  算好环形缓冲各段长度；在 `dspsPlayInit` 之后写 `roomsize/decay/lat6_coeff` 而不重算，
  Lex 立刻从 −inf 掉到 0.6…2.2 dBFS 残差。参考侧 harness 的 play 分支因此在写完参数后
  补一次 `dspsLexReverbInit(..., DSPS_RE_INIT_MEMORY, rate)`（与单独 `--stage lex` 的两步
  走法一致）。Rust 侧对应 `Lex::set_roomsize` 内部的 `rebuild()`。
- **交叉馈入是死代码**。整段在 `#ifdef PLY_DO_CROSS_FEED` 里，而这个宏在仓库里从未定义
  过（`grep -rn PLY_DO_CROSS_FEED` 只命中 `#ifdef` 本身）。所以实际构建的 headphone 路径
  **只有 Dly8**，`crates/dsp/src/play.rs` 用 `CROSS_FEED_ENABLED = false` 如实反映，
  `head_delay` 相关字段与 `CROSSFEED_GAIN = 0.707` 只作以后启用的预留。
- **Maximizer 永远执行**，UI 关闭 dynamic boost 时是把它的 `target_level` 设成单位增益
  语义，而不是跳过这一级。Rust 侧同样无条件调用。
- bass boost 是 Play 内的单段 biquad（不是子模块），注释说明它由
  `kerSosFiltDirectForm2TransPara` 改写而来，假定 `b1 == a1`，系数序 `b0, b1, b2, a2`：
  `out = w1 + b0*(in + 1e-30); w1 = (in-out)*b1 + w2; w2 = b2*in - a2*out;`。

效果值到参数的映射在 `dfxpComm.cpp`（M3 的引擎层要用）：fidelity → `AURAL_DRIVE`、
ambience → Lex 的 `decay/lat6_coeff/wet/dry`（roomsize 固定 64）、surround →
`DSP_WID_INTENSITY`、dynamic boost → `MAXIMIZE_GAIN_BOOST`、bass → 上面的 biquad，
中间还要过 `qntIToRCalc` 的 MIDI 0–100 量化表 —— 这层**尚未移植**，目前对拍是直接设内部
参数。

`cargo xtask stage-play` 覆盖 8 种链配置（全开/只 fidelity/只 ambience/只 surround/只 bass/
耳机/全关/bypass）× 4 种输入 = **32 组**，全部 bit-identical。

## 频谱（`ptutil/DspUtil/spectrum`）

上游的「频谱」不是 FFT，而是 **10 个固定系数的带通滤波器并联**（44.1 kHz 下用
`mkfilter -Bu -Bp` 设计出来的常量），每个滤波器吃相邻样本的差分，输出平方后做一阶平滑，
再用位移近似开方（`union { int tmp; float x; }`，误差 ≤6%）压成 0..1 的电平。
`crates/dsp/src/spectrum.rs` 逐位复刻了这条路径：`(1e-5)` 反下溢偏置、位技巧开方、
`band_buf` 环形延迟缓冲、96k/192k 按 2/4 抽取。

三个必须小心的点：

- **参数必须放在最后一次 `spectrumReset()` 之后设**。`spectrumProcess()` 在采样率变化时
  会 reset，`spectrumSetDelay()`/`spectrumSetSensitivity()` 内部也会 reset，而 reset 会把
  时间常数打回默认 10 秒。参考实现对拍入口的顺序是：0 样本空跑一次对齐采样率 → 设 delay →
  设 sensitivity → 显式 `spectrumReset()` → 设时间常数 → 才开始跑。
- **输入必须先归一化**。harness 的其它阶段都做了 `sample / 32768`，频谱分支一开始漏了，
  于是 0.3 幅度的正弦按 9830 的量级喂进去，10 个频段全被顶到 1.0 —— 对拍前一律
  `static_cast<float>(wav.samples[i]) * (1.0f / 32768.0f)`。
- **刷新是单次 `if` 不是 `while`**。上游用 `time_since_last_buffer_store >= refresh_rate_secs`
  判断一次就够（每块 256 帧 = 5.33 ms，而刷新周期 40 ms）。

`cargo xtask stage-spectrum` 覆盖 4 种参数（default / 时间常数 1 s / 灵敏度 0.5 / 延迟 20 ms）
× 6 种输入（sine-440、sine-80、multi、noise、quiet(1e-3)、tiny(1e-5)）= **24 组、每组 188 块**，
逐块逐段与参考完全一致（最大差 0.0）。

## 效果值映射（`dfxpComm` + `ptutil/Qnt`）

UI 的 0–10 旋钮到 DSP 参数是三层：

1. `qntRToIInit`（LINEAR + 128 级量化）把 0–10 换成 MIDI 0–127；
2. `qntIToRCalc` 查表把 MIDI 换成物理量，五张静态表在 `dfxpQnt.cpp:104` 初始化：

   | 表 | 响应 | 区间 |
   | --- | --- | --- |
   | fidelity | LINEAR | 0 .. `DSP_AURAL_DRIVE_MAX_VALUE × 0.8` |
   | ambience | EXP | 0.095 .. 0.95 |
   | dynamic_boost | MAXI_BOOST_DSP | 0 .. 30（dB，表内转线性） |
   | spaciousness | LINEAR | 0 .. 0.7 |
   | room_size | LINEAR | 0.5 .. 1.5 |

3. `dfxpComm.cpp` 的组合逻辑：fidelity → Aural drive；ambience → Lex 的
   decay/lat6/wet/dry（room size 硬编码成 MIDI 64）；surround → Wide intensity；
   dynamic boost → Maximizer gain boost（MIDI 先乘 0.7）。

### 三个必须小心的点

1. **`DSP_AURAL_DRIVE_MAX_VALUE` 要按上游的 double 算式算再截 float**：
   `(TAU/4.0 * 1.8 * 2.0 * 0.75) as f32`。字面量硬写会差 1 ULP，量化表随之差
   1 ULP（表现为 `fidelity @ midi 38` 起整段偏 1.19e-7）。
2. **EXP 表的 `factor` 是 `realtype`（float）**：先 `pow` 出 double 再截 float，
   之后逐项做 *float* 乘法。用 f64 连乘会让表尾偏 1 ULP。
3. **MAXI_BOOST_DSP 是分段步进**（0–6 dB 步 0.1、6–12 dB 步 0.2、12–30 dB 步
   0.5），填完会多出一个点，上游把它覆盖成末项，然后整表转线性 `10^(dB/20)`。

### 对拍

`cargo xtask stage-mapping`：参考侧 `dfx-ref --dump-qnt` 打印 5 张表共 640 项
（`%.9g`），Rust 用同参数重建后逐项比较，门限 1e-7。当前 640 项全部一致。

### bass boost 表（`qntIToBoostCutInit`）

`dfxpQnt.cpp:530` 的 `dfxp_InitDynamicQnts()` 建的是**参数均衡**（`FILT_BOOST_CUT`，
不是 shelf）：0–15 dB、中心 **90 Hz**、**Q = 2.5**，`boost_factor = 15/127`，逐档调
`filtCalcParametric`。

两个细节：

1. 生效的常量是 `c_play.h` 里**第三组**（0/15/90/2.5）；前两组（12 dB/100 Hz/1.5、
   15 dB/73.4 Hz/2.5）在注释里，已废弃。
2. **boost 为 0 的那一档不能走设计函数**：上游 `filtCalcParametric` 对 `boost == 0`
   直接写 `section_on_flag = FALSE; b0 = 1.0; b1 = b2 = a1 = a2 = 0.0`，注释说明
   「0 dB 设计出来的系数分子分母相消，但把 Q 一起压扁到 0.2，直接单位直通又会 boink」。
   Rust 侧照抄这个单位直通，否则 MIDI 0 的 b1/b2/a1/a2 会差 1.9 左右。

`cargo xtask stage-mapping` 顺带对拍 44.1 kHz 与 48 kHz 两张表：128 档 × 2 × 6 项
共 1536 项全部一致（`dfx-ref --dump-bass`）。

## Play 链的子模块 wet/dry 默认值（e2e 抓到的问题）

上游 `Play32.c` 在每次 `dspsXxxInit` 之后都会**覆盖**子模块自己的默认值：

| 子模块 | wet | dry |
| --- | --- | --- |
| Aural | 0.377953 | 0.622047 |
| Lex | 0.21 * 1.3 = 0.273 | 0.69 * 1.3 = 0.897 |
| Wide | （只设 `master_gain = 1.0`、`intensity = 0.354331`） | |
| Maximizer | 1.0 | 0.0 |

而 `Aural`/`Lex` 自己的 init 把 wet/dry 都设成 0。Rust 侧 `Play::new` 必须照抄上面这组覆盖值，
否则「Fidelity 一开就出声」会变成「一开就静音」——这个行为差异在 `stage-play` 对上抓不到
（harness 显式设置了子模块 wet/dry），只有 `cargo xtask e2e` 真跑链路才会暴露。
