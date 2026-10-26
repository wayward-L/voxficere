// SPDX-License-Identifier: AGPL-3.0-or-later
//! 引擎与命令注册表。
//!
//! 「一切都是命令」：UI、CLI、控制通道、将来的 MCP 全部通过
//! [`Engine::execute`] 走同一条路径。UI 不是特权客户端，因此不存在「UI 绕过引擎
//! 直接改 DSP」这种状态不一致。
//!
//! M0 实现的是纯状态机（设置 + 校验 + revision）。音频图在 M1 接进来，DSP 在 M2。

use std::sync::Arc;

use serde_json::{Value, json};
use thiserror::Error;

use voxficere_dsp::{CommandQueue, DspCommand};

use voxficere_audio_io::{DeviceInfo, StreamStats};
use voxficere_model::{
    BALANCE_LIMIT_DB, EQ_BAND_COUNTS, Effect, MASTER_GAIN_LIMIT_DB, MAX_EQ_BANDS, Settings,
};

/// 命令注册表 + 当前状态。
#[derive(Debug)]
pub struct Engine {
    settings: Settings,
    revision: u64,
    stats: StreamStats,
    devices: Vec<DeviceInfo>,
    /// 往音频线程下达参数的队列（M3 接入；`None` 表示当前没有活着的音频图）。
    commands: Option<Arc<CommandQueue>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// 用默认设置构造。
    pub fn new() -> Self {
        Self {
            settings: Settings::default(),
            revision: 0,
            stats: StreamStats::default(),
            devices: Vec::new(),
            commands: None,
        }
    }

    /// 用给定设置构造（会先校验）。
    pub fn with_settings(settings: Settings) -> Result<Self, CommandError> {
        settings
            .validate()
            .map_err(|error| CommandError::InvalidState(error.to_string()))?;
        Ok(Self {
            settings,
            revision: 0,
            stats: StreamStats::default(),
            devices: Vec::new(),
            commands: None,
        })
    }

    /// 当前设置（只读）。
    pub const fn settings(&self) -> &Settings {
        &self.settings
    }

    /// 状态版本号，每成功改一次就 +1，UI 用它决定要不要重绘。
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// 音频流统计。
    pub const fn stats(&self) -> &StreamStats {
        &self.stats
    }

    /// 执行一条命令。
    pub fn execute(&mut self, id: &str, params: Value) -> Result<Value, CommandError> {
        match id {
            "app.status" => Ok(self.status_json()),
            "stream.status" => Ok(json!({
                "active_streams": self.stats.active_streams,
                "latency_ms": self.stats.latency_ms,
                "xruns": self.stats.xruns,
                "bypassed": self.stats.is_bypassed(),
            })),
            "app.quit" => Ok(json!({ "quit": true })),
            "device.list" => Ok(self.devices_json()),
            "device.select" => {
                let args: SelectDevice = parse(params)?;
                if let Some(name) = &args.name
                    && !self.devices.iter().any(|device| &device.name == name)
                {
                    return Err(CommandError::Rejected(format!(
                        "输出设备 {name} 不在当前设备列表里"
                    )));
                }
                self.update(|settings| {
                    settings.output_device = args.name.clone();
                    Some(())
                })?;
                Ok(self.devices_json())
            }
            "dsp.set_power" => {
                let args: SetPower = parse(params)?;
                self.update(|settings| {
                    settings.power = args.power;
                    Some(())
                })?;
                Ok(self.status_json())
            }
            "dsp.set_effect" => {
                let args: SetEffect = parse(params)?;
                let effect = Effect::from_id(&args.effect)
                    .ok_or_else(|| CommandError::UnknownEffect(args.effect.clone()))?;
                self.update(|settings| {
                    settings.effects.set(effect, args.value);
                    Some(())
                })?;
                Ok(json!({ "effect": effect.id(), "value": args.value, "revision": self.revision }))
            }
            "dsp.set_master_gain" => {
                let args: SetDb = parse(params)?;
                self.update(|settings| {
                    settings.master_gain_db = args.db;
                    Some(())
                })?;
                Ok(json!({ "master_gain_db": args.db, "revision": self.revision }))
            }
            "dsp.set_balance" => {
                let args: SetDb = parse(params)?;
                self.update(|settings| {
                    settings.balance_db = args.db;
                    Some(())
                })?;
                Ok(json!({ "balance_db": args.db, "revision": self.revision }))
            }
            "dsp.set_leveling" => {
                let args: SetDb = parse(params)?;
                self.update(|settings| {
                    settings.volume_leveling_db = args.db;
                    Some(())
                })?;
                Ok(json!({ "volume_leveling_db": args.db, "revision": self.revision }))
            }
            "dsp.set_eq_band" => {
                let args: SetEqBand = parse(params)?;
                self.update(|settings| {
                    let band = settings.eq.bands.get_mut(args.index)?;
                    if let Some(frequency_hz) = args.frequency_hz {
                        band.frequency_hz = frequency_hz;
                    }
                    if let Some(gain_db) = args.gain_db {
                        band.gain_db = gain_db;
                    }
                    Some(())
                })?;
                Ok(json!({ "index": args.index, "revision": self.revision }))
            }
            "dsp.set_num_bands" => {
                let args: SetNumBands = parse(params)?;
                if !EQ_BAND_COUNTS.contains(&args.count) || args.count > MAX_EQ_BANDS {
                    return Err(CommandError::InvalidParams(format!(
                        "count 必须是 {:?} 之一，收到 {}",
                        EQ_BAND_COUNTS, args.count
                    )));
                }
                self.update(|settings| {
                    settings.eq.bands.resize(
                        args.count,
                        voxficere_model::EqBand {
                            frequency_hz: 1_000.0,
                            gain_db: 0.0,
                        },
                    );
                    Some(())
                })?;
                Ok(json!({ "num_bands": args.count, "revision": self.revision }))
            }
            other => Err(CommandError::UnknownCommand(other.to_owned())),
        }
    }

