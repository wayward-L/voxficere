// SPDX-License-Identifier: AGPL-3.0-or-later
//! egui 主界面（FxSound 布局的复刻，ADR-0035）。
//!
//! 薄客户端：所有操作都翻译成控制通道命令（[`crate::state`]），渲染只读本地快照。
//! 没有 `/dev` 服务端时也要能启动，只是把错误显示出来而不是崩掉。
//!
//! # 布局（对齐上游 `FxProView`，「频谱隐藏」形态）
//!
//! 内容区固定 1040 宽、按窗口居中：
//! - 顶行（y=12）：品牌竖条 + 名称；右侧状态/错误、电源按钮、汉堡菜单；
//! - 双下拉框（y=56）：预设（40, 470×40）+ 输出设备（530, 470×40）；
//! - 控制区（y=112）：左侧效果/高级控制面板（40, 168×257，`crate::controls`），
//!   右侧 EQ 面板（224, 776×257，`crate::equalizer`）。
//!
//! 频谱区域不画：DSP 有 spectrum 模块但控制通道没有 `spectrum.get`，伪造实时
//! 曲线会骗人；上游本身也有「隐藏频谱」的形态，布局坐标就是按它取的。
//!
//! # 状态同步方式
//!
//! 界面状态是**拉**的：`logic()` 里每帧检查是否需要，需要的条件有两个——控制通道
//! 推来了 `state.changed` 事件，或距上次轮询超过 [`POLL_INTERVAL`]（兜底，防止漏
//! 事件或事件通道断开）。真正拉取是发一条 `app.status`，把返回的 JSON 解析成
//! [`EngineSnapshot`]。
//!
//! 事件不携带数据、只当「该刷新了」的信号：快照永远以 `app.status` 的结果为准，
//! 这样同一个状态不会被两套来源写出两种值。命令的返回值里若恰好带了新状态
//! （`dsp.set_power`、`ui.set_language` 等返回完整 status），会直接拿来更新快照，
//! 省掉一次往返。
//!
//! # 线程
//!
//! 所有方法都跑在 egui 的主线程上（`eframe::App` 的回调），控制通道的读线程在
//! `ControlClient` 内部，事件经 `mpsc` 送过来。`Intent` 通道来自桌面集成层
//! （托盘/热键），由 `apps/voxficere` 转发。

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::Value;
use voxficere_automation::ControlClient;
use voxficere_model::Effect;

use crate::i18n::{Language, Strings};
use crate::state::{self, Command, EngineSnapshot, SpectrumSnapshot};
use crate::theme::{self, Palette};
use crate::{APP_NAME, Tokens, controls, equalizer, settings, widgets};

/// 轮询间隔。
/// 状态兜底轮询；正常情况下事件会先把界面叫醒。
///
/// 2 s 是「最坏情况下状态有多旧」的上限：事件通道正常时根本走不到它，但如果
/// 服务端重启、事件丢失，界面最多 2 s 后自己纠正。
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 收事件的重绘节奏（事件只在重绘时才被读到）。
///
/// egui 是惰性的：没有重绘就不会调 `logic()`，通道里的事件也就没人取。这里用
/// `request_repaint_after` 保证至少每 250 ms 醒一次去 `try_event`；比每帧重绘
/// 省电，又比 2 s 轮询跟手。
const REPAINT_INTERVAL: Duration = Duration::from_millis(250);

/// 频谱的采样节奏（约 30 Hz）。
///
/// DSP 侧的频谱每 40 ms 刷新一次，取 30 Hz 是为了柱子看起来连续、又不至于每帧
/// 都发一次命令。它只在「上一帧真的画过」时才跑，见 `logic()`。
const SPECTRUM_INTERVAL: Duration = Duration::from_millis(33);

/// 内容区固定宽度（对齐 `FxProView::WIDTH`）。
const CONTENT_WIDTH: f32 = 1040.0;
/// 内容区左边距（下拉框与面板的 x，对齐上游）。
const CONTENT_LEFT: f32 = 40.0;
/// 下拉框尺寸与右列 x（对齐 `FxProView` 的 470×40 @ 40 / 530）。
const COMBO_WIDTH: f32 = 470.0;
const COMBO_HEIGHT: f32 = 40.0;
const COMBO_Y: f32 = 56.0;
const RIGHT_COLUMN_X: f32 = 530.0;
/// 控制区 y（对齐上游无频谱时的 88 + 顶行占位）。
const CONTROLS_Y: f32 = 112.0;
/// 左侧控制面板与 EQ 面板的间距。
const PANEL_GAP: f32 = 16.0;

