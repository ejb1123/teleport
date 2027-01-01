//! Pieces shared by the host sections of the Settings window: Linux's
//! (`host`) and macOS's (`mac_host`).
use super::*;

pub(super) fn heading(ui: &mut Ui, title: &str, detail: &str) {
    ui.label(RichText::new(title).size(17.).strong());
    if !detail.is_empty() {
        ui.add_space(2.);
        ui.label(RichText::new(detail).color(muted(ui)));
    }
    ui.add_space(12.);
}

pub(super) fn caption(ui: &mut Ui, label: &str) {
    ui.label(RichText::new(label).size(12.5).strong().color(muted(ui)));
    ui.add_space(4.);
}

/// A text field; true when its text changed.
pub(super) fn input(
    ui: &mut Ui,
    id: &str,
    value: &mut String,
    hint: &str,
    secret: bool,
    width: f32,
) -> bool {
    let response = ui.add(
        TextEdit::singleline(value)
            .id_salt(id)
            .hint_text(hint)
            .password(secret)
            .margin(vec2(10., 8.))
            .desired_width(width),
    );
    if secret && let Some(mut state) = TextEdit::load_state(ui.ctx(), response.id) {
        // Never make an earlier password available via Undo.
        state.clear_undoer();
        state.store(ui.ctx(), response.id);
    }
    response.changed()
}

pub(super) fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

pub(super) fn mono(ui: &mut Ui, text: &str) {
    ui.add(
        egui::Label::new(RichText::new(text).monospace().size(13.5))
            .wrap_mode(egui::TextWrapMode::Wrap),
    );
}

/// A problem shown under the status line: plain words, the detail behind
/// them, and the buttons that fix it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(in crate::launcher) struct Notice {
    pub text: String,
    pub details: String,
    pub actions: Vec<(String, NoticeAction)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(in crate::launcher) enum NoticeAction {
    /// Change a setting to this value (`Use port 4444`).
    Setting(String, serde_json::Value),
    /// Set the damaged account aside and make it again.
    RepairAccount,
    /// Open a System Settings pane (an `x-apple.systempreferences:` URL).
    Open(&'static str),
    /// Start the host again (after a permission was granted).
    Restart,
    /// Reinstall the service.
    Install,
}

/// System Settings → Privacy & Security → Screen & System Audio Recording.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(in crate::launcher) const SCREEN_RECORDING_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
/// System Settings → Privacy & Security → Accessibility.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(in crate::launcher) const ACCESSIBILITY_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// The listen address with the next port: what "Use port N" sets.
pub(in crate::launcher) fn next_port(listen: &serde_json::Value, port: u16) -> Option<String> {
    let next = port.checked_add(1)?;
    let ip = listen
        .as_str()
        .and_then(|text| text.parse::<std::net::SocketAddr>().ok())
        .map_or_else(|| "127.0.0.1".parse().unwrap(), |address| address.ip());
    Some(std::net::SocketAddr::new(ip, next).to_string())
}

/// What to say about a failed start, and how to fix it.
pub(in crate::launcher) fn failure_notice(state: &crate::daemon::State) -> Notice {
    use crate::daemon::Problem;
    let listen = setting(state, "listen");
    let error = state.host_error.clone().unwrap_or_default();
    let mut notice = Notice {
        details: error.detail.clone(),
        ..Notice::default()
    };
    match error.problem {
        Problem::PortInUse { port } => {
            let port = port.unwrap_or_else(|| {
                listen
                    .as_str()
                    .and_then(|text| text.parse::<std::net::SocketAddr>().ok())
                    .map_or(crate::daemon::DEFAULT_PORT, |address| address.port())
            });
            notice.text = format!(
                "Sharing could not start: port {port} is used by another program on this Mac."
            );
            if let Some(address) = next_port(&listen, port) {
                notice.actions.push((
                    format!("Use port {}", port.saturating_add(1)),
                    NoticeAction::Setting("listen".into(), address.into()),
                ));
            }
        }
        Problem::AccountDamaged => {
            notice.text =
                "Sharing could not start: this Mac's account file is damaged and cannot be read."
                    .into();
            notice
                .actions
                .push(("Repair account".into(), NoticeAction::RepairAccount));
        }
        Problem::AccountBusy => {
            notice.text = "Another Teleport host (started in Terminal) is using this Mac's account. Sharing starts by itself when it quits.".into();
        }
        Problem::ScreenRecording => {
            notice.text = "macOS does not let Teleport record the screen.".into();
            notice.actions.push((
                "Open Privacy & Security".into(),
                NoticeAction::Open(SCREEN_RECORDING_PANE),
            ));
        }
        Problem::ScreenSharingRefused => {
            notice.text = "The desktop refused to share the screen.".into();
        }
        Problem::CrashLoop => {
            notice.text = "Sharing stopped: it quit again and again right after it started.".into();
        }
        Problem::Other => {
            notice.text = if error.detail.is_empty() {
                "Sharing could not start.".into()
            } else {
                "Sharing could not start. The details say why.".into()
            };
        }
    }
    notice
}

/// A setting's value in `state` (null when it has none).
pub(in crate::launcher) fn setting(state: &crate::daemon::State, key: &str) -> serde_json::Value {
    state
        .settings
        .iter()
        .find(|s| s.key == key)
        .map(|s| s.value.clone())
        .unwrap_or_default()
}

/// What the Prometheus row shows when it is on.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct MetricsRow {
    /// The line under the label: the page, or why the host could not
    /// serve it.
    pub line: String,
    /// The page to copy, while it is served (or the host is starting).
    pub url: Option<String>,
    /// Its port is taken: the address to switch to in one click.
    pub other_address: Option<String>,
}

