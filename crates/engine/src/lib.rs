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
    /// 预设目录覆盖（测试用；`None` 走 `$XDG_DATA_HOME/voxficere/presets`）。
    presets_dir: Option<std::path::PathBuf>,
    /// 配置文件路径（`None` 表示不落盘，测试与 `--headless --duration` 用）。
    config_path: Option<std::path::PathBuf>,
    /// 设置自上次写盘后有没有变过。
    dirty: bool,
    /// 界面语言偏好（`None` = 跟随系统）；与声音无关，但同样写进 config.toml。
    ui_language: Option<String>,
    /// 用户级自启文件路径（`None` = 不碰磁盘，测试与 `--command` 用）。
    autostart_path: Option<std::path::PathBuf>,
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
            presets_dir: None,
            config_path: None,
            dirty: false,
            ui_language: None,
            autostart_path: voxficere_format::autostart::autostart_file().ok(),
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
            presets_dir: None,
            config_path: None,
            dirty: true,
            ui_language: None,
            autostart_path: voxficere_format::autostart::autostart_file().ok(),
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

    /// 界面语言偏好（`None` = 跟随系统区域设置）。
    pub fn ui_language(&self) -> Option<&str> {
        self.ui_language.as_deref()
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
            "ui.set_language" => {
                let args: SetLanguage = parse(params)?;
                if let Some(tag) = &args.language {
                    if !UI_LANGUAGES.contains(&tag.as_str()) {
                        return Err(CommandError::Rejected(format!(
                            "界面语言只支持 {UI_LANGUAGES:?}，收到 {tag}"
                        )));
                    }
                    if self.ui_language.as_deref() != Some(tag.as_str()) {
                        self.ui_language = Some(tag.clone());
                        self.dirty = true;
                    }
                } else if self.ui_language.is_some() {
                    // null 表示「跟随系统」，与设置项其它字段的写法一致。
                    self.ui_language = None;
                    self.dirty = true;
                }
                Ok(json!({ "ui_language": self.ui_language }))
            }
            "app.autostart" => {
                let args: SetAutostart = parse(params)?;
                let Some(path) = self.autostart_path.clone() else {
                    return Err(CommandError::Rejected(
                        "当前环境没有可写的配置目录，无法设置开机自启".to_owned(),
                    ));
                };
                voxficere_format::autostart::set_enabled_at(&path, args.enabled).map_err(
                    |error| CommandError::Rejected(format!("写入自启文件失败：{error}")),
                )?;
                Ok(json!({ "autostart": args.enabled }))
            }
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
            "preset.list" => {
                let dir = self.presets_dir()?;
                Ok(json!({
                    "directory": dir.display().to_string(),
                    "presets": self.preset_names(&dir),
                    "builtin": voxficere_format::builtin_names(),
                }))
            }
            "preset.save" => {
                let args: PresetName = parse(params)?;
                let dir = self.presets_dir()?;
                let path = preset_path(&dir, &args.name)?;
                let preset =
                    voxficere_format::Preset::new(args.name.clone(), self.settings.clone());
                voxficere_format::save_preset(&path, &preset)
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                Ok(json!({ "name": args.name, "path": path.display().to_string() }))
            }
            "preset.load" => {
                let args: PresetName = parse(params)?;
                // 用户自己的同名预设优先：他可以把 "Default" 存成自己的参数组合。
                let dir = self.presets_dir()?;
                let path = preset_path(&dir, &args.name)?;
                // 没有同名文件时的内置直通预设「原始音频」：关掉处理并清空全部参数。
                if !path.is_file() && voxficere_format::is_default_preset(&args.name) {
                    let device = self.settings.output_device.clone();
                    let applied = voxficere_format::default_preset_settings(device);
                    self.update(|settings| {
                        *settings = applied.clone();
                        Some(())
                    })?;
                    return Ok(json!({
                        "name": voxficere_format::DEFAULT_PRESET_NAME,
                        "kind": "builtin",
                        "revision": self.revision,
                    }));
                }
                if !path.is_file()
                    && let Some(builtin) = voxficere_format::builtin(&args.name)
                {
                    let fac = builtin
                        .parse()
                        .map_err(|error| CommandError::Rejected(error.to_string()))?;
                    let applied = fac.apply_to(&self.settings);
                    self.update(|settings| {
                        *settings = applied.clone();
                        Some(())
                    })?;
                    return Ok(json!({
                        "name": builtin.name,
                        "kind": "builtin",
                        "revision": self.revision,
                    }));
                }
                let preset = voxficere_format::load_preset(&path)
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                let device = self.settings.output_device.clone();
                self.update(|settings| {
                    *settings = preset.settings.clone();
                    // 预设不携带「这台机器该输出到哪」，保留当前选择。
                    settings.output_device = device.clone();
                    Some(())
                })?;
                Ok(json!({ "name": args.name, "revision": self.revision }))
            }
            "preset.import_fac" => {
                let args: PresetPath = parse(params)?;
                let text = std::fs::read_to_string(&args.path).map_err(|error| {
                    CommandError::Rejected(format!("读不了 {}: {error}", args.path))
                })?;
                let fac = voxficere_format::fac::parse_fac(&text)
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                let applied = fac.apply_to(&self.settings);
                self.update(|settings| {
                    *settings = applied.clone();
                    Some(())
                })?;
                Ok(json!({
                    "name": fac.name,
                    "bands": fac.bands.len(),
                    "revision": self.revision,
                }))
            }
            "preset.export_fac" => {
                let args: PresetPath = parse(params)?;
                let name = std::path::Path::new(&args.path)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("voxficere")
                    .to_owned();
                let fac = voxficere_format::fac::FacPreset::from_settings(name, &self.settings);
                let text = voxficere_format::fac::to_fac(&fac);
                voxficere_format::atomic_write(std::path::Path::new(&args.path), text.as_bytes())
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                Ok(json!({ "path": args.path, "bands": fac.bands.len() }))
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
            "dsp.set_eq" => {
                let args: SetEqOn = parse(params)?;
                self.update(|settings| {
                    settings.eq.on = args.on;
                    Some(())
                })?;
                Ok(json!({ "eq_on": args.on, "revision": self.revision }))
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
    /// 当前处理开关（托盘勾选状态要跟它同步）。
    pub fn power(&self) -> bool {
        self.settings.power
    }

    /// 当前选定的输出设备（`None` = 跟随系统默认）。
    pub fn output_device(&self) -> Option<&str> {
        self.settings.output_device.as_deref()
    }

    /// 直接设定输出设备（`--device` 与「选中的设备已经消失」都走这里）。
    ///
    /// 与 `device.select` 不同，这里不做「必须出现在设备列表里」的校验：CLI 可能
    /// 在设备扫描完成之前就被调用，校验交给 [`Engine::reconcile_output_device`]。
    pub fn set_output_device(&mut self, name: Option<String>) {
        if self.settings.output_device == name {
            return;
        }
        let _ = self.update(|settings| {
            settings.output_device = name.clone();
            Some(())
        });
    }

    /// 把「选中的设备」对齐到当前设备列表。
    ///
    /// 设备拔掉或改名之后配置里还留着旧名字。不纠正的话，音频主循环每个 tick 都会
    /// 发现「想要的 ≠ 当前的」去重建播放流 —— 声音会持续卡顿并最终彻底断掉。
    /// 选中的设备不在列表里时回落成「跟随系统默认」，返回是否发生了回落。
    pub fn reconcile_output_device(&mut self) -> bool {
        let stale = match self.settings.output_device.as_deref() {
            Some(name) => !self.devices.iter().any(|device| device.name == name),
            None => false,
        };
        if stale {
            self.set_output_device(None);
        }
        stale
    }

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
        let bands: Vec<Value> = self
            .settings
            .eq
            .bands
            .iter()
            .map(|band| {
                json!({
                    "frequency_hz": band.frequency_hz,
                    "gain_db": band.gain_db,
                })
            })
            .collect();
        json!({
            "power": self.settings.power,
            "revision": self.revision,
            "num_bands": self.settings.eq.bands.len(),
            "effects": Value::Object(effects),
            "output_device": self.settings.output_device,
            "master_gain_db": self.settings.master_gain_db,
            "balance_db": self.settings.balance_db,
            "volume_leveling_db": self.settings.volume_leveling_db,
            "eq_on": self.settings.eq.on,
            "bands": bands,
            "ui_language": self.ui_language,
            "autostart": self.autostart_enabled(),
            "devices": self.devices_json(),
            "stats": {
                "active_streams": self.stats.active_streams,
                "latency_ms": self.stats.latency_ms,
                "xruns": self.stats.xruns,
            },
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
        self.dirty = true;
        self.sync_commands();
        Ok(())
    }

    /// 指定配置文件路径（`None` = 不落盘）。
    /// 当前自启是否启用（以文件存在为准）。
    pub fn autostart_enabled(&self) -> bool {
        self.autostart_path
            .as_deref()
            .is_some_and(voxficere_format::autostart::is_enabled_at)
    }

    /// 自启文件路径（`None` 表示不落盘）。
    pub fn autostart_path(&self) -> Option<&std::path::Path> {
        self.autostart_path.as_deref()
    }

    /// 覆盖自启文件路径（测试用）。
    pub fn set_autostart_path(&mut self, path: Option<std::path::PathBuf>) {
        self.autostart_path = path;
    }

    pub fn set_config_path(&mut self, path: Option<std::path::PathBuf>) {
        self.config_path = path;
    }

    /// 配置文件路径。
    pub fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }

    /// 从配置读设置；任何问题都回落默认值并返回来源说明。
    ///
    /// 启动时调一次。损坏的配置不会中断启动，只会在日志里留一句原因。
    pub fn load_config(&mut self) -> voxficere_format::ConfigSource {
        let Some(path) = self.config_path.clone() else {
            return voxficere_format::ConfigSource::Fresh;
        };
        let (settings, ui, source) = voxficere_format::load_or_default_with_ui(&path);
        self.settings = settings;
        self.ui_language = ui.language;
        self.revision = self.revision.saturating_add(1);
        self.dirty = source.is_default();
        self.sync_commands();
        source
    }

    /// 有改动就把设置写回配置文件；返回是否真的写了。
    pub fn save_config_if_dirty(&mut self) -> Result<bool, String> {
        if !self.dirty {
            return Ok(false);
        }
        let Some(path) = self.config_path.clone() else {
            return Ok(false);
        };
        let config = voxficere_format::Config::with_ui(
            self.settings.clone(),
            voxficere_format::UiConfig {
                language: self.ui_language.clone(),
            },
        );
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Err(format!("创建配置目录 {} 失败：{error}", parent.display()));
        }
        voxficere_format::save_config(&path, &config).map_err(|error| error.to_string())?;
        self.dirty = false;
        Ok(true)
    }

    /// 覆盖预设目录（测试用）。
    pub fn set_presets_dir(&mut self, dir: impl Into<std::path::PathBuf>) {
        self.presets_dir = Some(dir.into());
    }

    fn presets_dir(&self) -> Result<std::path::PathBuf, CommandError> {
        match &self.presets_dir {
            Some(dir) => Ok(dir.clone()),
            None => voxficere_format::paths::presets_dir()
                .map_err(|error| CommandError::Rejected(error.to_string())),
        }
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
    /// 列出预设目录里的 `.vxf` 名字（按名字排序）。
    fn preset_names(&self, dir: &std::path::Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "vxf"))
            .filter_map(|entry| {
                entry
                    .path()
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_owned)
            })
            .collect();
        names.sort();
        names
    }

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

