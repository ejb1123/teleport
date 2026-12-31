//! The in-session Stream settings panel (Ctrl+Alt+O, Control+Option+O on
//! macOS, or the toolbar's settings button): every stream setting of the
//! running session, its choices, and how a change reaches the session.
//!
//! - Local settings (audio mute, pacing, mouse, scrolling, keys, overlays)
//!   apply at once on this computer.
//! - Size, frame rate, bitrate and the host display go to the host with the
//!   messages the session already uses (`ClientDisplay` / `ConfigureVideo`,
//!   `SelectMonitor`); the encoder preset with `ConfigureEncoder` to hosts
//!   advertising `Desktop::live_encoder_preset`. The host's answering
//!   `Update::Desktop` confirms them ([`HostRequests`]).
//! - Codec, 4:4:4, 10-bit, HDR, decoder, vsync, audio quality and the
//!   microphone are fixed when the session's tracks and decoder are set up,
//!   so they are staged and applied together by a quick reconnect.
//!
//! No SDL here: the session loop feeds keys and clicks in and applies what
//! comes out.
use super::RelativeMouse;
use super::controllers::GamepadChoice;
use super::stream_settings::{CodecChoice, FormatChoice, Setting};
use crate::key_options::Hotkey;
use crate::pacing::Pacing;
use crate::protocol::{self, AudioFormat, Desktop, DynamicRange, EncoderPreset};
use crate::scroll::{DeviceMode, Direction};
use std::time::{Duration, Instant};

/// How a change to a setting reaches the running session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// On this computer, at once.
    Local,
    /// A message to the host, confirmed by its next `Update::Desktop`.
    Host,
    /// Staged, then applied by reconnecting.
    Reconnect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Width,
    Fps,
    Bitrate,
    EncoderPreset,
    Monitor,
    Codec,
    Chroma444,
    TenBit,
    DynamicRange,
    Decoder,
    VSync,
    Pacing,
    AudioQuality,
    Speakers,
    Mute,
    Microphone,
    MicrophoneMuted,
    RelativeMouse,
    ScrollDirection,
    ScrollDevice,
    ScrollSpeed,
    GamepadType,
    SwapCtrlCmd,
    KeepLocal,
    Clipboard,
    Stats,
    Warnings,
    PixelPerfect,
}

pub const ITEMS: [Item; 28] = [
    Item::Width,
    Item::Fps,
    Item::Bitrate,
    Item::EncoderPreset,
    Item::Monitor,
    Item::Codec,
    Item::Chroma444,
    Item::TenBit,
    Item::DynamicRange,
    Item::Decoder,
    Item::VSync,
    Item::Pacing,
    Item::AudioQuality,
    Item::Speakers,
    Item::Mute,
    Item::Microphone,
    Item::MicrophoneMuted,
    Item::RelativeMouse,
    Item::ScrollDirection,
    Item::ScrollDevice,
    Item::ScrollSpeed,
    Item::GamepadType,
    Item::SwapCtrlCmd,
    Item::KeepLocal,
    Item::Clipboard,
    Item::Stats,
    Item::Warnings,
    Item::PixelPerfect,
];

impl Item {
    pub fn label(self) -> &'static str {
        match self {
            Self::Width => "Stream width",
            Self::Fps => "Frame rate",
            Self::Bitrate => "Bitrate",
            Self::EncoderPreset => "Encoder preset",
            Self::Monitor => "Host display",
            Self::Codec => "Codec",
            Self::Chroma444 => "4:4:4 colour",
            Self::TenBit => "10-bit",
            Self::DynamicRange => "Dynamic range",
            Self::Decoder => "Decoder",
            Self::VSync => "Vertical sync",
            Self::Pacing => "Frame pacing",
            Self::AudioQuality => "Audio quality",
            Self::Speakers => "Speakers",
            Self::Mute => "Desktop audio",
            Self::Microphone => "Microphone",
            Self::MicrophoneMuted => "Microphone mute",
            Self::RelativeMouse => "Relative mouse",
            Self::ScrollDirection => "Scroll direction",
            Self::ScrollDevice => "Scroll device",
            Self::ScrollSpeed => "Scroll speed",
            Self::GamepadType => "Gamepad type",
            Self::SwapCtrlCmd => "Swap Ctrl/Cmd",
            Self::KeepLocal => "Keep local",
            Self::Clipboard => "Clipboard",
            Self::Stats => "Statistics",
            Self::Warnings => "Warnings",
            Self::PixelPerfect => "1:1 pixels",
        }
    }

    pub fn apply(self) -> Apply {
        match self {
            Self::Width | Self::Fps | Self::Bitrate | Self::EncoderPreset | Self::Monitor => {
                Apply::Host
            }
            Self::Codec
            | Self::Chroma444
            | Self::TenBit
            | Self::DynamicRange
            | Self::Decoder
            | Self::VSync
            | Self::AudioQuality
            | Self::Speakers
            | Self::Microphone => Apply::Reconnect,
            _ => Apply::Local,
        }
    }
}

/// Desktop audio encoding and bitrate; `(None, None)` is the host's default.
pub type AudioQuality = (Option<AudioFormat>, Option<u32>);

