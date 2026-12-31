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

/// The system service's settings, a row each with its control on the
/// right. Returns the change asked for: a key and its new value, or `None`
/// to reset it. `edits` holds values being typed.
pub(super) fn settings_rows(
    ui: &mut Ui,
    state: &crate::daemon::State,
    edits: &mut std::collections::BTreeMap<String, String>,
    editable: bool,
    message: &mut String,
) -> Option<(String, Option<serde_json::Value>)> {
    let mut setting = None;
    let rule = ui.visuals().widgets.noninteractive.bg_stroke;
    for (slot, entry) in state.settings.iter().enumerate() {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.), Sense::hover());
        if slot > 0 {
            ui.painter().hline(row.x_range(), row.top(), rule);
        }
        let cy = row.center().y;
        text(
            ui,
            row.left(),
            cy - if entry.changed { 8. } else { 0. },
            &entry.label,
            15.,
            ui.visuals().text_color(),
        );
        if entry.changed {
            text(
                ui,
                row.left(),
                cy + 11.,
                "Changed on this computer",
                12.,
                muted(ui),
            );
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
