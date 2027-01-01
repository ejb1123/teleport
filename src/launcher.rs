//! Native connection manager. Streaming runs in a separate process.
pub(crate) mod remap;
mod sessions;
mod settings;
mod view;
use crate::profiles::Profile;
use anyhow::{Context, Result};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use zeroize::{Zeroize, Zeroizing};

fn session_profile(
    address: &str,
    pairing: &crate::protocol::Pairing,
) -> Result<(crate::profiles::Profile, tempfile::TempDir)> {
    use std::io::Write;
    pairing.validate()?;
    let directory = tempfile::Builder::new()
        .prefix("teleport-session-")
        .tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    crate::windows::restrict_to_user(directory.path())?;
    let path = directory.path().join("session.json");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let serialized = Zeroizing::new(serde_json::to_vec(pairing)?);
    let mut file = options.open(&path)?;
    #[cfg(windows)]
    crate::windows::restrict_to_user(&path)?;
    file.write_all(&serialized)?;
    Ok((
        crate::profiles::Profile {
            name: String::new(),
            address: address.into(),
            pairing_file: Some(path),
            fingerprint: Some(pairing.fingerprint.clone()),
            relay: None,
            wake: None,
            stream: None,
        },
        directory,
    ))
}

#[cfg(test)]
fn system_fingerprint(
    address: &str,
    explicit: &str,
    profiles: &[crate::profiles::Profile],
) -> Result<String> {
    let fingerprint = if explicit.trim().is_empty() {
        let profile = profiles
            .iter()
            .find(|profile| profile.address == address)
            .context("a trusted host fingerprint is required")?;
        profile
            .trusted_fingerprint()?
            .context("approve this desktop's fingerprint first")?
    } else {
        explicit.trim().to_ascii_lowercase()
    };
    anyhow::ensure!(
        fingerprint.len() == 64 && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "expected a SHA-256 fingerprint"
    );
    Ok(fingerprint.to_ascii_lowercase())
}

pub fn font_path() -> Result<PathBuf> {
    let candidates = [
        std::env::var_os("TELEPORT_FONT").map(PathBuf::from),
        // The Windows zip ships DejaVu Sans next to teleport.exe.
        #[cfg(windows)]
        std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("DejaVuSans.ttf"))),
        #[cfg(windows)]
        std::env::var_os("WINDIR").map(|windows| PathBuf::from(windows).join("Fonts/segoeui.ttf")),
        Some(PathBuf::from(
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        )),
        Some(PathBuf::from(
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        )),
        Some(PathBuf::from("/usr/share/fonts/TTF/DejaVuSans.ttf")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|path| path.is_file())
        .context("No UI font found; run through Nix or set TELEPORT_FONT to a .ttf font")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Settings,
    Add,
    Auth,
    Relay,
    Edit,
    Delete,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Teleport,
    Support,
    System,
}

#[derive(Default)]
struct DecoderPreference {
    software: bool,
}

impl DecoderPreference {
    fn toggle(&mut self) {
        self.software = !self.software;
    }

    fn label(&self) -> &'static str {
        if self.software {
            "Decoder: software"
        } else {
            "Decoder: hardware"
        }
    }

    fn apply(&self, command: &mut Command) {
        if self.software {
            command.arg("--software-decoder");
        }
    }
}

/// Stream choices in Connection settings: (label, client argument). The
/// first entry of each is the default. "Match" lets the client and host
/// negotiate from the session window's size and display refresh rate; other
/// sizes and rates are explicit (a rate is a cap: never above the refresh
/// rate of either end). Hosts older than 240 FPS support stream at most 120.
const RESOLUTIONS: [(&str, &str); 6] = [
    ("Match client", "match"),
    ("Native resolution", "0"),
    ("1080p width", "1920"),
    ("1440p width", "2560"),
    ("720p width", "1280"),
    ("4K width", "3840"),
];
const FRAME_RATES: [(&str, &str); 7] = [
    ("Match display", "match"),
    ("60 fps", "60"),
    ("120 fps", "120"),
    ("144 fps", "144"),
    ("165 fps", "165"),
    ("180 fps", "180"),
    ("240 fps", "240"),
];
/// Auto scales the 20 Mbps baseline with stream size and frame rate.
const QUALITIES: [(&str, &str); 5] = [
    ("Auto bitrate", "auto"),
    ("8 Mbps cap", "8000"),
    ("20 Mbps cap", "20000"),
    ("40 Mbps cap", "40000"),
    ("80 Mbps cap", "80000"),
];
/// Auto is AV1, else H.265, when the host encodes and this client decodes it
/// in hardware, otherwise H.264 (and always H.264 with older hosts).
const CODECS: [(&str, &str); 4] = [
    ("Auto codec", "auto"),
    ("H.264", "h264"),
    ("H.265", "h265"),
    ("AV1", "av1"),
];
/// `--chroma-444`: full-resolution chroma for sharp coloured text.
const CHROMA_444: [(&str, &str); 3] = [
    ("4:4:4 colour: off", "off"),
    ("4:4:4 colour: auto", "auto"),
    ("4:4:4 colour: on", "on"),
];
/// `--ten-bit`: Main 10 from 8-bit capture, against banding.
const TEN_BIT: [(&str, &str); 3] = [
    ("10-bit: off", "off"),
    ("10-bit: auto", "auto"),
    ("10-bit: on", "on"),
];
/// `--relative-mouse`: lock the pointer for games while the host hides it,
/// always, or only by Ctrl+Alt+M.
const RELATIVE_MOUSE: [(&str, &str); 3] = [
    ("Mouse: auto lock", "auto"),
    ("Mouse: always relative", "always"),
    ("Mouse: lock by hotkey", "never"),
];
/// `--scroll-direction` (docs/scrolling.md).
const SCROLL_DIRECTION: [(&str, &str); 3] = [
    ("Scroll: as this computer", "auto"),
    ("Scroll: natural", "natural"),
    ("Scroll: traditional", "traditional"),
];
/// `--scroll-device` overrides automatic wheel and trackpad detection.
const SCROLL_DEVICE: [(&str, &str); 3] = [
    ("Detect automatically", "auto"),
    ("Mouse wheel", "wheel"),
    ("Trackpad", "trackpad"),
];
/// `--scroll-speed` for trackpads.
const SCROLL_SPEED: [(&str, &str); 3] = [
    ("Scroll speed: normal", "1"),
    ("Scroll speed: fast", "1.6"),
    ("Scroll speed: slow", "0.6"),
];
/// Connection settings tabs and the setting buttons on each (indices of
/// the button labels, in their grid order). Every setting is on one tab.
const SETTINGS_TABS: [(&str, &[usize]); 4] = [
    ("Display", &[0, 1, 2, 4, 9, 14, 20, 21]),
    ("Input", &[10, 18, 19, 15, 26, 25, 22, 23]),
    ("Audio & sharing", &[6, 17, 16, 5, 7]),
    ("Advanced", &[3, 8, 11, 13, 12, 24]),
];