/// Every setting of a session.
#[derive(Clone, Debug, PartialEq)]
pub struct Values {
    pub width: Option<Setting>,
    pub fps: Option<Setting>,
    pub bitrate: Option<Setting>,
    pub encoder_preset: Option<EncoderPreset>,
    pub monitor: usize,
    pub codec: CodecChoice,
    pub chroma_444: FormatChoice,
    pub ten_bit: FormatChoice,
    pub dynamic_range: DynamicRange,
    pub software_decoder: bool,
    pub vsync: bool,
    pub pacing: Pacing,
    pub audio: AudioQuality,
    pub speakers: Option<u8>,
    pub muted: bool,
    pub mic: bool,
    pub mic_muted: bool,
    pub relative_mouse: RelativeMouse,
    pub scroll_direction: Direction,
    pub scroll_device: DeviceMode,
    pub scroll_speed: f64,
    pub gamepad_type: GamepadChoice,
    pub swap_ctrl_cmd: bool,
    pub keep_local: Vec<Hotkey>,
    pub clipboard: bool,
    /// F8 page: 0 hidden, 1 summary, 2 details.
    pub stats: u8,
    pub warnings: bool,
    pub pixel_perfect: bool,
}

/// What the session offers right now, for the choices and their notes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Context {
    pub monitors: usize,
    /// HDR presentation exists on this client (macOS).
    pub hdr: bool,
    /// The host sends frame timing (smooth pacing needs it).
    pub frame_timing: bool,
    pub configurable_video: bool,
    pub encoder_presets: bool,
    pub audio: bool,
    pub microphone: bool,
    /// A microphone runs in this session.
    pub microphone_running: bool,
    pub clipboard: bool,
    pub av1: bool,
}

impl Context {
    pub fn of(desktop: &Desktop) -> Self {
        Self {
            monitors: desktop.monitors.len(),
            hdr: cfg!(target_os = "macos"),
            frame_timing: desktop.frame_timing,
            configurable_video: desktop.configurable_video,
            encoder_presets: desktop.encoder_presets,
            audio: desktop.audio,
            microphone: desktop.microphone,
            microphone_running: false,
            clipboard: desktop.clipboard,
            av1: desktop.av1,
        }
    }
}

const WIDTHS: [Setting; 7] = [
    Setting::Match,
    Setting::Value(0),
    Setting::Value(1280),
    Setting::Value(1600),
    Setting::Value(1920),
    Setting::Value(2560),
    Setting::Value(3840),
];
const RATES: [Setting; 8] = [
    Setting::Match,
    Setting::Value(30),
    Setting::Value(60),
    Setting::Value(90),
    Setting::Value(120),
    Setting::Value(144),
    Setting::Value(165),
    Setting::Value(240),
];
const BITRATES: [Setting; 8] = [
    Setting::Match,
    Setting::Value(5_000),
    Setting::Value(10_000),
    Setting::Value(15_000),
    Setting::Value(20_000),
    Setting::Value(30_000),
    Setting::Value(50_000),
    Setting::Value(80_000),
];
const AUDIO: [AudioQuality; 8] = [
    (None, None),
    (Some(AudioFormat::Opus), Some(64)),
    (Some(AudioFormat::Opus), Some(96)),
    (Some(AudioFormat::Opus), Some(128)),
    (Some(AudioFormat::Opus), Some(192)),
    (Some(AudioFormat::Opus), Some(256)),
    (Some(AudioFormat::Opus), Some(510)),
    (Some(AudioFormat::Pcm), None),
];
const SCROLL_SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0];
/// The keys the launcher offers to keep local.
const KEEP_LOCAL: [&str; 3] = ["F13", "ScrollLock", "Pause"];

