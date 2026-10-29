// SPDX-License-Identifier: AGPL-3.0-or-later
//! 纯数据层：设置、预设、效果、EQ、设备。
//!
//! 这一层没有 IO、没有平台依赖、没有线程。它只回答两个问题：合法的状态长什么样，
//! 以及怎么判断一个值越界。取值范围全部来自上游 `DfxDsp.h` 的公共 API。
//!
//! 分层位置是 L0（ADR-0007）：`format`、`dsp`、`engine` 都向下依赖它，它谁也不依赖。
//! 因此这里的校验必须能脱离运行时成立——不读文件、不查设备、不碰时钟，全是纯函数。
//!
//! 单位约定（engine、CLI、UI 共用同一套，跨层不做换算）：
//! - 增益一律 dB，`0.0` 表示不改变电平；
//! - 效果强度是 0–10 的连续刻度（上游内部用 0–100 的 MIDI 刻度，这里 ÷10，见 ADR-0022）；
//! - 频率、采样率一律 Hz；位深用 bit 数；声道数用声道总数。
//!
//! 校验只有这一份：引擎在每次改状态后整份调用 `validate()`，失败就整体回滚
//! （`Engine::update`）；`format` 在读配置文件/预设后调用它，失败就回落默认值。
//! UI 只按 `engine::limits()` 画滑块，不自己夹取范围，否则范围会不一致。

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// EQ 段数上限（上游 `setNumBands` 支持到 31 段）。
///
/// 它同时是 DSP 侧预分配状态的上限（ADR-0011：31 段 × 8 声道就地重建、零分配）。
/// 命令层真正的白名单是 [`EQ_BAND_COUNTS`]；这个常量只在 `dsp.set_num_bands` 里
/// 当第二道兜底，避免以后有人往档位表里加了超限值。
pub const MAX_EQ_BANDS: usize = 31;

/// 上游 UI 提供的 EQ 段数档位。
///
/// 只接受这五档，任意其它段数（例如 7、12）都会被 [`Eq::validate`] 拒绝：
/// DSP 的频段表是按这五档预先算好的（`crates/dsp/src/eq.rs` 的 `BAND_TABLES`），
/// 换成别的段数就没有对应的频率栅格与 Q 了。
pub const EQ_BAND_COUNTS: [usize; 5] = [5, 10, 15, 20, 31];

/// 效果强度下限。
///
/// `0.0` 表示该效果关闭，而不是「最小值」——五个效果独立开关，没有单独的布尔字段。
pub const EFFECT_MIN: f32 = 0.0;

/// 效果强度上限。
///
/// 上游内部用 0–100 的 MIDI 刻度，本工程除以 10 映射成 0–10（ADR-0022 的 `.fac`
/// 导入同样走这个换算）。`f32::NAN`/`INFINITY` 也会被 [`Effects::validate`] 拒掉。
pub const EFFECT_MAX: f32 = 10.0;

/// master gain 的绝对值上限（dB）。
///
/// 对称范围 `-20.0..=20.0`；UI 的 master 滑块也是这个量程。引擎收到超出范围的值
/// 返回 `ModelError::OutOfRange`（不会静默截断到边界）。
pub const MASTER_GAIN_LIMIT_DB: f32 = 20.0;

/// balance 的绝对值上限（dB）。
///
/// 对称范围 `-20.0..=20.0`。balance 是「左右声道的增益差」，不是 -1..1 的 pan：
/// DSP 侧正值压左声道、负值压右声道（`GraphicEq::set_balance_db`），模型沿用 dB 单位。
pub const BALANCE_LIMIT_DB: f32 = 20.0;

/// volume leveling 上限（dB）。
///
/// 注意：字段名里的 `_db` 是沿用上游叫法的历史命名，实际是 0–4 的**无量纲档位**：
/// 0 = 关闭，4 = 最强。DSP 把它线性映射成目标 RMS（`GraphicEq::set_volume_leveling`），
/// 所以这里只有正半轴，没有 ±。
pub const VOLUME_LEVELING_MAX_DB: f32 = 4.0;

