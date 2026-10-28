// SPDX-License-Identifier: AGPL-3.0-or-later
//! 纯数据层：设置、预设、效果、EQ、设备。
//!
//! 这一层没有 IO、没有平台依赖、没有线程。它只回答两个问题：合法的状态长什么样，
//! 以及怎么判断一个值越界。取值范围全部来自上游 `DfxDsp.h` 的公共 API。

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// EQ 段数上限（上游 `setNumBands` 支持到 31 段）。
pub const MAX_EQ_BANDS: usize = 31;

/// 上游 UI 提供的 EQ 段数档位。
pub const EQ_BAND_COUNTS: [usize; 5] = [5, 10, 15, 20, 31];

/// 效果强度下限。
pub const EFFECT_MIN: f32 = 0.0;

/// 效果强度上限。
pub const EFFECT_MAX: f32 = 10.0;

/// master gain 的绝对值上限（dB）。
pub const MASTER_GAIN_LIMIT_DB: f32 = 20.0;

/// balance 的绝对值上限（dB）。
pub const BALANCE_LIMIT_DB: f32 = 20.0;

/// volume leveling 上限（dB）。
pub const VOLUME_LEVELING_MAX_DB: f32 = 4.0;

/// 单段 EQ 增益的绝对值上限（dB）。
pub const EQ_GAIN_LIMIT_DB: f32 = 12.0;

/// 上游默认 10 段 EQ 的中心频率。
pub const DEFAULT_BAND_FREQUENCIES: [f32; 10] = [
    62.5, 115.0, 250.0, 450.0, 630.0, 1250.0, 2700.0, 5300.0, 7500.0, 13000.0,
];

/// 五个效果，顺序与上游 `enum Effect` 一致。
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
    pub const ALL: [Effect; 5] = [
        Effect::Fidelity,
        Effect::Ambience,
        Effect::Surround,
        Effect::DynamicBoost,
        Effect::Bass,
    ];

    /// 命令通道里使用的名字。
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
    pub fn from_id(id: &str) -> Option<Effect> {
        Effect::ALL.into_iter().find(|effect| effect.id() == id)
    }
}

/// 音频格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalFormat {
    /// 位深。
    pub bits: u16,
    /// 声道数。
    pub channels: u16,
    /// 采样率（Hz）。
    pub sample_rate: u32,
}

impl SignalFormat {
    /// 上游允许的最大声道数（8 声道设备足够覆盖消费级硬件）。
    pub const MAX_CHANNELS: u16 = 8;

    /// 校验格式是否可用。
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
    /// 各段。
    pub bands: Vec<EqBand>,
}

impl Default for Eq {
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
    pub fn set(&mut self, effect: Effect, value: f32) {
        self.values[effect.index()] = value;
    }
}

/// 全部可变设置。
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
    #![allow(clippy::unwrap_used)]

    use super::*;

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

    #[test]
    fn defaults_are_valid() {
        assert!(Settings::default().validate().is_ok());
    }

    #[test]
    fn effect_ids_round_trip() {
        for effect in Effect::ALL {
            assert_eq!(Effect::from_id(effect.id()), Some(effect));
        }
        assert_eq!(Effect::from_id("nope"), None);
    }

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
