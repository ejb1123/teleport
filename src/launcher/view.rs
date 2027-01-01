use super::*;
use crate::presence::State;
use egui::{
    Align2, Button, Color32, FontId, Rect, RichText, Sense, Stroke, TextEdit, Ui, pos2, vec2,
};
use egui_software_backend::{App, SoftwareBackend, SoftwareBackendAppConfiguration};
#[cfg(target_os = "linux")]
pub(super) mod host;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod host_parts;
#[cfg(target_os = "macos")]
pub(super) mod mac_host;
#[cfg(target_os = "linux")]
use host::HostSection;
#[cfg(target_os = "macos")]
use mac_host::MacSection;
const BLUE: Color32 = Color32::from_rgb(36, 99, 232);
const WIDTH: f32 = 640.;
/// The Settings window: a sidebar of sections beside their content.
const SETTINGS_SIZE: [f32; 2] = [880., 640.];
const SIDEBAR: f32 = 212.;
const SETTINGS_HEADER: f32 = 60.;

/// What a Settings sidebar entry shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Section {
    /// An index into `SETTINGS_TABS`.
    Stream(usize),
    #[cfg(target_os = "linux")]
    Host(HostSection),
    #[cfg(target_os = "macos")]
    Mac(MacSection),
}

/// Sidebar groups and their entries, in order.
pub(super) fn sections() -> Vec<(&'static str, Vec<(&'static str, Section)>)> {
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(unused_mut))]
    let mut groups = vec![(
        "STREAM",
        SETTINGS_TABS
            .iter()
            .enumerate()
            .map(|(i, (label, _))| (*label, Section::Stream(i)))
            .collect(),
    )];
    #[cfg(target_os = "linux")]
    groups.push((
        "THIS COMPUTER (HOST)",
        vec![
            ("Account", Section::Host(HostSection::Account)),
            ("Trusted devices", Section::Host(HostSection::Devices)),
            ("Quick Support", Section::Host(HostSection::Support)),
            ("Sessions", Section::Host(HostSection::Sessions)),
            ("Sign-in security", Section::Host(HostSection::Advanced)),
            ("Configuration", Section::Host(HostSection::Configuration)),
        ],
    ));
    #[cfg(target_os = "macos")]
    groups.push((
        "THIS MAC (SHARING)",
        vec![
            ("Sharing", Section::Mac(MacSection::Sharing)),
            ("Account", Section::Mac(MacSection::Account)),
            ("Options", Section::Mac(MacSection::Options)),
        ],
    ));
    groups
}

/// The sidebar position of `section`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn tab_of(section: Section) -> usize {
    sections()
        .into_iter()
        .flat_map(|(_, entries)| entries)
        .position(|(_, s)| s == section)
        .unwrap_or(0)
}
/// The home screen's "finish setting up" strip (macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const BANNER: f32 = 52.;
const ROW: f32 = 82.;
const HEADER: f32 = 56.;
const FOOT: f32 = 62.;

pub(super) fn run(mut launcher: Launcher, title: &str) -> Result<()> {
    let size = launcher.size();
    launcher.last_size = size;
    let mut app = Some(launcher);
    let viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_min_inner_size(min_size(app.as_ref().expect("launcher")))
        .with_icon(egui::IconData {
            rgba: crate::windowing::ICON_RGBA.to_vec(),
            width: 64,
            height: 64,
        });
    let config = SoftwareBackendAppConfiguration::new().viewport_builder(viewport);
    egui_software_backend::run_app_with_software_backend(config, move |ctx| {
        configure(&ctx, crate::appearance::dark_mode());
        // This backend redraws immediately for delayed repaint requests. Use
        // a timer for asynchronous session and presence updates instead.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut interval = None;
            loop {
                let update = match interval {
                    None => rx.recv().ok(),
                    Some(delay) => match rx.recv_timeout(delay) {
                        Ok(next) => Some(next),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            ctx.request_repaint();
                            continue;
                        }
                    },
                };
                let Some(next) = update else {
                    break;
                };
                interval = next;
            }
        });
        Desktop {
            launcher: app.take().expect("one launcher window"),
            timer: tx,
            interval: None,
        }
    })
    .map_err(|error| anyhow::anyhow!("Could not open Teleport: {error:?}"))
}