    /// 刷新已知的真实输出设备（启动扫描、设备插拔时由 IO 层推过来）。
    pub fn set_devices(&mut self, devices: Vec<DeviceInfo>) {
        self.devices = devices;
    }

    /// 已知的真实输出设备。
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    fn devices_json(&self) -> Value {
        let devices: Vec<Value> = self
            .devices
            .iter()
            .map(|device| {
                json!({
                    "name": device.name,
                    "description": device.description,
                    "is_default": device.is_default,
                })
            })
            .collect();
        json!({
            "devices": devices,
            "selected": self.settings.output_device,
            "device_count": devices.len(),
        })
    }

    fn status_json(&self) -> Value {
        let mut effects = serde_json::Map::new();
        for effect in Effect::ALL {
            effects.insert(
                effect.id().to_owned(),
                json!(self.settings.effects.get(effect)),
            );
        }
        json!({
            "power": self.settings.power,
            "revision": self.revision,
            "num_bands": self.settings.eq.bands.len(),
            "effects": Value::Object(effects),
            "output_device": self.settings.output_device,
        })
    }

    /// 改设置：改完校验，失败则整体回滚（不留半截状态）。
    fn update(
        &mut self,
        mutate: impl FnOnce(&mut Settings) -> Option<()>,
    ) -> Result<(), CommandError> {
        let mut candidate = self.settings.clone();
        if mutate(&mut candidate).is_none() {
            return Err(CommandError::InvalidParams("索引越界".to_owned()));
        }
        candidate
            .validate()
            .map_err(|error| CommandError::Rejected(error.to_string()))?;
        self.settings = candidate;
        self.revision = self.revision.saturating_add(1);
        self.sync_commands();
        Ok(())
    }

    /// 接上音频图的参数队列（启动时由 `apps/voxficere` 调用）。
    pub fn set_command_queue(&mut self, commands: Arc<CommandQueue>) {
        self.commands = Some(commands);
        self.sync_commands();
    }

