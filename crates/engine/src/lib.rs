// SPDX-License-Identifier: AGPL-3.0-or-later
//! 引擎与命令注册表。
//!
//! 「一切都是命令」：UI、CLI、控制通道、将来的 MCP 全部通过
//! [`Engine::execute`] 走同一条路径。UI 不是特权客户端，因此不存在「UI 绕过引擎
//! 直接改 DSP」这种状态不一致。
//!
//! M0 实现的是纯状态机（设置 + 校验 + revision）。音频图在 M1 接进来，DSP 在 M2。
//!
//! # 唯一真相
//!
//! `Engine` 持有唯一一份 [`Settings`]（"用户以为现在是什么状态"）；音频图不保存
//! 参数，只保存 DSP 里已生效的副本，靠 [`Engine::sync_commands`] 单向推送。
//! 因此「读」永远看引擎（[`Engine::settings`] / `app.status`），不要反查 DSP。
//!
//! # [`Engine::execute`] 的契约
//!
//! 参数是命令行/协议层的 `id` 字符串加一个 `serde_json::Value`；成功返回该命令
//! 自己的结果 JSON，失败返回 [`CommandError`]。请求的 `seq` 不属于这一层——
//! 它由 `crates/automation` 原样回显，引擎不关心。
//!
//! 失败分五种，客户端按 [`CommandError::code`] 分支：
//!
//! | code | 触发条件 | 状态是否变化 |
//! |------|----------|--------------|
//! | `unknown_command` | id 不在注册表里 | 否 |
//! | `invalid_params` | 参数形状错：缺字段/多字段/类型不符，或 EQ 索引越界 | 否 |
//! | `rejected` | 形状对但值被拒绝：超出范围、预设名非法、设备不在列表、文件读写失败 | 否（`update` 先克隆后校验，失败整体丢弃） |
//! | `unknown_effect` | `dsp.set_effect` 的效果名不认识 | 否 |
//! | `invalid_state` | 设置本身不合法 | 只由 [`Engine::with_settings`] 产生；`execute` 不会返回它 |
//!
//! 两个「索引越界」的归属特意区分开：`dsp.set_eq_band` 的 `index` 指向不存在的
//! 段是参数形状问题（`invalid_params`），而数值超出 `gain_db` 范围是值问题
//! （`rejected`，由 `Settings::validate` 判定）。这让 UI 能把「你传错了字段」
//! 和「你调得太狠了」显示成不同的提示。
//!
//! # revision、dirty 与落盘
//!
//! - `revision` 只在 [`Engine::update`] 成功时 +1（[`Engine::load_config`] 因为整份
//!   替换状态也 +1）。只读命令（`app.status`、`stream.status`、`device.list`、`spectrum.get`、
//!   `preset.list`、`app.quit`）不动它。UI 只比较 revision 决定要不要重绘。
//! - `ui.set_language` 与 `app.autostart` 只改界面/开机偏好：置 `dirty`，**不**递增
//!   revision——它们不改变声音，也不需要音频线程重推参数。
//! - `execute` 本身从不写 `config.toml`；它只把 `dirty` 置位，由调用方在主循环里
//!   调 [`Engine::save_config_if_dirty`] 做 2 秒节流落盘（ADR-0027）。直接写文件的
//!   命令只有三个：`preset.save`（`.vxf`）、`preset.export_fac`（`.fac`）、
//!   `app.autostart`（`.desktop`）；`preset.load` / `preset.import_fac` 只读文件。
//!
//! # 校验为什么放在这一层
//!
//! 模型层（`crates/model`）只守「模型不变量」（段数属于支持档位、dB 不越界），
//! 不知道命令 id、参数 JSON 和错误码；DSP 层在音频线程上跑，不能分配内存、不能
//! 格式化错误字符串，也不该做输入校验。于是把「参数名 → 字段」的映射、错误码、
//! 回滚语义集中在这里：所有入口（UI、CLI、控制通道）因此得到完全一致的拒绝行为，
//! 这正是 AGENTS.md「参数非法时返回结构化错误，不允许 panic 或静默截断」的落点。

use std::sync::Arc;

use serde_json::{Value, json};
use thiserror::Error;

use voxficere_dsp::{CommandQueue, DspCommand, NUM_BANDS, SpectrumBands};

use voxficere_audio_io::{DeviceInfo, StreamStats};
use voxficere_model::{
    BALANCE_LIMIT_DB, EQ_BAND_COUNTS, Effect, MASTER_GAIN_LIMIT_DB, MAX_EQ_BANDS, Settings,
};

