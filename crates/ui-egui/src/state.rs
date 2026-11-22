// SPDX-License-Identifier: AGPL-3.0-or-later
//! UI 的状态镜像与命令构造。
//!
//! 这里不碰 socket、不碰 DSP：只把 `app.status` 的 JSON 解析成快照，把用户操作变成
//! `(命令 id, 参数)` 二元组。`crate::app` 负责把二元组交给控制通道，测试只测这一层。
//!
//! 约定：
//! - 快照只取界面画一屏要用的字段，**不是**引擎状态的完整拷贝；缺字段一律回落默认，
//!   这样引擎加字段不会把旧界面弄坏（前向兼容），少字段时界面也只是少显示一点。
//! - 命令的 `params` 键名必须与引擎的命令参数结构一致（两侧各有一份 serde 定义）。
//!   这里只负责拼形状，校验（范围、设备是否存在、预设名是否合法）由引擎做，失败时
//!   回结构化错误，界面把 `message` 显示在顶栏。

use serde_json::{Value, json};
use voxficere_model::Effect;

/// 一台可选输出设备（`devices[]` 数组的一项）。
///
/// `description` 是 PipeWire 给的显示名（给人看的），`name` 才是 `device.select`
/// 要的标识；`is_default` 用来在列表里标注「系统默认」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// 设备标识（`device.select` 的参数）。
    pub name: String,
    /// 显示名；可能为空串，界面此时回落显示 `name`。
    pub description: String,
    /// 是否为系统默认输出。
    pub is_default: bool,
}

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
    /// EQ 段数（5/10/15/20/31 之一；与 `bands.len()` 一致，单列出来省得数）。
    pub num_bands: usize,
    /// 当前输出设备（`None` = 跟随系统默认）。
    pub output_device: Option<String>,
    /// 可选输出设备列表（`devices.devices`）；空 = 引擎还没扫到或字段缺失。
    pub devices: Vec<DeviceInfo>,
    /// 引擎记住的界面语言标签（`None` = 跟随系统）。
    pub ui_language: Option<String>,
    /// 是否已设置开机自启（以自启文件存在为准）。
    pub autostart: bool,
    /// 状态修订号，用来判断是否需要重画。
    pub revision: u64,
}

/// 频谱段数：与 `voxficere-dsp` 的 `NUM_BANDS` 对应。
///
/// 这里重复一份是为了不让 UI 依赖 dsp crate——界面只需要知道「画几根柱子」。
/// 解析按 `bands` 数组的实际长度截断/补零，所以上游改段数不会把界面弄崩，
/// 最坏也就是少画或空几根。
pub const SPECTRUM_BANDS: usize = 10;

/// 十段频谱读数（`spectrum.get` 的解析结果）。
///
/// `available` 为假表示没有音频图在跑（`--command` 模式、图启动失败）：
/// 界面据此决定画柱子还是留空，不把「没有流」显示成一排假柱子。
#[derive(Debug, Clone, PartialEq)]
pub struct SpectrumSnapshot {
    /// 十段电平，0..1。
    pub bands: [f32; SPECTRUM_BANDS],
    /// 是否有音频图在提供数据。
    pub available: bool,
}

impl Default for SpectrumSnapshot {
    /// 连上之前、或服务端重启期间：全零 + 不可用。
    fn default() -> Self {
        Self {
            bands: [0.0; SPECTRUM_BANDS],
            available: false,
        }
    }
}

