// SPDX-License-Identifier: AGPL-3.0-or-later
//! UI 的状态镜像与命令构造。
//!
//! 这里不碰 socket、不碰 DSP：只把 `app.status` 的 JSON 解析成快照，把用户操作变成
//! `(命令 id, 参数)` 二元组。`crate::app` 负责把二元组交给控制通道，测试只测这一层。

use serde_json::{Value, json};
use voxficere_model::Effect;

/// 引擎状态快照（`app.status` 的子集，够画一屏）。
#[derive(Debug, Clone, PartialEq)]
pub struct EngineSnapshot {
    /// 总开关。
    pub power: bool,
    /// 五个效果的 0–10 值。
    pub effects: [f32; 5],
    /// master gain（dB）。
    pub master_gain_db: f32,
    /// balance（dB）。
    pub balance_db: f32,
    /// volume leveling（dB，0–4）。
    pub volume_leveling_db: f32,
    /// EQ 总开关。
    pub eq_on: bool,
    /// 各段（频率, 增益 dB）。
    pub bands: Vec<(f32, f32)>,
    /// 当前输出设备（`None` = 跟随系统默认）。
    pub output_device: Option<String>,
    /// 引擎记住的界面语言标签（`None` = 跟随系统）。
    pub ui_language: Option<String>,
    /// 是否已设置开机自启（以自启文件存在为准）。
    pub autostart: bool,
    /// 状态修订号，用来判断是否需要重画。
    pub revision: u64,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            power: true,
            effects: [0.0; 5],
            master_gain_db: 0.0,
            balance_db: 0.0,
            volume_leveling_db: 0.0,
            eq_on: true,
            bands: Vec::new(),
            output_device: None,
            ui_language: None,
            autostart: false,
            revision: 0,
        }
    }
}

impl EngineSnapshot {
    /// 从 `app.status` 的 `result` 解析；缺字段时用默认值，不 panic。
    pub fn from_status(result: &Value) -> Option<Self> {
        let object = result.as_object()?;
        let mut snapshot = Self {
            power: object.get("power").and_then(Value::as_bool).unwrap_or(true),
            master_gain_db: number(object.get("master_gain_db")).unwrap_or(0.0),
            balance_db: number(object.get("balance_db")).unwrap_or(0.0),
            volume_leveling_db: number(object.get("volume_leveling_db")).unwrap_or(0.0),
            eq_on: object.get("eq_on").and_then(Value::as_bool).unwrap_or(true),
            output_device: object
                .get("output_device")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ui_language: object
                .get("ui_language")
                .and_then(Value::as_str)
                .map(str::to_owned),
            autostart: object
                .get("autostart")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            revision: object.get("revision").and_then(Value::as_u64).unwrap_or(0),
            ..Self::default()
        };

        if let Some(effects) = object.get("effects").and_then(Value::as_object) {
            for effect in Effect::ALL {
                if let Some(value) = number(effects.get(effect.id())) {
                    snapshot.effects[effect.index()] = value;
                }
            }
        }
        if let Some(bands) = object.get("bands").and_then(Value::as_array) {
            snapshot.bands = bands
                .iter()
                .filter_map(|band| {
                    let frequency = number(band.get("frequency_hz"))?;
                    let gain = number(band.get("gain_db"))?;
                    Some((frequency, gain))
                })
                .collect();
        }
        Some(snapshot)
    }
}

fn number(value: Option<&Value>) -> Option<f32> {
    value.and_then(Value::as_f64).map(|value| value as f32)
}

/// 一条要发给引擎的命令。
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    /// 命令 id，例如 `dsp.set_effect`。
    pub id: String,
    /// 参数。
    pub params: Value,
}

impl Command {
    /// 构造命令。
    pub fn new(id: impl Into<String>, params: Value) -> Self {
        Self {
            id: id.into(),
            params,
        }
    }
}

/// 总开关。
pub fn set_power(on: bool) -> Command {
    Command::new("dsp.set_power", json!({ "power": on }))
}

/// 某个效果的 0–10 值。
pub fn set_effect(effect: Effect, value: f32) -> Command {
    Command::new(
        "dsp.set_effect",
        json!({ "effect": effect.id(), "value": value }),
    )
}

/// master gain（dB）。
pub fn set_master_gain(db: f32) -> Command {
    Command::new("dsp.set_master_gain", json!({ "db": db }))
}

/// balance（dB）。
pub fn set_balance(db: f32) -> Command {
    Command::new("dsp.set_balance", json!({ "db": db }))
}