/// The next (or previous) entry of `list` after `current`; the first (or
/// last) when `current` is not in it.
fn cycle<T: Clone + PartialEq>(list: &[T], current: &T, forward: bool) -> T {
    let next = match list.iter().position(|value| value == current) {
        Some(index) if forward => (index + 1) % list.len(),
        Some(index) => (index + list.len() - 1) % list.len(),
        None if forward => 0,
        None => list.len() - 1,
    };
    list[next].clone()
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn setting_text(setting: Option<Setting>, unset: &str, auto: &str, unit: &str) -> String {
    match setting {
        None => unset.into(),
        Some(Setting::Match) => auto.into(),
        Some(Setting::Value(value)) => format!("{value}{unit}"),
    }
}

impl Values {
    /// Move `item` to its next (or previous) choice. `false` when it has no
    /// other choice here (the panel says why).
    pub fn step(&mut self, item: Item, forward: bool, context: &Context) -> bool {
        let before = self.clone();
        match item {
            Item::Width => {
                self.width = Some(cycle(
                    &WIDTHS,
                    &self.width.unwrap_or(Setting::Value(u32::MAX)),
                    forward,
                ))
            }
            Item::Fps => {
                self.fps = Some(cycle(
                    &RATES,
                    &self.fps.unwrap_or(Setting::Value(u32::MAX)),
                    forward,
                ))
            }
            Item::Bitrate => {
                self.bitrate = Some(cycle(
                    &BITRATES,
                    &self.bitrate.unwrap_or(Setting::Value(u32::MAX)),
                    forward,
                ))
            }
            Item::EncoderPreset if context.encoder_presets => {
                // Once chosen, one of the three (no message reverts to the
                // host's default).
                let presets = [
                    EncoderPreset::Latency,
                    EncoderPreset::Balanced,
                    EncoderPreset::Quality,
                ];
                self.encoder_preset = Some(match self.encoder_preset {
                    Some(preset) => cycle(&presets, &preset, forward),
                    None if forward => EncoderPreset::Latency,
                    None => EncoderPreset::Quality,
                });
            }
            Item::Monitor if context.monitors > 1 => {
                let list: Vec<usize> = (0..context.monitors).collect();
                self.monitor = cycle(&list, &self.monitor, forward);
            }
            Item::Codec => {
                let mut list = vec![CodecChoice::Auto, CodecChoice::H264, CodecChoice::H265];
                if context.av1 {
                    list.push(CodecChoice::Av1);
                }
                if self.dynamic_range == DynamicRange::Hdr10 {
                    list.retain(|codec| *codec != CodecChoice::H264);
                }
                self.codec = cycle(&list, &self.codec, forward);
            }
            Item::Chroma444 => {
                let list = [FormatChoice::Off, FormatChoice::Auto, FormatChoice::On];
                self.chroma_444 = cycle(&list, &self.chroma_444, forward);
            }
            Item::TenBit => {
                let list = [FormatChoice::Off, FormatChoice::Auto, FormatChoice::On];
                self.ten_bit = cycle(&list, &self.ten_bit, forward);
            }
            Item::DynamicRange if context.hdr => {
                self.dynamic_range = match self.dynamic_range {
                    DynamicRange::Sdr => DynamicRange::Hdr10,
                    DynamicRange::Hdr10 => DynamicRange::Sdr,
                };
                // HDR10 is H.265 only.
                if self.dynamic_range == DynamicRange::Hdr10 && self.codec == CodecChoice::H264 {
                    self.codec = CodecChoice::H265;
                }
            }
            Item::Decoder => self.software_decoder = !self.software_decoder,
            Item::VSync => self.vsync = !self.vsync,
            Item::Pacing if context.frame_timing => {
                self.pacing = cycle(&[Pacing::Latency, Pacing::Smooth], &self.pacing, forward)
            }
            Item::AudioQuality if context.audio => self.audio = cycle(&AUDIO, &self.audio, forward),
            Item::Speakers if context.audio => {
                self.speakers = cycle(&[None, Some(2), Some(6), Some(8)], &self.speakers, forward)
            }
            Item::Mute if context.audio => self.muted = !self.muted,
            Item::Microphone => self.mic = !self.mic,
            Item::MicrophoneMuted if context.microphone_running => self.mic_muted = !self.mic_muted,
            Item::RelativeMouse => {
                let list = [
                    RelativeMouse::Auto,
                    RelativeMouse::Always,
                    RelativeMouse::Never,
                ];
                self.relative_mouse = cycle(&list, &self.relative_mouse, forward);
            }
            Item::ScrollDirection => {
                let list = [Direction::Auto, Direction::Natural, Direction::Traditional];
                self.scroll_direction = cycle(&list, &self.scroll_direction, forward);
            }
            Item::ScrollDevice => {
                let list = [DeviceMode::Auto, DeviceMode::Wheel, DeviceMode::Trackpad];
                self.scroll_device = cycle(&list, &self.scroll_device, forward);
            }
            Item::ScrollSpeed => {
                let index = SCROLL_SPEEDS
                    .iter()
                    .position(|speed| (speed - self.scroll_speed).abs() < 0.01);
                let next = match index {
                    Some(index) if forward => (index + 1) % SCROLL_SPEEDS.len(),
                    Some(index) => (index + SCROLL_SPEEDS.len() - 1) % SCROLL_SPEEDS.len(),
                    // From a custom speed to the next listed one that way.
                    None if forward => SCROLL_SPEEDS
                        .iter()
                        .position(|speed| *speed > self.scroll_speed)
                        .unwrap_or(0),
                    None => SCROLL_SPEEDS
                        .iter()
                        .rposition(|speed| *speed < self.scroll_speed)
                        .unwrap_or(SCROLL_SPEEDS.len() - 1),
                };
                self.scroll_speed = SCROLL_SPEEDS[next];
            }
            Item::GamepadType => {
                let list = [
                    GamepadChoice::Auto,
                    GamepadChoice::Xbox,
                    GamepadChoice::Ds4,
                    GamepadChoice::DualSense,
                    GamepadChoice::Off,
                ];
                self.gamepad_type = cycle(&list, &self.gamepad_type, forward);
            }
            Item::SwapCtrlCmd => self.swap_ctrl_cmd = !self.swap_ctrl_cmd,
            Item::KeepLocal => {
                let mut list: Vec<Vec<Hotkey>> = vec![Vec::new()];
                list.extend(
                    KEEP_LOCAL
                        .iter()
                        .filter_map(|name| Hotkey::parse(name).ok())
                        .map(|key| vec![key]),
                );
                if !list.contains(&self.keep_local) {
                    // Keep a custom list (from --keep-local) one step away.
                    list.insert(0, self.keep_local.clone());
                }
                self.keep_local = cycle(&list, &self.keep_local, forward);
            }
            Item::Clipboard if context.clipboard => self.clipboard = !self.clipboard,
            Item::Stats => self.stats = cycle(&[0, 1, 2], &self.stats, forward),
            Item::Warnings => self.warnings = !self.warnings,
            Item::PixelPerfect => self.pixel_perfect = !self.pixel_perfect,
            _ => (),
        }
        *self != before
    }

    pub fn text(&self, item: Item) -> String {
        match item {
            Item::Width => match self.width {
                Some(Setting::Value(0)) => "host's native".into(),
                width => setting_text(width, "host's current", "match this window", " px"),
            },
            Item::Fps => setting_text(self.fps, "host's current", "match this display", " fps"),
            Item::Bitrate => match self.bitrate {
                Some(Setting::Value(kbps)) => format!("{:.0} Mbit/s", f64::from(kbps) / 1000.0),
                bitrate => setting_text(bitrate, "host's current", "automatic", ""),
            },
            Item::EncoderPreset => self
                .encoder_preset
                .map_or("host's default", EncoderPreset::label)
                .into(),
            Item::Monitor => format!("display {}", self.monitor + 1),
            Item::Codec => match self.codec {
                CodecChoice::Auto => "automatic",
                CodecChoice::H264 => "H.264",
                CodecChoice::H265 => "H.265",
                CodecChoice::Av1 => "AV1",
            }
            .into(),
            Item::Chroma444 => self.chroma_444.label().into(),
            Item::TenBit => self.ten_bit.label().into(),
            Item::DynamicRange => self.dynamic_range.label().into(),
            Item::Decoder => if self.software_decoder {
                "software"
            } else {
                "hardware when available"
            }
            .into(),
            Item::VSync => on_off(self.vsync).into(),
            Item::Pacing => self.pacing.label().into(),
            Item::AudioQuality => match self.audio {
                (None, None) => "host's default".into(),
                (Some(AudioFormat::Pcm), _) => "PCM (uncompressed)".into(),
                (_, Some(kbps)) => format!("Opus {kbps} kbit/s"),
                (_, None) => "Opus".into(),
            },
            Item::Speakers => match self.speakers {
                None => "host's default",
                Some(2) => "stereo",
                Some(6) => "5.1",
                Some(8) => "7.1",
                Some(_) => "other",
            }
            .into(),
            Item::Mute => if self.muted { "muted" } else { "on" }.into(),
            Item::Microphone => on_off(self.mic).into(),
            Item::MicrophoneMuted => if self.mic_muted { "muted" } else { "live" }.into(),
            Item::RelativeMouse => self.relative_mouse.label().into(),
            Item::ScrollDirection => self.scroll_direction.label().into(),
            Item::ScrollDevice => match self.scroll_device {
                DeviceMode::Auto => "automatic",
                DeviceMode::Wheel => "mouse wheel",
                DeviceMode::Trackpad => "trackpad",
            }
            .into(),
            Item::ScrollSpeed => format!("×{}", self.scroll_speed),
            Item::GamepadType => match self.gamepad_type {
                GamepadChoice::Auto => "automatic",
                GamepadChoice::Xbox => "Xbox 360",
                GamepadChoice::Ds4 => "DualShock 4",
                GamepadChoice::DualSense => "DualSense",
                GamepadChoice::Off => "off",
            }
            .into(),
            Item::SwapCtrlCmd => on_off(self.swap_ctrl_cmd).into(),
            Item::KeepLocal if self.keep_local.is_empty() => "none".into(),
            Item::KeepLocal => self
                .keep_local
                .iter()
                .map(Hotkey::label)
                .collect::<Vec<_>>()
                .join(", "),
            Item::Clipboard => on_off(self.clipboard).into(),
            Item::Stats => ["off", "summary", "details"][usize::from(self.stats.min(2))].into(),
            Item::Warnings => on_off(self.warnings).into(),
            Item::PixelPerfect => on_off(self.pixel_perfect).into(),
        }
    }

    /// Why `item` cannot change here, if it cannot.
    pub fn unavailable(item: Item, context: &Context) -> Option<&'static str> {
        match item {
            Item::Width | Item::Fps | Item::Bitrate if !context.configurable_video => {
                Some("this host's video is fixed")
            }
            Item::EncoderPreset if !context.encoder_presets => Some("this host has a fixed preset"),
            Item::Monitor if context.monitors < 2 => Some("one display on the host"),
            Item::DynamicRange if !context.hdr => Some("HDR needs a Mac client"),
            Item::Pacing if !context.frame_timing => Some("needs host frame timing"),
            Item::AudioQuality | Item::Speakers | Item::Mute if !context.audio => {
                Some("host audio is off")
            }
            Item::Microphone if !context.microphone => Some("this host takes no microphone"),
            Item::MicrophoneMuted if !context.microphone_running => Some("no microphone running"),
            Item::Clipboard if !context.clipboard => Some("host clipboard is off"),
            _ => None,
        }
    }

    /// The reconnect-only settings that differ from `other`.
    pub fn reconnect_changes(&self, other: &Self) -> Vec<Item> {
        ITEMS
            .into_iter()
            .filter(|item| item.apply() == Apply::Reconnect)
            .filter(|item| self.text(*item) != other.text(*item))
            .collect()
    }
}