impl SpectrumSnapshot {
    /// 解析 `spectrum.get` 的返回值。
    ///
    /// 缺字段、非数字、NaN 一律按 0：频谱是装饰性读数，不该因为一个坏值让面板
    /// 整块画不出来；超过十段截断，少几段补零。
    pub fn from_result(result: &Value) -> Self {
        let mut bands = [0.0; SPECTRUM_BANDS];
        if let Some(values) = result.get("bands").and_then(Value::as_array) {
            for (slot, value) in bands.iter_mut().zip(values.iter()) {
                *slot = match value.as_f64() {
                    Some(value) if value.is_finite() => value.clamp(0.0, 1.0) as f32,
                    _ => 0.0,
                };
            }
        }
        Self {
            bands,
            available: result
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

impl Default for EngineSnapshot {
    /// 连上引擎之前、或某个字段没给时的兜底值。
    ///
    /// 默认「处理开、EQ 开」而不是全关：首帧还没拿到状态时，界面显示成正常运行
    /// 比显示成全关更接近真实（引擎启动时默认就是开的），不会闪一下。
    fn default() -> Self {
        Self {
            power: true,
            effects: [0.0; 5],
            master_gain_db: 0.0,
            balance_db: 0.0,
            volume_leveling_db: 0.0,
            eq_on: true,
            bands: Vec::new(),
            num_bands: 0,
            output_device: None,
            devices: Vec::new(),
            ui_language: None,
            autostart: false,
            revision: 0,
        }
    }
}

impl EngineSnapshot {
    /// 从 `app.status` 的 `result` 解析；缺字段时用默认值，不 panic。
    ///
    /// - `result` 不是 JSON 对象时返回 `None`：这是协议层出问题，不是「字段缺失」，
    ///   调用方应当当作没拿到状态（保留旧快照）而不是显示一堆默认值。
    /// - 字段逐个取、逐个回落，任一字段类型不对都不影响其他字段。
    /// - `effects` 在 JSON 里是按效果 id 索引的对象，这里按 [`Effect::ALL`] 的顺序
    ///   填回固定数组，界面就不用再查表。
    /// - `bands` 里格式不对的项直接跳过，不因为一段坏数据整块丢掉。
    pub fn from_status(result: &Value) -> Option<Self> {
        let object = result.as_object()?;
        // 先铺默认值再覆盖已知字段：`..Self::default()` 让「状态里新增但这里还不认识的
        // 字段」自然被忽略。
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
        // `num_bands` 信任引擎给的字面值；缺失时用 `bands` 长度兜底（两者本应一致）。
        snapshot.num_bands = object
            .get("num_bands")
            .and_then(Value::as_u64)
            .map(|count| count as usize)
            .unwrap_or(snapshot.bands.len());
        // 设备列表在 `devices` 子对象里（与 `device.list` 同形）；坏项跳过，不整列丢。
        if let Some(devices) = object
            .get("devices")
            .and_then(|devices| devices.get("devices"))
            .and_then(Value::as_array)
        {
            snapshot.devices = devices
                .iter()
                .filter_map(|device| {
                    let name = device.get("name").and_then(Value::as_str)?;
                    Some(DeviceInfo {
                        name: name.to_owned(),
                        description: device
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        is_default: device
                            .get("is_default")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect();
        }
        Some(snapshot)
    }
}

/// JSON 数字统一是 f64；界面只用到 f32 的精度（滑块的步进远大于尾数误差）。
fn number(value: Option<&Value>) -> Option<f32> {
    value.and_then(Value::as_f64).map(|value| value as f32)
}

/// 一条要发给引擎的命令。
///
/// 命令 id 形如 `命名空间.动词`（见 AGENTS.md「一切都是命令」）：UI 与 CLI 走同一
/// 条控制通道、同一套 id，引擎不区分调用方是谁。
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
///
/// 返回值是完整的 `status`，界面可以直接拿来刷新快照（见 `VoxficereApp::call` 的
/// 调用处）。
pub fn set_power(on: bool) -> Command {
    Command::new("dsp.set_power", json!({ "power": on }))
}

/// 某个效果的 0–10 值。
///
/// 返回值只有 `{effect, value, revision}`，不含其他字段，所以界面得靠轮询补齐
/// 快照，不能像 [`set_power`] 那样整体回填。
pub fn set_effect(effect: Effect, value: f32) -> Command {
    Command::new(
        "dsp.set_effect",
        json!({ "effect": effect.id(), "value": value }),
    )
}

/// master gain（dB）。
/// 只改参数、返回 `{master_gain_db, revision}`。
pub fn set_master_gain(db: f32) -> Command {
    Command::new("dsp.set_master_gain", json!({ "db": db }))
}

/// balance（dB）。
/// 与 [`set_master_gain`] 同形：返回 `{balance_db, revision}`。
pub fn set_balance(db: f32) -> Command {
    Command::new("dsp.set_balance", json!({ "db": db }))
}

/// volume leveling（0–4）。
/// 返回值 `{volume_leveling_db, revision}`。
pub fn set_leveling(db: f32) -> Command {
    Command::new("dsp.set_leveling", json!({ "db": db }))
}

/// EQ 总开关。
/// 返回值 `{eq_on, revision}`。
pub fn set_eq_on(on: bool) -> Command {
    Command::new("dsp.set_eq", json!({ "on": on }))
}

/// 单段频率与增益。
///
/// 频率和增益必须一次提交：引擎按 `index` 定位波段，分两次发会中间闪一下旧值。
/// 返回值 `{index, revision}`。
pub fn set_eq_band(index: usize, frequency_hz: f32, gain_db: f32) -> Command {
    Command::new(
        "dsp.set_eq_band",
        json!({ "index": index, "frequency_hz": frequency_hz, "gain_db": gain_db }),
    )
}

/// 保存当前设置为预设。
///
/// 引擎把当前 settings 快照写成用户预设文件（`$XDG_DATA_HOME/voxficere/presets/*.vxf`），
/// 返回 `{name, path}`。预设列表会变，界面随后要 `preset.list` 一次。
pub fn save_preset(name: &str) -> Command {
    Command::new("preset.save", json!({ "name": name }))
}

/// 载入预设。
///
/// 会一次性改很多参数（效果值、增益、EQ……），所以界面发完要立刻 `poll()`，
/// 否则要等下一次兜底轮询才看到新值。用户同名预设优先，其次才是内置预设。
pub fn load_preset(name: &str) -> Command {
    Command::new("preset.load", json!({ "name": name }))
}

/// 列预设。
///
/// 没有任何参数，`params` 填 [`Value::Null`] 即可（这条命令的 dispatch 不解析参数）。
/// 返回 `{directory, presets, builtin}`：前两者来自磁盘，`builtin` 是编译进引擎的
/// 内置名。
pub fn list_presets() -> Command {
    Command::new("preset.list", Value::Null)
}

/// 记住界面语言（引擎写进 config.toml 的 `[ui] language`）。
///
/// 返回值是完整的 `status`，调用方可以立即回填快照。`tag` 用 `Language::tag()` 的
/// 稳定形式（`zh_CN` / `en_US`），不是环境变量里的地域写法。
pub fn set_language(tag: &str) -> Command {
    Command {
        id: "ui.set_language".to_owned(),
        params: serde_json::json!({ "language": tag }),
    }
}

/// 开关开机自启。
///
/// 引擎按「自启 .desktop 文件是否存在」判断状态，没有可写的配置目录时直接拒绝。
/// 返回 `{autostart}`，不是完整快照，界面等下次轮询纠正勾选框。
pub fn set_autostart(enabled: bool) -> Command {
    Command::new("app.autostart", serde_json::json!({ "enabled": enabled }))
}

/// 读状态：快照的唯一来源（`state.changed` 触发与 2s 兜底轮询都走它）。
pub fn status() -> Command {
    Command::new("app.status", Value::Null)
}

/// 读十段频谱电平（`spectrum.get`：只读、无参数）。
///
/// 与 `status()` 不同，这条会被界面以约 30 Hz 轮询；引擎侧是无锁读，不进
/// `revision`，服务端也不会为它广播 `state.changed`（见 `automation::server` 的
/// `READ_ONLY`）。
pub fn spectrum() -> Command {
    Command::new("spectrum.get", Value::Null)
}

/// 选择输出设备；`None` = 跟随系统默认（引擎把 `name: null` 翻译成清除选择）。
///
/// 返回 `{selected, revision}`，不含完整快照，界面靠轮询纠正下拉框显示。
pub fn select_device(name: Option<&str>) -> Command {
    Command::new("device.select", json!({ "name": name }))
}

/// 切换 EQ 段数（只接受 5/10/15/20/31，引擎按白名单校验）。
///
/// 段数变化会重建 `bands`（新增段按默认频率、0 dB 补齐），界面发完立刻 `poll()`。
pub fn set_num_bands(count: usize) -> Command {
    Command::new("dsp.set_num_bands", json!({ "count": count }))
}

/// 从 `.fac` 文件导入预设（FxSound 兼容格式）。
///
/// 导入会落地成一个用户预设并加载它，界面随后要 `poll()` + `refresh_presets()`。
pub fn import_fac(path: &str) -> Command {
    Command::new("preset.import_fac", json!({ "path": path }))
}

/// 把当前设置导出成 `.fac` 文件；预设名取自文件名主干。
pub fn export_fac(path: &str) -> Command {
    Command::new("preset.export_fac", json!({ "path": path }))
}

/// 退出整个应用（引擎收到后停音频图并退出，窗口随 socket 断开而关）。
pub fn quit() -> Command {
    Command::new("app.quit", Value::Null)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn parses_spectrum_and_survives_bad_values() {
        // 正常形状。
        let mut bands = Vec::new();
        for index in 0..SPECTRUM_BANDS {
            bands.push(json!(index as f64 / SPECTRUM_BANDS as f64));
        }
        let parsed = SpectrumSnapshot::from_result(&json!({
            "bands": bands,
            "available": true,
        }));
        assert!(parsed.available);
        assert!((parsed.bands[9] - 0.9).abs() < 1e-6);

        // 缺字段 / 类型不对 / NaN / 越界：一律不 panic，按 0 与「不可用」处理。
        let parsed = SpectrumSnapshot::from_result(&json!({}));
        assert!(!parsed.available);
        assert_eq!(parsed.bands, [0.0; SPECTRUM_BANDS]);

        let parsed = SpectrumSnapshot::from_result(&json!({
            "bands": [null, "x", 5.0, -1.0],
            "available": "yes",
        }));
        assert!(!parsed.available);
        // 5.0 与 -1.0 被钳到 1.0 与 0.0，其余（null/"x"）与缺位补零。
        assert_eq!(
            parsed.bands,
            [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );

        // 多出来的段被截断（上游若改段数，界面也不炸）。
        let long: Vec<Value> = (0..20).map(|_| json!(1.0)).collect();
        let parsed = SpectrumSnapshot::from_result(&json!({ "bands": long, "available": true }));
        assert_eq!(parsed.bands, [1.0; SPECTRUM_BANDS]);
    }

    #[test]
    fn spectrum_command_has_no_params() {
        // 契约：`spectrum.get` 无参数，界面不拼任何字段（引擎那边也是无参分支）。
        let command = spectrum();
        assert_eq!(command.id, "spectrum.get");
        assert!(command.params.is_null());
    }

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
            "num_bands": 10,
            "effects": { "fidelity": 5.0, "ambience": 2.0, "bass": 6.0 },
            "bands": [{ "frequency_hz": 62.5, "gain_db": 3.0 }],
            "autostart": true,
            "ui_language": "zh_CN",
            "devices": {
                "devices": [
                    { "name": "alsa_output.a", "description": " speakers ", "is_default": true },
                    { "name": "alsa_output.b" },
                    { "description": "缺 name 的坏项" }
                ],
                "selected": "null-sink",
                "device_count": 2
            },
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
        assert_eq!(snapshot.num_bands, 10);
        assert!(snapshot.autostart);
        assert_eq!(snapshot.ui_language.as_deref(), Some("zh_CN"));
        assert_eq!(
            snapshot.devices,
            vec![
                DeviceInfo {
                    name: "alsa_output.a".to_owned(),
                    description: " speakers ".to_owned(),
                    is_default: true,
                },
                DeviceInfo {
                    name: "alsa_output.b".to_owned(),
                    description: String::new(),
                    is_default: false,
                },
            ]
        );
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let snapshot = EngineSnapshot::from_status(&json!({ "power": true })).expect("能解析");
        assert!(snapshot.power);
        assert_eq!(snapshot.master_gain_db, 0.0);
        assert!(snapshot.bands.is_empty());
        assert_eq!(snapshot.num_bands, 0);
        assert!(snapshot.devices.is_empty());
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
        assert_eq!(select_device(None).id, "device.select");
        assert_eq!(select_device(None).params, json!({ "name": null }));
        assert_eq!(
            select_device(Some("alsa_output.a")).params,
            json!({ "name": "alsa_output.a" })
        );
        assert_eq!(set_num_bands(10).id, "dsp.set_num_bands");
        assert_eq!(set_num_bands(31).params, json!({ "count": 31 }));
        assert_eq!(
            import_fac("/tmp/a.fac").params,
            json!({ "path": "/tmp/a.fac" })
        );
        assert_eq!(
            export_fac("/tmp/a.fac").params,
            json!({ "path": "/tmp/a.fac" })
        );
        assert_eq!(quit().id, "app.quit");
    }
}