/// 命令注册表 + 当前状态。
///
/// 字段分三组：
/// - **权威状态**：`settings` 与它的版本号 `revision`；
/// - **外部世界的快照**：设备列表、流统计，由主循环用 `set_*` 注入（引擎自己不做
///   设备枚举——那会是命令线程里的阻塞 IO）；
/// - **持久化与偏好**：配置文件/预设目录/自启文件路径，以及「自上次写盘后有没有
///   变过」的 `dirty` 标记。
///
/// 引擎不含音频图，只有一个无锁 [`CommandQueue`] 句柄；音频线程从不回调进这里。
#[derive(Debug)]
pub struct Engine {
    settings: Settings,
    revision: u64,
    stats: StreamStats,
    devices: Vec<DeviceInfo>,
    /// 往音频线程下达参数的队列（M3 接入；`None` 表示当前没有活着的音频图）。
    commands: Option<Arc<CommandQueue>>,
    /// 十段频谱电平的读取端（`None` 表示没有音频图，`spectrum.get` 回全零）。
    ///
    /// 它和 `commands` 是一对反方向句柄：`commands` 由引擎写给音频线程，这个由
    /// 音频线程写给引擎（内部是十个原子字，音频线程不加锁、不分配）。
    spectrum: Option<Arc<SpectrumBands>>,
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
    /// 等价于 [`Engine::new`]。
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// 用默认设置构造。
    ///
    /// 这是一个「不落盘、无设备、无音频队列」的纯状态机：`Settings::default()`
    /// 就是出厂值（Fidelity 5.0、其余效果 0、EQ 关、处理开启，见 ADR-0029）。
    /// 自启路径在这里尝试解析真实位置，解析失败（比如没有 `$XDG_CONFIG_HOME`）
    /// 就留 `None`，等 `app.autostart` 命令时诚实拒绝。
    pub fn new() -> Self {
        Self {
            settings: Settings::default(),
            revision: 0,
            stats: StreamStats::default(),
            devices: Vec::new(),
            commands: None,
            spectrum: None,
            presets_dir: None,
            config_path: None,
            dirty: false,
            ui_language: None,
            autostart_path: voxficere_format::autostart::autostart_file().ok(),
        }
    }