fn configure(ctx: &egui::Context, dark: bool) {
    ctx.set_theme(if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    });
    ctx.global_style_mut(|style| {
        let v = &mut style.visuals;
        v.panel_fill = if dark {
            Color32::from_rgb(31, 32, 36)
        } else {
            Color32::WHITE
        };
        v.override_text_color = Some(if dark {
            Color32::from_gray(242)
        } else {
            Color32::from_rgb(33, 35, 42)
        });
        v.text_cursor.blink = false;
        // Selected list items and text: a tint with readable text on it
        // (never blue text on a blue fill).
        v.selection.bg_fill = if dark {
            Color32::from_rgb(39, 67, 124)
        } else {
            Color32::from_rgb(219, 230, 253)
        };
        v.selection.stroke = Stroke::new(
            1.5_f32,
            if dark {
                Color32::from_rgb(164, 194, 255)
            } else {
                Color32::from_rgb(22, 64, 170)
            },
        );
        // Text fields: a clear well with high-contrast text and a dimmer hint.
        v.extreme_bg_color = if dark {
            Color32::from_rgb(22, 23, 27)
        } else {
            Color32::WHITE
        };
        v.text_edit_bg_color = Some(v.extreme_bg_color);
        v.weak_text_color = Some(if dark {
            Color32::from_gray(128)
        } else {
            Color32::from_gray(150)
        });
        v.faint_bg_color = if dark {
            Color32::from_gray(40)
        } else {
            Color32::from_rgb(244, 246, 250)
        };
        v.widgets.noninteractive.bg_stroke = Stroke::new(
            1_f32,
            if dark {
                Color32::from_gray(64)
            } else {
                Color32::from_gray(222)
            },
        );
        v.widgets.hovered.weak_bg_fill = if dark {
            Color32::from_gray(48)
        } else {
            Color32::from_rgb(238, 241, 246)
        };
        v.widgets.inactive.bg_fill = if dark {
            Color32::from_gray(53)
        } else {
            Color32::from_rgb(242, 244, 248)
        };
        v.widgets.inactive.weak_bg_fill = v.widgets.inactive.bg_fill;
        v.widgets.inactive.bg_stroke = Stroke::new(
            1_f32,
            if dark {
                Color32::from_gray(98)
            } else {
                Color32::from_gray(198)
            },
        );
        v.widgets.hovered.expansion = 0.;
        v.widgets.active.expansion = 0.;
        style.spacing.interact_size.y = 32.;
        style.spacing.button_padding = vec2(12., 6.);
        style
            .text_styles
            .insert(egui::TextStyle::Button, FontId::proportional(15.));
        style
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(15.));
    });
}
fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w, h))
}
fn muted(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_gray(184)
    } else {
        Color32::from_rgb(96, 101, 113)
    }
}
fn line(ui: &Ui, y: f32, inset: f32) {
    ui.painter().hline(
        inset..=ui.max_rect().right() - inset,
        y,
        Stroke::new(
            1_f32,
            if ui.visuals().dark_mode {
                Color32::from_gray(66)
            } else {
                Color32::from_gray(230)
            },
        ),
    );
}
fn text(ui: &Ui, x: f32, y: f32, label: &str, size: f32, color: Color32) {
    ui.painter().text(
        pos2(x, y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(size),
        color,
    );
}
fn button(ui: &mut Ui, r: Rect, label: &str, primary: bool) -> egui::Response {
    let b = if primary {
        Button::new(RichText::new(label).color(Color32::WHITE)).fill(BLUE)
    } else {
        Button::new(label)
    };
    ui.place(
        r,
        b.min_size(r.size()).stroke(Stroke::NONE).corner_radius(7),
    )
}
fn field(
    ui: &mut Ui,
    y: f32,
    label: &str,
    hint: &str,
    value: &mut String,
    secret: bool,
    focus: bool,
) {
    text(ui, 24., y - 16., label, 14., muted(ui));
    let r = rect(24., y, ui.max_rect().width() - 48., 40.);
    let edit = TextEdit::singleline(value)
        .hint_text(hint)
        .password(secret)
        .id_salt(label)
        .margin(vec2(10., 10.))
        .min_size(r.size())
        .desired_width(r.width() - 20.);
    let response = ui.place(r, edit);
    if focus {
        response.request_focus();
    }
    if secret && let Some(mut state) = TextEdit::load_state(ui.ctx(), response.id) {
        // Never make a password from an earlier sign-in available via Undo.
        state.clear_undoer();
        state.store(ui.ctx(), response.id);
    }
    if !(response.has_focus() || focus) {
        ui.painter().rect_stroke(
            r,
            5,
            Stroke::new(
                1_f32,
                if ui.visuals().dark_mode {
                    Color32::from_gray(100)
                } else {
                    Color32::from_gray(199)
                },
            ),
            egui::StrokeKind::Inside,
        );
    } else {
        ui.painter()
            .rect_stroke(r, 5, Stroke::new(2_f32, BLUE), egui::StrokeKind::Inside);
    }
}

struct Desktop {
    launcher: Launcher,
    timer: std::sync::mpsc::Sender<Option<Duration>>,
    interval: Option<Duration>,
}
impl App for Desktop {
    fn ui(&mut self, ui: &mut Ui, _: &mut SoftwareBackend) {
        let app = &mut self.launcher;
        let old = (
            app.page,
            app.approval.is_some(),
            app.sessions.len(),
            app.worker.is_some(),
        );
        if let Err(err) = app.poll() {
            app.status = err.to_string();
        }
        if std::mem::take(&mut app.raise) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        app.draw(ui);
        // Before connecting: the selected desktop's own settings.
        app.sync_stream_settings();
        if let Err(err) = app.submit() {
            app.status = err.to_string();
        }
        if old
            != (
                app.page,
                app.approval.is_some(),
                app.sessions.len(),
                app.worker.is_some(),
            )
        {
            ui.ctx().request_repaint();
        }
        // Host settings repaint when their followers or replies say so.
        let interval = if app.worker.is_some() || app.power.is_some() {
            Some(Duration::from_millis(100))
        } else if !app.sessions.is_empty() {
            Some(Duration::from_millis(500))
        } else if app.profiles.iter().any(presence_shown) || app.agent_consent.pending.is_some() {
            Some(Duration::from_secs(1))
        } else {
            None
        };
        if interval != self.interval {
            self.interval = interval;
            let _ = self.timer.send(interval);
        }
    }
}

fn min_size(app: &Launcher) -> [f32; 2] {
    if app.approval.is_none() && app.page == Page::Settings {
        [760., 520.]
    } else if app.approval.is_some() || app.page == Page::Auth {
        [600., 420.]
    } else {
        [600., 260.]
    }
}

impl Launcher {
    #[cfg(test)]
    fn height(&self) -> f32 {
        self.size()[1]
    }
    /// The window size each page wants. The window is resized only when
    /// this changes, never on ordinary repaints.
    fn size(&self) -> [f32; 2] {
        if self.approval.is_some() {
            return [WIDTH, 432.];
        }
        match self.page {
            Page::Home => [
                WIDTH,
                HEADER + self.banner() + FOOT + ROW * self.profiles.len().clamp(2, 7) as f32,
            ],
            Page::Add | Page::Edit => [WIDTH, 350.],
            Page::Delete => [WIDTH, 300.],
            Page::Auth => [WIDTH, 432.],
            Page::Relay => [WIDTH, 516.],
            Page::Settings => SETTINGS_SIZE,
        }
    }
    /// The height of the home screen's banner (update the service, or
    /// finish setting up), when it shows.
    fn banner(&self) -> f32 {
        #[cfg(target_os = "macos")]
        if self.mac.banner().is_some() {
            return BANNER;
        }
        0.
    }
    /// Open Settings at a This Mac section.
    #[cfg(target_os = "macos")]
    pub(super) fn open_mac_settings(&mut self, section: MacSection) {
        self.page = Page::Settings;
        self.settings_tab = tab_of(Section::Mac(section));
        self.status.clear();
    }
    fn section(&self) -> Section {
        sections()
            .into_iter()
            .flat_map(|(_, entries)| entries)
            .nth(self.settings_tab)
            .map_or(Section::Stream(0), |(_, section)| section)
    }
    /// Open Settings at the first Host section.
    #[cfg(target_os = "linux")]
    pub(super) fn open_host_settings(&mut self) {
        self.page = Page::Settings;
        self.settings_tab = SETTINGS_TABS.len();
        self.status.clear();
    }
    fn draw(&mut self, root: &mut Ui) {
        let size = self.size();
        if size != self.last_size {
            root.ctx()
                .send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min_size(self).into()));
            root.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(size.into()));
            self.last_size = size;
        }
        let height = size[1];
        if root.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::WindowFocused(true)))
        }) {
            configure(root.ctx(), crate::appearance::dark_mode());
            // Back from System Settings, perhaps: what macOS allows now.
            #[cfg(target_os = "macos")]
            self.mac.focused();
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(root.visuals().panel_fill))
            .show_inside(root, |ui| {
                let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                if self.approval.is_some() {
                    self.confirm(ui, esc);
                    return;
                }
                if let Some(editor) = &mut self.remap_editor {
                    if (esc && !egui::Popup::is_any_open(ui.ctx()))
                        || egui::Frame::NONE
                            .inner_margin(16)
                            .show(ui, |ui| editor.show(ui))
                            .inner
                    {
                        self.remap_editor = None;
                    }
                    return;
                }
                if self.page == Page::Home {
                    self.home(ui);
                    return;
                }
                if self.page == Page::Settings {
                    if esc && !egui::Popup::is_any_open(ui.ctx()) {
                        self.cancel();
                        return;
                    }
                    self.settings(ui);
                    return;
                }
                if esc && self.worker.is_none() && !egui::Popup::is_any_open(ui.ctx()) {
                    self.cancel();
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt("forms")
                    .show(ui, |ui| {
                        ui.set_min_height(height);
                        let offset = ui.min_rect().min;
                        // Form controls use local coordinates inside the scroll area.
                        ui.scope_builder(
                            egui::UiBuilder::new().max_rect(rect(
                                offset.x,
                                offset.y,
                                ui.available_width(),
                                height,
                            )),
                            |ui| {
                                self.form(ui);
                            },
                        );
                    });
            });
    }
    fn cancel(&mut self) {
        #[cfg(target_os = "linux")]
        self.host.clear_secrets();
        #[cfg(target_os = "macos")]
        self.mac.clear_secrets();
        self.page = Page::Home;
        self.secret.zeroize();
        self.relay_key.zeroize();
        self.status.clear();
        self.focus = false;
    }
    fn choose(&mut self, index: usize) {
        self.mode = AuthMode::Teleport;
        self.remember_device = true;
        self.username.clear();
        self.secret.zeroize();
        let profile = &self.profiles[index];
        self.agent_consent.select(&profile.address);
        self.selected = Some(profile.clone());
        self.ephemeral = None;
    }
    /// The sharing banner below the header (`MacHost::banner`): finish
    /// setting up, update or reinstall the service, an install's progress
    /// and its result.
    #[cfg(target_os = "macos")]
    fn setup_banner(&mut self, ui: &mut Ui, w: f32) {
        use mac_host::{BannerAction, BannerEnd};
        let Some(banner) = self.mac.banner() else {
            return;
        };
        let strip = rect(0., HEADER, w, BANNER);
        ui.painter().rect_filled(
            strip,
            0,
            if ui.visuals().dark_mode {
                Color32::from_rgb(52, 46, 30)
            } else {
                Color32::from_rgb(255, 247, 224)
            },
        );
        line(ui, HEADER + BANNER, 0.);
        let y = HEADER + BANNER / 2.;
        // The line, shortened to the room left of the buttons.
        let room = w - 23. - if banner.button.is_some() { 206. } else { 80. };
        let mut job = egui::text::LayoutJob::simple_singleline(
            banner.text.clone(),
            FontId::proportional(15.),
            ui.visuals().text_color(),
        );
        job.wrap.max_width = room;
        job.wrap.max_rows = 1;
        let galley = ui.painter().layout_job(job);
        let shown = rect(23., y - galley.size().y / 2., room, galley.size().y);
        ui.painter()
            .galley(shown.min, galley, ui.visuals().text_color());
        if banner.text.len() > 60 || banner.hover.is_some() {
            let hover = banner.hover.as_ref().map_or(banner.text.clone(), |more| {
                format!("{}\n\n{more}", banner.text)
            });
            ui.interact(shown, egui::Id::new("banner-text"), Sense::hover())
                .on_hover_text(hover);
        }
        if let Some((label, action)) = &banner.button {
            let clicked = button(ui, rect(w - 186., y - 16., 116., 32.), label, true)
                .on_hover_text(banner.hover.clone().unwrap_or_default())
                .clicked();
            if clicked {
                let ctx = ui.ctx().clone();
                match action {
                    BannerAction::Install => self.mac.install(&ctx),
                    BannerAction::SetUp => self.open_mac_settings(MacSection::Account),
                    BannerAction::Reveal(path) => self.mac.reveal(path),
                }
            }
        }
        let (symbol, hint) = match banner.end {
            BannerEnd::Details => ("⚙", "Details in Settings → This Mac"),
            BannerEnd::Dismiss => ("✕", "Don't show this again"),
            BannerEnd::Clear => ("✕", "Close"),
        };
        if ui
            .place(
                rect(w - 60., y - 16., 40., 32.),
                Button::new(symbol).frame(false),
            )
            .on_hover_text(hint)
            .clicked()
        {
            match banner.end {
                BannerEnd::Details => self.open_mac_settings(MacSection::Sharing),
                BannerEnd::Dismiss => self.mac.dismiss(),
                BannerEnd::Clear => self.mac.clear_result(),
            }
        }
    }
    fn home(&mut self, ui: &mut Ui) {
        let w = ui.max_rect().width();
        let foot = ui.max_rect().bottom() - FOOT;
        let ink = ui.visuals().text_color();
        let dim = muted(ui);
        text(ui, 23., 28., "Teleport", 19., ink);
        if ui
            .place(
                rect(w - 156., 10., 140., 36.),
                Button::new("+  Add desktop").frame(false),
            )
            .clicked()
        {
            self.agent_consent.clear();
            self.name.clear();
            self.address.clear();
            self.status.clear();
            self.page = Page::Add;
            self.focus = true;
        }
        line(ui, HEADER, 0.);
        #[cfg(target_os = "macos")]
        self.mac.update(ui.ctx());
        let top = HEADER + self.banner();
        #[cfg(target_os = "macos")]
        if top > HEADER {
            self.setup_banner(ui, w);
        }
        if self.profiles.is_empty() {
            text(ui, 26., top + 58., "No desktops yet", 20., ink);
            text(
                ui,
                26.,
                top + 90.,
                "Add a desktop by name and address. Sign in when you connect.",
                15.,
                dim,
            );
        }
        let list = rect(0., top, w, foot - top);
        ui.scope_builder(egui::UiBuilder::new().max_rect(list), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("desktops")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.;
                    for index in 0..self.profiles.len() {
                        let (row, _) =
                            ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                        let profile = &self.profiles[index];
                        let selected = self
                            .selected
                            .as_ref()
                            .is_some_and(|p| p.address == profile.address);
                        // Each desktop may have its own session.
                        let connected = self.sessions.connected(&profile.address);
                        let running = connected.is_some();
                        let state = if running {
                            State::Online
                        } else {
                            self.presence.state(&profile.address)
                        };
                        let wake = state == State::Offline && wakeable(profile);
                        let y = row.center().y;
                        let right = row.right() - 20.;
                        if index > 0 {
                            line(ui, row.top(), 22.);
                        }
                        let paint = ui.painter().clone();
                        paint.rect_stroke(
                            rect(24., y - 12., 28., 19.),
                            3,
                            Stroke::new(1.8_f32, if selected { BLUE } else { dim }),
                            egui::StrokeKind::Inside,
                        );
                        paint.line_segment(
                            [pos2(38., y + 7.), pos2(38., y + 12.)],
                            Stroke::new(2_f32, dim),
                        );
                        paint.hline(31.0..=45., y + 12., Stroke::new(2_f32, dim));
                        let title = rect(68., y - 29., right - 340., 58.);
                        let active = ui
                            .interact(title, ui.id().with(&profile.address), Sense::click())
                            .on_hover_text(&profile.address)
                            .clicked();
                        for (value, size, dy, color) in [
                            (profile.label(), 17., -12., ink),
                            (profile.address.as_str(), 14., 11., dim),
                        ] {
                            let mut job = egui::text::LayoutJob::simple_singleline(
                                value.to_owned(),
                                FontId::proportional(size),
                                color,
                            );
                            job.wrap.max_width = title.width();
                            job.wrap.max_rows = 1;
                            job.wrap.break_anywhere = true;
                            let galley = paint.layout_job(job);
                            paint.galley(
                                pos2(title.left(), y + dy - galley.size().y / 2.),
                                galley,
                                color,
                            );
                        }
                        if running || presence_shown(profile) {
                            let dot = pos2(right - 241., y);
                            let color = match state {
                                State::Online => Color32::from_rgb(32, 177, 112),
                                State::Offline => Color32::from_gray(141),
                                State::Unknown => dim,
                            };
                            if state == State::Unknown {
                                paint.circle_stroke(dot, 4., Stroke::new(1_f32, dim));
                            } else {
                                paint.circle_filled(dot, 4., color);
                            }
                            text(
                                ui,
                                dot.x + 11.,
                                y,
                                match connected {
                                    Some(true) => "In use",
                                    Some(false) => "Connecting",
                                    None => state.label(),
                                },
                                14.,
                                dim,
                            );
                        }
                        let action = if running {
                            "Disconnect"
                        } else if wake {
                            "Wake"
                        } else {
                            "Connect"
                        };
                        let mut command = None;
                        if button(
                            ui,
                            rect(right - 149., y - 18., 105., 36.),
                            action,
                            !running && !wake,
                        )
                        .clicked()
                        {
                            command = Some(action);
                        }
                        if !running {
                            let dots = ui.place(
                                rect(right - 38., y - 18., 38., 36.),
                                Button::new("•••").frame(false),
                            );
                            egui::Popup::menu(&dots)
                                .align(egui::RectAlign::BOTTOM_END)
                                .show(|ui| {
                                    ui.set_min_width(165.);
                                    for (label, show) in [
                                        ("Sign in again", true),
                                        ("Relay settings", true),
                                        ("Connect", wake),
                                        ("Wake", !wake && wakeable(profile)),
                                        ("Sleep", profile.wake.as_ref().is_some_and(|w| w.suspend)),
                                    ] {
                                        if show && ui.button(label).clicked() {
                                            command = Some(label);
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    for label in ["Edit", "Delete"] {
                                        if ui.button(label).clicked() {
                                            command = Some(label);
                                            ui.close();
                                        }
                                    }
                                    if let Some(info) = &profile.wake {
                                        ui.separator();
                                        ui.set_max_width(245.);
                                        ui.small(info.summary());
                                    }
                                });
                        }
                        if running && command.is_some() {
                            let address = profile.address.clone();
                            self.disconnect(&address);
                        } else if running && active {
                            // Select it, so Disconnect and Enter act on it.
                            self.choose(index);
                            let address = &self.profiles[index].address;
                            self.status =
                                self.sessions.status(address).unwrap_or_default().to_owned();
                        } else if active || command.is_some() {
                            self.choose(index);
                            match command {
                                Some("Connect") => self.connect_requested = true,
                                Some("Wake") => self.power(false),
                                Some("Sleep") => self.power(true),
                                Some("Sign in again") => {
                                    self.page = Page::Auth;
                                    self.focus = true;
                                    self.secret.zeroize();
                                    self.status.clear();
                                }
                                Some("Relay settings") => {
                                    self.status.clear();
                                    self.open_relay();
                                }
                                Some("Edit") => {
                                    let profile = &self.profiles[index];
                                    self.name = profile.name.clone();
                                    self.address = profile.address.clone();
                                    self.status.clear();
                                    self.page = Page::Edit;
                                    self.focus = true;
                                }
                                Some("Delete") => {
                                    self.status.clear();
                                    self.page = Page::Delete;
                                }
                                _ => {}
                            }
                        }
                    }
                });
        });
        ui.painter().rect_filled(
            rect(0., foot, w, FOOT),
            0,
            if ui.visuals().dark_mode {
                Color32::from_gray(42)
            } else {
                Color32::from_rgb(246, 247, 249)
            },
        );
        line(ui, foot, 0.);
        if ui
            .place(
                rect(12., foot + 12., 158., 38.),
                Button::new("⚙  Stream settings").frame(false),
            )
            .clicked()
        {
            self.page = Page::Settings;
            self.status.clear();
        }
        if cfg!(target_os = "linux")
            && ui
                .place(
                    rect(172., foot + 12., 124., 38.),
                    Button::new("Host settings").frame(false),
                )
                .clicked()
        {
            #[cfg(target_os = "linux")]
            self.open_host_settings();
        }
        #[cfg(target_os = "macos")]
        if ui
            .place(
                rect(172., foot + 12., 124., 38.),
                Button::new("Share this Mac").frame(false),
            )
            .clicked()
        {
            self.open_mac_settings(MacSection::Sharing);
        }
        let [size, rate, _] = self.stream.labels();
        let summary = format!("{size}   ·   {rate}");
        let left = if cfg!(any(target_os = "linux", target_os = "macos")) {
            300.
        } else {
            177.
        };
        let label = &self.status;
        if self.status.is_empty() {
            ui.painter().text(
                pos2(w - 22., foot + FOOT / 2.),
                Align2::RIGHT_CENTER,
                &summary,
                FontId::proportional(14.),
                dim,
            );
        } else {
            ui.place(
                rect(left, foot + 5., w - left - 22., 52.),
                egui::Label::new(RichText::new(label).color(dim).size(14.))
                    .halign(egui::Align::Max)
                    .wrap(),
            )
            .on_hover_text(label);
        }
        if self.page == Page::Home
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input(|i| i.key_pressed(egui::Key::Enter))
            && self.selected.is_some()
        {
            self.connect_requested = true;
        }
    }

    fn confirm(&mut self, ui: &mut Ui, esc: bool) {
        let p = self.approval.as_mut().unwrap();
        let w = ui.max_rect().width();
        let ink = ui.visuals().text_color();
        let replacing = p.replaces.is_some();
        text(
            ui,
            24.,
            36.,
            if replacing {
                "This desktop's identity changed"
            } else {
                "Approve this desktop?"
            },
            23.,
            ink,
        );
        text(ui, 24., 78., &p.address, 16., ink);
        text(
            ui,
            24.,
            127.,
            if replacing {
                "Its new SHA-256 host fingerprint"
            } else {
                "SHA-256 host fingerprint"
            },
            15.,
            muted(ui),
        );
        for (i, part) in [&p.fingerprint[..32], &p.fingerprint[32..]]
            .iter()
            .enumerate()
        {
            ui.painter().text(
                pos2(24., 162. + i as f32 * 28.),
                Align2::LEFT_CENTER,
                part,
                FontId::monospace(18.),
                ink,
            );
        }
        if replacing {
            ui.place(
                rect(24., 222., w - 48., 44.),
                egui::Label::new(
                    RichText::new(crate::launcher::IDENTITY_CHANGED)
                        .color(ink)
                        .size(15.),
                )
                .wrap(),
            );
            text(
                ui,
                24.,
                290.,
                "Approve only if it matches the fingerprint on the host screen.",
                15.,
                muted(ui),
            );
        } else {
            text(
                ui,
                24.,
                239.,
                "Compare this fingerprint over trusted SSH or on the host screen.",
                15.,
                ink,
            );
            text(
                ui,
                24.,
                267.,
                "Only approve if both fingerprints match.",
                15.,
                muted(ui),
            );
        }
        let bottom = 358.;
        let ok = button(
            ui,
            rect(24., bottom, w - 194., 42.),
            if replacing {
                "Replace identity and continue"
            } else {
                "Approve fingerprint and continue"
            },
            true,
        );
        let reject = button(ui, rect(w - 158., bottom, 134., 42.), "Cancel", false);
        let clicks = if ok.double_clicked() || ok.triple_clicked() {
            2
        } else {
            1
        };
        let approve = ok.clicked_by(egui::PointerButton::Primary) && p.accepts_click(clicks);
        p.presented = true;
        if esc || reject.clicked() {
            self.approval = None;
            self.secret.zeroize();
            self.status = if replacing {
                "Cancelled. The approved identity was kept; Teleport won't connect to the new one."
                    .into()
            } else {
                "Approval cancelled. No trust was saved.".into()
            };
        } else if approve {
            self.approve();
        }
    }
    fn form(&mut self, ui: &mut Ui) {
        let y = ui.max_rect().top();
        let w = ui.max_rect().width();
        let title = match self.page {
            Page::Add => "Add desktop",
            Page::Auth => "Sign in",
            Page::Relay => "Relay settings",
            Page::Edit => "Edit desktop",
            Page::Delete => "Delete desktop",
            _ => return,
        };
        let ink = ui.visuals().text_color();
        text(ui, 24., y + 32., title, 22., ink);
        if self.page != Page::Add
            && let Some(profile) = &self.selected
        {
            ui.place(
                rect(200., y + 14., w - 224., 36.),
                egui::Label::new(RichText::new(&profile.address).color(muted(ui))).truncate(),
            );
        }
        line(ui, y + 62., 0.);
        let focus = std::mem::take(&mut self.focus);
        let busy = self.worker.is_some();
        if busy {
            ui.disable();
        }
        let (submit, top, tip) = match self.page {
            Page::Add | Page::Edit => {
                field(
                    ui,
                    y + 104.,
                    "Name",
                    "Studio PC",
                    &mut self.name,
                    false,
                    focus,
                );
                field(
                    ui,
                    y + 180.,
                    "Address",
                    "desktop.local:4443",
                    &mut self.address,
                    false,
                    false,
                );
                if self.page == Page::Edit {
                    (
                        "Save changes",
                        242.,
                        "A new address keeps this desktop’s approved identity: a different computer there is refused.",
                    )
                } else {
                    ("Save desktop", 242., "Sign in when you connect.")
                }
            }
            Page::Delete => {
                let label = self.selected.as_ref().map_or_else(String::new, |selected| {
                    self.profiles
                        .iter()
                        .find(|p| p.address == selected.address)
                        .unwrap_or(selected)
                        .label()
                        .to_owned()
                });
                ui.place(
                    rect(24., y + 84., w - 48., 30.),
                    egui::Label::new(RichText::new(format!("Delete “{label}”?")).size(18.))
                        .truncate(),
                );
                ui.place(
                    rect(24., y + 122., w - 48., 60.),
                    egui::Label::new(
                        RichText::new(
                            "Its address, saved sign-in, relay settings and stream settings are removed from this computer.",
                        )
                        .size(15.),
                    )
                    .wrap(),
                );
                (
                    "Delete desktop",
                    196.,
                    "The host keeps this device in its trusted devices until you remove it there.",
                )
            }
            Page::Relay => {
                use crate::relay::Route;
                field(
                    ui,
                    y + 104.,
                    "Relay URL",
                    "moqt://relay.example:4444",
                    &mut self.relay_url,
                    false,
                    focus,
                );
                field(
                    ui,
                    y + 180.,
                    "Relay fingerprint",
                    "Leave blank for a provider relay",
                    &mut self.relay_pin,
                    false,
                    false,
                );
                let saved = self
                    .selected
                    .as_ref()
                    .and_then(|p| p.relay.as_ref())
                    .is_some_and(|r| r.key_file.is_some());
                if self.relay_forget_key {
                    self.relay_key.zeroize();
                }
                ui.add_enabled_ui(!self.relay_forget_key, |ui| {
                    field(
                        ui,
                        y + 256.,
                        "Relay key",
                        if saved {
                            "Leave blank to keep saved key"
                        } else {
                            "Optional"
                        },
                        &mut self.relay_key,
                        true,
                        false,
                    );
                });
                if saved {
                    ui.place(
                        rect(w - 210., y + 224., 186., 28.),
                        egui::Checkbox::new(&mut self.relay_forget_key, "Remove saved key"),
                    );
                }
                for (i, (route, label)) in [
                    (Route::Auto, "Direct, then relay"),
                    (Route::Direct, "Direct only"),
                    (Route::Relay, "Relay only"),
                ]
                .iter()
                .enumerate()
                {
                    let step = (w - 40.) / 3.;
                    if button(
                        ui,
                        rect(24. + i as f32 * step, y + 322., step - 8., 36.),
                        label,
                        self.relay_route == *route,
                    )
                    .clicked()
                    {
                        self.relay_route = *route;
                    }
                }
                (
                    "Save settings",
                    389.,
                    "Clear the URL and save to remove the relay. Keys are saved in a private file.",
                )
            }
            Page::Auth => {
                let mut reset = focus;
                let advanced = self.mode == AuthMode::System;
                let mut next = None;
                if advanced {
                    text(ui, 24., y + 98., "System login", 18., ink);
                } else {
                    let step = (w - 174.) / 2.;
                    for (i, (mode, label)) in [
                        (AuthMode::Teleport, "Teleport account"),
                        (AuthMode::Support, "Quick Support"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if button(
                            ui,
                            rect(24. + i as f32 * step, y + 80., step - 8., 36.),
                            label,
                            self.mode == mode,
                        )
                        .clicked()
                        {
                            next = Some(mode);
                        }
                    }
                }
                if ui
                    .place(
                        rect(w - 150., y + 80., 126., 36.),
                        Button::new(if advanced { "Back" } else { "Advanced" }).frame(false),
                    )
                    .clicked()
                {
                    next = Some(if advanced {
                        AuthMode::Teleport
                    } else {
                        AuthMode::System
                    });
                }
                if let Some(mode) = next {
                    if self.mode != mode {
                        self.secret.zeroize();
                        self.username.clear();
                    }
                    self.mode = mode;
                    reset = true;
                    self.status.clear();
                }
                let account = self.mode != AuthMode::Support;
                if account {
                    field(
                        ui,
                        y + 158.,
                        "Username",
                        "Username",
                        &mut self.username,
                        false,
                        reset,
                    );
                } else {
                    text(
                        ui,
                        24.,
                        y + 176.,
                        "Enter the host’s one-time code. The host must approve access.",
                        15.,
                        muted(ui),
                    );
                }
                let label = match self.mode {
                    AuthMode::Support => "Quick Support code",
                    _ => "Password",
                };
                field(
                    ui,
                    y + 234.,
                    label,
                    label,
                    &mut self.secret,
                    account,
                    reset && !account,
                );
                if self.mode == AuthMode::Teleport {
                    ui.place(
                        rect(w - 216., y + 200., 192., 32.),
                        egui::Checkbox::new(&mut self.remember_device, "Remember this device"),
                    );
                }
                (
                    if busy { "Please wait…" } else { "Continue" },
                    295.,
                    match self.mode {
                        AuthMode::Support => {
                            "The host chooses view-only or remote control for this session. No access is saved."
                        }
                        AuthMode::Teleport if self.remember_device => {
                            "Next time, connect without signing in. Your password is never saved."
                        }
                        AuthMode::Teleport => {
                            "Sign in for this session only. No new device access is saved."
                        }
                        AuthMode::System => {
                            "Use the host’s Linux username and password for one session."
                        }
                    },
                )
            }
            _ => return,
        };
        let submit_clicked = button(ui, rect(24., y + top, w - 194., 40.), submit, true).clicked();
        let cancel = button(ui, rect(w - 158., y + top, 134., 40.), "Cancel", false).clicked();
        if cancel {
            self.cancel();
            return;
        }
        // Deleting takes a click, never just Enter.
        let enter = self.page != Page::Delete && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if !busy && (submit_clicked || enter) {
            match self.page {
                Page::Add => match crate::profiles::save_desktop(
                    self.name.trim(),
                    self.address.trim(),
                    &mut self.profiles,
                ) {
                    Ok(profile) => {
                        self.agent_consent.select(&profile.address);
                        self.selected = Some(profile);
                        self.cancel();
                    }
                    Err(e) => self.status = format!("Could not add desktop: {e}"),
                },
                Page::Auth => {
                    if self.mode == AuthMode::Support {
                        let mut code = String::new();
                        append_code(&mut code, &self.secret);
                        self.secret.zeroize();
                        *self.secret = code;
                    }
                    self.auth_requested = true;
                }
                Page::Relay => self.save_relay(),
                Page::Edit => self.edit_selected(),
                Page::Delete => self.delete_selected(),
                _ => {}
            }
        }
        let msg = if self.status.is_empty() {
            tip
        } else {
            &self.status
        };
        ui.place(
            rect(24., y + top + 48., w - 48., 54.),
            egui::Label::new(RichText::new(msg).color(muted(ui)).size(14.)).wrap(),
        );
    }

    /// Save the Edit form to the selected desktop.
    fn edit_selected(&mut self) {
        let Some(address) = self.selected.as_ref().map(|p| p.address.clone()) else {
            return;
        };
        // Its session needs the address and sign-in file it started with.
        if self.selected_running() {
            self.status = "Disconnect this desktop before it can be edited.".into();
            return;
        }
        let (name, new_address) = (self.name.trim(), self.address.trim());
        let result = match &self.settings_sync.directory {
            Some(directory) => crate::profiles::edit_desktop_in(
                &address,
                name,
                new_address,
                &mut self.profiles,
                directory,
            ),
            None => crate::profiles::edit_desktop(&address, name, new_address, &mut self.profiles),
        };
        match result {
            Ok(profile) => {
                // Consent and a session-only sign-in were for the old address.
                self.agent_consent.clear();
                self.ephemeral = None;
                self.agent_consent.select(&profile.address);
                self.selected = Some(profile);
                self.cancel();
            }
            Err(e) => self.status = format!("Could not save changes: {e}"),
        }
    }
    /// Forget the selected desktop (after the Delete page's confirmation).
    fn delete_selected(&mut self) {
        let Some(address) = self.selected.as_ref().map(|p| p.address.clone()) else {
            return;
        };
        // Its session needs the address and sign-in file it started with.
        if self.selected_running() {
            self.status = "Disconnect this desktop before it can be deleted.".into();
            return;
        }
        let result = match &self.settings_sync.directory {
            Some(directory) => {
                crate::profiles::delete_desktop_in(&address, &mut self.profiles, directory)
            }
            None => crate::profiles::delete_desktop(&address, &mut self.profiles),
        };
        match result {
            Ok(()) => {
                self.agent_consent.clear();
                self.ephemeral = None;
                self.selected = self.profiles.last().cloned();
                self.cancel();
                self.status = format!("Deleted {address}.");
            }
            Err(e) => self.status = format!("Could not delete desktop: {e}"),
        }
    }

    /// The Settings window: header, sidebar, and the chosen section.
    fn settings(&mut self, ui: &mut Ui) {
        let full = ui.max_rect();
        let (w, h) = (full.width(), full.height());
        let dark = ui.visuals().dark_mode;
        let ink = ui.visuals().text_color();
        let dim = muted(ui);
        text(ui, 24., SETTINGS_HEADER / 2., "Settings", 20., ink);
        if button(
            ui,
            rect(w - 104., (SETTINGS_HEADER - 36.) / 2., 84., 36.),
            "Done",
            true,
        )
        .clicked()
        {
            self.cancel();
            return;
        }
        line(ui, SETTINGS_HEADER, 0.);
        // Sidebar.
        let side = rect(0., SETTINGS_HEADER + 1., SIDEBAR, h - SETTINGS_HEADER - 1.);
        ui.painter().rect_filled(
            side,
            0,
            if dark {
                Color32::from_rgb(36, 37, 42)
            } else {
                Color32::from_rgb(247, 248, 250)
            },
        );
        ui.painter().vline(
            SIDEBAR,
            side.y_range(),
            ui.visuals().widgets.noninteractive.bg_stroke,
        );
        let mut y = SETTINGS_HEADER + 18.;
        let mut index = 0;
        for (group, entries) in sections() {
            text(ui, 22., y + 6., group, 11.5, dim);
            y += 22.;
            for (label, _) in entries {
                let r = rect(10., y, SIDEBAR - 20., 34.);
                let response = ui
                    .interact(r, ui.id().with(("settings-section", index)), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let selected = self.settings_tab == index;
                let fill = if selected {
                    ui.visuals().selection.bg_fill
                } else if response.hovered() {
                    ui.visuals().widgets.hovered.weak_bg_fill
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(r, 6, fill);
                text(
                    ui,
                    22.,
                    r.center().y,
                    label,
                    14.5,
                    if selected {
                        ui.visuals().selection.stroke.color
                    } else {
                        ink
                    },
                );
                if response.clicked() && !selected {
                    #[cfg(target_os = "linux")]
                    self.host.clear_secrets();
                    #[cfg(target_os = "macos")]
                    self.mac.clear_secrets();
                    self.settings_tab = index;
                    self.status.clear();
                }
                y += 36.;
                index += 1;
            }
            y += 14.;
        }
        // Content.
        let section = self.section();
        let content = rect(
            SIDEBAR + 1.,
            SETTINGS_HEADER + 1.,
            w - SIDEBAR - 1.,
            h - SETTINGS_HEADER - 1.,
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("settings-content", self.settings_tab))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 28,
                            right: 28,
                            top: 22,
                            bottom: 22,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            match section {
                                Section::Stream(tab) => self.stream_settings(ui, tab),
                                #[cfg(target_os = "linux")]
                                Section::Host(section) => self.host_section(ui, section),
                                #[cfg(target_os = "macos")]
                                Section::Mac(section) => self.mac_section(ui, section),
                            }
                        });
                });
        });
    }

    /// One Stream tab: a row per setting, its control on the right.
    fn stream_settings(&mut self, ui: &mut Ui, tab: usize) {
        let (title, rows) = SETTINGS_TABS[tab];
        ui.label(RichText::new(title).size(17.).strong());
        ui.add_space(2.);
        let desktop = self.selected.as_ref().and_then(|selected| {
            self.profiles
                .iter()
                .find(|p| p.address == selected.address)
                .map(|p| p.label().to_owned())
        });
        let own = self.own_stream_settings().is_some();
        let mut reset = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(match &desktop {
                    Some(label) if own => {
                        format!("Saved for {label}. Used for its next connection.")
                    }
                    Some(label) => {
                        format!("{label} uses the defaults. A change is saved for this desktop.")
                    }
                    None => "Defaults for desktops without their own settings.".into(),
                })
                .color(muted(ui)),
            );
            if own && ui.small_button("Use defaults").clicked() {
                reset = true;
            }
        });
        if reset {
            self.reset_stream_settings();
        }
        ui.add_space(10.);
        let ink = ui.visuals().text_color();
        let rule = ui.visuals().widgets.noninteractive.bg_stroke;
        for (slot, &index) in rows.iter().enumerate() {
            let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.), Sense::hover());
            if slot > 0 {
                ui.painter().hline(row.x_range(), row.top(), rule);
            }
            let cy = row.center().y;
            let lx = row.left();
            let value = Rect::from_min_size(pos2(row.right() - 270., cy - 17.), vec2(270., 34.));
            let check = Rect::from_min_size(pos2(row.right() - 30., cy - 16.), vec2(30., 32.));
            macro_rules! select {
                ($title:expr,$var:expr,$list:expr) => {{
                    text(ui, lx, cy, $title, 15., ink);
                    // A child that does not move the row layout.
                    let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(value));
                    {
                        egui::ComboBox::from_id_salt(index)
                            .width(270.)
                            .height(320.)
                            .selected_text($list[$var].0)
                            .show_ui(ui, |ui| {
                                for (i, (label, _)) in $list.iter().enumerate() {
                                    ui.selectable_value(&mut $var, i, *label);
                                }
                            });
                    }
                }};
            }
            macro_rules! toggle {
                ($title:expr,$var:expr) => {{
                    text(ui, lx, cy, $title, 15., ink);
                    ui.place(check, egui::Checkbox::without_text(&mut $var));
                }};
            }
            match index {
                0 => select!("Resolution", self.stream.resolution, RESOLUTIONS),
                1 => select!("Frame rate", self.stream.frame_rate, FRAME_RATES),
                2 => select!("Bitrate", self.stream.quality, QUALITIES),
                3 => {
                    select!("Video codec", self.codec, CODECS);
                    if CODECS[self.codec].1 != "h265" {
                        self.hdr = false;
                    }
                }
                4 => {
                    let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(row));
                    if !cfg!(target_os = "macos") {
                        ui.disable();
                    }
                    text(
                        ui,
                        lx,
                        cy,
                        "HDR preview (macOS)",
                        15.,
                        ui.visuals().text_color(),
                    );
                    ui.place(check, egui::Checkbox::without_text(&mut self.hdr));
                    if self.hdr {
                        self.codec = 2;
                    }
                }
                5 => toggle!("Share clipboard", self.clipboard),
                6 => toggle!("Mute desktop audio", self.mute),
                7 => {
                    let target = self.selected.as_ref().map_or("", |p| p.address.as_str());
                    let now = std::time::Instant::now();
                    let waiting = self.agent_consent.awaiting_for(target, now);
                    text(ui, lx, cy, "SSH agent forwarding", 15., ink);
                    if !target.is_empty()
                        && button(
                            ui,
                            value,
                            if waiting {
                                "Confirm SSH"
                            } else if self.agent_consent.enabled_for(target) {
                                "Disable for this session"
                            } else {
                                "Enable for this session"
                            },
                            waiting,
                        )
                        .clicked()
                    {
                        self.agent_consent.click(target, now);
                    }
                    if waiting || self.agent_consent.awaiting_for(target, now) {
                        self.status = format!(
                            "{target} can request signatures with your SSH keys. Click Confirm SSH to allow this session."
                        );
                    } else {
                        self.status = if target.is_empty() {
                            "Select a desktop to enable SSH forwarding.".into()
                        } else {
                            format!("Sharing with {target}")
                        };
                    }
                }
                8 => {
                    text(ui, lx, cy, "Decoder", 15., ink);
                    if button(ui, value, self.decoder.label(), false).clicked() {
                        self.decoder.toggle();
                    }
                }
                9 => toggle!("VSync", self.stream.vsync),
                10 => select!("Mouse capture", self.relative_mouse, RELATIVE_MOUSE),
                11 => select!("Encoder preset", self.encoder_preset, ENCODER_PRESETS),
                12 => toggle!("Show warnings", self.overlay_warnings),
                13 => select!("Host display", self.host_display, HOST_DISPLAY),
                14 => toggle!("Smooth frame pacing", self.smooth_pacing),
                15 => select!("Gamepad", self.gamepad_type, GAMEPAD_TYPES),
                16 => select!("Microphone", self.microphone, MICROPHONE),
                17 => select!("Audio quality", self.audio_quality, AUDIO_QUALITY),
                18 => toggle!("Swap Ctrl and Command", self.swap_ctrl_cmd),
                19 => select!("Keep key local", self.keep_local, KEEP_LOCAL),
                20 => select!("Full chroma", self.chroma_444, CHROMA_444),
                21 => select!("10-bit video", self.ten_bit, TEN_BIT),
                22 => select!("Scroll direction", self.scroll_direction, SCROLL_DIRECTION),
                23 => select!("Scroll speed", self.scroll_speed, SCROLL_SPEED),
                24 => toggle!("Record session metrics", self.record_metrics),
                25 => select!("Scroll device", self.scroll_device, SCROLL_DEVICE),
                26 => {
                    text(ui, lx, cy, "Gamepad buttons", 15., ink);
                    if button(ui, value, "Remap buttons", false).clicked() {
                        match remap::Editor::open() {
                            Ok(editor) => self.remap_editor = Some(editor),
                            Err(error) => self.status = format!("Could not load mappings. {error}"),
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        if !self.status.is_empty() {
            ui.add_space(14.);
            ui.label(RichText::new(&self.status).color(muted(ui)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Launcher {
        Launcher::new(
            ["Studio PC", "Workstation", "Living room"]
                .into_iter()
                .enumerate()
                .map(|(i, name)| Profile {
                    name: name.to_string(),
                    address: format!("192.168.1.{}:4443", 12 + i * 11),
                    pairing_file: None,
                    fingerprint: None,
                    relay: None,
                    wake: None,
                    stream: None,
                })
                .collect(),
        )
    }

    #[test]
    fn render_views() {
        use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
        let mut app = sample();
        for (i, page) in [
            Page::Home,
            Page::Auth,
            Page::Settings,
            Page::Relay,
            Page::Add,
            Page::Home,
        ]
        .into_iter()
        .enumerate()
        {
            let ctx = egui::Context::default();
            configure(&ctx, i == 5);
            app.page = page;
            app.focus = true;
            let h = app.height();
            let mut renderer = EguiSoftwareRender::new(ColorFieldOrder::Rgba);
            let mut pixels = vec![[0u8; 4]; 640 * h as usize];
            for _ in 0..2 {
                let out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(rect(0., 0., 640., h)),
                        ..Default::default()
                    },
                    |ui| app.draw(ui),
                );
                let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
                renderer.render(
                    &mut BufferMutRef::new(&mut pixels, 640, h as _),
                    &primitives,
                    &out.textures_delta,
                    out.pixels_per_point,
                );
            }
            assert!(pixels.iter().any(|p| p[..3] == [36, 99, 232]));
            assert_eq!(
                &pixels[0][..3],
                if i == 5 {
                    &[31, 32, 36]
                } else {
                    &[255, 255, 255]
                }
            );
        }
    }
    /// Settings must not flicker: with nothing changing, consecutive frames
    /// (pointer resting over the content) are identical in every section.
    #[test]
    fn settings_frames_are_stable() {
        use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
        let count: usize = sections().iter().map(|(_, e)| e.len()).sum();
        for dark in [false, true] {
            for tab in 0..count {
                let mut app = sample();
                #[cfg(target_os = "linux")]
                {
                    app.host = host::HostSettings::sample();
                }
                #[cfg(target_os = "macos")]
                {
                    app.mac = mac_host::MacHost::sample();
                }
                app.page = Page::Settings;
                app.settings_tab = tab;
                let ctx = egui::Context::default();
                configure(&ctx, dark);
                let [w, h] = app.size();
                let mut renderer = EguiSoftwareRender::new(ColorFieldOrder::Rgba);
                let mut frames = Vec::new();
                for _ in 0..6 {
                    let out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(rect(0., 0., w, h)),
                            events: vec![egui::Event::PointerMoved(pos2(500., 300.))],
                            ..Default::default()
                        },
                        |ui| app.draw(ui),
                    );
                    assert!(
                        out.platform_output.commands.is_empty() || frames.is_empty(),
                        "section {tab} keeps issuing commands"
                    );
                    let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
                    let mut pixels = vec![[0u8; 4]; (w * h) as usize];
                    renderer.render(
                        &mut BufferMutRef::new(&mut pixels, w as _, h as _),
                        &primitives,
                        &out.textures_delta,
                        out.pixels_per_point,
                    );
                    frames.push(pixels);
                }
                for pair in frames[2..].windows(2) {
                    assert!(
                        pair[0] == pair[1],
                        "section {tab} (dark: {dark}) changes between frames"
                    );
                }
            }
        }
    }

    /// Render every Settings section, light and dark, as RGBA files in
    /// `$TELEPORT_UI_DUMP` (for looking at the layout).
    #[test]
    #[ignore = "writes images for manual review"]
    fn dump_settings() {
        use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
        // CI runs ignored tests too; without a place to write, do nothing.
        let Some(dir) = std::env::var_os("TELEPORT_UI_DUMP").map(std::path::PathBuf::from) else {
            return;
        };
        let count: usize = sections().iter().map(|(_, e)| e.len()).sum();
        for dark in [false, true] {
            for tab in 0..count {
                let mut app = sample();
                #[cfg(target_os = "linux")]
                {
                    app.host = host::HostSettings::sample();
                }
                #[cfg(target_os = "macos")]
                {
                    app.mac = mac_host::MacHost::sample();
                }
                app.page = Page::Settings;
                app.settings_tab = tab;
                let ctx = egui::Context::default();
                configure(&ctx, dark);
                let [w, h] = app.size();
                let mut renderer = EguiSoftwareRender::new(ColorFieldOrder::Rgba);
                let mut pixels = vec![[0u8; 4]; (w * h) as usize];
                for _ in 0..3 {
                    let out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(rect(0., 0., w, h)),
                            ..Default::default()
                        },
                        |ui| app.draw(ui),
                    );
                    let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
                    pixels.fill([0; 4]);
                    renderer.render(
                        &mut BufferMutRef::new(&mut pixels, w as _, h as _),
                        &primitives,
                        &out.textures_delta,
                        out.pixels_per_point,
                    );
                }
                let name = format!("{}-{tab}-{w}x{h}.rgba", if dark { "dark" } else { "light" });
                std::fs::write(dir.join(name), pixels.concat()).unwrap();
            }
        }
    }
    fn frame(ctx: &egui::Context, app: &mut Launcher, events: Vec<egui::Event>) {
        let [w, h] = app.size();
        let input = egui::RawInput {
            screen_rect: Some(rect(0., 0., w, h)),
            events,
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |ui| app.draw(ui));
    }
    fn click(ctx: &egui::Context, app: &mut Launcher, x: f32, y: f32) {
        let pos = pos2(x, y);
        frame(ctx, app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                ctx,
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                }],
            );
        }
        frame(ctx, app, vec![]);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn host_device_rows_select_on_click() {
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = sample();
        app.host = host::HostSettings::sample();
        app.page = Page::Settings;
        app.settings_tab = SETTINGS_TABS.len() + 1;
        frame(&ctx, &mut app, vec![]);
        click(&ctx, &mut app, 300., 233.);
        assert_eq!(app.host.selected_device(), Some("dev-0"));
    }

    /// macOS: with the service installed and no account, the home screen
    /// offers to finish setting up; Set up opens This Mac → Account, and
    /// the reminder can be put away.
    #[cfg(target_os = "macos")]
    #[test]
    fn setup_reminder_opens_the_account_section() {
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = sample();
        let plain = app.height();
        app.mac = mac_host::MacHost::sample();
        assert_eq!(app.height(), plain + BANNER);
        frame(&ctx, &mut app, vec![]);
        click(&ctx, &mut app, 640. - 186. + 58., HEADER + BANNER / 2.);
        assert!(app.page == Page::Settings);
        assert_eq!(app.section(), Section::Mac(MacSection::Account));
        app.cancel();
        assert!(app.page == Page::Home);
        click(&ctx, &mut app, 640. - 40., HEADER + BANNER / 2.);
        assert!(!app.mac.reminder());
        assert_eq!(app.height(), plain);
        // With an account there is nothing to finish.
        app.mac = mac_host::MacHost::sample();
        app.mac.set_account(Some("ej"));
        assert_eq!(app.height(), plain);
        // The footer's Share this Mac opens the Sharing section.
        app.page = Page::Home;
        frame(&ctx, &mut app, vec![]);
        let foot = app.height() - FOOT;
        click(&ctx, &mut app, 230., foot + 31.);
        assert!(app.page == Page::Settings);
        assert_eq!(app.section(), Section::Mac(MacSection::Sharing));
    }

    /// After an upgrade whose service step failed, the home screen asks
    /// to update the service, above the setup reminder, until it matches.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_outdated_service_shows_the_update_banner() {
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = sample();
        let plain = app.height();
        app.mac = mac_host::MacHost::sample();
        app.mac.set_account(Some("ej"));
        app.mac.set_service(mac_host::APP, None);
        assert!(app.mac.update_needed().is_some());
        assert_eq!(app.height(), plain + BANNER);
        frame(&ctx, &mut app, vec![]);
        // Update asks macOS (no dialog in tests: nothing runs).
        click(&ctx, &mut app, 640. - 186. + 58., HEADER + BANNER / 2.);
        assert_eq!(app.mac.message(), "Waiting for macOS…");
        assert!(app.page == Page::Home);
        // The gear opens the details.
        click(&ctx, &mut app, 640. - 40., HEADER + BANNER / 2.);
        assert!(app.page == Page::Settings);
        assert_eq!(app.section(), Section::Mac(MacSection::Sharing));
        app.cancel();
        // A matching service: no banner.
        app.mac.set_service(mac_host::APP, Some("0.13.0"));
        assert!(app.mac.update_needed().is_none());
        assert_eq!(app.height(), plain);
    }

    #[test]
    fn approval_requires_its_own_click() {
        let ctx = egui::Context::default();
        let mut app = sample();
        app.page = Page::Auth;
        app.approval = Some(Approval {
            address: "studio:4443".into(),
            fingerprint: "ab".repeat(32),
            pairing: None,
            session_only: false,
            presented: false,
            replaces: None,
        });
        click(&ctx, &mut app, 220., 315.);
        assert!(app.approval.is_some());
        click(&ctx, &mut app, 550., 375.);
        assert!(app.approval.is_none());
        assert!(!app.auth_requested);
    }

    /// Pair again… for a reinstalled host: a fresh sign-in that reaches a
    /// new identity shows the warning with the new fingerprint, and only
    /// approving it there replaces the saved pin. Cancel keeps the old one.
    #[test]
    fn a_changed_identity_is_replaced_only_after_the_warning() -> anyhow::Result<()> {
        use super::super::WorkerResult;
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        crate::profiles::save_desktop_in("Studio", "studio:4443", &mut profiles, dir.path())?;
        let pairing = |fingerprint: &str| crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: fingerprint.to_owned(),
            device_key: None,
        };
        crate::profiles::save_pairing_in(
            "studio:4443",
            &pairing(&"ab".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = Launcher::new(profiles);
        app.settings_sync.directory = Some(dir.path().to_owned());
        app.open_pair_again("studio:4443");
        assert!(app.page == Page::Auth);
        assert_eq!(app.status, crate::launcher::IDENTITY_CHANGED);
        let signed_in = |app: &mut Launcher, fingerprint: &str| {
            let (sender, receiver) = std::sync::mpsc::channel();
            sender
                .send((
                    "studio:4443".to_owned(),
                    WorkerResult::Authenticated(false, Ok(pairing(fingerprint))),
                ))
                .unwrap();
            app.worker = Some(receiver);
            app.poll().unwrap();
        };
        let pin = || {
            crate::profiles::load_in(dir.path()).unwrap()[0]
                .trusted_fingerprint()
                .unwrap()
        };
        // Cancel: nothing replaced.
        signed_in(&mut app, &"cd".repeat(32));
        let approval = app.approval.as_ref().expect("the warning");
        assert_eq!(approval.replaces.as_deref(), Some("ab".repeat(32).as_str()));
        assert_eq!(approval.fingerprint, "cd".repeat(32));
        click(&ctx, &mut app, 220., 315.);
        click(&ctx, &mut app, 550., 375.);
        assert!(app.approval.is_none());
        assert_eq!(pin(), Some("ab".repeat(32)));
        assert!(app.status.contains("kept"), "{}", app.status);
        // Approve: replaced with the fresh sign-in.
        signed_in(&mut app, &"cd".repeat(32));
        click(&ctx, &mut app, 220., 315.);
        assert!(app.approval.is_some(), "the prompt needs its own click");
        click(&ctx, &mut app, 220., 379.);
        assert!(app.approval.is_none(), "{}", app.status);
        assert_eq!(pin(), Some("cd".repeat(32)));
        assert!(app.page == Page::Home);
        assert!(app.connect_requested);
        assert_eq!(app.selected.as_ref().unwrap().label(), "Studio");
        Ok(())
    }

    /// A system login sends the password only after the new identity is
    /// approved: the certificate is read first, approved against the
    /// warning, and the login's pairing then replaces the pin without a
    /// second prompt (and only for that approved identity).
    #[test]
    fn a_system_login_pairs_again_only_with_the_approved_identity() -> anyhow::Result<()> {
        use super::super::WorkerResult;
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        crate::profiles::save_desktop_in("Studio", "studio:4443", &mut profiles, dir.path())?;
        let pairing = |fingerprint: &str| crate::protocol::Pairing {
            token: "aa".repeat(32),
            fingerprint: fingerprint.to_owned(),
            device_key: None,
        };
        crate::profiles::save_pairing_in(
            "studio:4443",
            &pairing(&"ab".repeat(32)),
            &mut profiles,
            dir.path(),
        )?;
        let mut app = Launcher::new(profiles);
        app.settings_sync.directory = Some(dir.path().to_owned());
        app.open_pair_again("studio:4443");
        let result = |app: &mut Launcher, outcome: WorkerResult| {
            let (sender, receiver) = std::sync::mpsc::channel();
            sender.send(("studio:4443".to_owned(), outcome)).unwrap();
            app.worker = Some(receiver);
            app.poll().unwrap();
        };
        result(&mut app, WorkerResult::Observed(Ok("cd".repeat(32))));
        assert!(app.approval.as_ref().unwrap().replaces.is_some());
        app.approve();
        assert!(app.auth_requested);
        assert_eq!(
            app.replacing,
            Some(("studio:4443".to_owned(), "cd".repeat(32)))
        );
        // Another identity answering the login: warned about, not saved.
        result(
            &mut app,
            WorkerResult::Authenticated(false, Ok(pairing(&"ef".repeat(32)))),
        );
        assert!(app.approval.is_some());
        app.approval = None;
        result(
            &mut app,
            WorkerResult::Authenticated(false, Ok(pairing(&"cd".repeat(32)))),
        );
        assert!(app.approval.is_none());
        let saved = crate::profiles::load_in(dir.path())?;
        assert_eq!(saved[0].trusted_fingerprint()?, Some("cd".repeat(32)));
        Ok(())
    }

    #[test]
    fn row_actions_and_settings() {
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = sample();
        click(&ctx, &mut app, 520., 97.);
        assert!(app.connect_requested);
        assert_eq!(app.selected.as_ref().unwrap().name, "Studio PC");
        app.submit().unwrap();
        assert!(app.page == Page::Auth);
        assert!(app.mode == AuthMode::Teleport);
        assert!(app.remember_device);
        click(&ctx, &mut app, 500., 216.);
        assert!(!app.remember_device);
        click(&ctx, &mut app, 320., 98.);
        assert!(app.mode == AuthMode::Support);
        frame(&ctx, &mut app, vec![egui::Event::Text("123456".into())]);
        assert_eq!(app.secret.as_str(), "123456");
        click(&ctx, &mut app, 540., 98.);
        assert!(app.mode == AuthMode::System);
        assert!(app.secret.is_empty());
        click(&ctx, &mut app, 540., 98.);
        assert!(app.mode == AuthMode::Teleport);
        assert!(!app.remember_device);
        click(&ctx, &mut app, 552., 313.);
        assert!(app.secret.is_empty());
        click(&ctx, &mut app, 600., 97.);
        click(&ctx, &mut app, 510., 170.);
        assert!(app.page == Page::Relay);
        frame(
            &ctx,
            &mut app,
            vec![egui::Event::Text("moqt://example".into())],
        );
        assert_eq!(app.relay_url, "moqt://example");
        for input in ["pin", "key"] {
            frame(
                &ctx,
                &mut app,
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                }],
            );
            frame(&ctx, &mut app, vec![egui::Event::Text(input.into())]);
        }
        assert_eq!(app.relay_pin, "pin");
        assert_eq!(app.relay_key.as_str(), "key");
        click(&ctx, &mut app, 543., 411.);
        click(&ctx, &mut app, 75., 333.);
        assert!(app.page == Page::Settings);
        // Display: VSync is the fifth row.
        click(&ctx, &mut app, 837., 384.);
        assert!(app.stream.vsync);
    }

    #[test]
    fn row_menu_edits_and_deletes_after_confirmation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut profiles = Vec::new();
        for (name, address) in [("Studio PC", "studio:4443"), ("Workstation", "work:4443")] {
            crate::profiles::save_desktop_in(name, address, &mut profiles, dir.path())?;
        }
        let ctx = egui::Context::default();
        configure(&ctx, false);
        let mut app = Launcher::new(profiles);
        app.settings_sync.directory = Some(dir.path().to_owned());
        // ••• → Edit on the first row fills the form with that desktop.
        click(&ctx, &mut app, 600., 97.);
        click(&ctx, &mut app, 510., 214.);
        assert!(app.page == Page::Edit);
        assert_eq!(app.name, "Studio PC");
        assert_eq!(app.address, "studio:4443");
        app.name = "Studio".into();
        app.address = "studio.lan:4443".into();
        click(&ctx, &mut app, 200., 262.);
        assert!(app.page == Page::Home, "{}", app.status);
        let saved = crate::profiles::load_in(dir.path())?;
        assert_eq!(saved[0].label(), "Studio");
        assert_eq!(saved[0].address, "studio.lan:4443");
        assert_eq!(app.selected.as_ref().unwrap().address, "studio.lan:4443");
        // ••• → Delete asks first; Enter does not delete.
        click(&ctx, &mut app, 600., 97.);
        click(&ctx, &mut app, 510., 254.);
        assert!(app.page == Page::Delete);
        frame(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(app.page == Page::Delete);
        assert_eq!(crate::profiles::load_in(dir.path())?.len(), 2);
        click(&ctx, &mut app, 200., 216.);
        assert!(app.page == Page::Home, "{}", app.status);
        let saved = crate::profiles::load_in(dir.path())?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].label(), "Workstation");
        assert_eq!(app.selected.as_ref().unwrap().address, "work:4443");
        // Cancel keeps the desktop.
        click(&ctx, &mut app, 600., 97.);
        click(&ctx, &mut app, 510., 254.);
        assert!(app.page == Page::Delete);
        click(&ctx, &mut app, 560., 216.);
        assert!(app.page == Page::Home);
        assert_eq!(crate::profiles::load_in(dir.path())?.len(), 1);
        Ok(())
    }
}