/// What the session loop does after a panel key or click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Apply this setting from `Panel::current` now.
    Live(Item),
    /// Reconnect with `Panel::staged`.
    Reconnect,
    /// Nothing for the session to do.
    None,
    Close,
}

/// Keys the open panel takes for itself (never sent to the host).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Activate,
    Close,
}

/// The panel: open or not, the selected row, the settings in use and those
/// staged for the next reconnect, and each row's last outcome.
pub struct Panel {
    pub open: bool,
    selected: usize,
    pub current: Values,
    pub staged: Values,
    notes: Vec<(Item, String)>,
    /// Bumped whenever the text changes (cached panel textures).
    pub generation: u64,
}

/// Rows after the settings: apply the staged changes, discard them.
const APPLY_ROWS: usize = 2;

impl Panel {
    pub fn new(values: Values) -> Self {
        Self {
            open: false,
            selected: 0,
            staged: values.clone(),
            current: values,
            notes: Vec::new(),
            generation: 0,
        }
    }

    /// The selected row (settings first, then the apply rows).
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.generation += 1;
    }

    fn rows(&self) -> usize {
        ITEMS.len() + APPLY_ROWS
    }

    /// Changes waiting for a reconnect.
    pub fn pending(&self) -> Vec<Item> {
        self.staged.reconnect_changes(&self.current)
    }

    /// A row's outcome, shown after its value until the next change.
    pub fn note(&mut self, item: Item, text: impl Into<String>) {
        self.notes.retain(|(other, _)| *other != item);
        self.notes.push((item, text.into()));
        self.generation += 1;
    }

    /// Bring locally changed state (toolbar buttons, shortcuts) into view.
    pub fn sync(&mut self, update: impl FnOnce(&mut Values)) {
        let before = self.current.clone();
        update(&mut self.current);
        if self.current != before {
            // Staged reconnect choices stay; the rest follows.
            let staged = self.staged.clone();
            self.staged = self.current.clone();
            for item in ITEMS {
                if item.apply() == Apply::Reconnect {
                    copy(&staged, &mut self.staged, item);
                }
            }
            self.generation += 1;
        }
    }

    pub fn key(&mut self, key: Key, context: &Context) -> Change {
        self.generation += 1;
        let rows = self.rows();
        match key {
            Key::Up => self.selected = (self.selected + rows - 1) % rows,
            Key::Down => self.selected = (self.selected + 1) % rows,
            Key::Left => return self.change(self.selected, false, context),
            Key::Right | Key::Activate => return self.change(self.selected, true, context),
            Key::Close => {
                self.open = false;
                return Change::Close;
            }
        }
        Change::None
    }

    /// A click on text line `line` (0 is the title).
    pub fn click(&mut self, line: usize, forward: bool, context: &Context) -> Change {
        if line == 0 || line > self.rows() {
            return Change::None;
        }
        self.selected = line - 1;
        self.generation += 1;
        self.change(self.selected, forward, context)
    }

    fn change(&mut self, row: usize, forward: bool, context: &Context) -> Change {
        match row.checked_sub(ITEMS.len()) {
            Some(0) if !self.pending().is_empty() => return Change::Reconnect,
            Some(0) => {
                self.notes.clear();
                return Change::None;
            }
            Some(_) => {
                for item in self.pending() {
                    self.notes.retain(|(other, _)| *other != item);
                }
                self.staged = self.current.clone();
                return Change::None;
            }
            None => (),
        }
        let item = ITEMS[row];
        if let Some(reason) = Values::unavailable(item, context) {
            self.note(item, format!("unavailable: {reason}"));
            return Change::None;
        }
        if item.apply() == Apply::Reconnect {
            self.staged.step(item, forward, context);
            let note = if self.staged.text(item) == self.current.text(item) {
                String::new()
            } else {
                "applies on reconnect".into()
            };
            self.note(item, note);
            return Change::None;
        }
        if !self.current.step(item, forward, context) {
            return Change::None;
        }
        copy(&self.current.clone(), &mut self.staged, item);
        self.notes.retain(|(other, _)| *other != item);
        Change::Live(item)
    }

    /// The panel as text lines: a title, one line per setting, the apply
    /// rows.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            super::shortcut!("Stream settings · ↑↓ choose · ←→ change · Esc closes", "O")
                .to_owned(),
        ];
        for (row, item) in ITEMS.into_iter().enumerate() {
            let marker = if row == self.selected { "›" } else { " " };
            let mut value = self.current.text(item);
            let staged = self.staged.text(item);
            if staged != value {
                value = format!("{value} → {staged}");
            }
            let note = self
                .notes
                .iter()
                .find(|(other, _)| *other == item)
                .map(|(_, note)| note.as_str())
                .unwrap_or_default();
            let kind = match item.apply() {
                Apply::Local => "",
                Apply::Host => " ⇄",
                Apply::Reconnect => " ↻",
            };
            lines.push(
                format!("{marker} {}{kind}:  {value}   {note}", item.label())
                    .trim_end()
                    .to_owned(),
            );
        }
        let pending = self.pending();
        let marker = |row: usize| {
            if self.selected == ITEMS.len() + row {
                "›"
            } else {
                " "
            }
        };
        lines.push(if pending.is_empty() {
            format!(
                "{} ↻ settings apply by reconnecting; ⇄ by the host",
                marker(0)
            )
        } else {
            format!(
                "{} Apply {} change{} and reconnect",
                marker(0),
                pending.len(),
                if pending.len() == 1 { "" } else { "s" }
            )
        });
        lines.push(format!("{} Discard staged changes", marker(1)));
        lines
    }
}