/// 单段 EQ 增益的绝对值上限（dB）。
///
/// 12 dB 是 UI 的滑块量程（见 `ui-egui` 的均衡器面板）。DSP 内部按上游
/// `GRAPHIC_EQ_DEFAULT_MAX_BOOST_OR_CUT` 允许到 ±20 dB（`dsp::eq::MAX_BOOST_CUT_DB`），
/// 但那只是算法的安全夹取；命令通道的值先经过本模型，超过 ±12 直接报错。
pub const EQ_GAIN_LIMIT_DB: f32 = 12.0;

/// 上游默认 10 段 EQ 的中心频率。
///
/// [`Eq::default`] 用它构造初始段位。运行时以这张表为准：DSP 收到 `NumBands` 后
/// 会先按自己的频段表重建，随后引擎把 `sync_commands` 里的每条 `EqBand`（带本表
/// 频率）推过去，等于把频率写回模型里的值。
///
/// 这些是取整过的历史网格，不要「顺手」改成 10 段标准频点（62.5/115.7/214.3/…）：
/// 模型值与 DSP 表不完全相同是既有事实，改它会改变开箱与预设载入后的实际频点。
pub const DEFAULT_BAND_FREQUENCIES: [f32; 10] = [
    62.5, 115.0, 250.0, 450.0, 630.0, 1250.0, 2700.0, 5300.0, 7500.0, 13000.0,
];

/// 五个效果，顺序与上游 `enum Effect` 一致。
///
/// 这个顺序同时是：
/// - `Effects::values` 数组的下标（[`Effect::index`]）；
/// - DSP `DspCommand::EffectValue { effect, .. }` 里的 `effect` 编号；
/// - `app.status` 里 `effects` 对象的字段名（[`Effect::id`]）。
///
/// 注意：**`.fac` 的 `Main 0..5` 顺序与这里不同**（Fidelity / Surround / 保留 /
/// Ambience / DynamicBoost / Bass，见 `format::fac`），两者之间的换算是 `format`
/// 的事，模型层不掺和，所以不要把 `index()` 当成 `.fac` 槽位号。
///
/// `serde(rename_all = "snake_case")` 让配置文件里的效果名与 [`Effect::id`] 完全一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// 上游的 Fidelity / Clarity。
    Fidelity,
    /// 环境声。
    Ambience,
    /// 环绕。
    Surround,
    /// 动态提升。
    DynamicBoost,
    /// 低音。
    Bass,
}

impl Effect {
    /// 全部效果，隐式给出 0..5 的索引顺序。
    ///
    /// 遍历它而不是 `0..5`，是为了让「新增一个效果」时编译器能提醒补全 [`Effect::id`]
    /// 与 [`Effect::index`] 两个 match。
    pub const ALL: [Effect; 5] = [
        Effect::Fidelity,
        Effect::Ambience,
        Effect::Surround,
        Effect::DynamicBoost,
        Effect::Bass,
    ];

    /// 命令通道里使用的名字。
    ///
    /// 即 `dsp.set_effect` 的 `effect` 字段、`app.status` 里 `effects` 的键名。大小写
    /// 敏感、全小写下划线风格；`dynamic_boost` 中间的下划线不能省。
    pub const fn id(self) -> &'static str {
        match self {
            Effect::Fidelity => "fidelity",
            Effect::Ambience => "ambience",
            Effect::Surround => "surround",
            Effect::DynamicBoost => "dynamic_boost",
            Effect::Bass => "bass",
        }
    }

    /// 索引（0..5），与上游 `enum Effect` 对齐。
    ///
    /// 用于索引 [`Effects::values`] 与填充 `DspCommand::EffectValue`。别拿它当 `.fac`
    /// 的 `Main` 槽位号（顺序不同，见枚举文档）。
    pub const fn index(self) -> usize {
        match self {
            Effect::Fidelity => 0,
            Effect::Ambience => 1,
            Effect::Surround => 2,
            Effect::DynamicBoost => 3,
            Effect::Bass => 4,
        }
    }

    /// 从命令通道里的名字解析。
    ///
    /// 大小写敏感；认不出来返回 `None`，由引擎翻译成 `CommandError::UnknownEffect`
    /// （与「命令 id 不认识」的 `unknown_command` 区分开）。
    pub fn from_id(id: &str) -> Option<Effect> {
        Effect::ALL.into_iter().find(|effect| effect.id() == id)
    }
}