    /// 用给定设置构造（会先校验）。
    ///
    /// 校验失败返回 [`CommandError::InvalidState`]：与命令执行中的「参数被拒绝」
    /// 不同，这里是调用方给了一整份自相矛盾的状态（例如段数不在支持档位），
    /// 构造出来只会让后续 DSP 重建失败，所以直接拒绝。
    /// 初始 `dirty = true`：这份设置还没落过盘，调用方应尽快
    /// [`Engine::save_config_if_dirty`]。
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
            spectrum: None,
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
    ///
    /// 注意它不是协议里的 `seq`：`seq` 按请求回显，`revision` 是状态快照的版本，
    /// 多个客户端看到的是同一个增长序列。`load_config` 整份替换状态时也 +1。
    /// `saturating_add` 只是防 u64 回绕的兜底，实际跑不到。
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
    ///
    /// 完整的返回约定（错误码、revision/dirty 何时变、回滚语义）见[模块文档](self)；
    /// 这里按分支逐条说明参数与返回值。所有分支都不 panic：坏输入只会变成
    /// [`CommandError`]。
    ///
    /// # 只读命令
    ///
    /// - `app.status`：整个 [`Engine::status_json`]（UI 一次拿全量快照）；
    /// - `stream.status`：`active_streams` / `latency_ms` / `xruns` / `bypassed`；
    /// - `device.list`：设备列表 + 当前选择（扫描未完成时列表为空，不算错误）；
    /// - `spectrum.get`：十段频谱电平 + `available`（没有音频图时是全零，不算错误）；
    /// - `preset.list`：预设目录、用户预设名（排序）、内置预设名；
    /// - `app.quit`：只回 `{"quit":true}`，真正的退出由控制服务端/主循环完成。
    ///
    /// # 会改状态并递增 revision 的命令
    ///
    /// `device.select`、`preset.load`、`preset.import_fac`、`dsp.set_power`、
    /// `dsp.set_effect`、`dsp.set_master_gain`、`dsp.set_balance`、`dsp.set_leveling`、
    /// `dsp.set_eq`、`dsp.set_eq_band`、`dsp.set_num_bands` —— 它们全部经
    /// [`Engine::update`] 提交，因此「要么整体生效，要么完全不变」。
    ///
    /// # 只改偏好、不递增 revision 的命令
    ///
    /// `ui.set_language`、`app.autostart`：置 `dirty`（UI/自启偏好也要持久化），
    /// 但不影响音频状态；`app.autostart` 直接写/删 `.desktop` 文件。
    ///
    /// # 直接写文件的命令
    ///
    /// `preset.save`（`.vxf`）、`preset.export_fac`（`.fac`）、`app.autostart`
    /// （`.desktop`）。它们的状态变更（如有）与文件写入不在一个事务里：文件写
    /// 成功了但返回错误是不可能的，可反过来「状态没变、文件已写」是正常的
    /// （例如存预设不改当前设置）。
    pub fn execute(&mut self, id: &str, params: Value) -> Result<Value, CommandError> {
        match id {
            // 全量状态快照：字段见 status_json。只读，不动 revision。
            "app.status" => Ok(self.status_json()),
            // 只读的流统计。`bypassed` 是派生值（没有活流或处理被绕过时为 true），
            // 客户端不必自己判断 stats 各项的组合。
            "stream.status" => Ok(json!({
                "active_streams": self.stats.active_streams,
                "latency_ms": self.stats.latency_ms,
                "xruns": self.stats.xruns,
                "bypassed": self.stats.is_bypassed(),
            })),
            // 十段频谱电平（0..1）。只读，读的是音频线程刚发布的最近一帧：
            // 不经过主循环搬运，也不进 `revision`。
            //
            // 没有音频图时（`--command`、只跑命令的场景）回全零并标
            // `available=false`，而不是报错——UI 用这个标志决定画柱子还是画骨架，
            // 图没起来是正常状态，不该变成一个错误弹窗。
            "spectrum.get" => {
                let bands = self
                    .spectrum
                    .as_ref()
                    .map(|bands| bands.load().to_vec())
                    .unwrap_or_else(|| vec![0.0; NUM_BANDS]);
                Ok(json!({
                    "bands": bands,
                    "available": self.spectrum.is_some(),
                }))
            }
            // 引擎不是事件循环，退出没有副作用：回执交给协议层，
            // 由控制服务端置停止标志、主循环在下一个 tick 收尾。
            "app.quit" => Ok(json!({ "quit": true })),
            // 设备列表快照。`selected` 可能暂时不在列表里（设备刚拔掉），
            // 那种情况由 reconcile_output_device 纠正。
            "device.list" => Ok(self.devices_json()),
            "ui.set_language" => {
                let args: SetLanguage = parse(params)?;
                if let Some(tag) = &args.language {
                    // 白名单而不是「任意 BCP-47」：i18n 目前只有两套文案，
                    // 收下 de_DE 只会让界面回落到英文却把垃圾写进配置。
                    if !UI_LANGUAGES.contains(&tag.as_str()) {
                        return Err(CommandError::Rejected(format!(
                            "界面语言只支持 {UI_LANGUAGES:?}，收到 {tag}"
                        )));
                    }
                    // 设成同一个值不算改动，不置 dirty（避免无意义的磁盘写）。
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
                // `--command`/`--headless` 与测试里没有可写的配置目录：
                // 明确拒绝，而不是假装成功。
                let Some(path) = self.autostart_path.clone() else {
                    return Err(CommandError::Rejected(
                        "当前环境没有可写的配置目录，无法设置开机自启".to_owned(),
                    ));
                };
                // 自启是文件系统事实（`enabled` ⇔ 文件存在），所以状态不另存一份：
                // 删/写失败时把原因带回去，别让 UI 显示「已开启」但实际没生效。
                voxficere_format::autostart::set_enabled_at(&path, args.enabled).map_err(
                    |error| CommandError::Rejected(format!("写入自启文件失败：{error}")),
                )?;
                Ok(json!({ "autostart": args.enabled }))
            }
            "device.select" => {
                let args: SelectDevice = parse(params)?;
                // 这里校验列表、`set_output_device` 不校验，原因见后者文档：
                // 这个命令来自 UI，用户是从列表里点的，按名字找不到一定是过期/伪造；
                // 而 CLI 的 `--device` 可能在设备扫描完成前就调用。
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
                // 回整个列表：UI 用一次响应就能刷新「哪些设备、哪台选中」。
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
                // 名字在这里就拦掉，避免 `../` 之类把文件写到预设目录外面。
                let path = preset_path(&dir, &args.name)?;
                let preset =
                    voxficere_format::Preset::new(args.name.clone(), self.settings.clone());
                voxficere_format::save_preset(&path, &preset)
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                // 存预设不改当前状态：不递增 revision。
                Ok(json!({ "name": args.name, "path": path.display().to_string() }))
            }
            "preset.load" => {
                let args: PresetName = parse(params)?;
                // 三级查找顺序（ADR-0033）：用户文件 → 内置直通 Default → 12 个
                // Bonus `.fac`。用户文件排第一，所以他可以把 "Default" 存成自己的
                // 参数组合并真的生效。
                let dir = self.presets_dir()?;
                let path = preset_path(&dir, &args.name)?;
                // 没有同名文件时的内置直通预设「原始音频」：关掉处理并清空全部参数。
                if !path.is_file() && voxficere_format::is_default_preset(&args.name) {
                    // 直通预设不携带设备选择：构造时把当前选择原样带回去。
                    let device = self.settings.output_device.clone();
                    let applied = voxficere_format::default_preset_settings(device);
                    self.update(|settings| {
                        *settings = applied.clone();
                        Some(())
                    })?;
                    // 返回规范名 "Default"，客户端不要回显用户的输入大小写。
                    return Ok(json!({
                        "name": voxficere_format::DEFAULT_PRESET_NAME,
                        "kind": "builtin",
                        "revision": self.revision,
                    }));
                }
                if !path.is_file()
                    && let Some(builtin) = voxficere_format::builtin(&args.name)
                {
                    // 内置 `.fac` 用 apply_to 叠到当前设置上：保留段数设置与设备
                    // 选择（ADR-0022：导入预设不改用户的 EQ 段数）。
                    let fac = builtin
                        .parse()
                        .map_err(|error| CommandError::Rejected(error.to_string()))?;
                    let applied = fac.apply_to(&self.settings);
                    self.update(|settings| {
                        *settings = applied.clone();
                        Some(())
                    })?;
                    // 名字用内置表里的规范拼写（"jazz" → "Jazz"）。
                    return Ok(json!({
                        "name": builtin.name,
                        "kind": "builtin",
                        "revision": self.revision,
                    }));
                }
                // 落到用户 `.vxf`：整体替换设置。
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
                // 与内置预设同一条路径：叠加，不替换段数/设备。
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
                // `.fac` 里的预设名取自文件名主干；文件名叫 `导出` 之类时用兜底名，
                // 保证 `.fac` 的第一段永远非空。
                let name = std::path::Path::new(&args.path)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("voxficere")
                    .to_owned();
                let fac = voxficere_format::fac::FacPreset::from_settings(name, &self.settings);
                let text = voxficere_format::fac::to_fac(&fac);
                // 原子替换：写一半被 kill 也不会留下半截 `.fac`。
                voxficere_format::atomic_write(std::path::Path::new(&args.path), text.as_bytes())
                    .map_err(|error| CommandError::Rejected(error.to_string()))?;
                // 导出只含声音参数，不含本机设备选择。
                Ok(json!({ "path": args.path, "bands": fac.bands.len() }))
            }
            "dsp.set_power" => {
                let args: SetPower = parse(params)?;
                self.update(|settings| {
                    settings.power = args.power;
                    Some(())
                })?;
                // 回全量状态：托盘勾选与主界面开关共享这一条响应。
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
                // 返回规范的 id 与值，客户端可据此校正自己的别名（如 "dynamic_boost"）。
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
                // 字段名沿用模型的 `volume_leveling_db`；实际是 0–4 的档位（无量纲），
                // 不是 dB——DSP 侧再映射成目标 RMS。
                Ok(json!({ "volume_leveling_db": args.db, "revision": self.revision }))
            }
            "dsp.set_eq" => {
                let args: SetEqOn = parse(params)?;
                self.update(|settings| {
                    settings.eq.on = args.on;
                    Some(())
                })?;
                // 只切总开关，各段增益保留（用户关掉再打开，曲线还在）。
                Ok(json!({ "eq_on": args.on, "revision": self.revision }))
            }
            "dsp.set_eq_band" => {
                let args: SetEqBand = parse(params)?;
                self.update(|settings| {
                    // 索引不存在时 `get_mut` 返回 None，`update` 把它翻成
                    // `invalid_params("索引越界")`；数值越界则交给 validate 判 `rejected`。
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
                // 只接受 5/10/15/20/31：DSP 的频段表是按这几档预分配的（ADR-0011），
                // 任意段数会让 DSP 重建失败。`> MAX_EQ_BANDS` 是防御性冗余检查
                // （当前表已保证），留着是为了将来加档位时不会静默越界。
                if !EQ_BAND_COUNTS.contains(&args.count) || args.count > MAX_EQ_BANDS {
                    return Err(CommandError::InvalidParams(format!(
                        "count 必须是 {:?} 之一，收到 {}",
                        EQ_BAND_COUNTS, args.count
                    )));
                }
                self.update(|settings| {
                    // resize 只是截断尾部或追加 1 kHz/0 dB 的段，不会把已有段重排成
                    // 新档位的标准频率表；新段的频率由客户端用 `dsp.set_eq_band` 自己设。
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
            // 未注册的 id 一律 UnknownCommand：客户端可以据此提示「版本不匹配」。
            other => Err(CommandError::UnknownCommand(other.to_owned())),
        }
    }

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
    /// 名字设错（或设备确实不在）时，下一轮 reconcile 会把它清成「跟随系统默认」。
    pub fn set_output_device(&mut self, name: Option<String>) {
        // 同值早退：避免一次无意义的状态变更（revision 会跳、UI 会重绘）。
        if self.settings.output_device == name {
            return;
        }
        // 这里忽略错误是安全的：`Option<String>` 无需校验，`validate` 不会拒绝它；
        // 保留 `let _` 是因为 `update` 的签名对调用方统一。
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
    ///
    /// 调用方必须**先** [`Engine::set_devices`]、再调这里：设备列表为空（扫描还没
    /// 完成）时，任何非 `None` 的选择都会被判成失效并清掉。同理，`--device` 指定的
    /// 名字要等真实枚举结果里出现，才不会被这一轮纠正掉。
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

    /// 刷新已知的真实输出设备（启动扫描、设备插拔时由 IO 层推过来）。
    ///
    /// 引擎不自己做枚举：枚举是可能阻塞的系统调用，不能放在命令处理路径上。
    /// 推送方是 `apps/voxficere` 的主循环（每个 tick 与设备事件各一次）。
    pub fn set_devices(&mut self, devices: Vec<DeviceInfo>) {
        self.devices = devices;
    }

    /// 已知的真实输出设备。
    ///
    /// 这是最近一次 `set_devices` 的快照，可能落后于真实硬件；需要「此刻是否还在」
    /// 的判断请用 [`Engine::reconcile_output_device`] 的结果，而不是反复比对这个列表。
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// `device.list` / `device.select` 的响应体。
    ///
    /// `devices` 每项只有 `name` / `description` / `is_default` 三个字段（够 UI 渲染
    /// 列表与默认标记）；`selected` 是配置里的名字，可能暂时不在列表里——这正是
    /// reconcile 存在的理由，客户端看到这种组合不要自己清空选择。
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

    /// `app.status` / `dsp.set_power` 的响应体：一次给全 UI 需要的状态。
    ///
    /// - `effects` 是对象而不是数组，因为客户端按 id 取（`status.effects.bass`）；
    /// - `bands` 与 `settings.eq.bands` 同序，长度等于 `num_bands`；
    /// - `output_device` 是配置里的选择（`null` = 跟随系统），不是当前实际播放的设备；
    /// - `stats` 是主循环最近一次 `set_stats` 的快照，不实时。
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
    ///
    /// 契约：
    /// 1. 先克隆当前设置到 `candidate`，`mutate` 只改克隆体；
    /// 2. `mutate` 返回 `None` 表示「目标不存在」（目前只有 EQ 段索引越界），
    ///    翻成 `invalid_params`；
    /// 3. `candidate.validate()` 失败翻成 `rejected`（值越界、段数不支持等）；
    /// 4. 只有前两步都成功才原样替换 + `revision += 1` + 置 `dirty` + 推 DSP。
    ///
    /// 因此失败时 `settings`、`revision`、`dirty` 三者都保持在调用前的值——这是
    /// 「参数非法不留半截状态」的实现方式，不要改成「先改再校验失败回写」。
    /// `sync_commands` 在提交之后调用，所以音频线程永远看不到被拒绝的中间态。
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

    /// 当前自启是否启用（以文件存在为准）。
    ///
    /// 没有可写目录（`autostart_path == None`）时恒为 `false`：不假装支持。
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

    /// 指定配置文件路径（`None` = 不落盘）。
    ///
    /// 在 `load_config` 之前调用；`None` 时 `save_config_if_dirty` 永远返回
    /// `Ok(false)`，这是 `--headless --duration` 与测试不碰用户配置的方式。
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
    ///
    /// - `Fresh`：文件不存在，用出厂默认值；
    /// - `Loaded`：正常读入；
    /// - `Recovered(_)`：文件坏了，用出厂值并带上原因。
    ///
    /// `dirty` 设为 `source.is_default()`：前两种来源（Fresh/Recovered）都会让下一次
    /// `save_config_if_dirty` 真的写盘——首次启动留下 `config.toml`，坏文件被自动
    /// 修复覆盖；只有 `Loaded` 才认为盘上已是最新。revision +1 是因为整份状态被替换。
    /// UI 语言偏好与声音参数一起恢复；若音频队列已接上，这里也会整份重推一遍。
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
    ///
    /// 只有「`dirty` 且配置了路径」才真的落盘（`Ok(false)` 表示这次什么也没做）。
    /// 写入是原子的（临时文件 + rename，见 `voxficere_format`），`ui.language` 与
    /// 声音设置写进同一份 `config.toml`。
    ///
    /// 失败时**不清** `dirty`：这样下一轮节流保存会重试，不会因为一次磁盘错误
    /// 就把未保存的改动永久丢掉。创建父目录失败也按失败处理并带路径说明。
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

    /// 预设目录：测试覆盖优先，否则走 XDG 用户数据目录。
    ///
    /// 解析失败（没有 `$XDG_DATA_HOME`/`$HOME`）会变成 `Rejected` 而不是 panic 或
    /// 悄悄用当前目录——写错地方比报错更难查。
    fn presets_dir(&self) -> Result<std::path::PathBuf, CommandError> {
        match &self.presets_dir {
            Some(dir) => Ok(dir.clone()),
            None => voxficere_format::paths::presets_dir()
                .map_err(|error| CommandError::Rejected(error.to_string())),
        }
    }

    /// 接上音频图的参数队列（启动时由 `apps/voxficere` 调用）。
    ///
    /// 接上的瞬间立刻整份推一次：音频线程可能已经被创建并跑了一会儿默认值，
    /// 这里要保证它从「引擎认为正确的状态」开始。
    pub fn set_command_queue(&mut self, commands: Arc<CommandQueue>) {
        self.commands = Some(commands);
        self.sync_commands();
    }

    /// 接上音频图的频谱发布槽（启动时在 `AudioGraph::new` 之后由 `apps/voxficere` 调用）。
    ///
    /// 与 [`Self::set_command_queue`] 是两个方向：那边是引擎写音频线程，这边是读。
    /// 不接也能工作——`spectrum.get` 会回全零并标 `available=false`。
    pub fn set_spectrum(&mut self, spectrum: Arc<SpectrumBands>) {
        self.spectrum = Some(spectrum);
    }

    /// 列出预设目录里的 `.vxf` 名字（按名字排序）。
    ///
    /// 目录不存在或不可读时返回空列表而不是错误：`preset.list` 是 UI 每次打开
    /// 预设面板都会调的只读查询，一个新用户还没有预设目录是正常状态。
    fn preset_names(&self, dir: &std::path::Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            // 只认 `.vxf`：目录里可能有 `.fac`、备份文件、编辑器的临时文件。
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "vxf"))
            .filter_map(|entry| {
                entry
                    .path()
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_owned)
            })
            .collect();
        // 排序保证 UI 列表稳定（readdir 顺序跟文件系统相关）。
        names.sort();
        names
    }

    /// 把当前设置整份推给音频线程。
    ///
    /// 队列是「丢了就丢了」的语义（满则丢），所以这里只在状态真的变化时推；
    /// 推失败（队列满）不影响控制面的返回值——下一次改状态会再推一遍。
    ///
    /// 每次推的是全量快照（6 条全局命令 + 每段 EQ + 5 个效果值），而不是增量：
    /// 量很小（最多 42 条），全量让「音频线程状态 = 引擎状态」不需要版本协商；
    /// 顺序上先总线开关/增益，再逐段、再逐效果，DSP 侧可以边收边重建。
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
        // `effects.values` 的下标就是 `Effect::ALL` 的下标（与 DSP 的约定一致），
        // 所以直接按下标推，不需要再做名字映射。
        for (index, value) in settings.effects.values.iter().enumerate() {
            out.push(DspCommand::EffectValue {
                effect: index as u8,
                value: *value,
            });
        }
        for command in out {
            // 满队列丢命令是预期行为：下次 update 会重推全量。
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
    /// 单层文件名（不含 `.vxf` 后缀），大小写不敏感地匹配内置预设。
    name: String,
}

/// 以路径为参数的命令（`.fac` 导入/导出）。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetPath {
    /// 文件系统路径，原样交给 `std::fs`；相对路径相对进程工作目录。
    path: String,
}

/// 预设名只能是单层文件名，防止 `../` 越出预设目录。
///
/// 拒绝四种写法：空串、含 `/`、含 `\`、以及 `.`/`..`。注意这里不做单独的
/// 「去掉空格/控制字符」清洗——预设名最终只是拼一个文件名，非法部分由这里拦，
/// 不做静默改写（AGENTS.md：不允许静默截断）。
fn preset_path(dir: &std::path::Path, name: &str) -> Result<std::path::PathBuf, CommandError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err(CommandError::Rejected(format!(
            "预设名 {name} 不合法：不能为空、不能包含路径分隔符"
        )));
    }
    Ok(dir.join(format!("{name}.vxf")))
}

/// 把命令参数反序列化成对应结构体。
///
/// 所有参数结构体都带 `#[serde(deny_unknown_fields)]`（唯一的例外是
/// [`SetAutostart`]，见其文档），因此「缺字段」「多字段」「类型不符」都会在这里
/// 变成 `invalid_params`，serde 的错误文本会带上字段名。数值范围不在这里查——
/// 那是 `Settings::validate` 的职责，对应 `rejected`。
fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, CommandError> {
    serde_json::from_value(params).map_err(|error| CommandError::InvalidParams(error.to_string()))
}

/// `dsp.set_power` 的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPower {
    /// `true` 处理音频，`false` 直通（但流还在）。
    power: bool,
}

/// `dsp.set_effect` 的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEffect {
    /// 效果 id（`crates/model/src/lib.rs` 的 `Effect::id`，如 `"fidelity"`、`"bass"`）。
    effect: String,
    /// 效果强度，范围 0–10（上游 0–100 的中文刻度除以 10），越界由 validate 拒绝。
    value: f32,
}