/// volume leveling（0–4）。
pub fn set_leveling(db: f32) -> Command {
    Command::new("dsp.set_leveling", json!({ "db": db }))
}

/// EQ 总开关。
pub fn set_eq_on(on: bool) -> Command {
    Command::new("dsp.set_eq", json!({ "on": on }))
}

/// 单段频率与增益。
pub fn set_eq_band(index: usize, frequency_hz: f32, gain_db: f32) -> Command {
    Command::new(
        "dsp.set_eq_band",
        json!({ "index": index, "frequency_hz": frequency_hz, "gain_db": gain_db }),
    )
}

/// 保存当前设置为预设。
pub fn save_preset(name: &str) -> Command {
    Command::new("preset.save", json!({ "name": name }))
}

/// 载入预设。
pub fn load_preset(name: &str) -> Command {
    Command::new("preset.load", json!({ "name": name }))
}

/// 列预设。
pub fn list_presets() -> Command {
    Command::new("preset.list", Value::Null)
}

/// 读状态。
/// 记住界面语言（引擎写进 config.toml 的 `[ui] language`）。
pub fn set_language(tag: &str) -> Command {
    Command {
        id: "ui.set_language".to_owned(),
        params: serde_json::json!({ "language": tag }),
    }
}

/// 开关开机自启。
pub fn set_autostart(enabled: bool) -> Command {
    Command::new("app.autostart", serde_json::json!({ "enabled": enabled }))
}

pub fn status() -> Command {
    Command::new("app.status", Value::Null)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn parses_a_status_result() {
        let result = json!({
            "power": false,
            "revision": 7,
            "master_gain_db": 3.0,
            "balance_db": -1.5,
            "volume_leveling_db": 2.0,
            "eq_on": true,
            "output_device": "null-sink",
            "effects": { "fidelity": 5.0, "ambience": 2.0, "bass": 6.0 },
            "bands": [{ "frequency_hz": 62.5, "gain_db": 3.0 }],
            "autostart": true,
            "ui_language": "zh_CN",
        });
        let snapshot = EngineSnapshot::from_status(&result).expect("能解析");
        assert!(!snapshot.power);
        assert_eq!(snapshot.revision, 7);
        assert_eq!(snapshot.master_gain_db, 3.0);
        assert_eq!(snapshot.balance_db, -1.5);
        assert_eq!(snapshot.volume_leveling_db, 2.0);
        assert_eq!(snapshot.output_device.as_deref(), Some("null-sink"));
        assert_eq!(snapshot.effects[Effect::Fidelity.index()], 5.0);
        assert_eq!(snapshot.effects[Effect::Bass.index()], 6.0);
        assert_eq!(snapshot.effects[Effect::Surround.index()], 0.0);
        assert_eq!(snapshot.bands, vec![(62.5, 3.0)]);
        assert!(snapshot.autostart);
        assert_eq!(snapshot.ui_language.as_deref(), Some("zh_CN"));
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let snapshot = EngineSnapshot::from_status(&json!({ "power": true })).expect("能解析");
        assert!(snapshot.power);
        assert_eq!(snapshot.master_gain_db, 0.0);
        assert!(snapshot.bands.is_empty());
        assert!(!snapshot.autostart, "未知字段时自启按关闭处理");
        assert!(EngineSnapshot::from_status(&json!(null)).is_none());
    }

    #[test]
    fn commands_carry_the_expected_payload() {
        assert_eq!(set_autostart(true).id, "app.autostart");
        assert_eq!(set_autostart(false).params, json!({ "enabled": false }));
        assert_eq!(set_power(true).id, "dsp.set_power");
        assert_eq!(set_power(false).params, json!({ "power": false }));
        assert_eq!(
            set_effect(Effect::Bass, 6.5).params,
            json!({ "effect": "bass", "value": 6.5 })
        );
        assert_eq!(set_master_gain(3.0).params, json!({ "db": 3.0 }));
        assert_eq!(set_balance(-2.0).params, json!({ "db": -2.0 }));
        assert_eq!(set_leveling(4.0).params, json!({ "db": 4.0 }));
        assert_eq!(set_eq_on(false).params, json!({ "on": false }));
        assert_eq!(
            set_eq_band(2, 250.0, -3.0).params,
            json!({ "index": 2, "frequency_hz": 250.0, "gain_db": -3.0 })
        );
        assert_eq!(save_preset("night").id, "preset.save");
        assert_eq!(load_preset("night").params, json!({ "name": "night" }));
        assert_eq!(list_presets().id, "preset.list");
        assert_eq!(status().id, "app.status");
    }
}