/// 主窗口应用。
///
/// 所有字段都是「最后一次已知的良好状态」：渲染不阻塞、不查询，查询只发生在
/// `logic()` 的轮询里。
pub struct VoxficereApp {
    /// 控制通道客户端；`None` = 还没连上（顶行显示断开 + 重连按钮）。
    client: Option<ControlClient>,
    /// 最近一次 `app.status` 的解析结果。
    snapshot: EngineSnapshot,
    /// 最近一次 `spectrum.get` 的解析结果（约 30 Hz 刷新，只用于画柱子）。
    spectrum: SpectrumSnapshot,
    /// 上次拉频谱的时刻。
    last_spectrum: Instant,
    /// 上一帧有没有真的画出去。
    ///
    /// `logic()` 在窗口隐藏/最小化时也会跑，但那时不需要 30 Hz 的频谱轮询——
    /// 用这个标志把「窗口在画」当作拉数据的前提，省掉托盘里的无谓唤醒。
    painted_last_frame: bool,
    /// 用户预设名（`preset.list` 的 `presets`）。
    presets_user: Vec<String>,
    /// 内置预设名（`preset.list` 的 `builtin`）。
    presets_builtin: Vec<String>,
    /// 界面记住的「当前预设」（引擎不跟踪这个；最后载入/保存的名字，仅显示用）。
    current_preset: Option<String>,
    /// 「保存预设」对话框里的名字输入；默认名只是方便用户，不写入任何配置。
    preset_name: String,
    /// 最近一次失败的错误信息，顶行红字显示；成功后清空。
    error: Option<String>,
    /// 上次成功轮询的时刻，用来判断是否超过 [`POLL_INTERVAL`]。
    last_poll: Instant,
    /// 主题令牌，目前固定 [`Tokens::DARK`]（没有主题切换入口）。
    tokens: Tokens,
    /// 桌面集成层的意图通道；`None` = 没有托盘/热键（测试或直接跑 UI）。
    intents: Option<Receiver<Intent>>,
    /// 当前界面语言。
    language: Language,
    /// 与 `language` 对应的静态文案表（`&'static`：解析结果被 `OnceLock` 缓存）。
    strings: &'static Strings,
    /// 字体字形只在首帧后检查一次，这个标志防止每帧重复检查。
    fonts_checked: bool,
    /// 左侧面板当前显示效果视图（`false` = 高级 EQ 控制）；纯界面状态，不持久化。
    effects_shown: bool,
    /// 设置窗口是否打开。
    settings_open: bool,
    /// 设置窗口当前页。
    settings_tab: settings::Tab,
    /// 「保存预设」对话框是否打开。
    save_dialog_open: bool,
    /// 导入/导出 .fac 对话框（`Some` = 打开中）。
    fac_dialog: Option<FacDialog>,
    /// .fac 对话框里的路径输入。
    fac_path: String,
}

/// 导入或导出 .fac（决定对话框标题与按确定时发哪条命令）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FacDialog {
    /// 导入 .fac 预设。
    Import,
    /// 导出当前设置为 .fac。
    Export,
}

/// 一帧里用户触发的动作（绘制阶段收集，绘制后统一执行）。
///
/// 拆成「先收集、后执行」是因为绘制回调要借 `self` 的字段，而执行要 `&mut self`
/// （发命令、改状态）；混在一处会撞借用。
#[derive(Debug, Clone, PartialEq)]
enum Action {
    /// 电源按钮。
    TogglePower,
    /// 预设下拉选了一项。
    LoadPreset(String),
    /// 设备下拉选了一项（`None` = 跟随系统默认）。
    SelectDevice(Option<String>),
    /// 效果滑块。
    SetEffect(Effect, f32),
    /// Master gain。
    SetMasterGain(f32),
    /// Volume leveling。
    SetLeveling(f32),
    /// Balance。
    SetBalance(f32),
    /// EQ 段数。
    SetNumBands(usize),
    /// EQ 全部段增益归零。
    RestoreEqDefaults,
    /// 单段 EQ（频率 + 增益成对）。
    SetEqBand(usize, f32, f32),
    /// 翻转左侧面板视图。
    FlipControls,
    /// 菜单：打开设置。
    OpenSettings,
    /// 设置页：切语言。
    SetLanguage(Language),
    /// 设置页：改自启。
    SetAutostart(bool),
    /// 菜单：打开「保存预设」对话框。
    OpenSaveDialog,
    /// 菜单：打开导入/导出 .fac 对话框。
    OpenFacDialog(FacDialog),
    /// 菜单：退出。
    Quit,
    /// 顶行：重连。
    Reconnect,
}

/// 桌面集成层（托盘、全局热键）交给窗口的用户意图。
///
/// 这里刻意用 UI 自己的枚举：UI 层不依赖 `voxficere-desktop`（同层不互相依赖），
/// 由 `apps/voxficere` 做一次翻译。三个变体都只需要「知道发生了什么」，不需要
/// 携带数据——状态本身靠轮询同步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// 显示并聚焦主窗口。
    ShowWindow,
    /// 切换处理开关。
    TogglePower,
    /// 退出应用。
    Quit,
}