/// `dsp.set_master_gain` / `dsp.set_balance` / `dsp.set_leveling` 共用的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDb {
    /// 单位见命令：主增益/平衡是 dB（±20），音量均衡是 0–4 档。
    db: f32,
}

/// `dsp.set_eq` 的参数。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEqOn {
    /// 总线 EQ 开关；关掉时各段增益保留。
    on: bool,
}

/// `dsp.set_eq_band` 的参数。
///
/// 两个字段都可选：只调增益时不必重复传频率，对调曲线时也可以只改频率。
/// 一个都不传是合法的空操作（会成功并 bump revision），这让 UI 能把两个滑块
/// 的 drag 事件统一成同一种调用。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEqBand {
    /// 段下标，必须小于当前段数；越界返回 `invalid_params`。
    index: usize,
    /// 中心频率（Hz），模型校验闭区间 10–24000：低于 10 Hz 没有听感意义，
    /// 高于 24 kHz 超过常见采样率的奈奎斯特频率。
    frequency_hz: Option<f32>,
    /// 该段增益（dB），范围 ±12（UI 滑块范围；DSP 侧 ±20 只是安全夹取）。
    gain_db: Option<f32>,
}

/// `dsp.set_num_bands` 的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetNumBands {
    /// 必须是 5/10/15/20/31 之一（`EQ_BAND_COUNTS`）。
    count: usize,
}