    /// 把当前设置整份推给音频线程。
    ///
    /// 队列是「丢了就丢了」的语义（满则丢），所以这里只在状态真的变化时推；
    /// 推失败（队列满）不影响控制面的返回值——下一次改状态会再推一遍。
    fn sync_commands(&self) {
        let Some(commands) = self.commands.as_ref() else {
            return;
        };
        let settings = &self.settings;
        let mut out = vec![
            DspCommand::Power(settings.power),
            DspCommand::MasterGain(settings.master_gain_db),
            DspCommand::Balance(settings.balance_db),
            DspCommand::Leveling(settings.volume_leveling_db),
            DspCommand::EqOn(settings.eq.on),
            DspCommand::NumBands(settings.eq.bands.len() as u8),
        ];
        for (index, band) in settings.eq.bands.iter().enumerate() {
            out.push(DspCommand::EqBand {
                index: index as u8,
                frequency: band.frequency_hz,
                gain_db: band.gain_db,
            });
        }
        for (index, value) in settings.effects.values.iter().enumerate() {
            out.push(DspCommand::EffectValue {
                effect: index as u8,
                value: *value,
            });
        }
        for command in out {
            let _ = commands.push(command);
        }
    }

    /// 测试与 M1 用：直接写入统计。
    pub fn set_stats(&mut self, stats: StreamStats) {
        self.stats = stats;
    }
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, CommandError> {
    serde_json::from_value(params).map_err(|error| CommandError::InvalidParams(error.to_string()))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPower {
    power: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEffect {
    effect: String,
    value: f32,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDb {
    db: f32,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEqBand {
    index: usize,
    frequency_hz: Option<f32>,
    gain_db: Option<f32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetNumBands {
    count: usize,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectDevice {
    /// `null` 表示跟随系统默认设备。
    name: Option<String>,
}

/// 命令错误。全部可序列化，控制通道直接回给客户端。
#[derive(Debug, Error)]
pub enum CommandError {
    /// 命令 id 不认识。
    #[error("未知命令: {0}")]
    UnknownCommand(String),
    /// 参数结构不对（缺字段/多字段/类型错）。
    #[error("参数不合法: {0}")]
    InvalidParams(String),
    /// 参数值被校验拒绝（越界等）。
    #[error("参数被拒绝: {0}")]
    Rejected(String),
    /// 状态本身不合法（加载了坏配置）。
    #[error("状态不合法: {0}")]
    InvalidState(String),
    /// 效果名不认识。
    #[error("未知效果: {0}")]
    UnknownEffect(String),
}

impl CommandError {
    /// 稳定的错误码，客户端按它分支。
    pub const fn code(&self) -> &'static str {
        match self {
            CommandError::UnknownCommand(_) => "unknown_command",
            CommandError::InvalidParams(_) => "invalid_params",
            CommandError::Rejected(_) => "rejected",
            CommandError::InvalidState(_) => "invalid_state",
            CommandError::UnknownEffect(_) => "unknown_effect",
        }
    }
}

/// 供文档与 UI 使用的取值范围说明。
pub fn limits() -> Value {
    json!({
        "effect": [voxficere_model::EFFECT_MIN, voxficere_model::EFFECT_MAX],
        "master_gain_db": [-MASTER_GAIN_LIMIT_DB, MASTER_GAIN_LIMIT_DB],
        "balance_db": [-BALANCE_LIMIT_DB, BALANCE_LIMIT_DB],
        "volume_leveling_db": [0.0, voxficere_model::VOLUME_LEVELING_MAX_DB],
        "eq_gain_db": [-voxficere_model::EQ_GAIN_LIMIT_DB, voxficere_model::EQ_GAIN_LIMIT_DB],
        "num_bands": EQ_BAND_COUNTS,
        "device_select": "name 为 null 表示跟随系统默认设备",
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn settings_changes_reach_the_audio_queue() {
        use std::sync::Arc;
        use voxficere_dsp::{CommandQueue, DspCommand};

        let queue = Arc::new(CommandQueue::new());
        let mut engine = Engine::new();
        engine.set_command_queue(queue.clone());

        // 接上队列时会把当前设置整份推一遍。
        let mut drained = Vec::new();
        while let Some(command) = queue.pop() {
            drained.push(command);
        }
        assert!(drained.contains(&DspCommand::Power(true)));

        engine
            .execute(
                "dsp.set_effect",
                serde_json::json!({ "effect": "bass", "value": 7.5 }),
            )
            .expect("设置效果值应当成功");
        let mut values = Vec::new();
        while let Some(command) = queue.pop() {
            if let DspCommand::EffectValue { effect, value } = command {
                values.push((effect, value));
            }
        }
        assert!(
            values.contains(&(4, 7.5f32)),
            "bass 是第 4 个效果，实际 {values:?}"
        );
    }

    use super::*;

    #[test]
    fn power_toggles_and_bumps_revision() {
        let mut engine = Engine::new();
        assert!(engine.settings().power);
        let result = engine
            .execute("dsp.set_power", json!({"power": false}))
            .unwrap();
        assert_eq!(result["power"], json!(false));
        assert_eq!(engine.revision(), 1);
    }

    #[test]
    fn effect_out_of_range_is_rejected_and_state_is_untouched() {
        let mut engine = Engine::new();
        let error = engine
            .execute("dsp.set_effect", json!({"effect": "bass", "value": 99.0}))
            .unwrap_err();
        assert_eq!(error.code(), "rejected");
        assert_eq!(engine.settings().effects.get(Effect::Bass), 0.0);
        assert_eq!(engine.revision(), 0);
    }

    #[test]
    fn unknown_effect_and_command_are_distinguished() {
        let mut engine = Engine::new();
        assert_eq!(
            engine
                .execute("dsp.set_effect", json!({"effect": "warmth", "value": 5.0}))
                .unwrap_err()
                .code(),
            "unknown_effect"
        );
        assert_eq!(
            engine.execute("dsp.nope", json!({})).unwrap_err().code(),
            "unknown_command"
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let mut engine = Engine::new();
        let error = engine
            .execute("dsp.set_power", json!({"power": true, "sneaky": 1}))
            .unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[test]
    fn eq_band_update_and_bounds() {
        let mut engine = Engine::new();
        engine
            .execute("dsp.set_eq_band", json!({"index": 3, "gain_db": 6.0}))
            .unwrap();
        assert_eq!(engine.settings().eq.bands[3].gain_db, 6.0);

        let error = engine
            .execute("dsp.set_eq_band", json!({"index": 99, "gain_db": 1.0}))
            .unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[test]
    fn num_bands_only_accepts_supported_counts() {
        let mut engine = Engine::new();
        engine
            .execute("dsp.set_num_bands", json!({"count": 31}))
            .unwrap();
        assert_eq!(engine.settings().eq.bands.len(), 31);
        assert!(
            engine
                .execute("dsp.set_num_bands", json!({"count": 7}))
                .is_err()
        );
    }

    fn sample_devices() -> Vec<DeviceInfo> {
        vec![
            DeviceInfo {
                name: "alsa_output.a".to_owned(),
                description: "内置音频".to_owned(),
                is_default: true,
            },
            DeviceInfo {
                name: "bluez_output.b".to_owned(),
                description: "耳机".to_owned(),
                is_default: false,
            },
        ]
    }

    #[test]
    fn device_list_reports_devices_and_selection() {
        let mut engine = Engine::new();
        engine.set_devices(sample_devices());
        let result = engine.execute("device.list", json!({})).unwrap();
        assert_eq!(result["device_count"], json!(2));
        assert_eq!(result["devices"][0]["name"], json!("alsa_output.a"));
        assert_eq!(result["selected"], json!(null));
    }

    #[test]
    fn device_select_accepts_known_and_rejects_unknown() {
        let mut engine = Engine::new();
        engine.set_devices(sample_devices());
        let result = engine
            .execute("device.select", json!({"name": "bluez_output.b"}))
            .unwrap();
        assert_eq!(result["selected"], json!("bluez_output.b"));
        assert_eq!(engine.revision(), 1);

        let error = engine
            .execute("device.select", json!({"name": "nope"}))
            .unwrap_err();
        assert_eq!(error.code(), "rejected");

        // null = 跟随系统默认
        let result = engine
            .execute("device.select", json!({"name": null}))
            .unwrap();
        assert_eq!(result["selected"], json!(null));
        assert_eq!(engine.revision(), 2);
    }

    #[test]
    fn status_and_limits_are_serializable() {
        let mut engine = Engine::new();
        let status = engine.execute("app.status", json!({})).unwrap();
        assert_eq!(status["num_bands"], json!(10));
        assert!(limits()["num_bands"].is_array());
    }
}
