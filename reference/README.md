# reference/ — FxSound DSP 的离线参考实现

这里放的是**逐字复制**的上游源码，只为做 golden 对拍，不参与产品构建。
`cargo xtask parity` 会调用它生成“标准答案”，再和 Rust 侧的 `voxficere-dsp` 比对。

## 来源与许可证

| 目录 | 来源 | 许可证 |
| --- | --- | --- |
| `dsp-cpp/` | `fxsound-app/dsp/`（DFX 13 软 DSP 内核） | AGPL-3.0-or-later |
| `ptech-lib/` | `fxsound-app/audiopassthru/{src,include}` 里的 ptech 基础库（`dsp/` 依赖但该目录未自带） | AGPL-3.0-or-later |
| `compat/` | 本项目新写的 Windows 兼容层 | AGPL-3.0-or-later |
| `harness/` | 本项目新写的 `dfx-ref` 命令行壳 | AGPL-3.0-or-later |

## 构建

```sh
cd reference
cmake -S . -B build/cmake -DCMAKE_BUILD_TYPE=Release
cmake --build build/cmake -j
```

产物：`build/cmake/dfx-ref`。要求 `cmake`、`g++`（支持 C++14）、`python3`（生成大小写别名）。

编译定义与原始 `DfxDsp.vcxproj` 一致：`DSPSOFT_TARGET`、`PT_DSP_BUILD=PT_DSP_DFX`、`PT_NON_MFC`、`WIN32`。
`DSPSOFT_TARGET` 是关键：`ptechDsp/*.c` 只有在它存在时才走 PC 软 DSP 分支，
否则会引入仓库里根本不存在的 `dma32.h`。

## 用法

```sh
./build/cmake/dfx-ref --in sine.wav --out out.wav --preset Jazz.fac
./build/cmake/dfx-ref --in sine.wav --out out.wav --preset Jazz.fac --effect bass=8 --master-gain -3
```

参数见 `reference/harness/main.cpp`。输出格式固定为 48 kHz / 双声道 / 16-bit PCM（除非用 `--rate`、`--channels` 覆盖）。

## 相对上游的改动（逐条记录）

源码级改动只有五处，其余全部通过 `compat/` 兼容层吸收：

1. `dsp-cpp/DfxDspPrivate.cpp:31`：`#include "ptutil\dfxp\u_dfxp.h"` 改成 `#include "u_dfxp.h"`
   （反斜杠路径在 Linux 上无法解析）。
2. `dsp-cpp/DfxDspPrivate.cpp`（构造函数首部）：补 `preset_list_handle_ = NULL;`
   —— 上游没初始化这个成员，析构时 `if (preset_list_handle_ != NULL)` 会读到栈/堆垃圾；
   MSVC 下碰巧为零，Linux 上是未定义行为（实测崩在 `prelstFreeUp`）。
3. `ptech-lib/pstr/pstrWide.cpp`：原文件是 UTF-16LE + BOM（MSVC 习惯），转成 UTF-8。
   内容未改，只为让 g++ 能读。
4. 整个 `dsp-cpp` 与 `ptech-lib` 的 `long` 改成 `int32_t` / `unsigned long` 改成
   `uint32_t`（`compat/rewrite_long.py` 幂等重写，86 个文件）。Windows 的 `long` 是
   4 字节、Linux LP64 是 8 字节，DSP 代码里大量「把样本缓冲当 `long*` 解释」的写法
   在 Linux 上会把 float 两两并成 8 字节，实测产生 NaN。