/// What fits `fit` text lines of the panel: the title, then the rows
/// around the selected one; and the first row shown (for clicks).
pub fn visible(lines: &[String], fit: usize, selected: usize) -> (Vec<String>, usize) {
    if lines.len() <= fit || fit < 2 {
        return (lines.iter().take(fit).cloned().collect(), 0);
    }
    let rows = fit - 1;
    let first = selected
        .saturating_sub(rows / 2)
        .min(lines.len() - 1 - rows);
    let shown = std::iter::once(&lines[0])
        .chain(&lines[1 + first..1 + first + rows])
        .cloned()
        .collect();
    (shown, first)
}

/// Copy `item`'s value from `from` to `to`.
fn copy(from: &Values, to: &mut Values, item: Item) {
    match item {
        Item::Width => to.width = from.width,
        Item::Fps => to.fps = from.fps,
        Item::Bitrate => to.bitrate = from.bitrate,
        Item::EncoderPreset => to.encoder_preset = from.encoder_preset,
        Item::Monitor => to.monitor = from.monitor,
        Item::Codec => to.codec = from.codec,
        Item::Chroma444 => to.chroma_444 = from.chroma_444,
        Item::TenBit => to.ten_bit = from.ten_bit,
        Item::DynamicRange => to.dynamic_range = from.dynamic_range,
        Item::Decoder => to.software_decoder = from.software_decoder,
        Item::VSync => to.vsync = from.vsync,
        Item::Pacing => to.pacing = from.pacing,
        Item::AudioQuality => to.audio = from.audio,
        Item::Speakers => to.speakers = from.speakers,
        Item::Mute => to.muted = from.muted,
        Item::Microphone => to.mic = from.mic,
        Item::MicrophoneMuted => to.mic_muted = from.mic_muted,
        Item::RelativeMouse => to.relative_mouse = from.relative_mouse,
        Item::ScrollDirection => to.scroll_direction = from.scroll_direction,
        Item::ScrollDevice => to.scroll_device = from.scroll_device,
        Item::ScrollSpeed => to.scroll_speed = from.scroll_speed,
        Item::GamepadType => to.gamepad_type = from.gamepad_type,
        Item::SwapCtrlCmd => to.swap_ctrl_cmd = from.swap_ctrl_cmd,
        Item::KeepLocal => to.keep_local = from.keep_local.clone(),
        Item::Clipboard => to.clipboard = from.clipboard,
        Item::Stats => to.stats = from.stats,
        Item::Warnings => to.warnings = from.warnings,
        Item::PixelPerfect => to.pixel_perfect = from.pixel_perfect,
    }
}