impl VoxficereApp {
    /// 建应用并尝试连上控制通道（连不上只是记一条错误）。
    ///
    /// 界面语言按环境变量探测，测试里要确定语言就用 [`Self::with_language`]。
    pub fn new() -> Self {
        Self::with_language(Language::detect())
    }

    /// 用指定语言建应用。
    pub fn with_language(language: Language) -> Self {
        let mut app = Self {
            client: None,
            snapshot: EngineSnapshot::default(),
            spectrum: SpectrumSnapshot::default(),
            last_spectrum: Instant::now(),
            painted_last_frame: false,
            presets_user: Vec::new(),
            presets_builtin: Vec::new(),
            current_preset: None,
            preset_name: String::from("my-preset"),
            error: None,
            // 把「上次轮询」倒拨一个周期：首帧的 `elapsed() >= POLL_INTERVAL` 立即
            // 成立，界面不用干等 2 s 才显示真实状态。
            last_poll: Instant::now() - POLL_INTERVAL,
            tokens: Tokens::DARK,
            intents: None,
            language,
            // `Strings` 是编译进二进制的静态文案，`for_language` 内部用 `OnceLock`
            // 缓存解析结果，重复调用不重复读 TOML。
            strings: Strings::for_language(language),
            fonts_checked: false,
            effects_shown: true,
            settings_open: false,
            settings_tab: settings::Tab::Audio,
            save_dialog_open: false,
            fac_dialog: None,
            fac_path: String::new(),
        };
        app.try_connect();
        app
    }

    /// 切换界面语言（下拉框用）。
    pub fn set_language(&mut self, language: Language) {
        if language != self.language {
            self.language = language;
            self.strings = Strings::for_language(language);
        }
    }

    /// 接上桌面集成层的意图通道（托盘 / 全局热键）。
    pub fn with_intents(mut self, intents: Receiver<Intent>) -> Self {
        self.intents = Some(intents);
        self
    }

    /// 第一帧后检查一次字体到底有没有汉字（egui 在首帧前查不了字体）。
    ///
    /// 没装上 CJK 字体时界面文字会全变方块，所以这里明确告警一次，而不是让
    /// 用户对着一屏方框猜原因。
    fn check_fonts(&mut self, context: &egui::Context) {
        if self.fonts_checked {
            return;
        }
        self.fonts_checked = true;
        // 已经在显示连接错误时不再叠加字体告警：顶行只留一条更要紧的信息，
        // 免得两个问题互相挤占（连不上引擎时字体检查同样没有意义）。
        if !crate::fonts::covers_han(context) && self.error.is_none() {
            eprintln!(
                "{APP_NAME}: 当前字体没有汉字字形，界面会显示方块；\
                 装 fonts-noto-cjk 或用 VOXFICERE_FONT=<字体文件> 指定"
            );
        }
    }