/// 音频格式。
///
/// 描述一条流的位深 / 声道数 / 采样率。当前除本 crate 的测试外还没有调用方：音频图
/// 内部协商的是 PipeWire 的 f32（ADR-0010），这个类型留给将来的格式协商与文件导出。
/// `#[serde(deny_unknown_fields)]` 与其它结构一致：多字段视为损坏而不是静默忽略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalFormat {
    /// 位深（bit 数）。允许 16 / 24 / 32 / 64；64 表示浮点，不是 64 位整数。
    pub bits: u16,
    /// 声道数。允许 1..=8（见 [`SignalFormat::MAX_CHANNELS`]）。
    pub channels: u16,
    /// 采样率（Hz）。允许 8000..=384000，覆盖电话到 DXD 的常见档位。
    pub sample_rate: u32,
}

impl SignalFormat {
    /// 上游允许的最大声道数（8 声道设备足够覆盖消费级硬件）。
    ///
    /// 与 `dsp::eq::MAX_CHANNELS` 同值：DSP 按这个上限预分配每段的声道状态
    /// （ADR-0011），超过它的格式进不了音频图，所以在模型层就挡掉。
    pub const MAX_CHANNELS: u16 = 8;

    /// 校验格式是否可用。
    ///
    /// 边界（与测试一一对应）：
    /// - 位深只认 `16 | 24 | 32 | 64`，8 bit 之类直接 `UnsupportedBits`；
    /// - 声道数 `0` 或 `> 8` → `UnsupportedChannels`；
    /// - 采样率闭区间 `8000..=384_000`，越界 → `UnsupportedSampleRate`。
    ///
    /// 成功时原样返回 `self`，方便链式写 `format.validate()?`。
    pub fn validate(self) -> Result<Self, ModelError> {
        if !matches!(self.bits, 16 | 24 | 32) && self.bits != 64 {
            return Err(ModelError::UnsupportedBits(self.bits));
        }
        if self.channels == 0 || self.channels > Self::MAX_CHANNELS {
            return Err(ModelError::UnsupportedChannels(self.channels));
        }
        if !(8000..=384_000).contains(&self.sample_rate) {
            return Err(ModelError::UnsupportedSampleRate(self.sample_rate));
        }
        Ok(self)
    }
}

/// 单段 EQ。
///
/// 「频率 + 增益」是最小可持久化单位：`dsp.set_eq_band` 可以只改频率、只改增益，
/// 也可以两个一起改（两个字段都是 `Option`），但落盘后总是完整的一段。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EqBand {
    /// 中心频率（Hz）。
    pub frequency_hz: f32,
    /// 增益（dB），范围 ±12。
    pub gain_db: f32,
}

impl EqBand {
    /// 校验频率与增益。
    ///
    /// - 频率闭区间 `10.0..=24_000.0` Hz（低于 10 Hz 没有听感意义，高于 24 kHz
    ///   超出常见采样率的奈奎斯特频率）；
    /// - 增益绝对值 `<= 12.0` dB 且必须是有限值（`NaN` 的 `abs()` 比较恒为 false，
    ///   所以必须显式用 `is_finite` 挡住）。
    ///
    /// 失败返回 `OutOfRange`，`field` 写的是持久化路径风格的名字，方便客户端定位。
    pub fn validate(self) -> Result<Self, ModelError> {
        if !(10.0..=24_000.0).contains(&self.frequency_hz) {
            return Err(ModelError::OutOfRange {
                field: "eq_band.frequency_hz",
                min: 10.0,
                max: 24_000.0,
                got: self.frequency_hz,
            });
        }
        if self.gain_db.abs() > EQ_GAIN_LIMIT_DB || !self.gain_db.is_finite() {
            return Err(ModelError::OutOfRange {
                field: "eq_band.gain_db",
                min: -EQ_GAIN_LIMIT_DB,
                max: EQ_GAIN_LIMIT_DB,
                got: self.gain_db,
            });
        }
        Ok(self)
    }
}

/// EQ 状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eq {
    /// 是否启用。
    pub on: bool,
    /// 各段。段数必须落在 [`EQ_BAND_COUNTS`] 里，顺序即从低到高。
    pub bands: Vec<EqBand>,
}

