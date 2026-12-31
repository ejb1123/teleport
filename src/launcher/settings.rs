//! Per-desktop connection settings. The Stream settings panel edits the
//! launcher's setting fields; this keeps them in step with the selected
//! saved desktop: selecting a desktop loads its own settings (or the
//! defaults, for one without), and a change is saved to that desktop.
use super::*;
use crate::profiles::StreamSettings;

/// Stable keys for choices whose client arguments are not single values.
const MICROPHONE_KEYS: [&str; MICROPHONE.len()] = ["off", "on", "echo-cancel"];
const AUDIO_KEYS: [&str; AUDIO_QUALITY.len()] = [
    "host", "opus-64", "opus-96", "opus-128", "opus-192", "opus-256", "opus-510", "pcm",
];
const KEEP_LOCAL_KEYS: [&str; KEEP_LOCAL.len()] = ["none", "F13", "ScrollLock", "Pause"];

/// The keys of a table whose second column is the client argument:
/// the argument without a leading `--`, or `default` for "the host's".
fn keys<const N: usize>(choices: &[(&'static str, &'static str); N]) -> [&'static str; N] {
    choices.map(|(_, value)| {
        if value.is_empty() {
            "default"
        } else {
            value.trim_start_matches("--")
        }
    })
}

fn pick(keys: &[&str], index: usize) -> Option<String> {
    keys.get(index).map(|key| (*key).to_owned())
}

/// Select a saved choice; a missing or unknown one leaves `current`.
fn find(keys: &[&str], saved: &Option<String>, current: &mut usize) {
    if let Some(index) = saved
        .as_deref()
        .and_then(|saved| keys.iter().position(|key| *key == saved))
    {
        *current = index;
    }
}

fn flag(saved: Option<bool>, current: &mut bool) {
    if let Some(saved) = saved {
        *current = saved;
    }
}

/// Which desktop the setting fields currently belong to.
#[derive(Default)]
pub(super) struct Sync {
    /// The selected desktop's address when the fields were last loaded or
    /// saved (`None`: no desktop, the fields are the defaults).
    address: Option<String>,
    /// The fields as last loaded or saved, to notice a change.
    applied: StreamSettings,
    /// The settings for desktops without their own: the launcher's
    /// defaults, as changed while no desktop was selected.
    defaults: Option<StreamSettings>,
    /// Where profiles.json lives for the launcher's saves (tests); `None` is
    /// the real directory.
    pub(super) directory: Option<PathBuf>,
}

impl Launcher {
    /// The setting fields as a desktop's saved settings.
    pub(super) fn stream_settings_now(&self) -> StreamSettings {
        StreamSettings {
            width: pick(&keys(&RESOLUTIONS), self.stream.resolution),
            fps: pick(&keys(&FRAME_RATES), self.stream.frame_rate),
            bitrate: pick(&keys(&QUALITIES), self.stream.quality),
            vsync: Some(self.stream.vsync),
            codec: pick(&keys(&CODECS), self.codec),
            chroma_444: pick(&keys(&CHROMA_444), self.chroma_444),
            ten_bit: pick(&keys(&TEN_BIT), self.ten_bit),
            hdr: Some(self.hdr),
            encoder_preset: pick(&keys(&ENCODER_PRESETS), self.encoder_preset),
            host_display: pick(&keys(&HOST_DISPLAY), self.host_display),
            software_decoder: Some(self.decoder.software),
            smooth_pacing: Some(self.smooth_pacing),
            relative_mouse: pick(&keys(&RELATIVE_MOUSE), self.relative_mouse),
            scroll_direction: pick(&keys(&SCROLL_DIRECTION), self.scroll_direction),
            scroll_device: pick(&keys(&SCROLL_DEVICE), self.scroll_device),
            scroll_speed: pick(&keys(&SCROLL_SPEED), self.scroll_speed),
            gamepad_type: pick(&keys(&GAMEPAD_TYPES), self.gamepad_type),
            swap_ctrl_cmd: Some(self.swap_ctrl_cmd),
            keep_local: pick(&KEEP_LOCAL_KEYS, self.keep_local),
            microphone: pick(&MICROPHONE_KEYS, self.microphone),
            audio: pick(&AUDIO_KEYS, self.audio_quality),
            mute: Some(self.mute),
            clipboard: Some(self.clipboard),
            overlay_warnings: Some(self.overlay_warnings),
            record_metrics: Some(self.record_metrics),
        }
    }