    /// 吃掉托盘/热键产生的意图，翻译成命令或视口操作。
    ///
    /// `ShowWindow` / `Quit` 只是视口操作，不碰引擎；`TogglePower` 按本地快照取反
    /// 后发 `dsp.set_power`，并用返回值里的完整 status 立即刷新快照——否则用户要
    /// 等下一次轮询（最多 2 s）才看到开关变化。
    fn drain_intents(&mut self, context: &egui::Context) {
        let Some(intents) = self.intents.as_ref() else {
            return;
        };
        // 先把这一帧到达的意图都取出来，避免在 `call()` 里再借用 `self`。
        let mut pending = Vec::new();
        while let Ok(intent) = intents.try_recv() {
            pending.push(intent);
        }
        for intent in pending {
            match intent {
                Intent::ShowWindow => {
                    context.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Intent::Quit => {
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Intent::TogglePower => self.handle(Action::TogglePower, context),
            }
        }
    }

    /// 连默认控制 socket 并拉取首屏状态。
    ///
    /// 成功：`poll()` 拿快照、`refresh_presets()` 拿预设列表，保证首帧就有内容；
    /// 失败：清掉 client、把错误交给 [`Strings::connect_error`]（带「先启动服务」的
    /// 提示）显示在顶行，界面其余部分照常渲染——所有控件在没客户端时点下去只会
    /// 再记一次错，不会崩。
    fn try_connect(&mut self) {
        match ControlClient::connect_default() {
            Ok(client) => {
                self.client = Some(client);
                self.error = None;
                self.poll();
                self.refresh_presets();
            }
            Err(error) => {
                self.client = None;
                self.error = Some(self.strings.connect_error(&error.to_string()));
            }
        }
    }

    /// 发一条命令；失败时把错误留在 `self.error`（顶行红字显示）。
    ///
    /// 返回 `Option<Value>`：`None` = 没发出去或服务端拒绝。调用方只需要关心
    /// 「成功时怎么用返回值」，不必重复处理错误——这也是所有控件回调都走它的原因。
    fn call(&mut self, command: Command) -> Option<Value> {
        let Some(client) = self.client.as_mut() else {
            // 没连上时不静默：明确告诉用户「命令没发出去」。
            self.error = Some(self.strings.error_connect_bare.clone());
            return None;
        };
        match client.call(&command.id, command.params) {
            Ok(value) => {
                // 成功即清错：顶行不应该留一条已经被下一次成功操作推翻的旧错误。
                self.error = None;
                Some(value)
            }
            Err(error) => {
                self.error = Some(error.to_string());
                None
            }
        }
    }

    /// 拉一次完整状态；无论成败都刷新 `last_poll`。
    ///
    /// 失败也等满一个周期再重试，避免服务端没起来时每帧都往顶行写一条新错误。
    fn poll(&mut self) {
        if let Some(result) = self.call(state::status())
            && let Some(snapshot) = EngineSnapshot::from_status(&result)
        {
            self.snapshot = snapshot;
            // 引擎里存着用户上次选的语言，优先级高于环境变量探测。
            self.adopt_engine_language();
        }
        self.last_poll = Instant::now();
    }

    /// 拉一次频谱电平；无论成败都刷新 `last_spectrum`。
    ///
    /// 失败不乱写错误：`call()` 会把错误写进顶行，但一个 30 Hz 的装饰性读数
    /// 不值得把「连接断了」重复刷 30 次——`poll()` 那条 2 秒的兜底已经负责报错。
    fn poll_spectrum(&mut self) {
        if self.client.is_none() {
            return;
        }
        if let Some(result) = self.call(state::spectrum()) {
            self.spectrum = SpectrumSnapshot::from_result(&result);
        }
        self.last_spectrum = Instant::now();
    }

    /// 采用引擎记住的语言（用户上次选过的），没有偏好就保持当前探测结果。
    ///
    /// `ui_language` 为 `None` 表示老配置/从没在 UI 里切过语言，此时不要覆盖
    /// `Language::detect()` 的结果。
    fn adopt_engine_language(&mut self) {
        let Some(tag) = self.snapshot.ui_language.as_deref() else {
            return;
        };
        if let Some(language) = Language::from_tag(tag) {
            self.set_language(language);
        }
    }

    /// 把服务端推过来的 `state.changed` 事件吃掉；有事件就立刻拉一次状态。
    ///
    /// 事件体（`params`）故意不用：快照只从 `app.status` 取，事件只当「该刷新了」
    /// 的提示。其余事件在这轮循环里被读掉并丢弃，避免它们在 `ControlClient` 的
    /// 缓冲里越积越多。
    ///
    /// 返回值 = 「这轮是否有状态变化」，`logic()` 据此决定是否马上 `poll()`。
    fn drain_events(&mut self) -> bool {
        let Some(client) = self.client.as_mut() else {
            return false;
        };
        let mut changed = false;
        while let Some(event) = client.try_event() {
            if event.name == "state.changed" {
                changed = true;
            }
        }
        changed
    }

    /// 重新拉取预设列表（用户预设与内置预设分开存，下拉框分组显示）。
    fn refresh_presets(&mut self) {
        let Some(result) = self.call(state::list_presets()) else {
            return;
        };
        self.presets_user = collect_names(&result, "presets");
        self.presets_builtin = collect_names(&result, "builtin");
    }

    /// 执行一个绘制阶段收集到的动作。
    fn handle(&mut self, action: Action, context: &egui::Context) {
        match action {
            Action::TogglePower => {
                // 以「界面当前显示的值」取反：用户看到的是快照，操作也基于它。
                let power = !self.snapshot.power;
                if let Some(result) = self.call(state::set_power(power))
                    && let Some(snapshot) = EngineSnapshot::from_status(&result)
                {
                    self.snapshot = snapshot;
                }
            }
            Action::LoadPreset(name) => {
                if self.call(state::load_preset(&name)).is_some() {
                    self.current_preset = Some(name);
                    // 预设会一次性改很多参数，立刻拉一次状态，界面不用等 2 s
                    // 的兜底轮询。
                    self.poll();
                }
            }
            Action::SelectDevice(name) => {
                if self.call(state::select_device(name.as_deref())).is_some() {
                    self.poll();
                }
            }
            Action::SetEffect(effect, value) => {
                self.call(state::set_effect(effect, value));
            }
            Action::SetMasterGain(db) => {
                self.call(state::set_master_gain(db));
            }
            Action::SetLeveling(db) => {
                self.call(state::set_leveling(db));
            }
            Action::SetBalance(db) => {
                self.call(state::set_balance(db));
            }
            Action::SetNumBands(count) => {
                if self.call(state::set_num_bands(count)).is_some() {
                    // 段数变了 bands 会重建，立刻刷新快照。
                    self.poll();
                }
            }
            Action::RestoreEqDefaults => {
                // 逐段把增益归零（频率不动）；引擎没有「一键重置 EQ」命令。
                let bands = self.snapshot.bands.clone();
                for (index, (frequency, _)) in bands.iter().enumerate() {
                    self.call(state::set_eq_band(index, *frequency, 0.0));
                }
                self.poll();
            }
            Action::SetEqBand(index, frequency, gain) => {
                self.call(state::set_eq_band(index, frequency, gain));
            }
            Action::FlipControls => {
                self.effects_shown = !self.effects_shown;
            }
            Action::OpenSettings => {
                self.settings_open = true;
            }
            Action::SetLanguage(language) => {
                self.set_language(language);
                // 同步给引擎：这样下次启动就还是这套语言。
                // 用返回值里的 status 回填快照，避免下次轮询前还显示旧值。
                if let Some(result) = self.call(state::set_language(language.tag()))
                    && let Some(snapshot) = EngineSnapshot::from_status(&result)
                {
                    self.snapshot = snapshot;
                }
            }
            Action::SetAutostart(enabled) => {
                self.call(state::set_autostart(enabled));
            }
            Action::OpenSaveDialog => {
                self.save_dialog_open = true;
            }
            Action::OpenFacDialog(kind) => {
                self.fac_dialog = Some(kind);
            }
            Action::Quit => {
                // 先告诉引擎退出（它停音频图），再关窗口；命令失败也照关。
                self.call(state::quit());
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Action::Reconnect => {
                self.try_connect();
            }
        }
    }
}

/// 从 `preset.list` 的结果里取一组名字。
fn collect_names(result: &Value, key: &str) -> Vec<String> {
    result
        .get(key)
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

impl Default for VoxficereApp {
    fn default() -> Self {
        Self::new()
    }
}

impl eframe::App for VoxficereApp {
    /// 每帧的逻辑阶段（eframe 0.36 把「逻辑」和「画 UI」拆成两个回调）。
    ///
    /// `logic()` 在窗口隐藏时也会被调用，所以这里只做非绘制的事：主题、字体检查、
    /// 意图/事件消费、轮询、安排下一次重绘。需要 `&mut egui::Ui` 的绘制一律放在
    /// `ui()` 里。
    fn logic(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        // 每帧重设视觉与字号：egui 的样式是全局状态，测试或别处可能改过它。
        // egui 0.36 起浅/深两套样式分开存：只改深色那套（本应用强制深色）。
        context.set_visuals(visuals(self.tokens));
        let dark = context.style_of(egui::Theme::Dark);
        context.set_style_of(egui::Theme::Dark, fx_style((*dark).clone()));
        // 顺序有依赖：字体检查要赶在画之前；意图/事件要在轮询之前消费（它们决定
        // 这帧要不要立刻拉状态），最后再安排下一次重绘。
        self.check_fonts(context);
        self.drain_intents(context);
        if self.drain_events() || self.last_poll.elapsed() >= POLL_INTERVAL {
            self.poll();
        }
        // 频谱只在窗口真的在画的时候拉（约 30 Hz）：托盘里隐藏窗口时不该有
        // 每秒三十次的 socket 往返。`painted_last_frame` 由 `ui()` 置位、这里消费。
        let painted = std::mem::take(&mut self.painted_last_frame);
        let live = painted && self.client.is_some();
        if live && self.last_spectrum.elapsed() >= SPECTRUM_INTERVAL {
            self.poll_spectrum();
        }
        // 事件是推着来的，比较频繁地重绘一次窗口去收事件；状态兜底轮询慢一些。
        // 窗口在画且有连接时按频谱节奏重绘，否则回到 250 ms。
        context.request_repaint_after(if live {
            SPECTRUM_INTERVAL
        } else {
            REPAINT_INTERVAL
        });
    }

    /// 画整个窗口（FxSound 布局），再画设置窗口与对话框；最后统一执行动作。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let palette = theme::DARK;
        let mut actions = Vec::new();
        self.main_view(ui, &palette, &mut actions);
        // 设置窗口（`egui::Window` 是浮动层，画在主内容之后才能盖在上面）。
        if self.settings_open {
            let events = settings::show(
                ui.ctx(),
                &mut self.settings_open,
                &mut self.settings_tab,
                &self.snapshot,
                self.language,
                self.client.is_some(),
                env!("CARGO_PKG_VERSION"),
                self.strings,
                &palette,
            );
            for event in events {
                match event {
                    settings::SettingsEvent::SelectDevice(name) => {
                        actions.push(Action::SelectDevice(name));
                    }
                    settings::SettingsEvent::Language(language) => {
                        actions.push(Action::SetLanguage(language));
                    }
                    settings::SettingsEvent::Autostart(enabled) => {
                        actions.push(Action::SetAutostart(enabled));
                    }
                }
            }
        }
        self.dialogs(ui.ctx(), &palette);
        // 统一执行（绘制借用了 self 的字段，执行要 &mut self，必须分开）。
        let context = ui.ctx().clone();
        for action in actions {
            self.handle(action, &context);
        }
        // 本帧确实画出去了：`logic()` 据此决定下一帧要不要按 30 Hz 拉频谱。
        self.painted_last_frame = true;
    }
}

/// 主视图（顶行 + 双下拉框 + 控制区）。只收集动作，不执行。
impl VoxficereApp {
    fn main_view(&mut self, ui: &mut egui::Ui, palette: &Palette, actions: &mut Vec<Action>) {
        let full = ui.available_rect_before_wrap();
        ui.painter().rect_filled(full, 0.0, palette.window_bg);
        // 内容区固定 1040 宽，窗口更宽时水平居中。
        let origin_x = full.left() + (full.width() - CONTENT_WIDTH).max(0.0) / 2.0;
        let origin_y = full.top() + 12.0;

        self.top_row(ui, origin_x, origin_y, palette, actions);
        self.combos(ui, origin_x, origin_y, palette, actions);

        // 控制区：左面板 + EQ 面板（坐标对齐 FxProView 无频谱形态）。
        let enabled = self.snapshot.power;
        let snapshot = self.snapshot.clone();
        let controls_rect = egui::Rect::from_min_size(
            egui::pos2(origin_x + CONTENT_LEFT, origin_y + CONTROLS_Y),
            egui::vec2(controls::PANEL_WIDTH, controls::PANEL_HEIGHT),
        );
        let mut controls_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(controls_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        for event in controls::show(
            &mut controls_ui,
            &snapshot,
            self.effects_shown,
            enabled,
            self.strings,
            palette,
        ) {
            match event {
                controls::ControlsEvent::Effect(effect, value) => {
                    actions.push(Action::SetEffect(effect, value));
                }
                controls::ControlsEvent::MasterGain(db) => {
                    actions.push(Action::SetMasterGain(db));
                }
                controls::ControlsEvent::Leveling(db) => {
                    actions.push(Action::SetLeveling(db));
                }
                controls::ControlsEvent::Balance(db) => {
                    actions.push(Action::SetBalance(db));
                }
                controls::ControlsEvent::NumBands(count) => {
                    actions.push(Action::SetNumBands(count));
                }
                controls::ControlsEvent::RestoreDefaults => {
                    actions.push(Action::RestoreEqDefaults);
                }
                controls::ControlsEvent::Flip => actions.push(Action::FlipControls),
            }
        }

        let eq_rect = egui::Rect::from_min_size(
            egui::pos2(
                origin_x + CONTENT_LEFT + controls::PANEL_WIDTH + PANEL_GAP,
                origin_y + CONTROLS_Y,
            ),
            egui::vec2(equalizer::PANEL_WIDTH, equalizer::PANEL_HEIGHT),
        );
        let mut eq_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(eq_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        for event in equalizer::show(
            &mut eq_ui,
            &snapshot,
            &self.spectrum,
            enabled,
            self.strings,
            palette,
        ) {
            let equalizer::EqEvent::Band {
                index,
                frequency_hz,
                gain_db,
            } = event;
            actions.push(Action::SetEqBand(index, frequency_hz, gain_db));
        }
    }

    /// 顶行：品牌 + 状态/错误 + 电源 + 菜单。
    fn top_row(
        &mut self,
        ui: &mut egui::Ui,
        origin_x: f32,
        origin_y: f32,
        palette: &Palette,
        actions: &mut Vec<Action>,
    ) {
        let row = egui::Rect::from_min_size(
            egui::pos2(origin_x + CONTENT_LEFT, origin_y),
            egui::vec2(CONTENT_WIDTH - CONTENT_LEFT * 2.0, 28.0),
        );
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(row)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        // 品牌：竖条标志 + 名称（对齐 FxSound 的 white bars + 标题）。
        let (bars_rect, _) =
            row_ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
        theme::paint_bars(row_ui.painter(), bars_rect, palette.text_bright);
        row_ui.label(
            egui::RichText::new(APP_NAME)
                .size(16.0)
                .color(palette.text_bright),
        );

        // 右侧：从右往左排（菜单在最右，电源其次，状态文字再左）。
        row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let menu = widgets::icon_button(
                ui,
                "menu_button",
                22.0,
                &self.strings.menu,
                |painter, rect, color| {
                    theme::paint_menu(painter, rect, color);
                },
            );
            // 汉堡菜单（FxSound 主菜单的复刻：预设操作 + 设置 + 退出）。
            // `Popup::menu` 自带「点按钮开合」语义，不需要手动 toggle。
            egui::Popup::menu(&menu)
                .id(ui.id().with("main_menu"))
                .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                .frame(
                    egui::Frame::default()
                        .fill(palette.panel_bg)
                        .stroke(egui::Stroke::new(1.0, palette.panel_border))
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(4, 4)),
                )
                .show(|ui| {
                    ui.set_min_width(180.0);
                    let strings = self.strings;
                    if widgets::combo_row(ui, &strings.menu_save_preset, false, palette).clicked() {
                        actions.push(Action::OpenSaveDialog);
                    }
                    if widgets::combo_row(ui, &strings.menu_import_fac, false, palette).clicked() {
                        actions.push(Action::OpenFacDialog(FacDialog::Import));
                    }
                    if widgets::combo_row(ui, &strings.menu_export_fac, false, palette).clicked() {
                        actions.push(Action::OpenFacDialog(FacDialog::Export));
                    }
                    ui.separator();
                    if widgets::combo_row(ui, &strings.menu_settings, false, palette).clicked() {
                        actions.push(Action::OpenSettings);
                    }
                    if widgets::combo_row(ui, &strings.menu_quit, false, palette).clicked() {
                        actions.push(Action::Quit);
                    }
                });

            ui.add_space(8.0);
            // 电源按钮（总开关；FxSound 的电源在标题栏右侧）。
            if widgets::power_button(
                ui,
                &self.strings.processing,
                self.snapshot.power,
                true,
                palette,
            )
            .on_hover_text(&self.strings.processing)
            .clicked()
            {
                actions.push(Action::TogglePower);
            }
            ui.add_space(10.0);
            // 状态/错误：有错误显示错误；未连接给重连入口；正常则静默（对齐上游
            // 顶栏的克制——它没有常驻状态文字）。
            if let Some(error) = &self.error {
                ui.label(egui::RichText::new(error).color(palette.error).size(11.0));
                ui.add_space(6.0);
            }
            if self.client.is_none() {
                ui.label(
                    egui::RichText::new(&self.strings.disconnected)
                        .color(palette.text_disabled)
                        .size(11.0),
                );
                if ui.button(&self.strings.reconnect).clicked() {
                    actions.push(Action::Reconnect);
                }
            }
        });
    }

    /// 双下拉框行：预设（左）+ 输出设备（右）。
    fn combos(
        &mut self,
        ui: &mut egui::Ui,
        origin_x: f32,
        origin_y: f32,
        palette: &Palette,
        actions: &mut Vec<Action>,
    ) {
        // 预设下拉（用户预设/内置预设分组，对齐 `FxComboBox` 的预设分组）。
        let preset_rect = egui::Rect::from_min_size(
            egui::pos2(origin_x + CONTENT_LEFT, origin_y + COMBO_Y),
            egui::vec2(COMBO_WIDTH, COMBO_HEIGHT),
        );
        let mut preset_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(preset_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let selected_preset = self
            .current_preset
            .clone()
            .unwrap_or_else(|| self.strings.preset_placeholder.clone());
        let presets_user = self.presets_user.clone();
        let presets_builtin = self.presets_builtin.clone();
        widgets::combo_box(
            &mut preset_ui,
            "preset_combo",
            &self.strings.presets,
            egui::vec2(COMBO_WIDTH, COMBO_HEIGHT),
            &selected_preset,
            true,
            palette,
            |ui| {
                if !presets_user.is_empty() {
                    widgets::combo_header(ui, &self.strings.user_presets, palette);
                    for name in &presets_user {
                        let selected = self.current_preset.as_deref() == Some(name.as_str());
                        if widgets::combo_row(ui, name, selected, palette).clicked() {
                            actions.push(Action::LoadPreset(name.clone()));
                        }
                    }
                }
                if !presets_builtin.is_empty() {
                    widgets::combo_header(ui, &self.strings.builtin_presets, palette);
                    for name in &presets_builtin {
                        let selected = self.current_preset.as_deref() == Some(name.as_str());
                        if widgets::combo_row(ui, name, selected, palette).clicked() {
                            actions.push(Action::LoadPreset(name.clone()));
                        }
                    }
                }
            },
        );

        // 设备下拉。
        let device_rect = egui::Rect::from_min_size(
            egui::pos2(origin_x + RIGHT_COLUMN_X, origin_y + COMBO_Y),
            egui::vec2(COMBO_WIDTH, COMBO_HEIGHT),
        );
        let mut device_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(device_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let selected_device = settings::device_display(&self.snapshot, self.strings);
        let snapshot = self.snapshot.clone();
        widgets::combo_box(
            &mut device_ui,
            "device_combo",
            &self.strings.settings_output_device,
            egui::vec2(COMBO_WIDTH, COMBO_HEIGHT),
            &selected_device,
            true,
            palette,
            |ui| {
                if snapshot.devices.is_empty() {
                    widgets::combo_header(ui, &self.strings.no_devices, palette);
                }
                let default_selected = snapshot.output_device.is_none();
                if widgets::combo_row(ui, &self.strings.default_device, default_selected, palette)
                    .clicked()
                {
                    actions.push(Action::SelectDevice(None));
                }
                for device in &snapshot.devices {
                    let text = if device.is_default {
                        format!(
                            "{} ({})",
                            settings::label_of(device),
                            self.strings.default_device
                        )
                    } else {
                        settings::label_of(device)
                    };
                    let selected = snapshot.output_device.as_deref() == Some(device.name.as_str());
                    if widgets::combo_row(ui, &text, selected, palette).clicked() {
                        actions.push(Action::SelectDevice(Some(device.name.clone())));
                    }
                }
            },
        );
    }

    /// 「保存预设」与「导入/导出 .fac」两个模态对话框。
    fn dialogs(&mut self, ctx: &egui::Context, palette: &Palette) {
        if self.save_dialog_open {
            let mut open = self.save_dialog_open;
            let mut confirm = false;
            let mut close = false;
            egui::Window::new(&self.strings.menu_save_preset)
                .open(&mut open)
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&self.strings.presets);
                        ui.text_edit_singleline(&mut self.preset_name);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(&self.strings.dialog_ok).clicked() {
                            confirm = true;
                        }
                        if ui.button(&self.strings.dialog_cancel).clicked() {
                            close = true;
                        }
                    });
                });
            if confirm {
                if self.call(state::save_preset(&self.preset_name)).is_some() {
                    self.current_preset = Some(self.preset_name.clone());
                    self.refresh_presets();
                }
                close = true;
            }
            if close {
                open = false;
            }
            self.save_dialog_open = open;
        }