impl Default for Eq {
    /// 算法默认值：EQ 开启、10 段、每段 0 dB（平直）。
    ///
    /// 注意这不是产品默认——`Settings::factory()` 会在 10 段的基础上把 `on` 改成
    /// `false`（开箱 EQ 关，对齐 FxSound 首次启动，ADR-0029）。这里保持「开启」是
    /// 因为数学上 EQ 的中性状态就是开着但增益全 0。
    fn default() -> Self {
        Self {
            on: true,
            bands: DEFAULT_BAND_FREQUENCIES
                .into_iter()
                .map(|frequency_hz| EqBand {
                    frequency_hz,
                    gain_db: 0.0,
                })
                .collect(),
        }
    }
}

impl Eq {
    /// 校验段数与每段取值。
    ///
    /// 段数先查 [`EQ_BAND_COUNTS`]（不在此列直接 `InvalidBandCount`），再逐段调用
    /// [`EqBand::validate`]。顺序很重要：段数不对时即便每段都合法也必须拒绝，因为
    /// DSP 没有对应的频段表。
    pub fn validate(&self) -> Result<(), ModelError> {
        if !EQ_BAND_COUNTS.contains(&self.bands.len()) {
            return Err(ModelError::InvalidBandCount(self.bands.len()));
        }
        for band in &self.bands {
            band.validate()?;
        }
        Ok(())
    }
}

/// 五个效果的值，索引与 [`Effect::index`] 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Effects {
    /// 0..=10
    pub values: [f32; 5],
}

impl Default for Effects {
    /// 算法默认值：全 0（五个效果都关闭）。
    ///
    /// 与 `Settings::factory()` 的 Fidelity 5.0 不冲突：那是产品出厂预设，
    /// 这是 DSP 的数学中性值（ADR-0029 的「两个默认值分工」）。
    fn default() -> Self {
        Self { values: [0.0; 5] }
    }
}

impl Effects {
    /// 读取某个效果。
    pub fn get(&self, effect: Effect) -> f32 {
        self.values[effect.index()]
    }

    /// 写入某个效果（调用方需先用 [`Settings::validate`] 校验范围）。
    ///
    /// 这里刻意不做范围检查：DSP 线程只读快照，写入方（引擎）统一在 `update()` 里
    /// 整份校验，重复检查只会让「范围真相」出现两份。
    pub fn set(&mut self, effect: Effect, value: f32) {
        self.values[effect.index()] = value;
    }
}

/// 全部可变设置。
///
/// 这些字段就是「用户意图」的全部内容（ADR-0027）：每个字段都会翻译成一条 DSP 命令
/// （`Engine::sync_commands`），运行状态（上次接管的默认 sink、pid、统计）不在其中。
/// 配置文件 `config.toml` 的 `settings` 段与本结构一一对应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// 文件 schema 版本。
    pub schema: u32,
    /// 总开关；关闭即直通（这是直通的官方定义，不另开 `--passthrough`）。
    pub power: bool,
    /// 五个效果。
    pub effects: Effects,
    /// EQ。
    pub eq: Eq,
    /// master gain（dB），±20。
    pub master_gain_db: f32,
    /// balance（dB），±20。
    pub balance_db: f32,
    /// volume leveling（dB），0..=4。
    pub volume_leveling_db: f32,
    /// 选定的真实 sink（`node.name`），`None` 表示跟随系统默认。
    pub output_device: Option<String>,
}

/// 当前 schema 版本。
///
/// `config.toml` / `.vxf` 读盘时比对它：不认识的版本按「配置损坏」处理、回落默认值
/// （ADR-0027），而不是猜测字段含义。升级格式时必须同时给出迁移路径。
pub const SCHEMA: u32 = 1;

impl Default for Settings {
    /// 开箱默认值（= [`Settings::factory`]）。
    fn default() -> Self {
        Self::factory()
    }
}