/// How the encoder preset reaches this host.
#[derive(Debug)]
pub enum PresetRoute {
    Send(protocol::Event),
    /// Not applied in this session, and why.
    NotApplied(&'static str),
}

pub fn preset_route(desktop: &Desktop, preset: EncoderPreset) -> PresetRoute {
    if !desktop.encoder_presets {
        PresetRoute::NotApplied("not applied: this host has a fixed preset")
    } else if !desktop.live_encoder_preset {
        // An older host would end the session on an unknown event.
        PresetRoute::NotApplied(
            "not applied: this host changes it only when connecting (Apply and reconnect)",
        )
    } else {
        PresetRoute::Send(protocol::Event::ConfigureEncoder {
            encoder_preset: preset,
        })
    }
}

/// How long the host has to confirm a change.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(8);

/// Changes sent to the host, waiting for its `Update::Desktop`.
#[derive(Default)]
pub struct HostRequests {
    pending: Vec<(Item, Instant, Expect)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    /// Any answer (the host picks size, rate and bitrate).
    Stream,
    Preset(EncoderPreset),
    Monitor(usize),
}

impl HostRequests {
    pub fn sent(&mut self, item: Item, expect: Expect, now: Instant) {
        self.pending.retain(|(other, ..)| *other != item);
        self.pending.push((item, now, expect));
    }

    pub fn waiting(&self, item: Item) -> bool {
        self.pending.iter().any(|(other, ..)| *other == item)
    }

    /// The host's answer: each change it settles, with its outcome.
    pub fn desktop(&mut self, desktop: &Desktop) -> Vec<(Item, String)> {
        let mut settled = Vec::new();
        self.pending.retain(|(item, _, expect)| {
            let outcome = match *expect {
                Expect::Stream => Some(format!(
                    "applied: {}×{} at {} fps, {:.0} Mbit/s",
                    desktop.width,
                    desktop.height,
                    desktop.fps,
                    f64::from(desktop.bitrate) / 1000.0
                )),
                Expect::Preset(preset) if desktop.encoder_preset == preset => {
                    Some("applied".into())
                }
                Expect::Preset(_) => Some(format!(
                    "not applied: host kept {}",
                    desktop.encoder_preset.label()
                )),
                Expect::Monitor(index) if desktop.active_monitor == index => Some("applied".into()),
                // A switch may come after another update.
                Expect::Monitor(_) => None,
            };
            match outcome {
                Some(text) => {
                    settled.push((*item, text));
                    false
                }
                None => true,
            }
        });
        settled
    }