        if let Some(kind) = self.fac_dialog {
            let mut open = true;
            let mut confirm = false;
            let mut close = false;
            let title = match kind {
                FacDialog::Import => &self.strings.menu_import_fac,
                FacDialog::Export => &self.strings.menu_export_fac,
            };
            egui::Window::new(title)
                .open(&mut open)
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&self.strings.dialog_path);
                        ui.add_sized(
                            egui::vec2(320.0, 20.0),
                            egui::TextEdit::singleline(&mut self.fac_path)
                                .hint_text("/path/to/preset.fac"),
                        );
                    });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("*.fac")
                            .size(10.0)
                            .color(palette.text_disabled),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(&self.strings.dialog_ok).clicked() {
                            confirm = true;
                        }
                        if ui.button(&self.strings.dialog_cancel).clicked() {
                            close = true;
                        }
                    });
                });
            if confirm {
                let path = self.fac_path.trim().to_owned();
                if !path.is_empty() {
                    let result = match kind {
                        FacDialog::Import => self.call(state::import_fac(&path)),
                        FacDialog::Export => self.call(state::export_fac(&path)),
                    };
                    if result.is_some() && kind == FacDialog::Import {
                        // 导入会落地并加载一个预设：刷新列表与快照。
                        self.poll();
                        self.refresh_presets();
                    }
                }
                close = true;
            }
            if close {
                open = false;
            }
            self.fac_dialog = if open { Some(kind) } else { None };
        }
    }
}