    /// Set the fields from saved settings; missing or unknown values keep
    /// what the fields hold.
    fn apply_stream_settings(&mut self, saved: &StreamSettings) {
        find(
            &keys(&RESOLUTIONS),
            &saved.width,
            &mut self.stream.resolution,
        );
        find(&keys(&FRAME_RATES), &saved.fps, &mut self.stream.frame_rate);
        find(&keys(&QUALITIES), &saved.bitrate, &mut self.stream.quality);
        flag(saved.vsync, &mut self.stream.vsync);
        find(&keys(&CODECS), &saved.codec, &mut self.codec);
        find(&keys(&CHROMA_444), &saved.chroma_444, &mut self.chroma_444);
        find(&keys(&TEN_BIT), &saved.ten_bit, &mut self.ten_bit);
        flag(saved.hdr, &mut self.hdr);
        find(
            &keys(&ENCODER_PRESETS),
            &saved.encoder_preset,
            &mut self.encoder_preset,
        );
        find(
            &keys(&HOST_DISPLAY),
            &saved.host_display,
            &mut self.host_display,
        );
        flag(saved.software_decoder, &mut self.decoder.software);
        flag(saved.smooth_pacing, &mut self.smooth_pacing);
        find(
            &keys(&RELATIVE_MOUSE),
            &saved.relative_mouse,
            &mut self.relative_mouse,
        );
        find(
            &keys(&SCROLL_DIRECTION),
            &saved.scroll_direction,
            &mut self.scroll_direction,
        );
        find(
            &keys(&SCROLL_DEVICE),
            &saved.scroll_device,
            &mut self.scroll_device,
        );
        find(
            &keys(&SCROLL_SPEED),
            &saved.scroll_speed,
            &mut self.scroll_speed,
        );
        find(
            &keys(&GAMEPAD_TYPES),
            &saved.gamepad_type,
            &mut self.gamepad_type,
        );
        flag(saved.swap_ctrl_cmd, &mut self.swap_ctrl_cmd);
        find(&KEEP_LOCAL_KEYS, &saved.keep_local, &mut self.keep_local);
        find(&MICROPHONE_KEYS, &saved.microphone, &mut self.microphone);
        find(&AUDIO_KEYS, &saved.audio, &mut self.audio_quality);
        flag(saved.mute, &mut self.mute);
        flag(saved.clipboard, &mut self.clipboard);
        flag(saved.overlay_warnings, &mut self.overlay_warnings);
        flag(saved.record_metrics, &mut self.record_metrics);
        // HDR streams H.265 (as the panel enforces).
        if self.hdr {
            self.codec = 2;
        }
    }

    /// The selected saved desktop, if it has its own settings.
    pub(super) fn own_stream_settings(&self) -> Option<&StreamSettings> {
        let address = &self.selected.as_ref()?.address;
        self.profiles
            .iter()
            .find(|profile| &profile.address == address)?
            .stream
            .as_ref()
    }

    /// Run every frame between drawing and connecting: save a change to the
    /// desktop it was made for, then load the now-selected desktop's
    /// settings, so a connection always uses that desktop's settings.
    pub(super) fn sync_stream_settings(&mut self) {
        let now = self.stream_settings_now();
        if now != self.settings_sync.applied {
            match self.settings_sync.address.clone() {
                Some(address) if self.profiles.iter().any(|p| p.address == address) => {
                    let result = match &self.settings_sync.directory {
                        Some(directory) => crate::profiles::set_stream_settings_in(
                            &address,
                            Some(now.clone()),
                            &mut self.profiles,
                            directory,
                        ),
                        None => crate::profiles::set_stream_settings(
                            &address,
                            Some(now.clone()),
                            &mut self.profiles,
                        ),
                    };
                    if let Err(error) = result {
                        self.status = format!("Could not save these settings: {error}");
                    }
                }
                // No desktop (or it was just deleted): the defaults change.
                // The first frame records the launcher's own defaults here.
                _ => self.settings_sync.defaults = Some(now.clone()),
            }
            self.settings_sync.applied = now;
        }
        let address = self.selected.as_ref().map(|p| p.address.clone());
        if address != self.settings_sync.address {
            self.settings_sync.address = address;
            self.load_selected_stream_settings();
        }
    }

    /// Load the selected desktop's settings, or the defaults for a desktop
    /// without its own.
    pub(super) fn load_selected_stream_settings(&mut self) {
        let defaults = self
            .settings_sync
            .defaults
            .clone()
            .unwrap_or_else(|| self.stream_settings_now());
        self.apply_stream_settings(&defaults);
        if let Some(own) = self.own_stream_settings().cloned() {
            self.apply_stream_settings(&own);
        }
        self.settings_sync.applied = self.stream_settings_now();
    }