impl Settings {
    /// 开箱默认值：与 FxSound 首次启动后界面显示的参数一致。
    ///
    /// 上游把默认预设存在 `General.fac` 里，而那个文件不在开源仓库（安装包才带），
    /// 所以这里按界面可见值复刻：**Fidelity 5.0（上游刻度是 0–100 的 MIDI 50），
    /// 其余四个效果 0.0**，EQ 关、主增益/平衡/音量均衡都是 0 dB、处理开启。
    /// 见 `docs/decisions.md` 的 ADR-0029。
    ///
    /// 注意 `power: true`：开箱即开始处理（不是直通）；直通是预设 `Default`
    /// 的语义（ADR-0033），不是默认状态。
    pub fn factory() -> Self {
        let mut effects = Effects::default();
        effects.set(Effect::Fidelity, 5.0);
        let eq = Eq {
            on: false,
            ..Eq::default()
        };
        Self {
            schema: SCHEMA,
            power: true,
            effects,
            eq,
            master_gain_db: 0.0,
            balance_db: 0.0,
            volume_leveling_db: 0.0,
            output_device: None,
        }
    }

    /// 校验全部取值。
    ///
    /// 规则汇总（单位见各常量）：
    /// - 五个效果：每个都在 `0.0..=10.0` 且有限；
    /// - EQ：段数 ∈ {5, 10, 15, 20, 31}，每段频率 `10..=24000` Hz、
    ///   增益绝对值 `<= 12` dB 且有限；
    /// - master gain / balance：绝对值 `<= 20` dB 且有限；
    /// - volume leveling：`0.0..=4.0` 且有限（只有正半轴）。
    ///
    /// 任何一条不满足都返回第一个错误（`ModelError` 带字段名与期望范围），由引擎包成
    /// `CommandError::Rejected`。这里不修改 `self`——想改值请用引擎的
    /// `update()`（克隆 → 改 → 校验 → 提交）。
    pub fn validate(&self) -> Result<(), ModelError> {
        self.effects.validate()?;
        self.eq.validate()?;
        check_range("master_gain_db", self.master_gain_db, MASTER_GAIN_LIMIT_DB)?;
        check_range("balance_db", self.balance_db, BALANCE_LIMIT_DB)?;
        if !(0.0..=VOLUME_LEVELING_MAX_DB).contains(&self.volume_leveling_db)
            || !self.volume_leveling_db.is_finite()
        {
            return Err(ModelError::OutOfRange {
                field: "volume_leveling_db",
                min: 0.0,
                max: VOLUME_LEVELING_MAX_DB,
                got: self.volume_leveling_db,
            });
        }
        Ok(())
    }
}

impl Effects {
    /// 校验五个效果值。
    ///
    /// 与 [`check_range`] 分开写是因为错误信息要落到字段 `effect`（不带具体效果名），
    /// 且上下界不对称来源：这里直接引用 [`EFFECT_MIN`]/[`EFFECT_MAX`]。
    fn validate(&self) -> Result<(), ModelError> {
        for effect in Effect::ALL {
            let value = self.get(effect);
            if !(EFFECT_MIN..=EFFECT_MAX).contains(&value) || !value.is_finite() {
                return Err(ModelError::OutOfRange {
                    field: "effect",
                    min: EFFECT_MIN,
                    max: EFFECT_MAX,
                    got: value,
                });
            }
        }
        Ok(())
    }
}

/// 对称区间校验：`-limit..=limit` 且必须是有限值。
///
/// 单独抽出来是为了让 master gain 与 balance 共用一条规则，避免两处各写一遍边界
/// （历史上就是因为范围写了两次，改成一边后另一边忘了改）。
fn check_range(field: &'static str, value: f32, limit: f32) -> Result<(), ModelError> {
    if value.abs() > limit || !value.is_finite() {
        return Err(ModelError::OutOfRange {
            field,
            min: -limit,
            max: limit,
            got: value,
        });
    }
    Ok(())
}

