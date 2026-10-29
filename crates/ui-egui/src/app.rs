// SPDX-License-Identifier: AGPL-3.0-or-later
//! egui 主界面。
//!
//! 薄客户端：所有操作都翻译成控制通道命令（[`crate::state`]），渲染只读本地快照。
//! 没有 `/dev` 服务端时也要能启动，只是把错误显示出来而不是崩掉。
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
use crate::state::{self, Command, EngineSnapshot};
use crate::{APP_NAME, Tokens};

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

/// 主窗口应用。
///
/// 所有字段都是「最后一次已知的良好状态」：渲染不阻塞、不查询，查询只发生在
/// `logic()` 的轮询里。
pub struct VoxficereApp {
    /// 控制通道客户端；`None` = 还没连上（顶栏显示断开 + 重连按钮）。
    client: Option<ControlClient>,
    /// 最近一次 `app.status` 的解析结果。
    snapshot: EngineSnapshot,
    /// 预设名列表（用户预设在前、内置预设在后）。
    presets: Vec<String>,
    /// 「保存为」输入框的内容；默认名只是方便用户，不写入任何配置。
    preset_name: String,
    /// 最近一次失败的错误信息，顶栏红字显示；成功后清空。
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
            presets: Vec::new(),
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
        // 已经在显示连接错误时不再叠加字体告警：顶栏只留一条更要紧的信息，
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
                Intent::TogglePower => {
                    // 以「界面当前显示的值」取反：用户看到的是快照，操作也基于它。
                    let power = !self.snapshot.power;
                    if let Some(result) = self.call(state::set_power(power))
                        && let Some(snapshot) = EngineSnapshot::from_status(&result)
                    {
                        self.snapshot = snapshot;
                    }
                }
            }
        }
    }

    /// 连默认控制 socket 并拉取首屏状态。
    ///
    /// 成功：`poll()` 拿快照、`refresh_presets()` 拿预设列表，保证首帧就有内容；
    /// 失败：清掉 client、把错误交给 [`Strings::connect_error`]（带「先启动服务」的
    /// 提示）显示在顶栏，界面其余部分照常渲染——所有控件在没客户端时点下去只会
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

    /// 发一条命令；失败时把错误留在 `self.error`（顶栏红字显示）。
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
                // 成功即清错：顶栏不应该留一条已经被下一次成功操作推翻的旧错误。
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
    /// 失败也等满一个周期再重试，避免服务端没起来时每帧都往顶栏写一条新错误。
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

    /// 重新拉取预设列表：用户预设在前，内置预设只补不重名（大小写不敏感）。
    ///
    /// 为什么用户预设优先：`preset.load` 解析同名时也是用户文件优先；如果列表里
    /// 出现两条同名项，用户点哪条结果都一样，只会困惑。
    fn refresh_presets(&mut self) {
        let Some(result) = self.call(state::list_presets()) else {
            return;
        };
        let mut names = collect_names(&result, "presets");
        // 同名时用户预设优先：它才是 `preset.load` 真正加载的那个。
        for name in collect_names(&result, "builtin") {
            if !names
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                names.push(name);
            }
        }
        self.presets = names;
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
        // 每帧重设视觉：egui 的样式是全局状态，测试或别处可能改过它。
        context.set_visuals(visuals(self.tokens));
        // 顺序有依赖：字体检查要赶在画之前；意图/事件要在轮询之前消费（它们决定
        // 这帧要不要立刻拉状态），最后再安排下一次重绘。
        self.check_fonts(context);
        self.drain_intents(context);
        if self.drain_events() || self.last_poll.elapsed() >= POLL_INTERVAL {
            self.poll();
        }
        // 事件是推着来的，比较频繁地重绘一次窗口去收事件；状态兜底轮询慢一些。
        context.request_repaint_after(REPAINT_INTERVAL);
    }

    /// 画整个窗口：顶栏（全局开关/连接状态/语言/错误）→ 左栏（预设）→ 中央
    /// （效果/EQ）。所有回调都只发命令，绝不直接改 `snapshot`。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(APP_NAME);
                ui.separator();
                // 开关先拷到局部变量：`checkbox` 要 `&mut`，而快照不能就地改；
                // 只有 `changed()` 时才把新值发成命令（快照等轮询/返回值回填）。
                let mut power = self.snapshot.power;
                if ui
                    .checkbox(&mut power, self.strings.processing.as_str())
                    .changed()
                {
                    self.call(state::set_power(power));
                }
                ui.separator();
                // 自启写的是用户级 ~/.config/autostart，不碰系统目录。
                let mut autostart = self.snapshot.autostart;
                if ui
                    .checkbox(&mut autostart, self.strings.autostart.as_str())
                    .changed()
                {
                    self.call(state::set_autostart(autostart));
                }
                ui.separator();
                ui.label(if self.client.is_some() {
                    self.strings.connected.as_str()
                } else {
                    self.strings.disconnected.as_str()
                });
                // 断开时给出唯一的重连入口；重连成功会顺带 `poll()` + 刷新预设。
                if self.client.is_none() && ui.button(self.strings.reconnect.as_str()).clicked() {
                    self.try_connect();
                }
                if let Some(device) = &self.snapshot.output_device {
                    // 设备名不翻译（它是 PipeWire 里的标识），前缀才走 i18n。
                    ui.separator();
                    ui.label(format!("{}{device}", self.strings.output));
                }
                ui.separator();
                // 语言选择：选项用各语言自己的名字（中文 / English），这样就算切错
                // 语言也能认回来。`from_id_salt` 是 egui 0.36 的稳定 id 来源，同一
                // 窗口内不能与其他控件重名。
                let mut language = self.language;
                egui::ComboBox::from_id_salt("language")
                    .selected_text(language.tag())
                    .show_ui(ui, |ui| {
                        for (value, label) in
                            [(Language::Chinese, "中文"), (Language::English, "English")]
                        {
                            ui.selectable_value(&mut language, value, label);
                        }
                    });
                if language != self.language {
                    self.set_language(language);
                    // 同步给引擎：这样下次启动就还是这套语言。
                    // 用返回值里的 status 回填快照，避免顶栏在下次轮询前还显示旧值。
                    if let Some(result) = self.call(state::set_language(language.tag()))
                        && let Some(snapshot) = EngineSnapshot::from_status(&result)
                    {
                        self.snapshot = snapshot;
                    }
                }
                if let Some(error) = &self.error {
                    // 所有命令失败都汇总到这里；红字而不是弹窗，避免打断连续操作。
                    ui.separator();
                    ui.colored_label(egui::Color32::from_rgb(230, 120, 100), error);
                }
            });
        });

        egui::Panel::left("presets")
            .resizable(true)
            .default_size(220.0)
            .show(ui, |ui| {
                ui.heading(self.strings.presets.as_str());
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        // clone 一份再遍历：下面要 `&mut self` 调 `call()`，不能同时
                        // 借用 `self.presets`。
                        let names = self.presets.clone();
                        for name in names {
                            if ui.selectable_label(false, &name).clicked() {
                                self.call(state::load_preset(&name));
                                // 预设会一次性改很多参数，立刻拉一次状态，界面不用
                                // 等 2 s 的兜底轮询。
                                self.poll();
                            }
                        }
                    });
                ui.add_space(8.0);
                ui.text_edit_singleline(&mut self.preset_name);
                ui.horizontal(|ui| {
                    // 保存写用户预设目录（`$XDG_DATA_HOME/voxficere/presets`）；
                    // 成功后列表要刷新，新预设才会出现。
                    if ui.button(self.strings.save.as_str()).clicked() {
                        self.call(state::save_preset(&self.preset_name));
                        self.refresh_presets();
                    }
                    if ui.button(self.strings.refresh.as_str()).clicked() {
                        self.refresh_presets();
                    }
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(self.strings.effects.as_str());
            // 值从快照读、变更只发命令；快照随后由 `state.changed` 触发的轮询纠正。
            for effect in Effect::ALL {
                let mut value = self.snapshot.effects[effect.index()];
                let label = self.strings.effect(effect);
                if ui
                    .add(egui::Slider::new(&mut value, 0.0..=10.0).text(label))
                    .changed()
                {
                    self.call(state::set_effect(effect, value));
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.heading(self.strings.output_section.as_str());
            // 增益/声像/响度均衡都只改参数、不重建音频图，命令很轻。
            let mut gain = self.snapshot.master_gain_db;
            if ui
                .add(
                    egui::Slider::new(&mut gain, -20.0..=20.0)
                        .text(self.strings.master_gain.as_str()),
                )
                .changed()
            {
                self.call(state::set_master_gain(gain));
            }
            let mut balance = self.snapshot.balance_db;
            if ui
                .add(
                    egui::Slider::new(&mut balance, -20.0..=20.0)
                        .text(self.strings.balance.as_str()),
                )
                .changed()
            {
                self.call(state::set_balance(balance));
            }
            let mut leveling = self.snapshot.volume_leveling_db;
            if ui
                .add(
                    egui::Slider::new(&mut leveling, 0.0..=4.0)
                        .text(self.strings.leveling.as_str()),
                )
                .changed()
            {
                self.call(state::set_leveling(leveling));
            }

            ui.add_space(8.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.heading(self.strings.equalizer.as_str());
                let mut on = self.snapshot.eq_on;
                if ui.checkbox(&mut on, self.strings.enable.as_str()).changed() {
                    self.call(state::set_eq_on(on));
                }
            });
            egui::ScrollArea::vertical().show(ui, |ui| {
                // 同样 clone：循环体里要发命令。`index` 就是波段下标，服务端按它
                // 定位 EQ band。
                let bands = self.snapshot.bands.clone();
                for (index, (frequency, gain)) in bands.iter().enumerate() {
                    let mut gain = *gain;
                    let mut frequency = *frequency;
                    ui.horizontal(|ui| {
                        // 频率只影响显示与提交值；真正发命令要等下面增益滑块的
                        // `changed()`——两者共用一条 `dsp.set_eq_band`。
                        ui.label(format!("{} Hz", trim_float(frequency)));
                        ui.add(
                            egui::DragValue::new(&mut frequency)
                                .speed(1.0)
                                .range(20.0..=20_000.0),
                        );
                        if ui
                            .add(egui::Slider::new(&mut gain, -12.0..=12.0).text("dB"))
                            .changed()
                        {
                            self.call(state::set_eq_band(index, frequency, gain));
                        }
                    });
                }
            });
        });
    }
}