/// `--encoder-preset`; the first keeps the host's choice.
const ENCODER_PRESETS: [(&str, &str); 4] = [
    ("Encoder: host default", ""),
    ("Encoder: lowest latency", "latency"),
    ("Encoder: balanced", "balanced"),
    ("Encoder: best quality", "quality"),
];
/// Which pad the host emulates for local controllers (`--gamepad-type`).
const GAMEPAD_TYPES: [(&str, &str); 5] = [
    ("Gamepad: auto", "auto"),
    ("Gamepad: Xbox 360", "xbox"),
    ("Gamepad: DualShock 4", "ds4"),
    ("Gamepad: DualSense", "dualsense"),
    ("Gamepad: off", "off"),
];
/// Host monitors for this session: as they are, off (privacy mode, on hosts
/// that allow it) or plus a virtual monitor.
const HOST_DISPLAY: [(&str, &str); 3] = [
    ("Host screen: as is", ""),
    ("Host screen: private", "--privacy"),
    ("Host: + virtual monitor", "--virtual-monitor"),
];
/// `--mic` (G20): send this computer's microphone to hosts that take it,
/// optionally with echo cancellation (for speakers; off by default).
const MICROPHONE: [(&str, &[&str]); 3] = [
    ("Microphone off", &[]),
    ("Microphone on", &["--mic"]),
    ("Mic on, echo cancel", &["--mic", "--echo-cancel"]),
];
/// Desktop audio (G21): the host's choice, an Opus bitrate, or PCM.
const AUDIO_QUALITY: [(&str, &[&str]); 8] = [
    ("Audio: host default", &[]),
    (
        "Audio: Opus 64 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "64"],
    ),
    (
        "Audio: Opus 96 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "96"],
    ),
    (
        "Audio: Opus 128 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "128"],
    ),
    (
        "Audio: Opus 192 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "192"],
    ),
    (
        "Audio: Opus 256 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "256"],
    ),
    (
        "Audio: Opus 510 kbps",
        &["--audio-format", "opus", "--audio-bitrate", "510"],
    ),
    ("Audio: PCM 1.5 Mbps", &["--audio-format", "pcm"]),
];
/// `--keep-local`: a push-to-talk key that stays on this computer.
const KEEP_LOCAL: [(&str, &[&str]); 4] = [
    ("Keep local: none", &[]),
    ("Keep local: F13", &["--keep-local", "F13"]),
    ("Keep local: Scroll Lock", &["--keep-local", "ScrollLock"]),
    ("Keep local: Pause", &["--keep-local", "Pause"]),
];

#[derive(Default)]
struct StreamPreferences {
    resolution: usize,
    frame_rate: usize,
    quality: usize,
    vsync: bool,
}

impl StreamPreferences {
    /// Advance setting `index` (0 size, 1 rate, 2 bitrate) to its next choice.
    #[cfg(test)]
    fn cycle(&mut self, index: usize) {
        let (choice, count) = match index {
            0 => (&mut self.resolution, RESOLUTIONS.len()),
            1 => (&mut self.frame_rate, FRAME_RATES.len()),
            _ => (&mut self.quality, QUALITIES.len()),
        };
        *choice = (*choice + 1) % count;
    }

    fn labels(&self) -> [&'static str; 3] {
        [
            RESOLUTIONS[self.resolution].0,
            FRAME_RATES[self.frame_rate].0,
            QUALITIES[self.quality].0,
        ]
    }

    fn apply(&self, command: &mut Command) {
        command
            .arg("--width")
            .arg(RESOLUTIONS[self.resolution].1)
            .arg("--fps")
            .arg(FRAME_RATES[self.frame_rate].1)
            .arg("--bitrate")
            .arg(QUALITIES[self.quality].1);
        if self.vsync {
            command.arg("--vsync");
        }
        tracing::info!(
            "starting session with stream settings --width {} --fps {} --bitrate {}{}",
            RESOLUTIONS[self.resolution].1,
            FRAME_RATES[self.frame_rate].1,
            QUALITIES[self.quality].1,
            if self.vsync { " --vsync" } else { "" }
        );
    }
}

/// Pass a desktop's relay settings to the client process. The URL (which may
/// carry a provider token) and the key travel in the child's environment,
/// never on its command line, which other local users can read.
fn apply_relay(profile: &crate::profiles::Profile, command: &mut Command) -> Result<()> {
    command
        .env_remove("TELEPORT_RELAY_URL")
        .env_remove("TELEPORT_RELAY_KEY");
    let Some(relay) = &profile.relay else {
        return Ok(());
    };
    relay.validate()?;
    command.env("TELEPORT_RELAY_URL", relay.url.trim());
    if let Some(pin) = &relay.fingerprint {
        command.arg("--relay-fingerprint").arg(pin);
    }
    if let Some(key) = relay.read_key()? {
        command.env("TELEPORT_RELAY_KEY", key.as_str());
    }
    command.arg("--route").arg(relay.route.as_str());
    Ok(())
}

/// Desktops whose presence the launcher follows: relay configured, the relay
/// path allowed, and a pinned host identity to verify statements against.
fn presence_targets(profiles: &[crate::profiles::Profile]) -> Vec<crate::presence::Target> {
    profiles
        .iter()
        .filter_map(|profile| {
            let relay = profile.relay.as_ref()?;
            if relay.route == crate::relay::Route::Direct {
                return None;
            }
            Some(crate::presence::Target {
                address: profile.address.clone(),
                endpoint: relay.endpoint().ok()?,
                fingerprint: profile.trusted_fingerprint().ok()??,
            })
        })
        .collect()
}

fn presence_shown(profile: &crate::profiles::Profile) -> bool {
    profile
        .relay
        .as_ref()
        .is_some_and(|relay| relay.route != crate::relay::Route::Direct)
}

/// The host shared a network card to wake (G23): an offline desktop may
/// just be asleep.
fn wakeable(profile: &crate::profiles::Profile) -> bool {
    profile
        .wake
        .as_ref()
        .is_some_and(|wake| wake.mac().is_some())
}

struct Approval {
    address: String,
    fingerprint: String,
    pairing: Option<crate::protocol::Pairing>,
    session_only: bool,
    presented: bool,
    /// The identity approved before, when this one would replace it (the
    /// host was reinstalled, or something impersonates it): the prompt
    /// warns, and approving replaces the pin only with a fresh sign-in.
    replaces: Option<String>,
}

/// The warning on a changed host identity.
pub(crate) const IDENTITY_CHANGED: &str = "This desktop's identity changed. If you reinstalled Teleport on it, pair again; otherwise someone may be impersonating it.";

impl Approval {
    fn accepts_click(&self, clicks: u8) -> bool {
        self.presented && clicks == 1
    }
}

#[derive(Default)]
struct AgentConsent {
    address: String,
    enabled: bool,
    pending: Option<std::time::Instant>,
}

impl AgentConsent {
    fn clear(&mut self) {
        *self = Self::default();
    }
    fn select(&mut self, address: &str) {
        if self.address != address {
            self.clear();
            self.address = address.into();
        }
    }
    fn enabled_for(&self, address: &str) -> bool {
        self.enabled && !address.is_empty() && self.address == address
    }
    fn awaiting_for(&self, address: &str, now: std::time::Instant) -> bool {
        self.address == address
            && self
                .pending
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(10))
    }
    fn click(&mut self, address: &str, now: std::time::Instant) {
        self.select(address);
        if self.enabled {
            self.clear();
        } else if !address.is_empty() && self.awaiting_for(address, now) {
            self.enabled = true;
            self.pending = None;
        } else if !address.is_empty() {
            self.pending = Some(now);
        }
    }
}
impl Drop for Approval {
    fn drop(&mut self) {
        if let Some(pairing) = &mut self.pairing {
            pairing.zeroize_secrets();
        }
    }
}
enum WorkerResult {
    Observed(Result<String>),
    Authenticated(bool, Result<crate::protocol::Pairing>),
}
type WorkerReceiver = std::sync::mpsc::Receiver<(String, WorkerResult)>;