/// 数据校验错误。
///
/// 带 `field` 和上下界的错误消息是给人和脚本看的：命令通道把它包进
/// `CommandError::Rejected`，CLI 直接打印，客户端不需要解析字符串就能拿到错误码。
#[derive(Debug, Error, PartialEq)]
pub enum ModelError {
    /// 数值超出允许范围。
    #[error("{field} 超出范围 [{min}, {max}]，收到 {got}")]
    OutOfRange {
        /// 字段名。
        field: &'static str,
        /// 下限。
        min: f32,
        /// 上限。
        max: f32,
        /// 实际值。
        got: f32,
    },
    /// EQ 段数不是上游支持的档位。
    #[error("EQ 段数 {0} 不受支持，只允许 5/10/15/20/31")]
    InvalidBandCount(usize),
    /// 位深不受支持。
    #[error("不支持的位深 {0}")]
    UnsupportedBits(u16),
    /// 声道数不受支持。
    #[error("不支持的声道数 {0}，允许 1..=8")]
    UnsupportedChannels(u16),
    /// 采样率不受支持。
    #[error("不支持的采样率 {0}")]
    UnsupportedSampleRate(u32),
}

#[cfg(test)]
mod tests {
    // 测试里允许 unwrap：失败就是测试失败，不需要 `Result` 传播。
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// 守住「开箱 = ADR-0029」：Fidelity 5.0、其余四个 0、EQ 关、处理开。
    /// 这个测试是产品默认值的唯一回归点，改默认值必须先改 ADR。
    #[test]
    fn default_settings_are_the_factory_preset() {
        let settings = Settings::default();
        assert_eq!(settings.effects.get(Effect::Fidelity), 5.0);
        for effect in [
            Effect::Ambience,
            Effect::Surround,
            Effect::DynamicBoost,
            Effect::Bass,
        ] {
            assert_eq!(settings.effects.get(effect), 0.0);
        }
        assert!(settings.power);
        assert!(!settings.eq.on, "开箱 EQ 是关的（与 FxSound 一致）");
        assert_eq!(settings.master_gain_db, 0.0);
    }

    /// 出厂预设必须能通过自己的校验：`Settings::default()` 不能是「非法值」。
    /// 否则 `Engine::with_settings` 启动就会拒绝配置。
    #[test]
    fn defaults_are_valid() {
        assert!(Settings::default().validate().is_ok());
    }

    /// 命令名与枚举双射：`id()` 写出去的名字必须能被 `from_id()` 认回来，
    /// 且未知名字返回 `None`（而不是回落到某个默认效果）。
    #[test]
    fn effect_ids_round_trip() {
        for effect in Effect::ALL {
            assert_eq!(Effect::from_id(effect.id()), Some(effect));
        }
        assert_eq!(Effect::from_id("nope"), None);
    }

    /// 效果值边界：11.0 越界、NaN 也越界、6.5 合法。
    /// 重点守 NaN 分支——只写 `!(0..=10).contains()` 在 Rust 里其实也能挡住 NaN
    /// （比较恒 false），但 `is_finite` 是显式契约，删掉它这个测试仍然要绿。
    #[test]
    fn effect_values_are_bounded() {
        let mut settings = Settings::default();
        settings.effects.set(Effect::Bass, 11.0);
        assert!(settings.validate().is_err());
        settings.effects.set(Effect::Bass, f32::NAN);
        assert!(settings.validate().is_err());
        settings.effects.set(Effect::Bass, 6.5);
        assert!(settings.validate().is_ok());
    }

    /// 段数白名单：7 段被拒绝，且错误里带具体段数（不是笼统的「非法」）。
    #[test]
    fn band_counts_are_restricted() {
        let mut settings = Settings::default();
        settings.eq.bands.truncate(7);
        assert_eq!(
            settings.validate(),
            Err(ModelError::InvalidBandCount(7)),
            "7 段不在 5/10/15/20/31 里"
        );
    }

    /// `SignalFormat::validate` 的三条边界各打一发：合法的 32/2/48k，
    /// 8 bit 与 9 声道分别报对应错误。采样率边界由实现里的闭区间保证。
    #[test]
    fn signal_format_validation() {
        let ok = SignalFormat {
            bits: 32,
            channels: 2,
            sample_rate: 48_000,
        };
        assert!(ok.validate().is_ok());
        assert_eq!(
            SignalFormat { bits: 8, ..ok }.validate(),
            Err(ModelError::UnsupportedBits(8))
        );
        assert_eq!(
            SignalFormat { channels: 9, ..ok }.validate(),
            Err(ModelError::UnsupportedChannels(9))
        );
    }
}