/// 预设命令的通用参数。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetName {
    name: String,
}

/// 以路径为参数的命令（`.fac` 导入/导出）。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetPath {
    path: String,
}

/// 预设名只能是单层文件名，防止 `../` 越出预设目录。
fn preset_path(dir: &std::path::Path, name: &str) -> Result<std::path::PathBuf, CommandError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err(CommandError::Rejected(format!(
            "预设名 {name} 不合法：不能为空、不能包含路径分隔符"
        )));
    }
    Ok(dir.join(format!("{name}.vxf")))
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

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEqOn {
    on: bool,
}

#[derive(Debug, serde::Deserialize)]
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLanguage {
    /// `null` 表示跟随系统区域设置。
    language: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct SetAutostart {
    /// `true` 写自启文件，`false` 删掉。
    enabled: bool,
}

/// 界面语言白名单（与 `crates/ui-egui/src/i18n.rs` 的 `Language::tag` 一致）。
const UI_LANGUAGES: [&str; 2] = ["zh_CN", "en_US"];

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
        "ui_language": UI_LANGUAGES,
        "app_autostart": "enabled 为 bool；写 $XDG_CONFIG_HOME/autostart/voxficere.desktop",
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn autostart_command_writes_and_removes_the_desktop_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart").join("voxficere.desktop");
        let mut engine = Engine::new();
        engine.set_autostart_path(Some(path.clone()));
        assert!(!engine.autostart_enabled());

        let result = engine
            .execute("app.autostart", serde_json::json!({ "enabled": true }))
            .unwrap();
        assert_eq!(result["autostart"], serde_json::json!(true));
        assert!(path.is_file());
        assert!(engine.autostart_enabled());
        assert_eq!(
            engine.execute("app.status", serde_json::json!({})).unwrap()["autostart"],
            serde_json::json!(true)
        );

        engine
            .execute("app.autostart", serde_json::json!({ "enabled": false }))
            .unwrap();
        assert!(!path.exists());
        assert!(!engine.autostart_enabled());
    }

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
    fn reconcile_drops_device_that_disappeared() {
        let mut engine = Engine::new();
        engine.set_devices(sample_devices());
        engine.set_output_device(Some("bluez_output.b".to_owned()));
        // 设备还在：不动。
        assert!(!engine.reconcile_output_device());
        assert_eq!(engine.output_device(), Some("bluez_output.b"));

        // 蓝牙耳机断开：只剩一个设备，选中项回落成「跟随系统默认」。
        engine.set_devices(vec![DeviceInfo {
            name: "alsa_output.a".to_owned(),
            description: "A".to_owned(),
            is_default: true,
        }]);
        assert!(engine.reconcile_output_device());
        assert_eq!(engine.output_device(), None);
        // 已经回落过了，再调一次不应反复触发重建。
        assert!(!engine.reconcile_output_device());
    }

    #[test]
    fn cli_device_overrides_persisted_choice() {
        let mut engine = Engine::new();
        engine.set_devices(sample_devices());
        engine
            .execute("device.select", json!({"name": "bluez_output.b"}))
            .unwrap();
        // 命令行给的是另一台设备：直接覆盖，且不做列表校验（扫描可能还没完成）。
        engine.set_output_device(Some("alsa_output.z".to_owned()));
        assert_eq!(engine.output_device(), Some("alsa_output.z"));
        // 这台设备不在列表里（枚举失败/已被拔掉），reconcile 会把陈旧选择纠正掉。
        assert!(engine.reconcile_output_device());
        assert_eq!(engine.output_device(), None);
    }

    #[test]
    fn status_and_limits_are_serializable() {
        let mut engine = Engine::new();
        let status = engine.execute("app.status", json!({})).unwrap();
        assert_eq!(status["num_bands"], json!(10));
        assert!(limits()["num_bands"].is_array());
    }

    #[test]
    fn presets_round_trip_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        engine
            .execute("dsp.set_effect", json!({"effect": "bass", "value": 8.0}))
            .unwrap();
        let saved = engine
            .execute("preset.save", json!({"name": "night"}))
            .unwrap();
        assert!(saved["path"].as_str().unwrap().ends_with("night.vxf"));

        let listed = engine.execute("preset.list", json!({})).unwrap();
        assert_eq!(listed["presets"], json!(["night"]));

        engine
            .execute("dsp.set_effect", json!({"effect": "bass", "value": 1.0}))
            .unwrap();
        engine
            .execute("preset.load", json!({"name": "night"}))
            .unwrap();
        assert!((engine.settings().effects.get(Effect::Bass) - 8.0).abs() < 1e-6);
    }

    #[test]
    fn preset_list_exposes_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        let listed = engine.execute("preset.list", json!({})).unwrap();
        assert!(listed["presets"].as_array().unwrap().is_empty());
        let builtin = listed["builtin"].as_array().unwrap();
        // 12 个上游 Bonus 预设 + 1 个内置直通预设。
        assert_eq!(builtin.len(), 13);
        assert_eq!(builtin[0], json!("Default"));
        assert!(builtin.iter().any(|name| name == "Jazz"));
    }

    #[test]
    fn preset_load_falls_back_to_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        let loaded = engine
            .execute("preset.load", json!({ "name": "Jazz" }))
            .unwrap();
        assert_eq!(loaded["kind"], json!("builtin"));
        assert!((engine.settings().effects.get(Effect::Fidelity) - 5.0).abs() < 1e-6);
        assert!((engine.settings().effects.get(Effect::Surround) - 2.0).abs() < 1e-6);
        assert!((engine.settings().effects.get(Effect::Bass) - 6.0).abs() < 1e-6);

        // 名字大小写不敏感，与 UI/CLI 输入习惯一致。
        engine
            .execute("preset.load", json!({ "name": "trap" }))
            .unwrap();
    }

    #[test]
    fn preset_load_default_is_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());
        engine.set_devices(vec![DeviceInfo {
            name: "alsa_output.usb-card".to_owned(),
            description: "USB 声卡".to_owned(),
            is_default: true,
        }]);
        engine
            .execute("device.select", json!({ "name": "alsa_output.usb-card" }))
            .unwrap();

        // 先把参数调脏，确认 Default 会把它们清回去。
        engine
            .execute("dsp.set_effect", json!({ "effect": "bass", "value": 7.5 }))
            .unwrap();
        engine
            .execute("dsp.set_master_gain", json!({ "db": 6.0 }))
            .unwrap();
        engine
            .execute("dsp.set_eq_band", json!({ "index": 3, "gain_db": 5.0 }))
            .unwrap();

        let loaded = engine
            .execute("preset.load", json!({ "name": "default" }))
            .unwrap();
        assert_eq!(loaded["name"], json!("Default"));
        assert_eq!(loaded["kind"], json!("builtin"));

        let settings = engine.settings();
        // 直通 = 关掉总线开关，其余参数全部归零。
        assert!(!settings.power, "Default 必须把处理关掉");
        for effect in Effect::ALL {
            assert_eq!(settings.effects.get(effect), 0.0, "{effect:?} 没有归零");
        }
        assert!(!settings.eq.on);
        assert!(settings.eq.bands.iter().all(|band| band.gain_db == 0.0));
        assert_eq!(settings.master_gain_db, 0.0);
        assert_eq!(settings.balance_db, 0.0);
        assert_eq!(settings.volume_leveling_db, 0.0);
        // 预设不携带本机设备选择。
        assert_eq!(
            settings.output_device.as_deref(),
            Some("alsa_output.usb-card")
        );
    }

    #[test]
    fn user_preset_named_default_wins_over_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        engine
            .execute("dsp.set_effect", json!({ "effect": "bass", "value": 4.0 }))
            .unwrap();
        engine
            .execute("preset.save", json!({ "name": "Default" }))
            .unwrap();
        engine
            .execute("preset.load", json!({ "name": "Default" }))
            .unwrap();

        // 落到用户文件：处理仍开着、参数是存下来的那份，而不是直通。
        assert!(engine.settings().power);
        assert!((engine.settings().effects.get(Effect::Bass) - 4.0).abs() < 1e-6);
    }

    #[test]
    fn preset_load_unknown_name_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        let error = engine
            .execute("preset.load", json!({ "name": "不存在" }))
            .unwrap_err();
        assert_eq!(error.code(), "rejected");
    }

    #[test]
    fn ui_language_is_persisted_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut engine = Engine::new();
        engine.set_config_path(Some(path.clone()));
        let stored = engine
            .execute("ui.set_language", json!({ "language": "zh_CN" }))
            .unwrap();
        assert_eq!(stored["ui_language"], json!("zh_CN"));
        assert!(engine.save_config_if_dirty().unwrap());

        let mut restored = Engine::new();
        restored.set_config_path(Some(path));
        restored.load_config();
        assert_eq!(restored.ui_language(), Some("zh_CN"));
        let status = restored.execute("app.status", json!({})).unwrap();
        assert_eq!(status["ui_language"], json!("zh_CN"));

        // 未知标签直接拒绝，别把垃圾写进配置。
        let error = restored
            .execute("ui.set_language", json!({ "language": "de_DE" }))
            .unwrap_err();
        assert_eq!(error.code(), "rejected");

        // null = 跟随系统。
        let cleared = restored
            .execute("ui.set_language", json!({ "language": null }))
            .unwrap();
        assert!(cleared["ui_language"].is_null());
    }

    #[test]
    fn fresh_start_applies_factory_preset_and_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut engine = Engine::new();
        engine.set_config_path(Some(path.clone()));
        let source = engine.load_config();
        assert_eq!(source, voxficere_format::ConfigSource::Fresh);
        // 开箱 Fidelity 5.0，其余四个效果关闭（对齐 FxSound 首次启动的界面值）。
        assert!((engine.settings().effects.get(Effect::Fidelity) - 5.0).abs() < 1e-6);
        for effect in [
            Effect::Ambience,
            Effect::Surround,
            Effect::DynamicBoost,
            Effect::Bass,
        ] {
            assert_eq!(engine.settings().effects.get(effect), 0.0);
        }
        assert!(!engine.settings().eq.on);

        // 首次启动也要把默认值落到盘上，否则下次启动又被当成「首次」。
        assert!(engine.save_config_if_dirty().unwrap());
        let mut restored = Engine::new();
        restored.set_config_path(Some(path));
        assert_eq!(
            restored.load_config(),
            voxficere_format::ConfigSource::Loaded
        );
        assert!((restored.settings().effects.get(Effect::Fidelity) - 5.0).abs() < 1e-6);
    }

    #[test]
    fn config_round_trips_through_engine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut engine = Engine::new();
        engine.set_config_path(Some(path.clone()));
        engine
            .execute("dsp.set_effect", json!({ "effect": "bass", "value": 7.5 }))
            .unwrap();
        engine
            .execute("dsp.set_master_gain", json!({ "db": 3.0 }))
            .unwrap();
        assert!(engine.save_config_if_dirty().unwrap());
        assert!(
            !engine.save_config_if_dirty().unwrap(),
            "没有改动就不该再写"
        );

        let mut restored = Engine::new();
        restored.set_config_path(Some(path));
        assert_eq!(
            restored.load_config(),
            voxficere_format::ConfigSource::Loaded
        );
        assert!((restored.settings().effects.get(Effect::Bass) - 7.5).abs() < 1e-6);
        assert!((restored.settings().master_gain_db - 3.0).abs() < 1e-6);
    }

    #[test]
    fn broken_config_recovers_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "schema = 1\nsettings = nope").unwrap();

        let mut engine = Engine::new();
        engine.set_config_path(Some(path));
        let source = engine.load_config();
        assert!(matches!(
            source,
            voxficere_format::ConfigSource::Recovered(_)
        ));
        assert_eq!(engine.settings(), &Settings::default());
    }

    #[test]
    fn saving_without_a_config_path_is_a_no_op() {
        let mut engine = Engine::new();
        engine
            .execute("dsp.set_effect", json!({ "effect": "bass", "value": 4.0 }))
            .unwrap();
        assert!(!engine.save_config_if_dirty().unwrap());
    }

    #[test]
    fn preset_name_cannot_escape_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new();
        engine.set_presets_dir(dir.path());

        for name in ["../evil", "a/b", "", ".."] {
            let error = engine
                .execute("preset.save", json!({ "name": name }))
                .unwrap_err();
            assert_eq!(error.code(), "rejected", "名字 {name:?} 应该被拒绝");
        }
    }

    #[test]
    fn fac_import_and_export_round_trip() {
        const SAMPLE: &str = "CLASS1 : Effect Type\n9: Version\nJazz\n0: Double Params Flag\n1: Total number of elements\n50: Main 0\n20: Main 1\n0: Main 2\n0: Main 3\n60: Main 4\n60: Main 5\n10: Number of EQ Bands\n1: On/Off Flag\nBand 1\n   62.5: CF\n   4.5: Boost/Cut\n";

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("Jazz.fac");
        std::fs::write(&input, SAMPLE).unwrap();

        let mut engine = Engine::new();
        let result = engine
            .execute(
                "preset.import_fac",
                json!({ "path": input.display().to_string() }),
            )
            .unwrap();
        assert_eq!(result["name"], json!("Jazz"));
        assert!((engine.settings().effects.get(Effect::Surround) - 2.0).abs() < 1e-6);
        assert!((engine.settings().effects.get(Effect::Bass) - 6.0).abs() < 1e-6);
        assert!((engine.settings().eq.bands[0].frequency_hz - 62.5).abs() < 1e-4);
        assert!((engine.settings().eq.bands[0].gain_db - 4.5).abs() < 1e-3);

        let output = dir.path().join("exported.fac");
        engine
            .execute(
                "preset.export_fac",
                json!({ "path": output.display().to_string() }),
            )
            .unwrap();
        let text = std::fs::read_to_string(&output).unwrap();
        let reparsed = voxficere_format::fac::parse_fac(&text).unwrap();
        assert_eq!(reparsed.eq_on, engine.settings().eq.on);
        assert!((reparsed.effects[5] - 6.0).abs() < 1e-3);
    }
}