/// The Prometheus row for the setting's `value`, `None` when off.
/// `status`: how the host's page last started.
pub(super) fn metrics_row(
    value: &serde_json::Value,
    status: Option<&crate::prometheus::Status>,
) -> Option<MetricsRow> {
    let address = crate::prometheus::setting(value).ok().flatten()?;
    let url = crate::prometheus::page(&address);
    let failed = status.is_some_and(|s| s.url.is_none() && s.error.is_some());
    if !failed {
        return Some(MetricsRow {
            line: url.clone(),
            url: Some(url),
            other_address: None,
        });
    }
    // Typed: the host says which port was taken.
    let taken = status.and_then(|s| s.port_taken);
    Some(match taken {
        Some(port) if port < u16::MAX - 100 => MetricsRow {
            line: format!("Not running: port {port} is used by another program."),
            url: None,
            other_address: Some(format!("127.0.0.1:{}", port + 100)),
        },
        _ => MetricsRow {
            line: "Not running: see the host's log for why.".into(),
            url: None,
            other_address: None,
        },
    })
}

/// The system service's settings, a row each with its control on the
/// right. Returns the change asked for: a key and its new value, or `None`
/// to reset it. `edits` holds values being typed; `metrics`: how the
/// host's Prometheus page last started.
pub(super) fn settings_rows(
    ui: &mut Ui,
    state: &crate::daemon::State,
    edits: &mut std::collections::BTreeMap<String, String>,
    editable: bool,
    message: &mut String,
    metrics: Option<&crate::prometheus::Status>,
) -> Option<(String, Option<serde_json::Value>)> {
    let mut setting = None;
    let rule = ui.visuals().widgets.noninteractive.bg_stroke;
    for (slot, entry) in state.settings.iter().enumerate() {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.), Sense::hover());
        if slot > 0 {
            ui.painter().hline(row.x_range(), row.top(), rule);
        }
        let cy = row.center().y;
        let metrics_row = (entry.kind == "metrics")
            .then(|| metrics_row(&entry.value, metrics))
            .flatten();
        let detail = metrics_row
            .as_ref()
            .map(|row| row.line.clone())
            .or_else(|| entry.changed.then(|| "Changed on this computer".to_owned()));
        text(
            ui,
            row.left(),
            cy - if detail.is_some() { 8. } else { 0. },
            &entry.label,
            15.,
            ui.visuals().text_color(),
        );
        if let Some(detail) = &detail {
            text(ui, row.left(), cy + 11., detail, 12., muted(ui));
        }
        let mut right = row.right();
        let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(row));
        if !editable {
            ui.disable();
        }
        if entry.changed {
            let r = Rect::from_min_size(pos2(right - 70., cy - 16.), vec2(70., 32.));
            if ui.place(r, Button::new("Reset").corner_radius(6)).clicked() {
                edits.remove(&entry.key);
                setting = Some((entry.key.clone(), None));
            }
            right -= 78.;
        }
        match entry.kind.as_str() {
            "metrics" => {
                let mut on = metrics_row.is_some();
                let r = Rect::from_min_size(pos2(right - 30., cy - 16.), vec2(30., 32.));
                if ui.place(r, egui::Checkbox::without_text(&mut on)).changed() {
                    setting = Some((entry.key.clone(), Some(on.into())));
                }
                let row = metrics_row.unwrap_or(MetricsRow {
                    line: String::new(),
                    url: None,
                    other_address: None,
                });
                if let Some(url) = row.url {
                    let r = Rect::from_min_size(pos2(right - 100., cy - 16.), vec2(62., 32.));
                    if ui.place(r, Button::new("Copy").corner_radius(6)).clicked() {
                        ui.ctx().copy_text(url.clone());
                        *message = format!("Copied {url}");
                    }
                }
                if let Some(address) = row.other_address {
                    let port = address.rsplit_once(':').map_or("", |(_, port)| port);
                    let r = Rect::from_min_size(pos2(right - 160., cy - 16.), vec2(122., 32.));
                    if ui
                        .place(r, Button::new(format!("Use port {port}")).corner_radius(6))
                        .clicked()
                    {
                        setting = Some((entry.key.clone(), Some(address.into())));
                    }
                }
            }
            "flag" => {
                let mut on = entry.value.as_bool().unwrap_or(false);
                let r = Rect::from_min_size(pos2(right - 30., cy - 16.), vec2(30., 32.));
                if ui.place(r, egui::Checkbox::without_text(&mut on)).changed() {
                    setting = Some((entry.key.clone(), Some(on.into())));
                }
            }
            "choice" => {
                let now = entry.value.as_str().unwrap_or("").to_owned();
                let mut chosen = now.clone();
                let r = Rect::from_min_size(pos2(right - 200., cy - 17.), vec2(200., 34.));
                let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(r));
                egui::ComboBox::from_id_salt(("host-setting", &entry.key))
                    .width(200.)
                    .selected_text(if now.is_empty() {
                        "Default".to_owned()
                    } else {
                        capitalized(&now)
                    })
                    .show_ui(ui, |ui| {
                        for choice in &entry.choices {
                            ui.selectable_value(&mut chosen, choice.clone(), capitalized(choice));
                        }
                    });
                if chosen != now {
                    setting = Some((entry.key.clone(), Some(chosen.into())));
                }
            }
            kind => {
                let shown = match &entry.value {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Number(number) => number.to_string(),
                    _ => String::new(),
                };
                let edit = edits
                    .entry(entry.key.clone())
                    .or_insert_with(|| shown.clone());
                let dirty = *edit != shown;
                if dirty {
                    let r = Rect::from_min_size(pos2(right - 70., cy - 16.), vec2(70., 32.));
                    let apply = ui.place(
                        r,
                        Button::new(RichText::new("Apply").color(Color32::WHITE))
                            .fill(BLUE)
                            .corner_radius(6),
                    );
                    if apply.clicked() {
                        let value = if kind == "number" {
                            edit.trim().parse::<u64>().ok().map(serde_json::Value::from)
                        } else {
                            Some(edit.trim().to_owned().into())
                        };
                        match value {
                            Some(value) => setting = Some((entry.key.clone(), Some(value))),
                            None => *message = "Enter a whole number.".into(),
                        }
                    }
                    right -= 78.;
                }
                let r = Rect::from_min_size(pos2(right - 250., cy - 17.), vec2(250., 34.));
                ui.place(
                    r,
                    TextEdit::singleline(edit)
                        .id_salt(("host-setting", &entry.key))
                        .hint_text("Default")
                        .margin(vec2(10., 8.))
                        .desired_width(230.),
                );
            }
        }
    }
    setting
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state(value: serde_json::Value) -> crate::daemon::State {
        crate::daemon::State {
            local_overrides: true,
            settings: serde_json::from_value(json!([
                {"key": "prometheus", "label": "Prometheus metrics (this computer only)",
                 "kind": "metrics", "value": value, "changed": false},
            ]))
            .unwrap(),
            ..Default::default()
        }
    }

    /// One frame of the rows; `click`: a press and release at that point.
    fn frame(
        ctx: &egui::Context,
        state: &crate::daemon::State,
        status: Option<&crate::prometheus::Status>,
        click: Option<egui::Pos2>,
        message: &mut String,
    ) -> Option<(String, Option<serde_json::Value>)> {
        let mut events = Vec::new();
        if let Some(at) = click {
            events.push(egui::Event::PointerMoved(at));
            for pressed in [true, false] {
                events.push(egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
            }
        }
        let mut setting = None;
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(pos2(0., 0.), vec2(600., 200.))),
                events,
                ..Default::default()
            },
            |ui| {
                let mut edits = Default::default();
                setting = settings_rows(ui, state, &mut edits, true, message, status);
            },
        );
        setting
    }

    /// The switch's centre, as `settings_rows` lays it out: 15 points in
    /// from the first row's right end, half its 52-point height down.
    fn at(ctx: &egui::Context) -> egui::Pos2 {
        let content = ctx.content_rect();
        pos2(content.right() - 15., content.top() + 26.)
    }

    #[test]
    fn the_prometheus_switch_turns_it_on_and_off() {
        let ctx = egui::Context::default();
        let mut message = String::new();
        let off = state(serde_json::Value::Null);
        assert_eq!(frame(&ctx, &off, None, None, &mut message), None);
        // A frame first, so egui knows where the switch is.
        frame(&ctx, &off, None, None, &mut message);
        let asked = frame(&ctx, &off, None, Some(at(&ctx)), &mut message);
        assert_eq!(asked, Some(("prometheus".into(), Some(json!(true)))));
        let on = state(json!(true));
        frame(&ctx, &on, None, None, &mut message);
        let asked = frame(&ctx, &on, None, Some(at(&ctx)), &mut message);
        assert_eq!(asked, Some(("prometheus".into(), Some(json!(false)))));
    }

    #[test]
    fn the_row_shows_the_page_or_a_one_click_fix() {
        assert_eq!(metrics_row(&serde_json::Value::Null, None), None);
        assert_eq!(metrics_row(&json!("off"), None), None);
        let served = crate::prometheus::Status {
            url: Some("http://127.0.0.1:14480/metrics".into()),
            error: None,
            port_taken: None,
        };
        let row = metrics_row(&json!(true), Some(&served)).unwrap();
        assert_eq!(row.url.as_deref(), Some("http://127.0.0.1:14480/metrics"));
        assert_eq!(row.line, "http://127.0.0.1:14480/metrics");
        // Not started yet (no status): the page it will have.
        assert!(
            metrics_row(&json!("[::1]:9999"), None)
                .unwrap()
                .url
                .is_some()
        );
        let taken = crate::prometheus::Status {
            url: None,
            error: Some("Prometheus metrics: port 14480 on this computer is already used by another program. Choose another port, for example 127.0.0.1:14580.".into()),
            port_taken: Some(14480),
        };
        let row = metrics_row(&json!(true), Some(&taken)).unwrap();
        assert_eq!(row.url, None);
        assert_eq!(row.other_address.as_deref(), Some("127.0.0.1:14580"));
        assert!(row.line.contains("port 14480 is used by another program"));
    }
}