/// `device.select` 的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectDevice {
    /// `null` 表示跟随系统默认设备。
    name: Option<String>,
}

/// `ui.set_language` 的参数。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLanguage {
    /// `null` 表示跟随系统区域设置。
    language: Option<String>,
}

/// `app.autostart` 的参数。
///
/// 注意：这个结构体**没有** `#[serde(deny_unknown_fields)]`，因此多余字段会被
/// 静默忽略（其余命令参数都会拒绝多余字段）。这里如实记录现状：如果后续要统一
/// 严格性，加属性即可，但那是行为变更，不属于注释任务。
#[derive(Debug, serde::Deserialize)]
struct SetAutostart {
    /// `true` 写自启文件，`false` 删掉。
    enabled: bool,
}

/// 界面语言白名单（与 `crates/ui-egui/src/i18n.rs` 的 `Language::tag` 一致）。
///
/// 用白名单而不是格式校验，是因为「合法的 BCP-47」不等于「我们翻译过」；
/// 收下 `de_DE` 会让界面回落英文但配置里留下一个永远匹配不上的 tag。
const UI_LANGUAGES: [&str; 2] = ["zh_CN", "en_US"];

/// 命令错误。全部可序列化，控制通道直接回给客户端。
///
/// 变体的取舍见模块文档的表格；这里的 `#[error]` 文本是给人读的，
/// 机读请用 [`CommandError::code`]。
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
    ///
    /// 这些字符串是协议的一部分（UI、CLI、脚本都按它判断），改名等于破坏兼容；
    /// 人类可读的原因在 `Display` 里，不要拿它来分支。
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
///
/// 不是校验实现（真值在 `crates/model/src/lib.rs` 的常量里，这里只是导出成 JSON
/// 给 UI 滑块设边界、给文档生成用）。两个字段是说明字符串而不是数值区间：
/// `device_select` 的 `null` 语义、`app_autostart` 的行为，无法用 `[min,max]` 表达。
/// `volume_leveling_db` 的 0–4 是**档位**，不是 dB，尽管字段名带 `_db`。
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

    //! 这些测试是 `execute` 契约的可执行版本：全部只经公开接口（`execute` /
    //! `settings` / `revision` / `set_*`）断言，不碰私有字段。
    //!
    //! 分组守住的东西：
    //! - **错误码与回滚**：越界 → `rejected` 且 settings/revision 都不动；
    //!   未知效果与未知命令分开；多余字段 → `invalid_params`；
    //! - **命令副作用**：每次成功的 `update` 把全量参数推进 `CommandQueue`；
    //!   `app.autostart` 真的写/删 `.desktop` 文件；
    //! - **设备**：列表/选择/`null` 语义、设备消失后的回落、CLI 覆盖先于 reconcile；
    //! - **持久化**：配置与预设往返、坏配置回落到默认、无路径时不写盘、
    //!   首次启动把出厂值落盘；
    //! - **预设查找顺序**：用户文件 > 内置 Default > Bonus `.fac`，名字大小写不敏感；
    //! - **`.fac` 导入导出**：效果值按 `Main` 顺序重排、EQ 段叠加不替换段数。

    #[test]
    fn autostart_command_writes_and_removes_the_desktop_file() {
        // 契约：`enabled: true` 落一个自启文件、`false` 删掉；`app.status.autostart`
        // 与文件是否存在一致。用临时目录，绝不碰真实 `~/.config`。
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
        // 契约：`set_command_queue` 接上立刻整份推一次；之后每个成功的 update 再推。
        // 效果下标就是 `Effect::ALL` 的下标（bass = 4），DSP 依赖这个约定。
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
        // 契约：成功的状态修改正好 +1 revision；`dsp.set_power` 回整个 status。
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
        // 契约（回滚）：值越界 → `rejected`，且 settings 与 revision 都保持原样，
        // 不会有「改了一半」的中间态。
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
        // 契约：效果名不认识与命令 id 不认识是两个错误码，客户端可分别提示。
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
        // 契约：参数结构 `deny_unknown_fields`——拼错字段名不会被静默忽略，
        // 否则用户会以为设置生效了。
        let mut engine = Engine::new();
        let error = engine
            .execute("dsp.set_power", json!({"power": true, "sneaky": 1}))
            .unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[test]
    fn eq_band_update_and_bounds() {
        // 契约：`dsp.set_eq_band` 只改给出的字段；索引越界是 `invalid_params`
        // （参数指向不存在的段），不是 `rejected`。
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
        // 契约：段数只收 `EQ_BAND_COUNTS` 里的值（DSP 预分配表按这几档建）。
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

    /// 两台假设备：一台系统默认（内置声卡），一台非默认（蓝牙耳机）。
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
        // 契约：`device.list` 带 device_count / 名字 / 默认标记 / 当前选择。
        let mut engine = Engine::new();
        engine.set_devices(sample_devices());
        let result = engine.execute("device.list", json!({})).unwrap();
        assert_eq!(result["device_count"], json!(2));
        assert_eq!(result["devices"][0]["name"], json!("alsa_output.a"));
        assert_eq!(result["selected"], json!(null));
    }

    #[test]
    fn device_select_accepts_known_and_rejects_unknown() {
        // 契约：只接受列表里存在的名字（否则 `rejected`）；`null` = 跟随系统默认，
        // 且「选已知设备 → 选 null」是两次独立的状态变更（revision 1 → 2）。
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
        // 契约：设备还在 → 不动作（返回 false）；设备消失 → 回落成 None 并返回
        // 一次 true；回落之后再调不会反复触发（避免每个 tick 都重建播放流）。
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
        // 契约：`set_output_device` 不做列表校验（命令行可先于扫描到达），
        // 陈旧/拼错的名字由下一次 reconcile 清掉。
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
        // 契约：status/limits 都能直接序列化给 UI；出厂段数是 10（模型默认）。
        let mut engine = Engine::new();
        let status = engine.execute("app.status", json!({})).unwrap();
        assert_eq!(status["num_bands"], json!(10));
        assert!(limits()["num_bands"].is_array());
    }

    #[test]
    fn presets_round_trip_through_disk() {
        // 契约：save/list/load 往返；load 把保存时的效果值原样恢复。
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
        // 契约：内置预设 = 12 个上游 Bonus + 1 个直通 Default，Default 排第一；
        // 用户目录为空时 `presets` 是空数组（不是错误）。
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
        // 契约：目录里没有同名 `.vxf` 时用内置 `.fac`；效果值按 `Main` 顺序重排后
        // 落进模型（Jazz 的 Fidelity/Surround/Bass 与上游一致）；名字大小写不敏感。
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
        // 契约（ADR-0033）：Default = 关处理 + 全部参数归零（EQ 关、增益 0），
        // 但**保留**本机输出设备选择——预设描述声音，不描述输出路由。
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
        // 契约：用户文件优先于内置同名预设——他可以把 "Default" 存成自己的参数。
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
        // 契约：用户目录没有、内置也没有 → `rejected`（不是「静默无操作」）。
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
        // 契约：语言写进 config.toml 并能读回；未知 tag `rejected`（不落垃圾）；
        // `null` 清空成「跟随系统」。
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
        // 契约：首次启动（无 config）用出厂值 Fidelity 5.0/其余 0/EQ 关，并立刻把
        // 它写盘，否则下次启动又被当成首次；第二次 load 必须返回 Loaded。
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
        // 契约：改动 → 保存 → 新引擎读回；没有改动时第二次保存是 no-op
        // （`dirty` 已被清掉，不会反复写盘）。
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
        // 契约：坏配置不阻塞启动——回落默认值并返回 `Recovered(原因)`，
        // 随后那次 save_config_if_dirty 会把坏文件覆盖掉。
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
        // 契约：没配路径（--headless/测试）时保存永远返回 Ok(false)，不 panic。
        let mut engine = Engine::new();
        engine
            .execute("dsp.set_effect", json!({ "effect": "bass", "value": 4.0 }))
            .unwrap();
        assert!(!engine.save_config_if_dirty().unwrap());
    }

    #[test]
    fn preset_name_cannot_escape_the_directory() {
        // 契约：预设名是单层文件名——`../evil`、含分隔符、空串、`..` 全部 `rejected`。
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
        // 契约：导入按 `Main` 顺序重排（Main 1 = Surround 2.0、Main 5 = Bass 6.0），
        // EQ 只叠前 N 段（62.5 Hz / +4.5 dB）；导出再解析能对上 `eq_on` 与 Bass。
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

    #[test]
    fn spectrum_get_reports_available_and_latest_frame() {
        // 契约一：没有音频图时也成功，回十段全零并标 available=false——
        // `--command` 模式下 UI/脚本不该看到错误。
        let mut engine = Engine::new();
        let result = engine.execute("spectrum.get", json!({})).unwrap();
        assert_eq!(result["available"], json!(false));
        assert_eq!(result["bands"].as_array().unwrap().len(), NUM_BANDS);
        assert!(
            result["bands"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v == &json!(0.0))
        );

        // 契约二：接上发布槽后读到的就是音频线程写进去的那一帧，
        // 且 command 不动 revision（只读）。
        let bands = SpectrumBands::new();
        bands.store(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0]);
        engine.set_spectrum(bands.clone());
        let revision = engine.revision();
        let result = engine.execute("spectrum.get", json!({})).unwrap();
        assert_eq!(result["available"], json!(true));
        let reported: Vec<f32> = result["bands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_f64().unwrap() as f32)
            .collect();
        assert_eq!(reported, bands.load());
        assert_eq!(engine.revision(), revision);

        // 契约三：非有限值不许穿过发布槽（UI 会把 NaN 画成空白）。
        bands.store(&[f32::NAN; NUM_BANDS]);
        assert!(bands.load().iter().all(|value| *value == 0.0));
    }
}
