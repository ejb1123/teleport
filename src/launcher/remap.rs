//! Native client button profiles. SDL normalizes physical controls before this step.
use crate::protocol::GAMEPAD_BUTTONS;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const COUNT: usize = GAMEPAD_BUTTONS as usize;
const LABELS: [&str; COUNT] = [
    "A",
    "B",
    "X",
    "Y",
    "Back",
    "Guide",
    "Start",
    "Left stick click",
    "Right stick click",
    "Left shoulder",
    "Right shoulder",
    "D-pad up",
    "D-pad down",
    "D-pad left",
    "D-pad right",
    "Misc",
    "Paddle 1",
    "Paddle 2",
    "Paddle 3",
    "Paddle 4",
    "Touchpad click",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Layout([Option<u8>; COUNT]);

impl Default for Layout {
    fn default() -> Self {
        Self(std::array::from_fn(|index| Some(index as u8)))
    }
}

impl Layout {
    pub(crate) fn target(&self, source: u8) -> Option<u8> {
        self.0.get(usize::from(source)).copied().flatten()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Profiles {
    default: Layout,
    models: BTreeMap<String, Layout>,
}

fn path() -> Result<std::path::PathBuf> {
    Ok(crate::profiles::directory()?.join("gamepad-buttons.json"))
}

impl Profiles {
    pub(crate) fn load() -> Result<Self> {
        Self::read(&path()?)
    }

    fn read(path: &Path) -> Result<Self> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let profiles: Self = serde_json::from_slice(&data)?;
        for layout in profiles.models.values().chain([&profiles.default]) {
            ensure!(
                layout.0.iter().flatten().all(|&v| v < GAMEPAD_BUTTONS),
                "Invalid gamepad button"
            );
        }
        Ok(profiles)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut file =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing directory")?)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    pub(crate) fn layout(&self, name: &str) -> Layout {
        self.models.get(name).copied().unwrap_or(self.default)
    }

    fn set(&mut self, name: Option<&str>, layout: Layout) {
        if let Some(name) = name {
            self.models.insert(name.to_owned(), layout);
        } else {
            self.default = layout;
        }
    }
}

pub(super) struct Editor {
    profiles: Profiles,
    models: Vec<String>,
    selected: Option<String>,
    message: String,
}

impl Editor {
    pub(super) fn open() -> Result<Self> {
        let profiles = Profiles::load()?;
        let mut models: Vec<_> = profiles.models.keys().cloned().collect();
        let mut message = String::new();
        match sdl2::init().and_then(|sdl| sdl.game_controller()) {
            Ok(pads) => {
                for index in 0..pads.num_joysticks().unwrap_or(0) {
                    if pads.is_game_controller(index)
                        && let Ok(name) = pads.name_for_index(index)
                    {
                        models.push(name);
                    }
                }
            }
            Err(e) => message = format!("Could not list controllers. {e}"),
        }
        models.sort();
        models.dedup();
        Ok(Self {
            profiles,
            models,
            selected: None,
            message,
        })
    }

    /// Returns true when the editor should close.
    pub(super) fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let mut close = false;
        ui.horizontal(|ui| {
            ui.heading("Gamepad buttons");
            if ui.button("Cancel").clicked() {
                close = true;
            }
            if ui.button("Save").clicked() {
                match path().and_then(|p| self.profiles.save(&p)) {
                    Ok(()) => close = true,
                    Err(e) => self.message = format!("Could not save mappings. {e}"),
                }
            }
        });
        ui.label("Changes apply to new sessions. Reopen this editor to detect newly connected controllers.");
        if !self.message.is_empty() {
            ui.colored_label(ui.visuals().warn_fg_color, &self.message);
        }
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("controller-model")
                .width(245.)
                .selected_text(
                    self.selected
                        .as_deref()
                        .unwrap_or("Default for all controllers"),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.selected, None, "Default for all controllers");
                    for name in &self.models {
                        ui.selectable_value(&mut self.selected, Some(name.clone()), name);
                    }
                });
            if ui.button("Reset to SDL").clicked() {
                self.profiles
                    .set(self.selected.as_deref(), Layout::default());
            }
            if let Some(name) = &self.selected
                && ui.button("Use default").clicked()
            {
                self.profiles.models.remove(name);
            }
        });
        let name = self.selected.as_deref();
        if let Some(name) = name
            && !self.profiles.models.contains_key(name)
        {
            ui.label(
                "Using the default layout. Any change creates a separate layout for this model.",
            );
        }
        let mut layout = name.map_or(self.profiles.default, |name| self.profiles.layout(name));
        let original = layout;
        egui::ScrollArea::vertical()
            .id_salt("remap-buttons")
            .show(ui, |ui| {
                egui::Grid::new("gamepad-layout")
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Controller button");
                        ui.strong("Send to host");
                        ui.end_row();
                        for (source, target) in layout.0.iter_mut().enumerate() {
                            ui.label(LABELS[source]);
                            egui::ComboBox::from_id_salt(("target", source))
                                .width(210.)
                                .selected_text(target.map_or("Disabled", |i| LABELS[i as usize]))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(target, None, "Disabled");
                                    for (index, label) in LABELS.iter().enumerate() {
                                        ui.selectable_value(target, Some(index as u8), *label);
                                    }
                                });
                            ui.end_row();
                        }
                    });
            });
        if layout != original {
            self.profiles.set(name, layout);
        }
        close
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_model_overrides_default_and_can_be_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("buttons.json");
        let mut profiles = Profiles::read(&path)?;
        assert_eq!(profiles.layout("Pad"), Layout::default());
        profiles.default.0[0] = None;
        let mut custom = profiles.default;
        custom.0[0] = Some(1);
        profiles.set(Some("Pad"), custom);
        profiles.save(&path)?;
        let mut saved = Profiles::read(&path)?;
        assert_eq!(saved.layout("Pad").target(0), Some(1));
        assert_eq!(saved.layout("Other").target(0), None);
        saved.models.remove("Pad");
        saved.save(&path)?;
        assert_eq!(Profiles::read(&path)?.layout("Pad").target(0), None);
        Ok(())
    }

    #[test]
    fn reject_invalid_target_or_truncated_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("buttons.json");
        let mut profiles = Profiles::default();
        profiles.default.0[0] = Some(GAMEPAD_BUTTONS);
        profiles.save(&path)?;
        assert!(Profiles::read(&path).is_err());
        std::fs::write(&path, b"{")?;
        assert!(Profiles::read(&path).is_err());
        Ok(())
    }
}
