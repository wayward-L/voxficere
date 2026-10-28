// SPDX-License-Identifier: AGPL-3.0-or-later
//! egui 主界面。
//!
//! 薄客户端：所有操作都翻译成控制通道命令（[`crate::state`]），渲染只读本地快照。
//! 没有 `/dev` 服务端时也要能启动，只是把错误显示出来而不是崩掉。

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
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 收事件的重绘节奏（事件只在重绘时才被读到）。
const REPAINT_INTERVAL: Duration = Duration::from_millis(250);

/// 主窗口应用。
pub struct VoxficereApp {
    client: Option<ControlClient>,
    snapshot: EngineSnapshot,
    presets: Vec<String>,
    preset_name: String,
    error: Option<String>,
    last_poll: Instant,
    tokens: Tokens,
    intents: Option<Receiver<Intent>>,
    language: Language,
    strings: &'static Strings,
    fonts_checked: bool,
}

/// 桌面集成层（托盘、全局热键）交给窗口的用户意图。
///
/// 这里刻意用 UI 自己的枚举：UI 层不依赖 `voxficere-desktop`（同层不互相依赖），
/// 由 `apps/voxficere` 做一次翻译。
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
            last_poll: Instant::now() - POLL_INTERVAL,
            tokens: Tokens::DARK,
            intents: None,
            language,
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
        if !crate::fonts::covers_han(context) && self.error.is_none() {
            eprintln!(
                "{APP_NAME}: 当前字体没有汉字字形，界面会显示方块；\
                 装 fonts-noto-cjk 或用 VOXFICERE_FONT=<字体文件> 指定"
            );
        }
    }

    /// 吃掉托盘/热键产生的意图，翻译成命令或视口操作。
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

    fn call(&mut self, command: Command) -> Option<Value> {
        let Some(client) = self.client.as_mut() else {
            self.error = Some(self.strings.error_connect_bare.clone());
            return None;
        };
        match client.call(&command.id, command.params) {
            Ok(value) => {
                self.error = None;
                Some(value)
            }
            Err(error) => {
                self.error = Some(error.to_string());
                None
            }
        }
    }

    fn poll(&mut self) {
        if let Some(result) = self.call(state::status())
            && let Some(snapshot) = EngineSnapshot::from_status(&result)
        {
            self.snapshot = snapshot;
            self.adopt_engine_language();
        }
        self.last_poll = Instant::now();
    }

    /// 采用引擎记住的语言（用户上次选过的），没有偏好就保持当前探测结果。
    fn adopt_engine_language(&mut self) {
        let Some(tag) = self.snapshot.ui_language.as_deref() else {
            return;
        };
        if let Some(language) = Language::from_tag(tag) {
            self.set_language(language);
        }
    }

    /// 把服务端推过来的 `state.changed` 事件吃掉；有事件就立刻拉一次状态。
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
    fn logic(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        context.set_visuals(visuals(self.tokens));
        self.check_fonts(context);
        self.drain_intents(context);
        if self.drain_events() || self.last_poll.elapsed() >= POLL_INTERVAL {
            self.poll();
        }
        // 事件是推着来的，比较频繁地重绘一次窗口去收事件；状态兜底轮询慢一些。
        context.request_repaint_after(REPAINT_INTERVAL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(APP_NAME);
                ui.separator();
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
                if self.client.is_none() && ui.button(self.strings.reconnect.as_str()).clicked() {
                    self.try_connect();
                }
                if let Some(device) = &self.snapshot.output_device {
                    ui.separator();
                    ui.label(format!("{}{device}", self.strings.output));
                }
                ui.separator();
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
                    if let Some(result) = self.call(state::set_language(language.tag()))
                        && let Some(snapshot) = EngineSnapshot::from_status(&result)
                    {
                        self.snapshot = snapshot;
                    }
                }
                if let Some(error) = &self.error {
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
                        let names = self.presets.clone();
                        for name in names {
                            if ui.selectable_label(false, &name).clicked() {
                                self.call(state::load_preset(&name));
                                self.poll();
                            }
                        }
                    });
                ui.add_space(8.0);
                ui.text_edit_singleline(&mut self.preset_name);
                ui.horizontal(|ui| {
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
                let bands = self.snapshot.bands.clone();
                for (index, (frequency, gain)) in bands.iter().enumerate() {
                    let mut gain = *gain;
                    let mut frequency = *frequency;
                    ui.horizontal(|ui| {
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

fn trim_float(value: f32) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{:.0}", value)
    } else {
        format!("{value:.1}")
    }
}

fn visuals(tokens: Tokens) -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = color(tokens.background);
    visuals.window_fill = color(tokens.surface);
    visuals.extreme_bg_color = color(tokens.surface);
    visuals.override_text_color = Some(color(tokens.foreground));
    visuals.widgets.active.bg_fill = color(tokens.accent);
    visuals.widgets.hovered.bg_fill = color(tokens.accent);
    visuals.selection.bg_fill = color(tokens.accent);
    visuals
}

fn color(rgb: [f32; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(
        (rgb[0].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0) as u8,
    )
}