    /// Forget the selected desktop's own settings: it uses the defaults.
    pub(super) fn reset_stream_settings(&mut self) {
        let Some(address) = self.selected.as_ref().map(|p| p.address.clone()) else {
            return;
        };
        let result = match &self.settings_sync.directory {
            Some(directory) => crate::profiles::set_stream_settings_in(
                &address,
                None,
                &mut self.profiles,
                directory,
            ),
            None => crate::profiles::set_stream_settings(&address, None, &mut self.profiles),
        };
        match result {
            Ok(_) => {
                self.load_selected_stream_settings();
                self.status = "This desktop uses the default settings.".into();
            }
            Err(error) => self.status = format!("Could not reset these settings: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launcher(directory: &std::path::Path) -> anyhow::Result<Launcher> {
        let mut profiles = Vec::new();
        crate::profiles::save_desktop_in("Home", "home:4443", &mut profiles, directory)?;
        crate::profiles::save_desktop_in("Work", "work:4443", &mut profiles, directory)?;
        let mut app = Launcher::new(profiles);
        app.settings_sync.directory = Some(directory.to_owned());
        Ok(app)
    }

    fn arguments(app: &Launcher) -> Vec<String> {
        let mut command = Command::new("teleport");
        app.stream.apply(&mut command);
        command
            .args(["--codec", CODECS[app.codec].1])
            .args(MICROPHONE[app.microphone].1);
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn every_choice_has_a_distinct_key() {
        fn distinct(keys: &[&str]) {
            let mut sorted = keys.to_vec();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), keys.len(), "{keys:?}");
        }
        distinct(&keys(&RESOLUTIONS));
        distinct(&keys(&FRAME_RATES));
        distinct(&keys(&QUALITIES));
        distinct(&keys(&CODECS));
        distinct(&keys(&CHROMA_444));
        distinct(&keys(&TEN_BIT));
        distinct(&keys(&ENCODER_PRESETS));
        distinct(&keys(&HOST_DISPLAY));
        distinct(&keys(&RELATIVE_MOUSE));
        distinct(&keys(&SCROLL_DIRECTION));
        distinct(&keys(&SCROLL_DEVICE));
        distinct(&keys(&SCROLL_SPEED));
        distinct(&keys(&GAMEPAD_TYPES));
        distinct(&MICROPHONE_KEYS);
        distinct(&AUDIO_KEYS);
        distinct(&KEEP_LOCAL_KEYS);
        assert_eq!(
            keys(&HOST_DISPLAY),
            ["default", "privacy", "virtual-monitor"]
        );
    }

    #[test]
    fn settings_round_trip_through_the_saved_form() {
        let mut app = Launcher::new(Vec::new());
        app.stream.resolution = 2;
        app.stream.frame_rate = 2;
        app.stream.vsync = true;
        app.codec = 3;
        app.host_display = 1;
        app.microphone = 2;
        app.audio_quality = 7;
        app.keep_local = 1;
        app.decoder.software = true;
        app.overlay_warnings = false;
        let saved = app.stream_settings_now();
        assert_eq!(saved.width.as_deref(), Some("1920"));
        assert_eq!(saved.host_display.as_deref(), Some("privacy"));
        assert_eq!(saved.audio.as_deref(), Some("pcm"));
        let mut other = Launcher::new(Vec::new());
        other.apply_stream_settings(&saved);
        assert_eq!(other.stream_settings_now(), saved);
        // Unknown values (another release) keep the current choice.
        let mut unknown = saved.clone();
        unknown.fps = Some("999".into());
        unknown.codec = None;
        let mut third = Launcher::new(Vec::new());
        third.apply_stream_settings(&unknown);
        assert_eq!(third.stream.frame_rate, 0);
        assert_eq!(third.codec, 0);
        assert_eq!(third.stream.resolution, 2);
    }

    #[test]
    fn each_desktop_connects_with_its_own_settings() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut app = launcher(dir.path())?;
        // Work is selected (the last saved) and starts with the defaults.
        app.sync_stream_settings();
        let defaults = arguments(&app);
        assert!(app.own_stream_settings().is_none());
        // A change is saved to Work only.
        app.stream.frame_rate = 2;
        app.codec = 3;
        app.sync_stream_settings();
        let work = arguments(&app);
        assert_ne!(work, defaults);
        let saved = crate::profiles::load_in(dir.path())?;
        assert_eq!(
            saved[1].stream.as_ref().unwrap().fps.as_deref(),
            Some("120")
        );
        assert!(saved[0].stream.is_none());
        // Home has none of its own: the defaults.
        app.selected = Some(app.profiles[0].clone());
        app.sync_stream_settings();
        assert_eq!(arguments(&app), defaults);
        app.microphone = 1;
        app.sync_stream_settings();
        let home = arguments(&app);
        // Back to Work: its settings, not Home's.
        app.selected = Some(app.profiles[1].clone());
        app.sync_stream_settings();
        assert_eq!(arguments(&app), work);
        // A new launcher reads them back.
        let mut again = Launcher::new(crate::profiles::load_in(dir.path())?);
        again.settings_sync.directory = Some(dir.path().to_owned());
        again.sync_stream_settings();
        assert_eq!(arguments(&again), work);
        again.selected = Some(again.profiles[0].clone());
        again.sync_stream_settings();
        assert_eq!(arguments(&again), home);
        // Reset: Home uses the defaults again.
        again.reset_stream_settings();
        assert_eq!(arguments(&again), defaults);
        assert!(crate::profiles::load_in(dir.path())?[0].stream.is_none());
        Ok(())
    }
}