/// FxSound 风格的字号层级（覆盖 egui 默认的 `TextStyle`）。
fn fx_style(mut style: egui::Style) -> egui::Style {
    use egui::TextStyle::*;
    style
        .text_styles
        .insert(Body, egui::FontId::proportional(13.0));
    style
        .text_styles
        .insert(Button, egui::FontId::proportional(13.0));
    style
        .text_styles
        .insert(Small, egui::FontId::proportional(10.0));
    style
        .text_styles
        .insert(Heading, egui::FontId::proportional(18.0));
    style
        .text_styles
        .insert(Monospace, egui::FontId::monospace(12.0));
    style
}

/// 把主题令牌套到 egui 的 `Visuals` 上（FxSound 暗色皮肤）。
///
/// 只覆盖用得到的几项，其余保持 `Visuals::dark()` 的默认值——这样交互态（禁用、
/// 悬停边框、滚动条等）都还有 egui 调好的对比度，不必逐个重画。
fn visuals(tokens: Tokens) -> egui::Visuals {
    let palette = theme::DARK;
    let _ = tokens; // 调色板以 theme::DARK 为准；Tokens 留给 lib.rs 的公开 API。
    let mut visuals = egui::Visuals::dark();
    // 背景类。
    visuals.panel_fill = palette.window_bg;
    visuals.window_fill = palette.window_bg;
    visuals.extreme_bg_color = palette.panel_bg;
    visuals.faint_bg_color = palette.panel_bg;
    // 文字。
    visuals.override_text_color = Some(palette.text);
    // 激活/悬停/选中统一用玫红。
    visuals.widgets.active.bg_fill = palette.accent_down;
    visuals.widgets.hovered.bg_fill = palette.accent;
    visuals.selection.bg_fill = palette.accent;
    visuals.hyperlink_color = palette.accent_hover;
    visuals.error_fg_color = palette.error;
    visuals
}