fn authenticated_profile(
    address: &str,
    pairing: &crate::protocol::Pairing,
    session_only: bool,
    profiles: &mut Vec<crate::profiles::Profile>,
    ephemeral: &mut Option<tempfile::TempDir>,
) -> Result<crate::profiles::Profile> {
    let trusted = profiles
        .iter()
        .find(|p| p.address == address)
        .context("desktop is no longer saved")?
        .trusted_fingerprint()?
        .context("approve this desktop's fingerprint first")?;
    anyhow::ensure!(
        moq_native::tls::parse_fingerprint(&trusted)?
            == moq_native::tls::parse_fingerprint(&pairing.fingerprint)?,
        "HOST IDENTITY CHANGED: connection blocked; saved trust was not replaced"
    );
    if session_only {
        let (mut profile, directory) = session_profile(address, pairing)?;
        if let Some(saved) = profiles.iter().find(|p| p.address == address) {
            profile.name = saved.name.clone();
            profile.relay = saved.relay.clone();
        }
        *ephemeral = Some(directory);
        Ok(profile)
    } else {
        *ephemeral = None;
        crate::profiles::save_pairing(address, pairing, profiles)
    }
}

struct Launcher {
    profiles: Vec<Profile>,
    selected: Option<Profile>,
    page: Page,
    mode: AuthMode,
    remember_device: bool,
    name: String,
    address: String,
    username: String,
    secret: Zeroizing<String>,
    status: String,
    worker: Option<WorkerReceiver>,
    approval: Option<Approval>,
    /// A single-use sign-in waiting for its session to start; the session
    /// then owns it.
    ephemeral: Option<tempfile::TempDir>,
    sessions: sessions::Sessions,
    connect_requested: bool,
    auth_requested: bool,
    /// The desktop whose identity changed, opened from the session card's
    /// Pair again…: its sign-in reads the host's certificate first (a
    /// system login sends the password only after the new one is approved).
    identity_changed: Option<String>,
    /// A new identity the user approved against the warning, for the
    /// system login that follows: (address, fingerprint).
    replacing: Option<(String, String)>,
    stream: StreamPreferences,
    codec: usize,
    chroma_444: usize,
    ten_bit: usize,
    relative_mouse: usize,
    settings_tab: usize,
    scroll_direction: usize,
    scroll_speed: usize,
    scroll_device: usize,
    encoder_preset: usize,
    host_display: usize,
    remap_editor: Option<remap::Editor>,
    /// Keeps the setting fields in step with the selected desktop.
    settings_sync: settings::Sync,
    gamepad_type: usize,
    microphone: usize,
    audio_quality: usize,
    swap_ctrl_cmd: bool,
    keep_local: usize,
    hdr: bool,
    decoder: DecoderPreference,
    clipboard: bool,
    mute: bool,
    overlay_warnings: bool,
    record_metrics: bool,
    smooth_pacing: bool,
    agent_consent: AgentConsent,
    relay_url: String,
    relay_pin: String,
    relay_key: Zeroizing<String>,
    relay_route: crate::relay::Route,
    relay_forget_key: bool,
    presence: crate::presence::Monitor,
    presence_profiles: String,
    power: Option<std::sync::mpsc::Receiver<String>>,
    sleep_armed: Option<(String, std::time::Instant)>,
    focus: bool,
    /// Bring the window to the front (a session asked to sign in again).
    raise: bool,
    last_size: [f32; 2],
    #[cfg(target_os = "linux")]
    host: view::host::HostSettings,
    #[cfg(target_os = "macos")]
    mac: view::mac_host::MacHost,
}
impl Launcher {
    /// The desktop's sign-in, in front.
    fn open_sign_in(&mut self, address: &str, label: &str) {
        self.selected = self.profiles.iter().find(|p| p.address == address).cloned();
        self.page = Page::Auth;
        self.focus = true;
        self.raise = true;
        self.status = format!("Sign in to {label} again.");
    }
    /// The session card's Pair again…: the desktop's sign-in, warning that
    /// its identity changed. Nothing is trusted until a fresh sign-in and
    /// the user's approval of the new fingerprint ([`Self::approve`]).
    fn open_pair_again(&mut self, address: &str) {
        self.open_sign_in(address, address);
        self.identity_changed = Some(address.to_owned());
        self.replacing = None;
        self.status = IDENTITY_CHANGED.into();
    }
    /// Save a fresh sign-in whose new identity the user approved against
    /// the warning: the saved desktop's pin is replaced, or for a
    /// session-only sign-in only this session uses it.
    fn finish_replacement(
        &mut self,
        host: &str,
        mut pairing: crate::protocol::Pairing,
        session_only: bool,
    ) {
        let result = if session_only {
            session_profile(host, &pairing).map(|(mut profile, directory)| {
                if let Some(saved) = self.profiles.iter().find(|p| p.address == host) {
                    profile.name = saved.name.clone();
                    profile.relay = saved.relay.clone();
                }
                self.ephemeral = Some(directory);
                profile
            })
        } else {
            self.ephemeral = None;
            match &self.settings_sync.directory {
                Some(directory) => crate::profiles::replace_identity_in(
                    host,
                    &pairing,
                    &mut self.profiles,
                    directory,
                ),
                None => crate::profiles::replace_identity(host, &pairing, &mut self.profiles),
            }
        };
        pairing.zeroize_secrets();
        self.replacing = None;
        self.identity_changed = None;
        match result {
            Ok(profile) => {
                self.selected = Some(profile);
                self.page = Page::Home;
                self.status = "Paired again. The new identity is approved.".into();
                self.connect_requested = true;
            }
            Err(error) => self.status = format!("Could not save access: {error:#}"),
        }
    }
    fn new(profiles: Vec<Profile>) -> Self {
        Self {
            selected: profiles.last().cloned(),
            profiles,
            page: Page::Home,
            mode: AuthMode::Teleport,
            remember_device: true,
            name: String::new(),
            address: String::new(),
            username: String::new(),
            secret: Zeroizing::new(String::new()),
            status: String::new(),
            worker: None,
            approval: None,
            ephemeral: None,
            sessions: sessions::Sessions::default(),
            connect_requested: false,
            auth_requested: false,
            identity_changed: None,
            replacing: None,
            stream: StreamPreferences::default(),
            codec: 0usize,
            chroma_444: 0usize,
            ten_bit: 0usize,
            relative_mouse: 0usize,
            settings_tab: 0usize,
            scroll_direction: 0usize,
            scroll_speed: 0usize,
            scroll_device: 0usize,
            encoder_preset: 0usize,
            host_display: 0usize,
            remap_editor: None,
            settings_sync: settings::Sync::default(),
            gamepad_type: 0usize,
            microphone: 0usize,
            audio_quality: 0usize,
            swap_ctrl_cmd: false,
            keep_local: 0usize,
            hdr: false,
            decoder: DecoderPreference::default(),
            clipboard: false,
            mute: false,
            overlay_warnings: true,
            record_metrics: false,
            smooth_pacing: false,
            agent_consent: AgentConsent::default(),
            relay_url: String::new(),
            relay_pin: String::new(),
            relay_key: Zeroizing::new(String::new()),
            relay_route: crate::relay::Route::Auto,
            relay_forget_key: false,
            presence: crate::presence::Monitor::new(),
            presence_profiles: String::new(),
            power: None,
            sleep_armed: None,
            focus: false,
            raise: false,
            last_size: [0.0; 2],
            #[cfg(target_os = "linux")]
            host: view::host::HostSettings::new(),
            #[cfg(target_os = "macos")]
            mac: view::mac_host::MacHost::new(),
        }
    }
    fn poll(&mut self) -> Result<()> {
        // Follow relay presence for saved desktops in the background; only
        // restart the watches when the saved desktops change.
        // (Stream settings do not matter to presence.)
        let current = serde_json::to_string(
            &self
                .profiles
                .iter()
                .map(|p| (&p.address, &p.pairing_file, &p.fingerprint, &p.relay))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        if current != self.presence_profiles {
            self.presence.follow(presence_targets(&self.profiles));
            self.presence_profiles = current;
        }
        self.agent_consent.select(
            self.selected
                .as_ref()
                .map_or("", |profile| profile.address.as_str()),
        );
        if let Some(receiver) = &self.worker {
            match receiver.try_recv() {
                Ok((host, outcome)) => {
                    self.worker = None;
                    let result: Result<()> = (|| {
                        match outcome {
                            WorkerResult::Observed(result) => {
                                let fingerprint = result?;
                                let pin = self
                                    .profiles
                                    .iter()
                                    .find(|p| p.address == host)
                                    .context("desktop missing")?
                                    .trusted_fingerprint()?;
                                match pin {
                                    Some(pin) if pin.eq_ignore_ascii_case(&fingerprint) => {
                                        self.identity_changed = None;
                                        self.auth_requested = true;
                                    }
                                    replaces => {
                                        self.status = if replaces.is_some() {
                                            IDENTITY_CHANGED.into()
                                        } else {
                                            "Verify the host fingerprint, then approve or cancel."
                                                .into()
                                        };
                                        self.approval = Some(Approval {
                                            address: host,
                                            fingerprint,
                                            pairing: None,
                                            session_only: false,
                                            presented: false,
                                            replaces,
                                        });
                                    }
                                }
                            }
                            WorkerResult::Authenticated(session, result) => {
                                self.secret.zeroize();
                                let mut pairing = result?;
                                pairing.validate()?;
                                let pin = self
                                    .profiles
                                    .iter()
                                    .find(|p| p.address == host)
                                    .context("desktop missing")?
                                    .trusted_fingerprint()?;
                                let changed = pin
                                    .as_ref()
                                    .filter(|pin| !pin.eq_ignore_ascii_case(&pairing.fingerprint))
                                    .cloned();
                                if let Some(pin) = changed {
                                    // A fresh sign-in reached another
                                    // identity: replaced only if the user
                                    // approves it against the warning (or
                                    // already did, for a system login).
                                    let approved = self.replacing.as_ref().is_some_and(
                                        |(address, approved)| {
                                            *address == host
                                                && approved
                                                    .eq_ignore_ascii_case(&pairing.fingerprint)
                                        },
                                    );
                                    if approved {
                                        self.finish_replacement(&host, pairing, session);
                                    } else {
                                        self.status = IDENTITY_CHANGED.into();
                                        self.approval = Some(Approval {
                                            address: host,
                                            fingerprint: pairing.fingerprint.clone(),
                                            pairing: Some(pairing),
                                            session_only: session,
                                            presented: false,
                                            replaces: Some(pin),
                                        });
                                    }
                                } else if pin.is_some() {
                                    self.selected = Some(authenticated_profile(
                                        &host,
                                        &pairing,
                                        session,
                                        &mut self.profiles,
                                        &mut self.ephemeral,
                                    )?);
                                    pairing.zeroize_secrets();
                                    self.page = Page::Home;
                                    self.connect_requested = true;
                                } else {
                                    anyhow::ensure!(
                                        self.mode != AuthMode::System,
                                        "System login requires prior host approval"
                                    );
                                    self.status =
                                        "Verify the host fingerprint, then approve or cancel."
                                            .into();
                                    self.approval = Some(Approval {
                                        address: host,
                                        fingerprint: pairing.fingerprint.clone(),
                                        pairing: Some(pairing),
                                        session_only: session,
                                        presented: false,
                                        replaces: None,
                                    });
                                }
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        self.secret.zeroize();
                        self.status = format!("Connection blocked: {error}");
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.secret.zeroize();
                    self.status = "Connection worker stopped. Try again.".into();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = &self.power {
            loop {
                match receiver.try_recv() {
                    Ok(message) => self.status = message,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.power = None;
                        break;
                    }
                }
            }
        }
        let (progress, ended) = self.sessions.poll()?;
        for update in progress {
            self.status = self.session_message(&update.address, &update.label, &update.message);
        }
        if !ended.is_empty() {
            // The session may have saved the host's wake info (G23).
            if let Ok(loaded) = crate::profiles::load() {
                self.profiles = loaded;
            }
            // A sign-in waiting for its session keeps its session profile.
            if self.ephemeral.is_none() {
                self.selected = self
                    .profiles
                    .iter()
                    .find(|p| {
                        self.selected
                            .as_ref()
                            .is_some_and(|s| s.address == p.address)
                    })
                    .cloned();
            }
        }
        for end in ended {
            self.forget_agent_consent(&end.address);
            if end.pair_again {
                self.open_pair_again(&end.address);
                continue;
            }
            if end.sign_in {
                // The session window's Sign in: this desktop's sign-in, in
                // front.
                self.open_sign_in(&end.address, &end.label);
                continue;
            }
            let message = if end.success {
                "Disconnected. Your desktop is saved for next time."
            } else {
                if self.is_selected(&end.address) {
                    self.page = Page::Auth;
                }
                "Connection failed. Check the network, or sign in again. Saved identity remains pinned."
            };
            self.status = self.session_message(&end.address, &end.label, message);
        }
        Ok(())
    }
    fn submit(&mut self) -> Result<()> {
        if self.auth_requested
            && self.worker.is_none()
            && self.approval.is_none()
            && !self.selected_running()
        {
            self.auth_requested = false;
            if let Some(profile) = self.selected.clone() {
                let host = profile.address.clone();
                let result: Result<()> = (|| {
                    let changed = self.identity_changed.as_deref() == Some(host.as_str());
                    let pin = match &self.replacing {
                        Some((address, approved)) if *address == host => Some(approved.clone()),
                        _ => profile.trusted_fingerprint()?,
                    };
                    let observe = pin.is_none()
                        || (changed
                            && self
                                .replacing
                                .as_ref()
                                .is_none_or(|(address, _)| *address != host));
                    if self.mode == AuthMode::System && observe {
                        let (sender, receiver) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let result = tokio::runtime::Builder::new_multi_thread()
                                .enable_all()
                                .build()
                                .map_err(anyhow::Error::from)
                                .and_then(|runtime| {
                                    runtime
                                        .block_on(crate::system_login::observe_fingerprint(&host))
                                });
                            let _ = sender.send((host, WorkerResult::Observed(result)));
                        });
                        self.worker = Some(receiver);
                        self.status =
                            "Reading the host certificate. No password is sent before approval."
                                .into();
                        return Ok(());
                    }
                    anyhow::ensure!(
                        !self.secret.is_empty(),
                        "enter your password or six-digit code"
                    );
                    if self.mode != AuthMode::Support {
                        anyhow::ensure!(!self.username.trim().is_empty(), "enter your username");
                    }
                    let user = self.username.trim().to_owned();
                    let credential = Zeroizing::new(std::mem::take(&mut *self.secret));
                    let auth_mode = self.mode;
                    let session_only = auth_mode != AuthMode::Teleport || !self.remember_device;
                    let (sender, receiver) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let result = tokio::runtime::Builder::new_multi_thread()
                            .enable_all()
                            .build()
                            .map_err(anyhow::Error::from)
                            .and_then(|runtime| match auth_mode {
                                AuthMode::System => runtime.block_on(crate::system_login::login(
                                    &host,
                                    &user,
                                    &credential,
                                    pin.as_deref().unwrap(),
                                )),
                                AuthMode::Teleport => {
                                    let name = format!("{} client", std::env::consts::OS);
                                    if session_only {
                                        runtime.block_on(crate::access::login_once(
                                            &host,
                                            &user,
                                            &credential,
                                            &name,
                                        ))
                                    } else {
                                        runtime.block_on(crate::access::login(
                                            &host,
                                            &user,
                                            &credential,
                                            &name,
                                        ))
                                    }
                                }
                                AuthMode::Support => runtime
                                    .block_on(crate::pairing::quick_support(&host, &credential)),
                            });
                        let _ =
                            sender.send((host, WorkerResult::Authenticated(session_only, result)));
                    });
                    self.worker = Some(receiver);
                    self.status =
                        "Authenticating. Touch your security key if this host requires it.".into();
                    Ok(())
                })();
                if let Err(error) = result {
                    self.secret.zeroize();
                    self.status = format!("Sign-in blocked: {error}");
                }
            }
        }
        if self.connect_requested && self.worker.is_none() && self.approval.is_none() {
            self.connect_requested = false;
            if let Some(profile) = self.selected.as_ref()
                && self.sessions.contains(&profile.address)
            {
                // One session per desktop: its window is already open.
                self.status = format!(
                    "{} already has a session. Disconnect it to start another.",
                    profile.label()
                );
            } else if let Some(profile) = self.selected.as_ref() {
                if let Some(credential) = &profile.pairing_file {
                    let result: Result<Child> = (|| {
                        profile
                            .trusted_fingerprint()?
                            .context("host identity is not approved")?;
                        crate::profiles::check_private_file(credential)?;
                        let mut command = Command::new(crate::self_exe()?);
                        #[cfg(windows)]
                        crate::windows::no_console_window(&mut command);
                        command
                            .arg("client")
                            .arg(&profile.address)
                            .arg("--pairing-file")
                            .arg(credential)
                            .arg("--codec")
                            .arg(CODECS[self.codec].1)
                            .arg("--chroma-444")
                            .arg(CHROMA_444[self.chroma_444].1)
                            .arg("--ten-bit")
                            .arg(TEN_BIT[self.ten_bit].1)
                            .arg("--relative-mouse")
                            .arg(RELATIVE_MOUSE[self.relative_mouse].1)
                            .arg("--scroll-direction")
                            .arg(SCROLL_DIRECTION[self.scroll_direction].1)
                            .arg("--scroll-device")
                            .arg(SCROLL_DEVICE[self.scroll_device].1)
                            .arg("--scroll-speed")
                            .arg(SCROLL_SPEED[self.scroll_speed].1)
                            .arg("--dynamic-range")
                            .arg(if self.hdr { "hdr10" } else { "sdr" });
                        self.stream.apply(&mut command);
                        if !ENCODER_PRESETS[self.encoder_preset].1.is_empty() {
                            command
                                .arg("--encoder-preset")
                                .arg(ENCODER_PRESETS[self.encoder_preset].1);
                        }
                        if !HOST_DISPLAY[self.host_display].1.is_empty() {
                            command.arg(HOST_DISPLAY[self.host_display].1);
                        }
                        command
                            .arg("--gamepad-type")
                            .arg(GAMEPAD_TYPES[self.gamepad_type].1);
                        command.args(MICROPHONE[self.microphone].1);
                        command.args(AUDIO_QUALITY[self.audio_quality].1);
                        if self.swap_ctrl_cmd {
                            command.arg("--swap-ctrl-cmd");
                        }
                        command.args(KEEP_LOCAL[self.keep_local].1);
                        self.decoder.apply(&mut command);
                        // The session window is titled after the desktop.
                        if !profile.name.trim().is_empty() {
                            command.arg("--title").arg(profile.name.trim());
                        }
                        apply_relay(profile, &mut command)?;
                        if self.clipboard {
                            command.arg("--clipboard");
                        }
                        if self.mute {
                            command.arg("--mute");
                        }
                        if !self.overlay_warnings {
                            command.arg("--no-warnings");
                        }
                        if self.record_metrics {
                            command.arg("--record-metrics");
                        }
                        if self.smooth_pacing {
                            command.args(["--pacing", "smooth"]);
                        }
                        // Session-only sign-ins yield a single-use ticket
                        // (kept in the ephemeral directory): retrying it after a
                        // drop can only be rejected, so that session ends and the
                        // user signs in again instead.
                        let single_use = self
                            .ephemeral
                            .as_ref()
                            .is_some_and(|directory| credential.starts_with(directory.path()));
                        // The session window's Sign in comes back here
                        // (`client::SIGN_IN_EXIT`) instead of opening
                        // another launcher.
                        command.env("TELEPORT_LAUNCHER_SESSION", "1");
                        if single_use {
                            command.arg("--single-use");
                        }
                        if self.agent_consent.enabled_for(&profile.address) {
                            command.arg("--forward-ssh-agent");
                        } else if !single_use {
                            // Survive Wi-Fi drops and host restarts. Agent
                            // forwarding is never resumed automatically.
                            command.arg("--reconnect");
                        }
                        command.stdin(Stdio::null()).stdout(Stdio::piped());
                        Ok(command.spawn()?)
                    })();
                    // The session owns its single-use sign-in from here on.
                    let ephemeral = self.ephemeral.take();
                    let single_use = ephemeral.is_some();
                    let result = result.and_then(|process| {
                        self.sessions
                            .start(&profile.address, profile.label(), process, ephemeral)
                    });
                    match result {
                        Ok(()) => {
                            self.page = Page::Home;
                            self.status = self
                                .sessions
                                .status(&profile.address)
                                .unwrap_or_default()
                                .to_owned();
                        }
                        Err(error) => {
                            // Never retry a one-time ticket or fall back to
                            // the desktop's previously remembered credential.
                            if single_use {
                                self.selected = self
                                    .profiles
                                    .iter()
                                    .find(|p| p.address == profile.address)
                                    .cloned();
                            }
                            self.status = format!("Connection blocked: {error}");
                            self.page = Page::Auth;
                        }
                    }
                } else {
                    self.page = Page::Auth;
                    self.focus = true;
                    self.status.clear();
                }
            } else {
                self.status = "Add or select a desktop first.".into();
            }
        }
        Ok(())
    }
    fn save_relay(&mut self) {
        if let Some(target) = self.selected.as_ref().map(|p| p.address.clone()) {
            let update = if self.relay_url.trim().is_empty() {
                None
            } else {
                Some(crate::profiles::RelayUpdate {
                    url: self.relay_url.trim().to_owned(),
                    fingerprint: Some(self.relay_pin.trim().to_owned()),
                    key: if self.relay_key.trim().is_empty() {
                        if self.relay_forget_key {
                            crate::profiles::RelayKey::Clear
                        } else {
                            crate::profiles::RelayKey::Keep
                        }
                    } else {
                        crate::profiles::RelayKey::Set(Zeroizing::new(std::mem::take(
                            &mut *self.relay_key,
                        )))
                    },
                    route: self.relay_route,
                })
            };
            let removing = update.is_none();
            match crate::profiles::set_relay(&target, update, &mut self.profiles) {
                Ok(profile) => {
                    self.selected = Some(profile);
                    self.page = Page::Home;
                    self.status = if removing {
                        "Relay removed. This desktop connects directly.".into()
                    } else {
                        "Relay settings saved. The relay key is stored in a private file.".into()
                    };
                }
                Err(error) => self.status = format!("Could not save relay settings: {error:#}"),
            }
            self.relay_key.zeroize();
        }
    }
    fn approve(&mut self) {
        let Some(pending) = self.approval.as_ref() else {
            return;
        };
        let host = pending.address.clone();
        let pin = pending.fingerprint.clone();
        if pending.replaces.is_some() {
            let mut pending = self.approval.take().expect("checked above");
            match pending.pairing.take() {
                Some(pairing) => self.finish_replacement(&host, pairing, pending.session_only),
                None => {
                    // A system login: the password goes to the approved
                    // new identity, and its pairing then replaces the pin.
                    self.replacing = Some((host, pin));
                    self.auth_requested = true;
                }
            }
            return;
        }
        match crate::profiles::approve_fingerprint(&host, &pin, &mut self.profiles) {
            Ok(profile) => {
                self.selected = Some(profile);
                let mut pending = self.approval.take().unwrap();
                if let Some(mut pairing) = pending.pairing.take() {
                    match authenticated_profile(
                        &host,
                        &pairing,
                        pending.session_only,
                        &mut self.profiles,
                        &mut self.ephemeral,
                    ) {
                        Ok(profile) => {
                            self.selected = Some(profile);
                            self.page = Page::Home;
                            self.connect_requested = true;
                        }
                        Err(error) => self.status = format!("Could not save access: {error}"),
                    }
                    pairing.zeroize_secrets();
                } else {
                    self.auth_requested = true;
                }
            }
            Err(error) => {
                self.approval = None;
                self.secret.zeroize();
                self.status = format!("Connection blocked: {error}");
            }
        }
    }
    fn open_relay(&mut self) {
        if let Some(profile) = &self.selected {
            let saved = profile.relay.as_ref();
            self.relay_url = saved.map_or_else(String::new, |r| r.url.clone());
            self.relay_pin = saved
                .and_then(|r| r.fingerprint.clone())
                .unwrap_or_default();
            self.relay_key.zeroize();
            self.relay_route = saved.map_or(crate::relay::Route::Auto, |r| r.route);
            self.relay_forget_key = false;
            self.page = Page::Relay;
            self.focus = true;
        }
    }
    /// End the desktop's session, if it has one.
    fn disconnect(&mut self, address: &str) {
        if let Some(end) = self.sessions.stop(address) {
            if end.single_use && self.is_selected(address) {
                self.selected = self.profiles.iter().find(|p| p.address == address).cloned();
            }
            self.forget_agent_consent(address);
            self.status = self.session_message(address, &end.label, "Disconnected.");
        }
    }
    fn is_selected(&self, address: &str) -> bool {
        self.selected.as_ref().is_some_and(|p| p.address == address)
    }
    /// Whether the selected desktop has a session (connecting or connected).
    fn selected_running(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|p| self.sessions.contains(&p.address))
    }
    /// SSH-agent consent is never carried into another session of the desktop.
    fn forget_agent_consent(&mut self, address: &str) {
        if self.agent_consent.address == address {
            self.agent_consent.clear();
        }
    }
    /// A session's status line, named after its desktop unless it is the
    /// selected one.
    fn session_message(&self, address: &str, label: &str, message: &str) -> String {
        if self.is_selected(address) {
            message.to_owned()
        } else {
            format!("{label}: {message}")
        }
    }
    fn power(&mut self, suspend: bool) {
        if self.power.is_none()
            && !self.selected_running()
            && let Some(profile) = self.selected.clone()
            && let Some(wake) = profile.wake.clone()
        {
            if !suspend && wake.mac().is_some() {
                self.sleep_armed = None;
                let (sender, receiver) = std::sync::mpsc::channel();

                let all = self.profiles.clone();
                std::thread::spawn(move || {
                    let label = profile.label().to_owned();
                    let report = |text: String| {
                        let _ = sender.send(text);
                    };
                    let outcome = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(anyhow::Error::from)
                        .and_then(|runtime| {
                            runtime.block_on(crate::wake::wake_saved(
                                profile,
                                all,
                                std::time::Duration::from_secs(120),
                                report,
                            ))
                        });
                    let _ = sender.send(match outcome {
                                            Ok(true) => format!("{label} is awake. Connect when ready."),
                                            Ok(false) => format!("{label} did not answer within 2 minutes. Check Wake-on-LAN in its firmware and network card ({}).", crate::docs::page("wake-and-unattended.md")),
                                            Err(error) => format!("Could not wake {label}: {error:#}"),
                                        });
                });
                self.power = Some(receiver);
                self.status = "Sending Wake-on-LAN...".into();
            } else if suspend && wake.suspend {
                let now = std::time::Instant::now();
                let confirmed = self.sleep_armed.take().is_some_and(|(target, at)| {
                    target == profile.address
                        && now.duration_since(at) < std::time::Duration::from_secs(5)
                });
                if confirmed {
                    let (sender, receiver) = std::sync::mpsc::channel();
                    let asking = format!("Asking {} to sleep...", profile.label());

                    std::thread::spawn(move || {
                        let label = profile.label().to_owned();
                        let outcome =
                            crate::host_command::Target::saved(&profile).and_then(|target| {
                                tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()?
                                    .block_on(crate::host_command::send(
                                        &target,
                                        &crate::host_command::Command::Suspend,
                                    ))
                            });
                        let _ = sender.send(match outcome {
                            Ok(reply) if reply.ok => {
                                format!("{label}: {}. Wake it from here later.", reply.message)
                            }
                            Ok(reply) => {
                                format!("{label} refused: {}", reply.message)
                            }
                            Err(error) => {
                                format!("Could not reach {label}: {error:#}")
                            }
                        });
                    });
                    self.power = Some(receiver);
                    self.status = asking;
                } else {
                    self.sleep_armed = Some((profile.address.clone(), now));
                    self.status = format!(
                        "Click Sleep again within 5 seconds to suspend {}.",
                        profile.label()
                    );
                }
            }
        }
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        // A single-use sign-in lives only as long as the launcher, so its
        // session ends here; remembered desktops keep running.
        self.sessions.stop_single_use();
    }
}
/// Set by a session window whose launcher is gone when its Sign in is
/// pressed (`client::open_sign_in`): the new launcher opens at that
/// desktop's sign-in.
pub const SIGN_IN_ENV: &str = "TELEPORT_SIGN_IN";
/// With [`SIGN_IN_ENV`]: the desktop's identity changed (the card's Pair
/// again…), so the sign-in warns and may replace the approved identity.
pub const PAIR_AGAIN_ENV: &str = "TELEPORT_PAIR_AGAIN";

pub fn run() -> Result<()> {
    let mut launcher = Launcher::new(crate::profiles::load()?);
    if let Some(address) = std::env::var_os(SIGN_IN_ENV).and_then(|a| a.into_string().ok()) {
        let label = launcher
            .profiles
            .iter()
            .find(|p| p.address == address)
            .map_or_else(|| address.clone(), |p| p.label().to_owned());
        if std::env::var_os(PAIR_AGAIN_ENV).is_some() {
            launcher.open_pair_again(&address);
        } else {
            launcher.open_sign_in(&address, &label);
        }
    }
    view::run(launcher, "Teleport")
}
/// The launcher opened at Settings → Host (`teleport host-manager`).
#[cfg(target_os = "linux")]
pub fn run_host_settings() -> Result<()> {
    let mut launcher = Launcher::new(crate::profiles::load()?);
    launcher.open_host_settings();
    view::run(launcher, "Teleport Host Settings")
}
fn append_code(code: &mut String, text: &str) {
    // Do not silently convert arbitrary clipboard text into a valid code.
    if text
        .bytes()
        .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace() || b == b'-')
    {
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        if code.len() + digits.len() <= 6 {
            code.push_str(&digits);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Every connection setting has its own button inside the settings area:
    /// below the session buttons and caption, above the status panel, inside
    /// the window, overlapping nothing.
    #[test]
    fn stream_settings_default_to_matching_and_reach_the_client() {
        use crate::client::stream_settings::{Setting, parse_bitrate, parse_fps, parse_width};
        let mut stream = super::StreamPreferences::default();
        assert_eq!(
            stream.labels(),
            ["Match client", "Match display", "Auto bitrate"]
        );
        let args = |stream: &super::StreamPreferences| {
            let mut command = std::process::Command::new("teleport");
            stream.apply(&mut command);
            command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args(&stream),
            ["--width", "match", "--fps", "match", "--bitrate", "auto"]
        );
        // Every choice is one the client accepts, and cycling wraps around.
        let mut rates = Vec::new();
        for _ in 0..super::FRAME_RATES.len() {
            let fps = args(&stream)[3].clone();
            assert!(parse_fps(&fps).is_ok(), "{fps}");
            rates.push(fps);
            stream.cycle(1);
        }
        assert_eq!(rates, ["match", "60", "120", "144", "165", "180", "240"]);
        assert_eq!(stream.frame_rate, 0);
        for (_, width) in super::RESOLUTIONS {
            assert!(parse_width(width).is_ok());
        }
        for (_, bitrate) in super::QUALITIES {
            assert!(parse_bitrate(bitrate).is_ok());
        }
        assert_eq!(parse_fps(super::FRAME_RATES[5].1), Ok(Setting::Value(180)));
        stream.cycle(0);
        stream.cycle(2);
        stream.vsync = true;
        assert_eq!(
            args(&stream),
            [
                "--width",
                "0",
                "--fps",
                "match",
                "--bitrate",
                "8000",
                "--vsync"
            ]
        );
    }

    #[test]
    fn software_decoder_is_explicit_and_passed_to_client() {
        let mut preference = super::DecoderPreference::default();
        let mut command = std::process::Command::new("teleport");
        command.arg("client");
        preference.apply(&mut command);
        assert_eq!(preference.label(), "Decoder: hardware");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["client"]);

        preference.toggle();
        let mut command = std::process::Command::new("teleport");
        command.arg("client");
        preference.apply(&mut command);
        assert_eq!(preference.label(), "Decoder: software");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["client", "--software-decoder"]
        );

        preference.toggle();
        let mut command = std::process::Command::new("teleport");
        preference.apply(&mut command);
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn relay_settings_reach_the_client_without_secrets_on_its_command_line() -> anyhow::Result<()> {
        use std::ffi::OsStr;
        let dir = tempfile::tempdir()?;
        let key_file = dir.path().join("relay-key-test");
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&key_file)?.write_all(b"relay secret\n")?;
        }
        let mut profile = crate::profiles::Profile {
            name: "Home".into(),
            address: "home:4443".into(),
            pairing_file: None,
            fingerprint: Some("ab".repeat(32)),
            relay: None,
            wake: None,
            stream: None,
        };
        // No relay: inherited relay variables never leak into the client.
        let mut command = std::process::Command::new("teleport");
        super::apply_relay(&profile, &mut command)?;
        assert_eq!(command.get_args().count(), 0);
        let removed: Vec<_> = command.get_envs().collect();
        assert!(removed.contains(&(OsStr::new("TELEPORT_RELAY_URL"), None)));
        assert!(removed.contains(&(OsStr::new("TELEPORT_RELAY_KEY"), None)));
        assert!(super::presence_targets(std::slice::from_ref(&profile)).is_empty());

        profile.relay = Some(crate::profiles::RelaySettings {
            url: "moqt://relay.example:4444/?jwt=token".into(),
            fingerprint: Some("cd".repeat(32)),
            key_file: Some(key_file),
            route: crate::relay::Route::Auto,
        });
        let mut command = std::process::Command::new("teleport");
        super::apply_relay(&profile, &mut command)?;
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                OsStr::new("--relay-fingerprint"),
                OsStr::new(&"cd".repeat(32)),
                OsStr::new("--route"),
                OsStr::new("auto")
            ]
        );
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(
            envs[OsStr::new("TELEPORT_RELAY_URL")],
            Some(OsStr::new("moqt://relay.example:4444/?jwt=token"))
        );
        assert_eq!(
            envs[OsStr::new("TELEPORT_RELAY_KEY")],
            Some(OsStr::new("relay secret"))
        );
        let targets = super::presence_targets(std::slice::from_ref(&profile));
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].fingerprint, "ab".repeat(32));
        assert!(super::presence_shown(&profile));
        // Direct-only desktops are never watched through the relay.
        profile.relay.as_mut().unwrap().route = crate::relay::Route::Direct;
        assert!(super::presence_targets(std::slice::from_ref(&profile)).is_empty());
        assert!(!super::presence_shown(&profile));
        // An invalid saved URL blocks the launch instead of being ignored.
        profile.relay.as_mut().unwrap().url = "http://relay.example".into();
        assert!(super::apply_relay(&profile, &mut std::process::Command::new("x")).is_err());
        Ok(())
    }

    #[test]
    fn host_approval_requires_presented_prompt_and_single_deliberate_click() {
        let mut approval = super::Approval {
            address: "desktop:4443".into(),
            fingerprint: "aa".repeat(32),
            pairing: None,
            session_only: false,
            presented: false,
            replaces: None,
        };
        assert!(!approval.accepts_click(1));
        assert!(!approval.accepts_click(2));
        approval.presented = true;
        assert!(approval.accepts_click(1));
        assert!(!approval.accepts_click(2));
        assert!(!approval.accepts_click(3));
    }
    #[test]
    fn ssh_consent_and_pending_confirmation_are_bound_to_exact_address() {
        let mut consent = super::AgentConsent::default();
        let now = std::time::Instant::now();
        consent.click("first:4443", now);
        assert!(consent.awaiting_for("first:4443", now));
        assert!(!consent.awaiting_for("second:4443", now));
        consent.click("second:4443", now);
        assert!(!consent.enabled_for("second:4443"));
        consent.click("second:4443", now);
        assert!(consent.enabled_for("second:4443"));
        // Even before the UI's next select/clear, spawning another address is forbidden.
        assert!(!consent.enabled_for("first:4443"));
        consent.select("first:4443");
        assert!(!consent.enabled_for("second:4443"));
        assert!(!consent.awaiting_for("second:4443", now));
        consent.click("first:4443", now);
        consent.clear(); // Add desktop, disconnect, or session exit.
        consent.click("first:4443", now);
        assert!(!consent.enabled_for("first:4443"));
        assert!(consent.awaiting_for("first:4443", now));
        consent.click("first:4443", now + std::time::Duration::from_secs(11));
        assert!(!consent.enabled_for("first:4443"));
    }

    #[test]
    fn linux_login_pin_requires_explicit_trust_and_session_file_is_temporary() -> anyhow::Result<()>
    {
        let pairing = crate::protocol::Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let (profile, directory) = super::session_profile("desktop:4443", &pairing)?;
        crate::profiles::check_private_file(profile.pairing_file.as_ref().unwrap())?;
        assert_eq!(
            crate::protocol::Pairing::read(profile.pairing_file.as_ref().unwrap())?.token,
            pairing.token
        );
        assert!(super::system_fingerprint("desktop:4443", "", &[]).is_err());
        assert!(
            super::system_fingerprint("alias:4443", "", std::slice::from_ref(&profile)).is_err()
        );
        assert_eq!(
            super::system_fingerprint("desktop:4443", "", std::slice::from_ref(&profile))?,
            pairing.fingerprint
        );
        assert_eq!(
            super::system_fingerprint("alias:4443", &"C".repeat(64), &[])?,
            "c".repeat(64)
        );
        assert!(
            super::system_fingerprint("desktop:4443", "bad", std::slice::from_ref(&profile))
                .is_err()
        );
        let path = profile.pairing_file.clone().unwrap();
        drop(directory);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn one_session_neither_uses_nor_replaces_saved_access() -> anyhow::Result<()> {
        let remembered = crate::protocol::Pairing {
            token: "a".repeat(64),
            fingerprint: "b".repeat(64),
            device_key: None,
        };
        let (saved, _saved_dir) = super::session_profile("desktop:4443", &remembered)?;
        let saved_path = saved.pairing_file.clone().unwrap();
        let mut profiles = vec![saved];
        let ticket = crate::protocol::Pairing {
            token: "c".repeat(64),
            fingerprint: remembered.fingerprint.clone(),
            device_key: None,
        };
        let mut ephemeral = None;
        let session = super::authenticated_profile(
            "desktop:4443",
            &ticket,
            true,
            &mut profiles,
            &mut ephemeral,
        )?;
        let path = session.pairing_file.unwrap();
        assert_ne!(path, saved_path);
        assert_eq!(crate::protocol::Pairing::read(&path)?.token, ticket.token);
        drop(ephemeral);
        assert!(!path.exists());
        assert_eq!(profiles[0].pairing_file.as_ref(), Some(&saved_path));
        assert_eq!(
            crate::protocol::Pairing::read(&saved_path)?.token,
            remembered.token
        );
        Ok(())
    }

    #[test]
    fn every_setting_is_on_one_tab() {
        let mut indices = super::SETTINGS_TABS
            .iter()
            .flat_map(|(_, tab)| tab.iter().copied())
            .collect::<Vec<_>>();
        indices.sort_unstable();
        assert_eq!(indices, (0..27).collect::<Vec<_>>());
    }
    #[test]
    fn code_entry_is_bounded_and_normalizes_separators() {
        let mut code = String::new();
        super::append_code(&mut code, "123-456\n");
        assert_eq!(code, "123456");
        super::append_code(&mut code, "7");
        assert_eq!(code, "123456");
        code.clear();
        super::append_code(&mut code, "code 123456");
        assert!(code.is_empty());
        super::append_code(&mut code, "1234567");
        assert!(code.is_empty());
    }

    /// Sessions are kept per desktop: a second desktop does not disturb the
    /// first, a desktop is never connected twice, Disconnect ends only its
    /// own desktop, and closing the launcher ends only single-use sessions.
    #[cfg(unix)]
    #[test]
    fn sessions_are_kept_per_desktop() -> anyhow::Result<()> {
        use std::process::{Command, Stdio};
        let profile = |name: &str, address: &str| crate::profiles::Profile {
            name: name.into(),
            address: address.into(),
            pairing_file: None,
            fingerprint: None,
            relay: None,
            wake: None,
            stream: None,
        };
        let client = || {
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
        };
        let mut launcher = super::Launcher::new(vec![
            profile("Studio", "studio:4443"),
            profile("Laptop", "laptop:4443"),
        ]);
        let ticket = tempfile::tempdir()?;
        let ticket_path = ticket.path().to_owned();
        launcher
            .sessions
            .start("studio:4443", "Studio", client()?, Some(ticket))?;
        launcher
            .sessions
            .start("laptop:4443", "Laptop", client()?, None)?;

        // Laptop is selected (the last saved desktop): connecting it again
        // starts nothing.
        assert!(launcher.selected_running());
        launcher.connect_requested = true;
        launcher.submit()?;
        assert!(!launcher.connect_requested);
        assert_eq!(launcher.sessions.len(), 2);
        assert!(launcher.status.contains("already has a session"));

        // Ending Studio's session leaves Laptop's running, and its status
        // names the desktop because Studio is not the selected one.
        launcher.disconnect("studio:4443");
        assert!(!launcher.sessions.contains("studio:4443"));
        assert!(launcher.sessions.contains("laptop:4443"));
        assert_eq!(launcher.status, "Studio: Disconnected.");
        assert!(!ticket_path.exists());

        // Closing the launcher keeps a remembered desktop's session running
        // (its window stays open); a single-use one would end.
        let ticket = tempfile::tempdir()?;
        let ticket_path = ticket.path().to_owned();
        launcher
            .sessions
            .start("studio:4443", "Studio", client()?, Some(ticket))?;
        launcher.sessions.stop_single_use();
        assert!(!ticket_path.exists());
        assert!(launcher.sessions.contains("laptop:4443"));
        launcher.disconnect("laptop:4443");
        assert_eq!(launcher.status, "Disconnected.");
        assert!(launcher.sessions.is_empty());
        Ok(())
    }
}