    /// Changes the host has not confirmed in time.
    pub fn expired(&mut self, now: Instant) -> Vec<(Item, String)> {
        let mut expired = Vec::new();
        self.pending.retain(|(item, sent, _)| {
            let late = now.duration_since(*sent) >= CONFIRM_WITHIN;
            if late {
                expired.push((*item, "not applied: the host did not confirm it".into()));
            }
            !late
        });
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> Values {
        Values {
            width: None,
            fps: Some(Setting::Match),
            bitrate: Some(Setting::Match),
            encoder_preset: None,
            monitor: 0,
            codec: CodecChoice::Auto,
            chroma_444: FormatChoice::Off,
            ten_bit: FormatChoice::Off,
            dynamic_range: DynamicRange::Sdr,
            software_decoder: false,
            vsync: false,
            pacing: Pacing::Latency,
            audio: (None, None),
            speakers: None,
            muted: false,
            mic: false,
            mic_muted: false,
            relative_mouse: RelativeMouse::Auto,
            scroll_direction: Direction::Auto,
            scroll_device: DeviceMode::Auto,
            scroll_speed: 1.0,
            gamepad_type: GamepadChoice::Auto,
            swap_ctrl_cmd: false,
            keep_local: Vec::new(),
            clipboard: false,
            stats: 0,
            warnings: true,
            pixel_perfect: false,
        }
    }

    fn context() -> Context {
        Context {
            monitors: 2,
            hdr: true,
            frame_timing: true,
            configurable_video: true,
            encoder_presets: true,
            audio: true,
            microphone: true,
            microphone_running: true,
            clipboard: true,
            av1: true,
        }
    }

    fn row(item: Item) -> usize {
        ITEMS.iter().position(|other| *other == item).unwrap() + 1
    }

    #[test]
    fn every_item_is_listed_once_and_shown() {
        let panel = Panel::new(values());
        let lines = panel.lines();
        assert_eq!(lines.len(), 1 + ITEMS.len() + APPLY_ROWS);
        for (index, item) in ITEMS.iter().enumerate() {
            assert_eq!(ITEMS.iter().filter(|other| *other == item).count(), 1);
            assert!(
                lines[index + 1].contains(item.label()),
                "{}",
                lines[index + 1]
            );
        }
    }

    #[test]
    fn local_and_host_changes_apply_at_once() {
        let mut panel = Panel::new(values());
        let context = context();
        assert_eq!(
            panel.click(row(Item::Mute), true, &context),
            Change::Live(Item::Mute)
        );
        assert!(panel.current.muted && panel.staged.muted);
        assert_eq!(
            panel.click(row(Item::Fps), true, &context),
            Change::Live(Item::Fps)
        );
        assert_eq!(panel.current.fps, Some(Setting::Value(30)));
        assert_eq!(
            panel.click(row(Item::Fps), false, &context),
            Change::Live(Item::Fps)
        );
        assert_eq!(panel.current.fps, Some(Setting::Match));
        // Unset width starts at "match this window".
        panel.click(row(Item::Width), true, &context);
        assert_eq!(panel.current.width, Some(Setting::Match));
        assert!(panel.pending().is_empty());
    }

    #[test]
    fn reconnect_changes_are_staged_until_applied_or_discarded() {
        let mut panel = Panel::new(values());
        let context = context();
        assert_eq!(panel.click(row(Item::Codec), true, &context), Change::None);
        assert_eq!(panel.click(row(Item::Codec), true, &context), Change::None);
        assert_eq!(panel.staged.codec, CodecChoice::H265);
        assert_eq!(panel.current.codec, CodecChoice::Auto);
        assert_eq!(panel.pending(), vec![Item::Codec]);
        let line = &panel.lines()[row(Item::Codec)];
        assert!(line.contains("automatic → H.265"), "{line}");
        assert!(line.contains("applies on reconnect"), "{line}");
        let apply = ITEMS.len() + 1;
        assert!(panel.lines()[apply].contains("Apply 1 change and reconnect"));
        // A local change meanwhile keeps the staged codec.
        panel.sync(|values| values.muted = true);
        assert_eq!(panel.staged.codec, CodecChoice::H265);
        assert!(panel.staged.muted);
        assert_eq!(panel.click(apply, true, &context), Change::Reconnect);
        // Discard.
        assert_eq!(panel.click(apply + 1, true, &context), Change::None);
        assert!(panel.pending().is_empty());
        // Back to the same value: nothing pending.
        panel.click(row(Item::Decoder), true, &context);
        panel.click(row(Item::Decoder), true, &context);
        assert!(panel.pending().is_empty());
        assert!(panel.click(apply, true, &context) != Change::Reconnect);
    }

    #[test]
    fn hdr_takes_h265_and_needs_a_mac() {
        let mut panel = Panel::new(Values {
            codec: CodecChoice::H264,
            ..values()
        });
        let mut context = context();
        panel.click(row(Item::DynamicRange), true, &context);
        assert_eq!(panel.staged.dynamic_range, DynamicRange::Hdr10);
        assert_eq!(panel.staged.codec, CodecChoice::H265);
        // The codec cycle skips H.264 while HDR10 is staged.
        for _ in 0..6 {
            panel.click(row(Item::Codec), true, &context);
            assert_ne!(panel.staged.codec, CodecChoice::H264);
        }
        context.hdr = false;
        let mut sdr = Panel::new(values());
        sdr.click(row(Item::DynamicRange), true, &context);
        assert_eq!(sdr.staged.dynamic_range, DynamicRange::Sdr);
        assert!(sdr.lines()[row(Item::DynamicRange)].contains("HDR needs a Mac"));
    }

    #[test]
    fn unavailable_settings_say_why_and_change_nothing() {
        let mut panel = Panel::new(values());
        let context = Context {
            audio: false,
            configurable_video: false,
            monitors: 1,
            ..context()
        };
        for item in [Item::Mute, Item::Bitrate, Item::Monitor, Item::AudioQuality] {
            assert_eq!(panel.click(row(item), true, &context), Change::None);
            assert!(panel.lines()[row(item)].contains("unavailable"));
        }
        assert_eq!(panel.current, values());
        assert_eq!(panel.staged, values());
    }

    #[test]
    fn keys_move_and_change_the_selection() {
        let mut panel = Panel::new(values());
        panel.toggle();
        let context = context();
        assert_eq!(panel.key(Key::Up, &context), Change::None);
        assert_eq!(panel.selected, ITEMS.len() + APPLY_ROWS - 1);
        panel.key(Key::Down, &context);
        assert_eq!(panel.key(Key::Right, &context), Change::Live(Item::Width));
        assert_eq!(panel.key(Key::Close, &context), Change::Close);
        assert!(!panel.open);
    }

    #[test]
    fn a_short_window_scrolls_with_the_selection() {
        let lines: Vec<String> = (0..10).map(|line| line.to_string()).collect();
        assert_eq!(visible(&lines, 20, 5), (lines.clone(), 0));
        // Title, then four rows around row 5 (line 6).
        let (shown, first) = visible(&lines, 5, 5);
        assert_eq!(shown, ["0", "4", "5", "6", "7"]);
        assert_eq!(first, 3);
        // Clamped at both ends.
        assert_eq!(visible(&lines, 5, 0).1, 0);
        let (shown, first) = visible(&lines, 5, 8);
        assert_eq!((shown.last().unwrap().as_str(), first), ("9", 5));
        assert_eq!(visible(&lines, 1, 8).0, ["0"]);
    }

    #[test]
    fn choices_cycle_both_ways() {
        let mut values = values();
        let context = context();
        assert!(values.step(Item::ScrollSpeed, true, &context));
        assert_eq!(values.scroll_speed, 1.5);
        values.scroll_speed = 1.2;
        values.step(Item::ScrollSpeed, false, &context);
        assert_eq!(values.scroll_speed, 1.0);
        values.step(Item::KeepLocal, true, &context);
        assert_eq!(values.text(Item::KeepLocal), "F13");
        values.step(Item::KeepLocal, false, &context);
        assert_eq!(values.text(Item::KeepLocal), "none");
        values.step(Item::AudioQuality, false, &context);
        assert_eq!(values.text(Item::AudioQuality), "PCM (uncompressed)");
        values.step(Item::Monitor, true, &context);
        assert_eq!(values.monitor, 1);
        values.step(Item::Monitor, true, &context);
        assert_eq!(values.monitor, 0);
        values.step(Item::EncoderPreset, true, &context);
        assert_eq!(values.encoder_preset, Some(EncoderPreset::Latency));
        values.step(Item::EncoderPreset, false, &context);
        assert_eq!(values.encoder_preset, Some(EncoderPreset::Quality));
        // Without AV1 on the host, the codec cycle skips it.
        let no_av1 = Context {
            av1: false,
            ..context
        };
        values.codec = CodecChoice::H265;
        values.step(Item::Codec, true, &no_av1);
        assert_eq!(values.codec, CodecChoice::Auto);
    }

    fn host(live: bool) -> Desktop {
        serde_json::from_value(serde_json::json!({ "version": 2,
            "width": 1920, "height": 1080, "fps": 120, "bitrate": 30000,
            "source": "portal", "monitors": [], "active_monitor": 0,
            "audio": false, "clipboard": false, "encoder_presets": true,
            "live_encoder_preset": live }))
        .unwrap()
    }

    #[test]
    fn the_preset_goes_only_to_hosts_that_take_it_live() {
        assert!(matches!(
            preset_route(&host(true), EncoderPreset::Quality),
            PresetRoute::Send(protocol::Event::ConfigureEncoder {
                encoder_preset: EncoderPreset::Quality
            })
        ));
        assert!(matches!(
            preset_route(&host(false), EncoderPreset::Quality),
            PresetRoute::NotApplied(reason) if reason.contains("reconnect")
        ));
        let mut fixed = host(true);
        fixed.encoder_presets = false;
        assert!(matches!(
            preset_route(&fixed, EncoderPreset::Quality),
            PresetRoute::NotApplied(_)
        ));
    }

    #[test]
    fn host_answers_settle_requests_and_silence_expires_them() {
        let start = Instant::now();
        let mut requests = HostRequests::default();
        requests.sent(
            Item::EncoderPreset,
            Expect::Preset(EncoderPreset::Quality),
            start,
        );
        requests.sent(Item::Fps, Expect::Stream, start);
        requests.sent(Item::Monitor, Expect::Monitor(1), start);
        assert!(requests.waiting(Item::Fps));
        // The host kept its preset; the stream answer counts; the monitor
        // switch is still on its way.
        let settled = requests.desktop(&host(true));
        assert_eq!(settled.len(), 2);
        assert!(settled.contains(&(
            Item::EncoderPreset,
            "not applied: host kept lowest latency".into()
        )));
        assert!(settled.contains(&(Item::Fps, "applied: 1920×1080 at 120 fps, 30 Mbit/s".into())));
        assert!(requests.waiting(Item::Monitor));
        assert!(requests.expired(start + Duration::from_secs(1)).is_empty());
        let expired = requests.expired(start + CONFIRM_WITHIN);
        assert_eq!(
            expired,
            vec![(
                Item::Monitor,
                "not applied: the host did not confirm it".into()
            )]
        );
        assert!(!requests.waiting(Item::Monitor));
        let mut quality = host(true);
        quality.encoder_preset = EncoderPreset::Quality;
        requests.sent(
            Item::EncoderPreset,
            Expect::Preset(EncoderPreset::Quality),
            start,
        );
        assert_eq!(
            requests.desktop(&quality),
            vec![(Item::EncoderPreset, "applied".into())]
        );
    }
}
