//! Display choices are scoped to an authenticated host. Never persist stream
//! indices: both SDL and the host can renumber displays after hotplug.
use crate::protocol::{Desktop, Monitor};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    #[serde(default)]
    primary: Option<String>,
    #[serde(default)]
    extra: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct Layout {
    host: Option<String>,
    path: Option<PathBuf>,
    saved: Saved,
    // Reconnect restores fullscreen only within this client invocation.
    pub(super) all: bool,
    pub(super) primary_local: Option<String>,
}

fn unique(monitors: &[Monitor], name: &str) -> Option<usize> {
    let mut hits = monitors.iter().enumerate().filter(|(_, m)| m.name == name);
    let (index, monitor) = hits.next()?;
    (hits.next().is_none()
        && !monitor.virtual_display
        && !name.trim().is_empty()
        && name.len() <= 256
        && name != format!("Monitor {}", index + 1))
    .then_some(index)
}

impl Layout {
    pub(crate) fn connect(&mut self, fingerprint: &str, persist: bool) {
        if self.host.as_deref() == Some(fingerprint) {
            return;
        }
        *self = Self {
            host: Some(fingerprint.to_owned()),
            ..Default::default()
        };
        if !persist {
            return;
        }
        let load = || -> Result<(PathBuf, Saved)> {
            let name = crate::relay::namespace(fingerprint)?;
            let path = crate::profiles::directory()?.join(format!("displays-{name}.json"));
            let saved = if path.try_exists()? {
                crate::profiles::check_private_file(&path)?;
                serde_json::from_slice(&std::fs::read(&path)?)?
            } else {
                Saved::default()
            };
            Ok((path, saved))
        };
        match load() {
            Ok((path, saved)) => {
                self.path = Some(path);
                self.saved = saved;
            }
            Err(error) => tracing::warn!(%error, "could not load monitor preferences"),
        }
    }

    fn save(&self) -> Result<()> {
        if let Some(path) = &self.path {
            let bytes = serde_json::to_vec(&self.saved)?;
            ensure!(bytes.len() <= 64 * 1024, "monitor preferences too large");
            crate::profiles::private_write(path, &bytes)?;
        }
        Ok(())
    }

    pub(super) fn remember(&mut self, local: Option<&str>, monitors: &[Monitor], index: usize) {
        let Some(monitor) = monitors.get(index) else {
            return;
        };
        let name = unique(monitors, &monitor.name).map(|_| monitor.name.clone());
        if let Some(local) = local {
            if let Some(name) = name {
                if self.saved.extra.len() >= 32 && !self.saved.extra.contains_key(local) {
                    self.saved.extra.pop_first();
                }
                self.saved.extra.insert(local.to_owned(), name);
            } else {
                self.saved.extra.remove(local);
            }
        } else {
            self.saved.primary = name;
        }
        if let Err(error) = self.save() {
            tracing::warn!(%error, "could not save monitor preferences");
        }
    }

    pub(crate) fn primary(&self, desktop: &Desktop) -> Option<usize> {
        if desktop.shared_stream {
            return None;
        }
        unique(&desktop.monitors, self.saved.primary.as_deref()?)
            .filter(|index| *index != desktop.active_monitor)
    }

    pub(super) fn mappings(
        &self,
        locals: &[(i32, String)],
        primary: i32,
        active: usize,
        monitors: &[Monitor],
    ) -> Vec<(i32, String, usize)> {
        // Give explicit choices priority, including intentional duplicates.
        // Only fill the remaining windows with distinct unused monitors.
        let pending = locals
            .iter()
            .filter(|(i, _)| *i != primary)
            .take(4)
            .map(|(i, name)| {
                (
                    *i,
                    name,
                    self.saved
                        .extra
                        .get(name)
                        .and_then(|remote| unique(monitors, remote)),
                )
            })
            .collect::<Vec<_>>();
        let used = pending
            .iter()
            .filter_map(|(_, _, remote)| *remote)
            .collect::<Vec<_>>();
        let mut available = (0..monitors.len()).filter(|i| *i != active && !used.contains(i));
        pending
            .into_iter()
            .filter_map(|(i, name, remote)| {
                Some((i, name.clone(), remote.or_else(|| available.next())?))
            })
            .collect()
    }
}

pub(super) fn local_names(video: &sdl2::VideoSubsystem) -> Result<Vec<(i32, String)>> {
    let names = (0..video.num_video_displays().map_err(anyhow::Error::msg)?)
        .map(|i| (i, video.display_name(i).unwrap_or_default()))
        .collect::<Vec<_>>();
    names
        .iter()
        .map(|(index, name)| {
            let key = if name.is_empty() || names.iter().filter(|(_, n)| n == name).count() > 1 {
                let bounds = video.display_bounds(*index).map_err(anyhow::Error::msg)?;
                format!("{name}@{},{}", bounds.x(), bounds.y())
            } else {
                name.clone()
            };
            Ok((*index, key))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn monitors(names: &[&str]) -> Vec<Monitor> {
        names
            .iter()
            .enumerate()
            .map(|(id, name)| Monitor {
                id,
                name: name.to_string(),
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                virtual_display: false,
            })
            .collect()
    }
    #[test]
    fn private_layout_round_trip_contains_no_pairing_data() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("displays.json");
        let mut layout = Layout {
            path: Some(path.clone()),
            host: Some("session identity".into()),
            ..Default::default()
        };
        let original = monitors(&["DP-1", "HDMI-2"]);
        layout.remember(None, &original, 1);
        layout.remember(Some("Internal"), &original, 0);
        crate::profiles::check_private_file(&path)?;
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        assert_eq!(
            saved,
            serde_json::json!({
                "primary": "HDMI-2", "extra": {"Internal": "DP-1"}
            })
        );
        Ok(())
    }

    #[test]
    fn saved_mappings_follow_names_across_hotplug_and_keep_intentional_duplicates() {
        let mut layout = Layout::default();
        let original = monitors(&["a", "b", "c"]);
        layout.remember(Some("left"), &original, 2);
        layout.remember(Some("right"), &original, 2);
        let locals = [(0, "main".into()), (1, "right".into()), (2, "left".into())];
        assert_eq!(
            layout.mappings(&locals, 0, 1, &monitors(&["c", "a", "b"])),
            [(1, "right".into(), 0), (2, "left".into(), 0)]
        );
        // Missing c is never addressed by its old slot. Its preference
        // survives until the monitor is shared again.
        assert_eq!(
            layout.mappings(&locals, 0, 0, &monitors(&["a", "b"])),
            [(1, "right".into(), 1)]
        );
        assert_eq!(layout.mappings(&locals, 0, 0, &original).len(), 2);
    }
    #[test]
    fn automatic_mapping_reserves_later_choices_and_disallows_ambiguous_names() {
        let mut layout = Layout::default();
        let original = monitors(&["a", "b", "c"]);
        layout.remember(Some("right"), &original, 1);
        let locals = [(0, "main".into()), (1, "left".into()), (2, "right".into())];
        assert_eq!(
            layout.mappings(&locals, 0, 0, &original),
            [(1, "left".into(), 2), (2, "right".into(), 1)]
        );
        assert_eq!(unique(&monitors(&["a", "a"]), "a"), None);
        assert_eq!(unique(&monitors(&["Monitor 1"]), "Monitor 1"), None);
        layout.connect("host A", false);
        layout.all = true;
        layout.remember(None, &original, 1);
        layout.connect("host A", false);
        assert!(layout.all);
        layout.connect("host B", false);
        assert!(!layout.all);
        assert!(layout.saved.primary.is_none());
    }
}