5. 延迟/混响模块里「把指针截成 `(int32_t)` 再比较」的写法改成 `(intptr_t)`
   （`ptutil/include/kerdelay.h`、`ptechDsp/Dly8/Dly8p.c`、`ptechDsp/Dly32/Dly832/dly8p32.c`、
   `ptechDsp/Lex/Lex32/{Lex32.c,Lex32loc.c}`、`ptechDsp/Lex/Lex16/Lex16.c`）。上游这段
   只在 `#ifndef DSP_TARGET` 的 PC 分支编译，32 位 DSP 上截断无害；64 位 Linux 上传入
   指针后回绕判断失效，读指针会落到数组之前（实测 Dly8 段错误）。**比较的两侧必须一起
   改**：只改左边、右边仍是 `(int32_t)` 时，右边截断成 32 位再符号扩展，比较结果反而
   全错（Lex 残差会从 `-inf` 掉到 0 dB）。改完 Lex 的对拍仍然逐样本一致，24 组 golden
   指纹也完全不变。

## 兼容层说明（`compat/`）

- `windows.h`：Win32 类型与宏、`CreateFile*`/`ReadFile`/`WriteFile` 等用 `FILE*` 实现、
  `MessageBoxA/W` 打到 stderr、`GetFileTime`/`SetFileTime`、`QueryPerformance*`。
  宽字符 printf 的 `%s` 语义与 MSVC 相反（MSVC 里 `%s` 是 `wchar_t*`），
  这里先把格式串翻译成 glibc 语义再调用 `vswprintf`；同时用重载吸收上游混用的
  “带 size / 不带 size”两种 `swprintf` 写法。
- `crt_compat.h`：`_w*` 系列 CRT 函数、`SYSTEMTIME`/`FILETIME` 与时间转换、
  `MultiByteToWideChar`/`WideCharToMultiByte`（含结尾 NUL 的返回值语义）、`GUID`、
  宽字符数值转换、`FormatMessageW` 等。
- `wincompat_reg.c`：进程内内存注册表。上游把 EQ/效果设置持久化到注册表，
  参考实现只需要“写进去能读回来”，因此用键值表实现，读写语义与 Win32 一致。
- `wincompat.c`：`fgetws` 的替代实现。Windows 允许在同一个 `FILE*` 上混用
  `fgets()`（读 UTF-8 注释行）与 `fgetws()`（读其余行），glibc 不允许；
  这里按 UTF-8 解码逐行读取，避免流方向冲突导致的读取错位。
- `gen_casefix.py`：Windows 文件名大小写不敏感（`C_Play.h`、`Windows.h`、`prelst.h` 等），
  按源码里实际出现的 include 名字在 `build/casefix/` 建符号链接。

## 编译范围

上游 `DfxDsp.vcxproj` 的 94 个 `ClCompile` 记录在 `build/srcs.txt`，
另外补入 `ptutil/PWAV/PwavConvert.cpp`（`Comwave.cpp` 需要的 24-bit 转换），
不编 `Pwav.cpp`/`PwavIO.cpp`/`PwavUtil.cpp`（依赖 `waveOut`/`mmsystem`）。
`ptech-lib` 里 `operatingSystem.cpp`、`operatingSystemMouse.cpp`、`operatingSystemSounds.cpp`
不编译，`operatingSystemIsWow64()` 由 `harness/ptech_stub.cpp` 提供（恒为 `IS_FALSE`）。

## 已验证

- `Jazz.fac` + 48 kHz/2ch 440 Hz 正弦：`frames=48000 peak=0.996368 rms=0.033780 checksum=7c2f4fb948ab515b`
- 同一输入连续两次运行，输出文件逐字节相同（作为 golden 生成的前提）。

## 模块级入口与调试开关

`dfx-ref --stage eq` 只跑图形 EQ 那一块（`GraphicEqNew` → 设置频段 → `GraphicEqProcess`），
用于和 `crates/dsp/src/eq.rs` 做模块级对拍；配 `--float` 输出 32 位 float WAV，避免 16 位
量化把残差压在 −96 dBFS。

调试开关（都不影响正常构建）：

- `VOXFICERE_EQ_TRACE=1`：在 `sosProcessBuffer` 打印每段 `on/b0/b1/a2`；
  在 `GraphicEqSetBandBoostCut` 打印段号、增益与响应数组里的旧值。
- `VOXFICERE_DFX_TRACE=1`：在 `DfxDspPrivate::processAudio` 打印输出非零样本数。