/// 只影响显示：整数附近（±0.05）省略小数，其余保留 1 位。
///
/// EQ 频率是连续值，显示成「1000.0 Hz」这种噪声没必要；这个函数只用于标签，
/// 不改变实际提交的频率。
fn trim_float(value: f32) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{:.0}", value)
    } else {
        format!("{value:.1}")
    }
}

/// 把主题令牌套到 egui 的 `Visuals` 上。
///
/// 只覆盖用得到的几项，其余保持 `Visuals::dark()` 的默认值——这样交互态（禁用、
/// 悬停边框、滚动条等）都还有 egui 调好的对比度，不必逐个重画。
fn visuals(tokens: Tokens) -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    // 背景类。
    visuals.panel_fill = color(tokens.background);
    visuals.window_fill = color(tokens.surface);
    visuals.extreme_bg_color = color(tokens.surface);
    // 文字。
    visuals.override_text_color = Some(color(tokens.foreground));
    // 激活/悬停/选中统一用强调色。
    visuals.widgets.active.bg_fill = color(tokens.accent);
    visuals.widgets.hovered.bg_fill = color(tokens.accent);
    visuals.selection.bg_fill = color(tokens.accent);
    visuals
}

/// 令牌（0..=1 的 sRGB）→ `Color32`。
///
/// `clamp` 是兜底：正常值由 `Tokens` 的单测保证在区间内，越界只会被静默截断
/// （颜色不对但不崩），这里显式夹一下让意图更清楚。
fn color(rgb: [f32; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(
        (rgb[0].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0) as u8,
    )
}
