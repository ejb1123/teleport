use crate::{
    media,
    protocol::{self, Desktop, Event, Input, Pairing, Update},
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use sdl2::{
    event::{Event as SdlEvent, WindowEvent},
    keyboard::{Keycode, Mod},
    mouse::MouseButton,
    pixels::PixelFormatEnum,
    rect::Rect,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::mpsc};

// SDL reports Option as Alt on macOS. Label the physical client keys.
macro_rules! shortcut {
    ($action:literal, $key:literal) => {
        if cfg!(target_os = "macos") {
            concat!($action, " (Control+Option+", $key, ")")
        } else {
            concat!($action, " (Ctrl+Alt+", $key, ")")
        }
    };
}
use shortcut;

#[path = "client_toolbar.rs"]
mod toolbar;
use crate::fullscreen::reveal_rect;
use toolbar::Control;
#[path = "controllers.rs"]
mod controllers;
#[path = "live_settings.rs"]
mod live_settings;
#[path = "multi_display.rs"]
mod multi_display;
#[path = "stream_settings.rs"]
pub mod stream_settings;
#[cfg(target_os = "macos")]
#[path = "xow.rs"]
mod xow;

#[derive(Args, Clone)]
pub struct Options {
    /// Experimental: allow this host to request SSH authentication signatures from SSH_AUTH_SOCK.
    #[arg(long, conflicts_with = "reconnect")]
    pub forward_ssh_agent: bool,
    /// Host name or IP and UDP port, e.g. 192.168.1.20:4443.
    pub address: String,
    #[arg(long, hide = true)]
    pub pairing_file: Option<PathBuf>,
    /// Open the session with a session ticket instead of a pairing
    /// (tickets.md#tickets-in-the-handshake): sent sealed in the relayed
    /// handshake, signed with --key-file. Relay only.
    #[arg(long, requires_all = ["key_file", "relay"], conflicts_with = "pairing_file")]
    pub ticket_file: Option<PathBuf>,
    /// The client key the ticket names (`teleport ticket client-keygen`).
    #[arg(long, requires = "ticket_file")]
    pub key_file: Option<PathBuf>,
    /// Desktop name for the window title (the launcher passes its saved
    /// name); default: the address.
    #[arg(long, hide = true)]
    pub title: Option<String>,
    /// Decode this many frames without opening a window (smoke testing).
    #[arg(long, hide = true)]
    pub headless_frames: Option<u32>,
    /// Use SDL software rendering when a GPU renderer is unavailable.
    #[arg(long)]
    pub software_renderer: bool,
    /// Force software video decoding (useful when diagnosing hardware decoders).
    #[arg(long)]
    pub software_decoder: bool,
    /// Close the native window after displaying N frames (diagnostics).
    #[arg(long)]
    pub exit_after_frames: Option<u32>,
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_input: bool,
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_switch_monitor: bool,
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_audio: bool,
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_clipboard: bool,
    /// Stream pointer motion at a gaming poll rate while timing probe round
    /// trips on the input path (network-condition tests).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_input_latency: bool,
    /// Change the stream width every 1.5 s, so the host rebuilds its encoder
    /// mid-session (input stall measurements with --smoke-input-latency).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_reconfigure: bool,
    /// Click every 400 ms and time each click until a decoded frame changes
    /// between black and white (hosts with `--flash-on-input`).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_flash: bool,
    /// From the fifth frame on, every tenth frame: pointer motion, a key and
    /// a click, and a test gamepad's connect, button and disconnect (shared
    /// sessions: what the host injects or refuses is in its log).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_guest_input: bool,
    /// At the fifth frame, take keyboard and mouse control (owners).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_take_control: bool,
    /// At the fifth frame, send secure attention (Ctrl+Alt+End), whatever
    /// the host offers (tests: the host decides who may).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_secure_attention: bool,
    /// Answer every guest request the host shows this owner: `allow` or
    /// `deny` (the overlay prompt's Ctrl+Alt+Y / Ctrl+Alt+N).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_answer_guests: Option<SmokeAnswer>,
    /// Send pointer motion on the ordered input track even when the host
    /// accepts datagrams (comparison and troubleshooting).
    #[arg(long, hide = true)]
    pub reliable_pointer: bool,
    /// Keep the host pointer drawn into the video instead of drawing it
    /// locally from cursor shapes (X11 hosts, and Wayland hosts whose
    /// portal sends cursor metadata).
    #[arg(long)]
    pub embedded_cursor: bool,
    /// Relative mouse (pointer lock) for games: `auto` locks while the host
    /// hides its pointer (needs a local cursor), `always` whenever a session window has focus,
    /// `never` only by the toolbar or shortcut.
    #[arg(long, value_enum, default_value_t = RelativeMouse::Auto,
        long_help = format!("Auto locks when the host hides its cursor. Always locks on focus. In never mode, lock manually. Use the toolbar or {}.", shortcut!("toggle mouse lock", "M")))]
    pub relative_mouse: RelativeMouse,
    /// Trackpad scrolling speed (0.1-10): host pixels per local scroll unit
    /// are ten times this. Mouse wheels always scroll whole notches.
    #[arg(long, default_value_t = 1.0, value_parser = parse_scroll_speed)]
    pub scroll_speed: f64,
    /// Scroll direction on the host: `auto` scrolls like this computer's own
    /// windows (its natural-scrolling setting included), `natural` and
    /// `traditional` force one convention (scrolling.md).
    #[arg(long, value_enum, default_value_t = crate::scroll::Direction::Auto)]
    pub scroll_direction: crate::scroll::Direction,
    /// Interpret ambiguous scroll events as wheel detents or trackpad movement.
    #[arg(long, value_enum, default_value_t = crate::scroll::DeviceMode::Auto)]
    pub scroll_device: crate::scroll::DeviceMode,
    /// Encoder speed/quality trade-off for this session: `latency`,
    /// `balanced` or `quality`. Default: the host's `--encoder-preset`.
    #[arg(long, value_enum)]
    pub encoder_preset: Option<protocol::EncoderPreset>,
    /// Reach the host through this MoQ relay with end-to-end encryption
    /// (e.g. moqt://relay.example:4444). The host must run with the same --relay.
    /// The environment form keeps a provider token out of the process list.
    #[arg(long, env = "TELEPORT_RELAY_URL", hide_env_values = true)]
    pub relay: Option<url::Url>,
    /// How to reach the host: `direct`, `relay`, or `auto` (direct with a
    /// short timeout, then the relay). Default: `relay` with --relay, else
    /// `direct`. Reconnects choose again.
    #[arg(long, value_enum)]
    pub route: Option<crate::relay::Route>,
    /// Pin a self-hosted relay's certificate (printed by `teleport relay`).
    #[arg(long, requires = "relay")]
    pub relay_fingerprint: Option<String>,
    /// Access key for a relay started with `teleport relay --key`.
    #[arg(
        long,
        requires = "relay",
        env = "TELEPORT_RELAY_KEY",
        hide_env_values = true
    )]
    pub relay_key: Option<String>,
    /// Peer-to-peer path for `--route auto` (src/p2p.rs).
    #[command(flatten)]
    pub p2p: crate::p2p::ClientArgs,
    /// Reconnect on its own after the connection drops, until the window
    /// is closed. Without it the window stays open and offers Reconnect.
    #[arg(long)]
    pub reconnect: bool,
    /// The sign-in is single-use (the launcher's session-only sign-in): a
    /// dropped session cannot be resumed and the window offers to sign in
    /// again instead.
    #[arg(long, hide = true)]
    pub single_use: bool,
    /// Keyboard capture was on when the last session stopped: the next one
    /// in this window takes it again.
    #[arg(skip)]
    pub resume_keyboard_capture: bool,
    /// Permit explicit text clipboard transfers using the toolbar.
    #[arg(long)]
    pub clipboard: bool,
    /// Ask the host to turn its monitors off (black on macOS hosts) while
    /// connected (privacy mode; hosts started with `--privacy-mode request`).
    #[arg(long)]
    pub privacy: bool,
    /// Ask the host for an extra virtual monitor sized to this display; it
    /// appears in the monitor list and goes away on disconnect.
    #[arg(long)]
    pub virtual_monitor: bool,
    /// Start with remote audio muted.
    #[arg(long)]
    pub mute: bool,
    /// Keep this hotkey on this computer: never send it to the host, also
    /// while keyboard capture is on (e.g. a voice chat push-to-talk key).
    /// SDL key names with optional modifiers: `F13`, `ScrollLock`,
    /// `Ctrl+Shift+M`. Repeat for more (keyboard-capture.md).
    #[arg(long, value_parser = crate::key_options::Hotkey::parse)]
    pub keep_local: Vec<crate::key_options::Hotkey>,
    /// Swap Ctrl and Command (Super) for the host: Command+C on a Mac
    /// becomes Ctrl+C on a Linux host, and the other way around.
    #[arg(long)]
    pub swap_ctrl_cmd: bool,
    /// Desktop audio encoding: `opus`, or `pcm` (48 kHz S16, 1.5 Mbps
    /// stereo to 6.1 Mbps 7.1). Defaults to the host's `--audio-format`.
    #[arg(long, value_enum)]
    pub audio_format: Option<protocol::AudioFormat>,
    /// Opus bitrate in kbit/s: 64, 96, 128, 192, 256 or 510. Default: the
    /// host's `--audio-bitrate` (128).
    #[arg(long, value_parser = protocol::parse_audio_bitrate)]
    pub audio_bitrate: Option<u32>,
    /// Desktop speaker layout: 2 (stereo), 6 (5.1), or 8 (7.1).
    /// Uses the host's default when omitted. Older hosts send stereo.
    #[arg(long, value_parser = protocol::parse_audio_channels)]
    pub audio_channels: Option<u8>,
    /// Send this computer's microphone to the host, where applications can
    /// record it as "Teleport Microphone" (hosts started with --microphone).
    /// Ctrl+Alt+V mutes and unmutes it.
    #[arg(long)]
    pub mic: bool,
    /// Start with the microphone muted (Ctrl+Alt+V unmutes).
    #[arg(long, requires = "mic")]
    pub mic_muted: bool,
    /// Microphone to send on Linux: a PulseAudio/PipeWire source name
    /// (`pactl list short sources`), or `test` for a tone. Default: the
    /// system's default input (on macOS always).
    #[arg(long, requires = "mic", value_parser = crate::audio::parse_mic_device)]
    pub mic_device: Option<String>,
    /// Cancel the host's audio, played on this computer's speakers, from the
    /// microphone. Off by default: it also cuts much of your own speech while
    /// host audio plays, and headphones need no cancellation.
    #[arg(long, requires = "mic")]
    pub echo_cancel: bool,
    /// Select this monitor on connection (zero-based).
    #[arg(long)]
    pub monitor: Option<usize>,
    /// Center decoded video at one physical pixel per source pixel. Larger
    /// frames shrink to fit so every edge of the desktop stays accessible.
    #[arg(long)]
    pub pixel_perfect: bool,
    /// Requested stream width; 0 uses the monitor's native resolution,
    /// `match` the size of this window (renegotiated as it changes).
    #[arg(long, value_parser = stream_settings::parse_width)]
    pub width: Option<stream_settings::Setting>,
    /// Frame-rate cap (1-240); `match` follows this display's refresh rate.
    /// Hosts that know their monitor's refresh rate never exceed it.
    #[arg(long, value_parser = stream_settings::parse_fps)]
    pub fps: Option<stream_settings::Setting>,
    /// Requested video bitrate in kbit/s. `auto` scales with resolution
    /// and frame rate, from 20,000 to 100,000.
    #[arg(long, value_parser = stream_settings::parse_bitrate)]
    pub bitrate: Option<stream_settings::Setting>,
    /// Wait for vertical sync before showing each frame (no tearing on
    /// fixed-refresh displays, up to one refresh of extra latency). By default
    /// frames are shown as they arrive, which variable-refresh displays follow.
    #[arg(long)]
    pub vsync: bool,
    /// Frame pacing: `latency` shows each frame as soon as it is decoded;
    /// `smooth` holds frames in a small adaptive buffer (at most 3 frames
    /// or 50 ms) and shows them as evenly as they were captured. Smooth
    /// needs a host that sends frame timing.
    #[arg(long, value_enum, default_value_t = crate::pacing::Pacing::Latency)]
    pub pacing: crate::pacing::Pacing,
    /// Headless runs: pretend to show video on a WxH display at R mHz
    /// (`1280x720@60000`); a second one is switched to halfway through.
    #[arg(long, hide = true, requires = "headless_frames", value_parser = stream_settings::parse_display)]
    pub smoke_display: Vec<stream_settings::LocalDisplay>,
    /// Headless runs: treat the host as one from before display negotiation
    /// and 240 FPS (ConfigureVideo, at most 120 FPS) and codec selection
    /// (no SelectCodec: the host keeps the requested codec, as for old clients).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_legacy_host: bool,
    /// Headless runs: behave like a client from before AV1, 4:4:4 and 10-bit
    /// (no decoder check of a shared stream, no `ClientFeatures::video_formats`).
    #[arg(long, hide = true, requires = "headless_frames")]
    pub smoke_legacy_formats: bool,
    /// Show the streaming performance overlay immediately (F8 toggles it).
    #[arg(long)]
    pub stats: bool,
    /// Do not show on-screen warnings when the network, decoder or host
    /// degrades (they are still logged).
    #[arg(long)]
    pub no_warnings: bool,
    /// Record this session's metrics (the F8 numbers, once a second) to a
    /// file for later review with `teleport metrics`
    /// (performance.md#recording-metrics). Nothing is sent anywhere.
    #[arg(long)]
    pub record_metrics: bool,
    /// Record to DIR instead of the standard directory (implies
    /// --record-metrics).
    #[arg(long, value_name = "DIR")]
    pub metrics_dir: Option<PathBuf>,
    #[command(flatten)]
    pub prometheus: crate::prometheus::ClientOption,
    /// Which pad the host emulates for each local controller: `auto` (a
    /// DualShock 4 or DualSense for PlayStation controllers, otherwise an
    /// Xbox 360 pad), `xbox`, `ds4`, `dualsense`, or `off`. Hosts without
    /// PlayStation pads create Xbox pads.
    #[arg(long, value_enum, default_value = "auto")]
    pub gamepad_type: controllers::GamepadChoice,
    /// Session video codec. `auto` uses AV1, else H.265, when the host
    /// encodes and this client decodes it in hardware, otherwise H.264
    /// (always H.264 with hosts that cannot negotiate). An explicit codec is
    /// always used (`av1` needs a host that offers it).
    #[arg(long, value_enum, default_value = "auto")]
    pub codec: stream_settings::CodecChoice,
    /// Full-resolution chroma (4:4:4) for sharper coloured text: `off`,
    /// `auto` (H.265 4:4:4 when the host encodes and this client decodes it
    /// in hardware) or `on` (whenever the host can, in software if need
    /// be). H.264/H.265 SDR only; costs bitrate and, on the client, a CPU
    /// conversion per frame.
    #[arg(long = "chroma-444", value_enum, default_value = "off")]
    pub chroma_444: stream_settings::FormatChoice,
    /// 10-bit SDR (Main 10 from the host's 8-bit capture: less banding in
    /// dark gradients on NVENC): `off`, `auto` (H.265/AV1 Main 10 when the
    /// host encodes and this client decodes it in hardware) or `on`
    /// (whenever the host can; moves an automatic H.264 choice to H.265).
    /// Not with 4:4:4.
    #[arg(long, value_enum, default_value = "off")]
    pub ten_bit: stream_settings::FormatChoice,
    /// Explicit experimental HDR10 requires patched capture and a macOS HDR display.
    #[arg(long, value_enum, default_value = "sdr")]
    pub dynamic_range: protocol::DynamicRange,
}

/// How long `--route auto` waits for the direct QUIC handshake before it
/// tries the relay.
const DIRECT_ATTEMPT: Duration = Duration::from_millis(2500);
/// Overall bound for one connection attempt on a single path.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The path a session actually took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionPath {
    Direct,
    /// Direct QUIC through hole punching, signalled via the relay; the
    /// candidate type that won once known.
    P2p(Option<crate::p2p::Kind>),
    Relay,
}

impl SessionPath {
    fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::P2p(_) => "p2p",
            Self::Relay => "relay",
        }
    }

    fn description(self) -> &'static str {
        use crate::p2p::Kind;
        match self {
            Self::Direct => "direct (pinned TLS)",
            Self::P2p(Some(Kind::Host)) => "p2p, host candidate (pinned TLS)",
            Self::P2p(Some(Kind::Srflx)) => "p2p, server-reflexive candidate (pinned TLS)",
            Self::P2p(Some(Kind::Mapped)) => "p2p, port-mapped candidate (pinned TLS)",
            Self::P2p(None) => "p2p (pinned TLS)",
            Self::Relay => "relay (end-to-end encrypted)",
        }
    }
}

/// The direct path could not be established at the transport level (no
/// answer, refused, or a different certificate), so nothing reached a host
/// that accepted our credential and the relay may be tried instead.
#[derive(Debug)]
struct DirectUnreachable;

impl std::fmt::Display for DirectUnreachable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("direct path unavailable")
    }
}

impl Options {
    /// The credential: the pairing file, or for a ticket session a
    /// one-session stand-in naming the ticket's host and key (its token is
    /// random and never sent) plus the ticket itself.
    fn credential(&self) -> Result<(Pairing, Option<String>)> {
        let Some(ticket_file) = &self.ticket_file else {
            let path = self
                .pairing_file
                .as_ref()
                .context("sign in to this desktop first")?;
            return Ok((Pairing::read(path)?, None));
        };
        let ticket = std::fs::read_to_string(ticket_file)?.trim().to_owned();
        let key_file = self
            .key_file
            .as_ref()
            .context("--ticket-file needs --key-file")?;
        let pairing = Pairing {
            token: crate::identity::token(),
            fingerprint: crate::ticket::audience(&ticket)?,
            device_key: Some(crate::ticket::read_client_seed(key_file)?.to_string()),
        };
        pairing.validate()?;
        Ok((pairing, Some(ticket)))
    }

    fn effective_route(&self) -> Result<crate::relay::Route> {
        use crate::relay::Route;
        if self.ticket_file.is_some() {
            ensure!(
                matches!(self.route, None | Some(Route::Relay)),
                "a ticket session goes through the relay only (--route relay)"
            );
        }
        let route = self.route.unwrap_or(if self.relay.is_some() {
            Route::Relay
        } else {
            Route::Direct
        });
        ensure!(
            route == Route::Direct || self.relay.is_some(),
            "--route {} needs --relay",
            route.as_str()
        );
        Ok(route)
    }

    /// Bound for a whole connection attempt, including a failed direct try.
    fn connect_timeout(&self) -> Duration {
        match self.effective_route() {
            Ok(crate::relay::Route::Auto) if self.p2p.enabled() => {
                CONNECT_TIMEOUT + DIRECT_ATTEMPT.max(crate::p2p::ATTEMPT_TIMEOUT)
            }
            Ok(crate::relay::Route::Auto) => CONNECT_TIMEOUT + DIRECT_ATTEMPT,
            _ => CONNECT_TIMEOUT,
        }
    }
}

struct Link {
    host_fingerprint: String,
    path: SessionPath,
    /// Relay handshake and bridges; dropping it ends a relayed session.
    _relay: Option<crate::relay::ClientSession>,
    /// The peer-to-peer socket (and any gateway mapping) of a p2p session.
    _p2p: Option<crate::p2p::Connected>,
    remote: moq_net::broadcast::Consumer,
    ssh_agent: Option<crate::ssh_agent::Task>,
    session: moq_net::Session,
    _origin: moq_net::origin::Producer,
    _broadcast: moq_net::broadcast::Producer,
    input: moq_net::track::Producer,
    pointer: moq_net::track::Producer,
    video: moq_net::track::Subscriber,
    /// `desktop.codec` is the session codec (after any `SelectCodec`).
    desktop: Desktop,
    /// Why `desktop.codec` was chosen, for logs and Stats.
    codec_reason: String,
    /// The next input sequence number (`SelectCodec` may have used 0).
    input_sequence: u64,
    updates: moq_net::track::Subscriber,
    audio: Option<moq_net::track::Subscriber>,
    /// The session's desktop audio (Opus 128 with older hosts).
    audio_settings: protocol::AudioSettings,
    /// Shown once the session runs: the shared stream's audio is not what
    /// this client asked for.
    audio_notice: Option<String>,
    /// Shown once the session runs: the shared stream's 4:4:4 or 10-bit is
    /// not what this client asked for.
    video_notice: Option<String>,
    /// `--mic`: the microphone track, sent only to hosts that take it.
    microphone: Option<moq_net::track::Producer>,
}

/// Connect along the configured route. `auto` tries the direct address for
/// [`DIRECT_ATTEMPT`] and, alongside it, a peer-to-peer path signalled
/// through the relay; then the relay itself. It only falls back when a
/// transport failed, never after a host answered. Every path authenticates
/// the host by its pinned certificate; the relay path always adds end-to-end
/// encryption.
async fn connect(options: &Options, progress: &Progress) -> Result<Link> {
    let started = Instant::now();
    let link = match options.effective_route()? {
        crate::relay::Route::Direct => {
            connect_via(options, SessionPath::Direct, None, progress).await?
        }
        crate::relay::Route::Relay => {
            connect_via(options, SessionPath::Relay, None, progress).await?
        }
        crate::relay::Route::Auto => match connect_direct_or_p2p(options, progress).await? {
            Fallback::Connected(link) => *link,
            Fallback::Relay { identity_changed } => {
                match connect_via(options, SessionPath::Relay, None, progress).await {
                    Ok(link) => link,
                    Err(error) => {
                        return Err(with_identity_changed(
                            error.context("direct path unavailable and relay failed"),
                            identity_changed,
                        ));
                    }
                }
            }
        },
    };
    tracing::info!(
        path = link.path.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "connection path chosen: {}",
        link.path.description()
    );
    Ok(link)
}

/// How `--route auto` went before the relay.
enum Fallback {
    Connected(Box<Link>),
    /// Both failed at the transport level; the relay may be tried.
    /// `identity_changed`: the direct address answered with another
    /// certificate than the approved one ([`crate::direct_dial::IdentityChanged`]).
    Relay {
        identity_changed: bool,
    },
}

/// An attempt that found nothing to connect to, after the direct address
/// answered with another identity: that is the reason the card gives
/// (pair again), not "can't reach". A host that answered and turned the
/// attempt away keeps its own reason.
fn with_identity_changed(error: anyhow::Error, identity_changed: bool) -> anyhow::Error {
    use crate::connection::{Failure, failure};
    if identity_changed && matches!(failure(&error), None | Some(Failure::Unreachable)) {
        error.context(Failure::IdentityChanged)
    } else {
        error
    }
}

/// `--route auto` before the relay: the direct address (for at most
/// [`DIRECT_ATTEMPT`]) and, at the same time, a peer-to-peer path signalled
/// through the relay. The first to connect wins. [`Fallback::Relay`] means
/// both failed at the transport level and the relay may be tried; an error
/// from a host that answered is returned as is.
async fn connect_direct_or_p2p(options: &Options, progress: &Progress) -> Result<Fallback> {
    let unreachable = |error: &anyhow::Error| error.downcast_ref::<DirectUnreachable>().is_some();
    let mut identity_changed = false;
    let direct = connect_via(options, SessionPath::Direct, Some(DIRECT_ATTEMPT), progress);
    let p2p = connect_via(options, SessionPath::P2p(None), None, progress);
    tokio::pin!(direct, p2p);
    let (mut direct_done, mut p2p_done) = (false, !options.p2p.enabled());
    while !(direct_done && p2p_done) {
        tokio::select! {
            result = &mut direct, if !direct_done => {
                direct_done = true;
                match result {
                    Ok(link) => return Ok(Fallback::Connected(Box::new(link))),
                    Err(error) if unreachable(&error) => {
                        identity_changed |= error
                            .downcast_ref::<crate::direct_dial::IdentityChanged>()
                            .is_some();
                        tracing::info!(error = format!("{error:#}"), "direct path unavailable");
                    }
                    Err(error) => return Err(error),
                }
            }
            result = &mut p2p, if !p2p_done => {
                p2p_done = true;
                match result {
                    Ok(link) => return Ok(Fallback::Connected(Box::new(link))),
                    Err(error) if error.downcast_ref::<crate::p2p::Unavailable>().is_some() => tracing::info!(
                        error = format!("{error:#}"),
                        "peer-to-peer path unavailable"
                    ),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    tracing::info!("direct path unavailable; trying the relay");
    Ok(Fallback::Relay { identity_changed })
}

/// How far a connection attempt got (`crate::connection::Stage`), for the
/// session window's card; headless runs pass [`Progress::none`].
#[derive(Clone)]
struct Progress(Option<std::sync::Arc<dyn Fn(crate::connection::Stage) + Send + Sync>>);

impl Progress {
    fn none() -> Self {
        Self(None)
    }
    fn report(&self, stage: crate::connection::Stage) {
        if let Some(report) = &self.0 {
            report(stage);
        }
    }
}

async fn connect_via(
    options: &Options,
    path: SessionPath,
    direct_timeout: Option<Duration>,
    progress: &Progress,
) -> Result<Link> {
    use crate::connection::{Failure, Stage};
    let mut path = path;
    let agent_path = options
        .forward_ssh_agent
        .then(crate::ssh_agent::agent_path)
        .transpose()
        .context(Failure::Unsupported)?;
    let (pairing, ticket) = options.credential().context(Failure::NoSignIn)?;
    ensure!(
        !options.address.contains('/') && !options.address.contains('@'),
        "use host:port, not a URL"
    );
    let mut url: url::Url =
        format!("moqt://{}/teleport/{}", options.address, pairing.token).parse()?;
    url.query_pairs_mut().append_pair(
        "codec",
        options.codec.requested(options.dynamic_range).track(),
    );
    if options.dynamic_range == protocol::DynamicRange::Hdr10 {
        url.query_pairs_mut().append_pair("range", "hdr10");
    }
    if options.forward_ssh_agent {
        url.query_pairs_mut().append_pair("ssh-agent", "1");
    }
    let mut config = moq_native::ClientConfig::default();
    config.version = vec![protocol::WIRE_VERSION.parse().map_err(anyhow::Error::msg)?];
    config.quic.idle_timeout = Some(protocol::QUIC_IDLE_TIMEOUT);
    config.quic.keep_alive = Some(protocol::QUIC_KEEP_ALIVE);
    config.quic.mtu_discovery = Some(protocol::QUIC_MTU_DISCOVERY);
    // Relay mode: authenticate the host end to end, then let the unchanged
    // session code below use plaintext origins that the bridge seals.
    let relay = match (&options.relay, path) {
        (Some(relay), SessionPath::Relay) => Some(
            crate::relay::client(
                &crate::relay::Endpoint {
                    url: relay.clone(),
                    fingerprint: options.relay_fingerprint.clone(),
                    key: options.relay_key.clone(),
                },
                &pairing,
                url.query().unwrap_or_default(),
                ticket.as_deref(),
            )
            .await?,
        ),
        (None, SessionPath::Relay | SessionPath::P2p(_)) => {
            anyhow::bail!("the relay and p2p paths need --relay")
        }
        (_, SessionPath::Direct | SessionPath::P2p(_)) => None,
    };
    config.tls.fingerprint = vec![pairing.fingerprint.clone()];
    let (outgoing, incoming) = match &relay {
        Some(relay) => (relay.outgoing.clone(), relay.incoming.clone()),
        None => (
            moq_net::Origin::random().produce(),
            moq_net::Origin::random().produce(),
        ),
    };
    let mut broadcast = outgoing.create_broadcast(
        "controls",
        moq_net::broadcast::Route::new().with_announce(true),
    )?;
    let input = broadcast.create_track(
        "input",
        moq_net::track::Info::default()
            .with_ordered(true)
            .with_priority(255)
            .with_latency_max(protocol::INPUT_TIMEOUT),
    )?;
    // Always published; a host only subscribes after ClientFeatures declares it.
    let pointer = broadcast.create_track(
        protocol::POINTER_TRACK,
        moq_net::track::Info::default().with_priority(255),
    )?;
    // Between input (255) and the host's video under congestion.
    let microphone = options
        .mic
        .then(|| {
            broadcast.create_track(
                protocol::MICROPHONE_TRACK,
                moq_net::track::Info::default().with_priority(media::AUDIO_PRIORITY),
            )
        })
        .transpose()?;
    let agent_responses = if options.forward_ssh_agent {
        Some(crate::ssh_agent::create_track(
            &mut broadcast,
            crate::ssh_agent::RESPONSE_TRACK,
        )?)
    } else {
        None
    };
    let mut p2p = None;
    let session = match (&relay, &options.relay, path) {
        (Some(relay), _, _) => relay.link.session.clone(),
        (None, Some(relay_url), SessionPath::P2p(_)) => {
            let mut target = url.path().to_owned();
            if let Some(query) = url.query() {
                target = format!("{target}?{query}");
            }
            let connected = crate::p2p::connect(
                &options.p2p,
                &crate::relay::Endpoint {
                    url: relay_url.clone(),
                    fingerprint: options.relay_fingerprint.clone(),
                    key: options.relay_key.clone(),
                },
                &pairing,
                target,
                &outgoing,
                incoming.clone(),
            )
            .await?;
            path = SessionPath::P2p(Some(connected.kind));
            let session = connected.session.clone();
            p2p = Some(connected);
            session
        }
        _ => {
            tracing::info!(address = %options.address, "connecting with pinned TLS certificate");
            // Dialled so that a host's close reason reaches the errors below
            // (see `direct_dial`).
            let attempt = crate::direct_dial::connect(&config, url, &outgoing, incoming.clone());
            let result = match direct_timeout {
                Some(limit) => match tokio::time::timeout(limit, attempt).await {
                    Ok(result) => result,
                    Err(_) => {
                        return Err(anyhow::anyhow!("no answer within {limit:?}")
                            .context(DirectUnreachable));
                    }
                },
                None => attempt.await,
            };
            match result {
                Ok(session) => session,
                Err(error) if direct_timeout.is_some() => {
                    return Err(error.context(DirectUnreachable));
                }
                Err(error)
                    if error
                        .downcast_ref::<crate::direct_dial::IdentityChanged>()
                        .is_some() =>
                {
                    return Err(error.context(Failure::IdentityChanged));
                }
                Err(error) => {
                    return Err(error.context(Failure::Unreachable).context(
                        "QUIC connection failed; check address, saved sign-in and UDP firewall",
                    ));
                }
            }
        }
    };
    // Something answered for this desktop; it now checks the sign-in.
    progress.report(Stage::SigningIn);
    // A relayed host may still turn the session away after the handshake
    // (a ticket already used): it says so beside the session.
    let relay_refused = async {
        match &relay {
            Some(relay) => crate::relay::refused(&relay.refusal).await,
            None => std::future::pending().await,
        }
    };
    let metadata = desktop_metadata(&incoming, session.closed());
    let metadata = async {
        tokio::select! {
            result = metadata => result,
            refused = relay_refused => Err(crate::refusal::error(&refused)),
        }
    };
    let (remote, desktop) = metadata.await.map_err(|error| {
        if options.forward_ssh_agent && crate::connection::failure(&error).is_none() {
            error.context("SSH forwarding requires a current host with --allow-ssh-agent")
        } else {
            error
        }
    })?;
    progress.report(Stage::Starting);
    if desktop.version != protocol::VERSION {
        return Err(anyhow::anyhow!(
            "incompatible Teleport version (host protocol {}, this client {})",
            desktop.version,
            protocol::VERSION
        )
        .context(Failure::Version));
    }
    // Settings this host cannot serve: the card says so instead of retrying.
    let unsupported = |error: anyhow::Error| error.context(Failure::Unsupported);
    if options.forward_ssh_agent && !desktop.ssh_agent {
        return Err(unsupported(anyhow::anyhow!(
            "host does not support or allow SSH agent forwarding; update it and explicitly enable --allow-ssh-agent"
        )));
    }
    let ssh_agent = match (agent_path, agent_responses) {
        (Some(path), Some(responses)) => {
            let requests = tokio::time::timeout(
                Duration::from_secs(10),
                remote
                    .track(crate::ssh_agent::REQUEST_TRACK)?
                    .subscribe(crate::ssh_agent::subscription()),
            )
            .await
            .context("host SSH forwarding track missing")??;
            tracing::warn!(
                "SSH agent forwarding enabled: remote host may request SSH authentication signatures; disconnect to revoke"
            );
            Some(crate::ssh_agent::client(path, requests, responses))
        }
        _ => None,
    };
    protocol::validate_video_size(desktop.width, desktop.height)?;
    if desktop.dynamic_range != options.dynamic_range {
        return Err(unsupported(anyhow::anyhow!(
            "host did not negotiate requested dynamic range; HDR is never inferred from an SDR stream"
        )));
    }
    let mut desktop = desktop;
    if options.smoke_legacy_host {
        // Behave like a client from before codec selection.
        desktop.codec_selection = false;
        desktop.chroma_444_selection = false;
        desktop.ten_bit_selection = false;
        desktop.av1 = false;
    }
    let decision = stream_settings::choose_codec(
        options.codec,
        options.chroma_444,
        options.ten_bit,
        options.dynamic_range,
        &desktop,
        &client_decoders(options),
    );
    if !(desktop.shared_stream
        || decision.codec != protocol::VideoCodec::Av1
        || (desktop.codec_selection && desktop.av1))
    {
        return Err(unsupported(anyhow::anyhow!(
            "host cannot stream AV1; update the host or choose another --codec"
        )));
    }
    // Desktop audio: this client's choice over the host's defaults, with
    // hosts that negotiate it; Opus 128 otherwise.
    // A shared stream's audio is the first session's choice: play it as it
    // is (docs/guests.md).
    let audio_options = desktop.audio_options && desktop.codec_selection;
    let mut audio_notice = None;
    let audio_settings = if desktop.shared_stream && desktop.audio_options {
        let mut shared = desktop.audio_settings;
        if options.audio_channels == Some(2) || !desktop.audio_surround {
            shared.channels = 2;
        }
        let wanted_format = options.audio_format.unwrap_or(shared.format);
        let wanted_bitrate = options.audio_bitrate.unwrap_or(shared.bitrate);
        if desktop.audio
            && (options
                .audio_channels
                .is_some_and(|channels| channels != shared.channels)
                || wanted_format != shared.format
                || (shared.format == protocol::AudioFormat::Opus
                    && wanted_bitrate != shared.bitrate))
        {
            let text = format!(
                "Desktop audio is shared with another session: playing {} as it chose",
                shared.label()
            );
            tracing::warn!("{text}");
            audio_notice = Some(text);
        }
        shared
    } else if audio_options {
        let channels = if desktop.audio_surround {
            options
                .audio_channels
                .unwrap_or(desktop.audio_settings.channels)
        } else {
            if desktop.audio && options.audio_channels.is_some_and(|c| c > 2) {
                audio_notice = Some("This host supports stereo audio only".into());
            }
            2
        };
        protocol::AudioSettings {
            channels,
            format: options
                .audio_format
                .unwrap_or(desktop.audio_settings.format),
            bitrate: options
                .audio_bitrate
                .unwrap_or(desktop.audio_settings.bitrate),
        }
    } else {
        if desktop.audio
            && (options.audio_format.is_some()
                || options.audio_bitrate.is_some()
                || options.audio_channels.is_some())
        {
            tracing::warn!("this host does not offer audio options; playing Opus at 128 kbit/s");
        }
        protocol::AudioSettings::default()
    };
    audio_settings.validate()?;
    if desktop.shared_stream && decision.codec != desktop.codec {
        return Err(unsupported(anyhow::anyhow!(
            "the host is already streaming {} to another session; reconnect with --codec auto or --codec {}",
            desktop.codec.label(),
            desktop.codec.label().to_ascii_lowercase().replace('.', "")
        )));
    }
    // A shared stream's 4:4:4 and 10-bit are the first session's choice
    // too: shown as they are, or the session ends here when this client
    // cannot decode them (docs/guests.md).
    let video_notice =
        stream_settings::shared_format_notice(options.chroma_444, options.ten_bit, &desktop);
    if desktop.shared_stream && !options.smoke_legacy_formats {
        let shared = media::VideoFormat {
            codec: desktop.codec,
            dynamic_range: desktop.dynamic_range,
            chroma444: desktop.chroma_444,
            ten_bit: desktop.ten_bit,
        };
        // The decoder probe the session makes anyway (cached), off the
        // async loop.
        let software = options.software_decoder;
        tokio::task::spawn_blocking(move || media::prepare_decoder(software, shared))
            .await
            .context("decoder probe failed")?
            .context(Failure::Unsupported)
            .with_context(|| {
            format!(
                "the host is already streaming {} to another session, which this client cannot decode",
                stream_settings::format_label(desktop.codec, desktop.chroma_444, desktop.ten_bit)
            )
        })?;
        if let Some(text) = &video_notice {
            tracing::warn!("{text}");
        }
    }
    tracing::info!(
        microphone = desktop.microphone,
        secure_attention = desktop.secure_attention,
        wake = desktop.wake.is_some(),
        "host offers"
    );
    if let Some(access) = &desktop.access {
        tracing::info!(role = access.role.label(), permissions = %access.permissions.label(), others = access.others, "session access");
    }
    let mut input = input;
    let mut input_sequence = 0;
    if desktop.codec_selection && !desktop.shared_stream {
        // First on the input track: the host waits for it to start video.
        let mut group = input.append_group()?;
        group.write_frame(
            moq_net::Timestamp::now(),
            serde_json::to_vec(&Input {
                sequence: 0,
                event: Event::SelectCodec {
                    codec: decision.codec,
                    encoder_preset: options.encoder_preset.filter(|_| desktop.encoder_presets),
                    audio: audio_options.then_some(audio_settings),
                    chroma_444: decision.chroma_444 && desktop.chroma_444_selection,
                    ten_bit: decision.ten_bit && desktop.ten_bit_selection,
                },
                motion: None,
            })?,
        )?;
        group.finish()?;
        input_sequence = 1;
        desktop.codec = decision.codec;
        desktop.chroma_444 = decision.chroma_444 && desktop.chroma_444_selection;
        desktop.ten_bit = decision.ten_bit && desktop.ten_bit_selection;
    }
    if desktop.codec != decision.codec {
        return Err(unsupported(anyhow::anyhow!(
            "host did not negotiate {}; update the host or select H.264",
            decision.codec.label()
        )));
    }
    tracing::info!(
        codec = decision.codec.label(),
        chroma_444 = desktop.chroma_444,
        ten_bit = desktop.ten_bit,
        reason = %decision.reason,
        host_hardware = ?desktop.hardware_codecs,
        "session video codec"
    );
    let video = remote
        .track(desktop.codec.track())?
        .subscribe(media::video_subscription())
        .await?;
    let updates = remote
        .track("updates")?
        .subscribe(
            moq_net::track::Subscription::default()
                .with_ordered(true)
                .with_group_start(0)
                .with_priority(media::UPDATES_PRIORITY),
        )
        .await?;
    let audio = if desktop.audio {
        Some(
            remote
                .track(audio_settings.track())?
                .subscribe(media::audio_subscription())
                .await?,
        )
    } else {
        None
    };
    Ok(Link {
        host_fingerprint: pairing.fingerprint.to_ascii_lowercase(),
        path,
        _relay: relay,
        _p2p: p2p,
        remote,
        ssh_agent,
        session,
        _origin: outgoing,
        _broadcast: broadcast,
        input,
        pointer,
        video,
        desktop,
        codec_reason: decision.reason,
        input_sequence,
        updates,
        audio,
        audio_settings,
        audio_notice,
        video_notice,
        microphone,
    })
}

async fn send_input(
    mut track: moq_net::track::Producer,
    mut pointer: moq_net::track::Producer,
    pointer_datagrams: bool,
    mut events: mpsc::Receiver<Event>,
    first_sequence: u64,
) -> Result<()> {
    let mut sequence = first_sequence;
    let mut group = track.append_group()?;
    let mut heartbeat = tokio::time::interval(Duration::from_millis(500));
    let mut motion_id = 0u64;
    let mut after_input = 0;
    // Latest datagram motion not yet repeated on the ordered track.
    let mut unconfirmed: Option<(u64, Event)> = None;
    let mut write = |group: &mut moq_net::group::Producer,
                     sequence: &mut u64,
                     event: Event,
                     motion: Option<u64>|
     -> Result<()> {
        if *sequence > 0 && sequence.is_multiple_of(256) {
            group.finish()?;
            *group = track.append_group()?;
        }
        group.write_frame(
            moq_net::Timestamp::now(),
            serde_json::to_vec(&Input {
                sequence: *sequence,
                event,
                motion,
            })?,
        )?;
        *sequence += 1;
        Ok(())
    };
    loop {
        let event = tokio::select! {
            event = events.recv() => match event { Some(event) => event, None => break },
            _ = heartbeat.tick() => Event::Ping,
        };
        if !pointer_datagrams {
            write(&mut group, &mut sequence, event, None)?;
            continue;
        }
        match event {
            Event::Motion { .. } | Event::MonitorMotion { .. } => {
                // Latest-wins and never retransmitted: a lost motion packet
                // cannot hold up keys queued behind it on the ordered track.
                motion_id += 1;
                pointer.append_datagram(
                    moq_net::Timestamp::now(),
                    serde_json::to_vec(&protocol::PointerInput {
                        motion: motion_id,
                        after_input,
                        event: event.clone(),
                    })?,
                )?;
                unconfirmed = Some((motion_id, event));
            }
            Event::Button { .. }
            | Event::Scroll { .. }
            | Event::ScrollSmooth { .. }
            | Event::RelativeMotion { .. } => {
                // Clicks and wheel steps land where the pointer was: repeat the
                // latest position reliably, in order, right before them.
                if let Some((id, motion)) = unconfirmed.take() {
                    write(&mut group, &mut sequence, motion, Some(id))?;
                }
                write(&mut group, &mut sequence, event, None)?;
                after_input = sequence;
            }
            event => write(&mut group, &mut sequence, event, None)?,
        }
    }
    group.finish()?;
    Ok(())
}

struct Network(tokio::task::JoinHandle<Result<()>>);
impl Drop for Network {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// This client's hardware decoders for `--codec auto` (H.265, AV1),
/// `--chroma-444 auto` (H.265 4:4:4) and `--ten-bit auto` (H.265/AV1 Main
/// 10), SDR only; probed once per process, so call it before connecting.
fn client_decoders(options: &Options) -> stream_settings::ClientDecoders {
    let mut decoders = stream_settings::ClientDecoders::default();
    if options.software_decoder || options.dynamic_range != protocol::DynamicRange::Sdr {
        return decoders;
    }
    let probe = |format: media::VideoFormat| {
        media::hardware_decoder(format).unwrap_or_else(|error| {
            tracing::info!(%error, codec = ?format.codec, chroma444 = format.chroma444, ten_bit = format.ten_bit, "no decoder for automatic codec choice");
            None
        })
    };
    if options.codec == stream_settings::CodecChoice::Auto {
        decoders.hevc = probe(protocol::VideoCodec::H265.into());
        decoders.av1 = probe(protocol::VideoCodec::Av1.into());
    }
    if options.chroma_444 == stream_settings::FormatChoice::Auto {
        decoders.hevc_444 = probe(media::VideoFormat {
            codec: protocol::VideoCodec::H265,
            chroma444: true,
            ..Default::default()
        });
    }
    if options.ten_bit == stream_settings::FormatChoice::Auto {
        let ten_bit = |codec| media::VideoFormat {
            codec,
            ten_bit: true,
            ..Default::default()
        };
        decoders.hevc_10 = probe(ten_bit(protocol::VideoCodec::H265));
        decoders.av1_10 = probe(ten_bit(protocol::VideoCodec::Av1));
    }
    decoders
}

pub fn run(mut options: Options, runtime: &Runtime) -> Result<()> {
    {
        let _runtime = runtime.enter();
        crate::prometheus::start_logged(
            crate::prometheus::Role::Client,
            options.prometheus.prometheus.as_deref(),
            crate::prometheus::CLIENT_SPARE,
            None,
        );
    }
    if options.pairing_file.is_none() && options.ticket_file.is_none() {
        let saved =
            crate::host_command::Target::by_address(&options.address, options.relay.is_some())?;
        options.pairing_file = Some(saved.pairing_file);
        if let Some(relay) = saved.relay {
            options.relay = Some(relay.url);
            options.relay_fingerprint = relay.fingerprint;
            options.relay_key = relay.key;
            options.route = Some(saved.route);
        }
    }
    let mut layout = multi_display::Layout::default();
    if options.headless_frames.is_some() {
        prepare(&options)?;
        let link = runtime
            .block_on(async {
                tokio::time::timeout(
                    options.connect_timeout(),
                    connect(&options, &Progress::none()),
                )
                .await
            })
            .context("connection timed out")??;
        return match run_session(&mut options, runtime, link, &mut layout, None)? {
            SessionEnd::Stopped(stopped) => Err(anyhow::anyhow!(stopped.detail)),
            _ => Ok(()),
        };
    }
    // One window for the whole session: it shows the connection card while
    // not connected and stays open when the connection drops.
    let mut window = session_window(&options)?;
    register_render_wake();
    let (signal_sender, signals) = std::sync::mpsc::channel();
    crate::net_watch::start(signal_sender.clone(), wake_render_loop, runtime);
    let kind = crate::connection::Kind {
        auto: options.reconnect,
        single_use: options.single_use || options.ticket_file.is_some(),
        agent: options.forward_ssh_agent,
    };
    let (mut machine, mut command) = match prepare(&options) {
        Ok(()) => crate::connection::Machine::start(kind),
        Err(error) if options.exit_after_frames.is_some() => return Err(error),
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "cannot connect with these settings"
            );
            (
                crate::connection::Machine::blocked(kind, format!("{error:#}")),
                crate::connection::Command::Redraw,
            )
        }
    };
    let mut backdrop = Backdrop::None;
    loop {
        let between = Between {
            runtime,
            signals: &signals,
            signal_sender: &signal_sender,
        };
        let link = match between.run(
            &mut window,
            &mut options,
            &mut machine,
            command,
            &mut backdrop,
        )? {
            Next::Connected(link) => *link,
            Next::Close => return Ok(()),
            Next::SignIn => {
                drop(window);
                return open_sign_in(&options, machine.identity_changed());
            }
        };
        machine.connected();
        crate::prometheus::client::connected();
        // The new session presents on its own layer.
        backdrop = Backdrop::None;
        let mut session_options = options.clone();
        layout.connect(&link.host_fingerprint, options.ticket_file.is_none());
        if options.monitor.is_none() && !options.privacy {
            session_options.monitor = layout.primary(&link.desktop);
        }
        let end = run_session(
            &mut session_options,
            runtime,
            link,
            &mut layout,
            Some(&mut window),
        );
        // Settings changed in the session (its Stream settings panel) stay
        // for the reconnects that follow.
        let previous = std::mem::replace(&mut options, session_options);
        options.monitor = previous.monitor;
        // A scripted run (`--exit-after-frames`) has nobody to answer the
        // card: a session that stops before its frames is its failure.
        let end = match end {
            Ok(SessionEnd::Stopped(stopped)) if options.exit_after_frames.is_some() => {
                return Err(anyhow::anyhow!(stopped.detail)
                    .context("the session stopped before --exit-after-frames was reached"));
            }
            Err(error) if options.exit_after_frames.is_some() => return Err(error),
            end => end,
        };
        use crate::connection::Ended;
        crate::prometheus::client::ended(match &end {
            Ok(SessionEnd::Closed) => "closed",
            Ok(SessionEnd::Reconnect) => "requested",
            Ok(SessionEnd::Restart(_)) => "settings",
            Ok(SessionEnd::Stopped(stopped)) => {
                crate::prometheus::client::end_label(&stopped.ended)
            }
            Err(error) if error.downcast_ref::<crate::connection::Lost>().is_some() => "dropped",
            Err(_) => "failed",
        });
        command = match end {
            Ok(SessionEnd::Closed) => return Ok(()),
            Ok(SessionEnd::Reconnect) => machine.ended(Ended::Requested, None),
            Ok(SessionEnd::Restart(status)) => {
                // A new codec or decoder is probed before connecting, as at
                // start; settings this client cannot use fall back.
                let status = match prepare(&options) {
                    Ok(()) => status,
                    Err(error) => {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "new stream settings unusable"
                        );
                        let resume = options.resume_keyboard_capture;
                        options = previous;
                        options.resume_keyboard_capture = resume;
                        format!(
                            "These stream settings don't work on this device ({error:#}). Reconnecting with the previous ones."
                        )
                    }
                };
                machine.ended(Ended::Settings(status), None)
            }
            Ok(SessionEnd::Stopped(stopped)) => {
                let Stopped {
                    ended,
                    detail,
                    backdrop: last,
                } = *stopped;
                backdrop = last;
                machine.ended(ended, Some(detail))
            }
            Err(error) => {
                let ended = session_error(&error);
                tracing::warn!(
                    error = format!("{error:#}"),
                    ?ended,
                    "session stopped; the window stays open"
                );
                machine.ended(ended, Some(format!("{error:#}")))
            }
        };
    }
}

/// How a running session stopped: as the host said
/// (`Update::SessionEnded`), or, without a word from it, a drop. Hosts that
/// predate `SessionEnded` end sessions without one, so their kicks read as
/// drops (docs/reconnecting.md, "Host compatibility").
fn stopped_by(
    host_ended: Option<(protocol::EndReason, Option<String>)>,
) -> crate::connection::Ended {
    match host_ended {
        Some((reason, text)) => crate::connection::Ended::ByHost { reason, text },
        None => crate::connection::Ended::Dropped,
    }
}

/// How a session that failed stopped: a lost connection (marked
/// [`crate::connection::Lost`]) is a drop and may reconnect; a host that
/// did not serve it as asked (marked `Failure::Unsupported`) is the host's;
/// anything else failed in this client.
fn session_error(error: &anyhow::Error) -> crate::connection::Ended {
    use crate::connection::{Ended, Failure, failure};
    if error.downcast_ref::<crate::connection::Lost>().is_some() {
        Ended::Dropped
    } else if failure(error) == Some(Failure::Unsupported) {
        Ended::Unsupported
    } else {
        Ended::Failed
    }
}

/// Wait for the host's desktop and read its metadata.
///
/// A typed refusal in its place ([`protocol::Refused`]) fails with
/// [`Failure::Refused`](crate::connection::Failure::Refused): only that may
/// ask for a sign-in. The connection closing first without one is a drop
/// ([`Failure::Unreachable`](crate::connection::Failure::Unreachable)) and
/// is tried again: hosts that predate refusals close the same way when
/// they restart, lose the network or decline a guest.
async fn desktop_metadata<E: std::fmt::Display>(
    incoming: &moq_net::origin::Producer,
    closed: impl std::future::Future<Output = E>,
) -> Result<(moq_net::broadcast::Consumer, Desktop)> {
    use crate::connection::Failure;
    tokio::pin!(closed);
    let dropped = |error: E, when: &str| {
        anyhow::anyhow!("{error}")
            .context(Failure::Unreachable)
            .context(format!(
                "the host closed the connection {when}; trying again"
            ))
    };
    let incoming_broadcasts = incoming.consume();
    let announced = incoming_broadcasts.announced_broadcast("desktop");
    tokio::pin!(announced);
    // Only for the log: a guest's connection waits, without a limit, until
    // the host's owner approves it (docs/guests.md).
    let waiting = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(waiting);
    let mut logged = false;
    let remote = loop {
        break tokio::select! {
            result = &mut announced => result.context("host did not announce desktop")?,
            error = &mut closed => return Err(dropped(error, "before the desktop was announced")),
            _ = &mut waiting, if !logged => {
                tracing::info!("waiting for the host; a guest's connection waits until the host approves it");
                logged = true;
                continue;
            }
        };
    };
    let metadata = tokio::select! {
        result = async {
            let mut metadata = remote.track("desktop")?.subscribe(None).await?;
            let mut group = metadata.recv_group().await?.context("desktop metadata missing")?;
            protocol::read_frame(&mut group, protocol::MAX_CONTROL).await?.context("empty desktop metadata")
        } => result?,
        error = &mut closed => return Err(dropped(error, "before desktop negotiation")),
    };
    if let Some(refused) = protocol::Refused::parse(&metadata) {
        return Err(crate::refusal::error(&refused));
    }
    Ok((remote, serde_json::from_slice(&metadata)?))
}

/// Exit status of a session that asks the launcher to sign in again
/// (src/launcher/sessions.rs).
pub const SIGN_IN_EXIT: i32 = 3;
/// Exit status of a session whose host's identity changed and that asks
/// the launcher to pair again (src/launcher/sessions.rs).
pub const PAIR_AGAIN_EXIT: i32 = 4;

/// The card's Sign in: the launcher that started this session opens its
/// sign-in for the desktop (it reads this window's exit status); if that
/// launcher has quit, or there was none, a new launcher opens at the
/// desktop's sign-in ([`crate::launcher::SIGN_IN_ENV`]).
/// `pair_again`: the host's identity changed (the card's Pair again…), so
/// the launcher warns and may replace the approved identity.
fn open_sign_in(options: &Options, pair_again: bool) -> Result<()> {
    if std::env::var_os("TELEPORT_LAUNCHER_SESSION").is_some() {
        match tell_launcher(&mut std::io::stdout().lock(), &options.address) {
            Ok(()) => std::process::exit(if pair_again {
                PAIR_AGAIN_EXIT
            } else {
                SIGN_IN_EXIT
            }),
            // Its end of this window's output is closed: nobody would
            // read the exit status, and the window would just vanish.
            Err(error) => {
                tracing::info!(%error, "the launcher is gone; opening Teleport to sign in")
            }
        }
    }
    launcher_at_sign_in(crate::self_exe()?, &options.address, pair_again)
        .spawn()
        .context("could not open Teleport to sign in")?;
    Ok(())
}

/// Tell the launcher that started this window (its pipe on our stdout)
/// that a sign-in is wanted: fails once that launcher has quit (the pipe's
/// reader is gone, so the write fails with a broken pipe).
fn tell_launcher(launcher: &mut impl std::io::Write, address: &str) -> std::io::Result<()> {
    writeln!(launcher, "sign-in requested for {address}")?;
    launcher.flush()
}

/// `teleport launcher`, opening at `address`'s sign-in.
fn launcher_at_sign_in(
    exe: std::path::PathBuf,
    address: &str,
    pair_again: bool,
) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    if pair_again {
        command.env(crate::launcher::PAIR_AGAIN_ENV, "1");
    } else {
        command.env_remove(crate::launcher::PAIR_AGAIN_ENV);
    }
    command
        .arg("launcher")
        .env(crate::launcher::SIGN_IN_ENV, address)
        // Not a session of the new launcher's: it must not look like one.
        .env_remove("TELEPORT_LAUNCHER_SESSION")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    command
}

/// How the time between sessions ended.
enum Next {
    Connected(Box<Link>),
    Close,
    SignIn,
}

/// The desktop's name as the window title shows it.
fn desktop_label(options: &Options) -> String {
    let title = window_title(options);
    title
        .trim_end_matches(" - Teleport - Remote Desktop")
        .to_owned()
}

/// The saved desktop's Wake-on-LAN information, with every profile for its
/// wake relays.
fn saved_wake(
    options: &Options,
) -> Option<(crate::profiles::Profile, Vec<crate::profiles::Profile>)> {
    if options.ticket_file.is_some() {
        return None;
    }
    let profiles = crate::profiles::load().ok()?;
    let profile = profiles
        .iter()
        .find(|profile| {
            profile.address == options.address
                && profile
                    .wake
                    .as_ref()
                    .is_some_and(|wake| wake.mac().is_some())
        })?
        .clone();
    Some((profile, profiles))
}

/// Aborts a task when dropped.
struct Abort<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for Abort<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The window between sessions: the connection card over the last frame,
/// attempts started on signals (`crate::connection`).
struct Between<'a> {
    runtime: &'a Runtime,
    signals: &'a std::sync::mpsc::Receiver<crate::connection::Signal>,
    signal_sender: &'a std::sync::mpsc::Sender<crate::connection::Signal>,
}

impl Between<'_> {
    fn run(
        &self,
        window: &mut SessionWindow,
        options: &mut Options,
        machine: &mut crate::connection::Machine,
        first: crate::connection::Command,
        backdrop: &mut Backdrop,
    ) -> Result<Next> {
        use crate::connection::{Action, Command, Signal, Stage};
        use crate::connection_card::{Card, Interaction, Layout, Palette};
        let (sdl, video, canvas) = window;
        // Changes from before this card are no news to it.
        while self.signals.try_recv().is_ok() {}
        let ttf = sdl2::ttf::init().map_err(anyhow::Error::msg)?;
        let mut card = Card::new(&ttf);
        let mut pump = sdl.event_pump().map_err(anyhow::Error::msg)?;
        let creator = canvas.texture_creator();
        let wake = saved_wake(options);
        let context = crate::connection::Context {
            name: desktop_label(options),
            wake: wake.is_some(),
            relay: options.relay.is_some(),
        };
        let mut theme = crate::appearance::Theme::system();
        let mut theme_refresh: Option<std::sync::mpsc::Receiver<crate::appearance::Theme>> = None;
        let mut interaction = Interaction::default();
        let mut layout = Layout::default();
        let mut keyboard_focus = false;
        let mut attempt: Option<(
            Abort<Result<Link>>,
            std::sync::Arc<std::sync::atomic::AtomicU8>,
        )> = None;
        let mut waking: Option<Abort<bool>> = None;
        // Relay presence: a host coming online is a signal to connect.
        let _presence = self.watch_presence(options);
        let mut backdrop_texture = match &*backdrop {
            Backdrop::Pixels {
                width,
                height,
                rgba,
            } => {
                let mut texture =
                    creator.create_texture_static(PixelFormatEnum::RGBA32, *width, *height)?;
                texture.update(None, rgba, *width as usize * 4)?;
                Some(texture)
            }
            _ => None,
        };
        if let Backdrop::Metal { presenter, .. } = backdrop {
            // The session's own layers (toolbar, stats, cursor) go.
            for layer in crate::hdr_present::UiLayer::ALL {
                presenter.set_layer(layer, None)?;
            }
        }
        let mut commands = std::collections::VecDeque::from([first]);
        let mut dirty = true;
        loop {
            WAKE_QUEUED.store(false, Ordering::Release);
            let now = Instant::now();
            while let Some(command) = commands.pop_front() {
                dirty = true;
                match command {
                    Command::Nothing | Command::Redraw => {}
                    Command::Attempt => {
                        options.forward_ssh_agent = machine.agent();
                        let stage = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
                        let reported = stage.clone();
                        let progress = Progress(Some(std::sync::Arc::new(move |stage: Stage| {
                            reported.fetch_max(stage as u8, Ordering::AcqRel);
                            wake_render_loop();
                        })));
                        let options = options.clone();
                        tracing::info!(address = %options.address, "connecting");
                        attempt = Some((
                            Abort(self.runtime.spawn(async move {
                                let result = tokio::time::timeout(
                                    options.connect_timeout(),
                                    connect(&options, &progress),
                                )
                                .await
                                .map_err(|_| {
                                    anyhow::anyhow!("connection timed out")
                                        .context(crate::connection::Failure::Unreachable)
                                })
                                .and_then(|result| result);
                                wake_render_loop();
                                result
                            })),
                            stage,
                        ));
                    }
                    Command::Close => return Ok(Next::Close),
                    Command::SignIn => return Ok(Next::SignIn),
                    Command::Wake => {
                        if let Some((profile, profiles)) = wake.clone() {
                            waking = Some(Abort(self.runtime.spawn(async move {
                                // The existing Wake: magic packets, then wait
                                // (bounded) for the desktop to answer.
                                let awake = crate::wake::wake_saved(
                                    profile,
                                    profiles,
                                    Duration::from_secs(120),
                                    |status| tracing::info!(%status, "waking the desktop"),
                                )
                                .await
                                .unwrap_or_else(|error| {
                                    tracing::warn!(error = format!("{error:#}"), "wake failed");
                                    false
                                });
                                wake_render_loop();
                                awake
                            })));
                        }
                    }
                    Command::Copy => {
                        if let Some(detail) = machine.detail() {
                            let _ = video.clipboard().set_clipboard_text(detail);
                        }
                    }
                }
            }
            if let Some((task, stage)) = &attempt {
                let reached = match stage.load(Ordering::Acquire) {
                    2 => Some(Stage::Starting),
                    1 => Some(Stage::SigningIn),
                    _ => None,
                };
                if let Some(reached) = reached {
                    commands.push_back(machine.stage(reached));
                }
                if task.0.is_finished() {
                    let (task, _) = attempt.take().expect("attempt checked above");
                    let result = self
                        .runtime
                        .block_on(async { (&mut { task }.0).await })
                        .map_err(anyhow::Error::from)
                        .and_then(|result| result);
                    match result {
                        Ok(link) => return Ok(Next::Connected(Box::new(link))),
                        // Scripted runs (`--exit-after-frames`): nobody
                        // answers the card, so the failure is the result.
                        Err(error) if options.exit_after_frames.is_some() => {
                            return Err(error.context("could not connect"));
                        }
                        Err(error) => {
                            tracing::warn!(error = format!("{error:#}"), "connection failed");
                            commands.push_back(machine.failed(
                                crate::connection::failure(&error),
                                format!("{error:#}"),
                                now,
                            ));
                        }
                    }
                }
            }
            if waking.as_ref().is_some_and(|task| task.0.is_finished()) {
                let task = waking.take().expect("checked above");
                let awake = self
                    .runtime
                    .block_on(async { (&mut { task }.0).await })
                    .unwrap_or(false);
                commands.push_back(machine.woke(awake));
            }
            while let Ok(signal) = self.signals.try_recv() {
                tracing::debug!(?signal, "reconnect signal");
                commands.push_back(machine.signal(signal, now));
            }
            if machine.fallback_at().is_some_and(|at| at <= now) {
                commands.push_back(machine.signal(Signal::Fallback, now));
            }
            if let Some(next) = theme_refresh
                .as_ref()
                .and_then(|refresh| refresh.try_recv().ok())
            {
                theme = next;
                theme_refresh = None;
                dirty = true;
            }
            if !commands.is_empty() {
                continue;
            }
            if dirty {
                dirty = false;
                let view = machine.view(&context);
                let output = canvas.output_size().map_err(anyhow::Error::msg)?;
                let window_size = canvas.window().size();
                let scale = output.0 as f32 / window_size.0.max(1) as f32;
                let shown = Interaction {
                    focus: interaction.focus.filter(|_| keyboard_focus),
                    ..interaction
                };
                let (image, placed) =
                    card.render(&view, shown, Palette::of(theme), output, scale)?;
                layout = placed;
                draw_between(
                    canvas,
                    &creator,
                    backdrop,
                    backdrop_texture.as_mut(),
                    &image,
                    theme,
                )?;
            }
            // Sleep until something happens: input, a wake from an attempt,
            // a signal or a theme read. Only the bounded fallback retry has
            // a deadline (see `crate::connection::fallback_delay`).
            let event = match machine.fallback_at() {
                Some(at) => {
                    let wait = at.saturating_duration_since(Instant::now());
                    pump.wait_event_timeout(wait.as_millis().clamp(1, u128::from(u32::MAX)) as u32)
                }
                None => Some(pump.wait_event()),
            };
            let scale = {
                let output = canvas.output_size().map_err(anyhow::Error::msg)?;
                output.0 as f32 / canvas.window().size().0.max(1) as f32
            };
            let at = |x: i32, y: i32| ((x as f32 * scale) as i32, (y as f32 * scale) as i32);
            for event in event.into_iter().chain(pump.poll_iter()) {
                match event {
                    SdlEvent::Quit { .. } => return Ok(Next::Close),
                    SdlEvent::Window { win_event, .. } => match win_event {
                        WindowEvent::Close => return Ok(Next::Close),
                        WindowEvent::FocusGained => {
                            commands.push_back(machine.signal(Signal::FocusGained, Instant::now()));
                            if theme_refresh.is_none() {
                                // Reading the system theme can take a moment.
                                let (sender, receiver) = std::sync::mpsc::channel();
                                theme_refresh = Some(receiver);
                                std::thread::spawn(move || {
                                    let _ = sender.send(crate::appearance::Theme::system());
                                    wake_render_loop();
                                });
                            }
                        }
                        WindowEvent::Leave => {
                            if interaction.hover.take().is_some() {
                                dirty = true;
                            }
                        }
                        _ => dirty = true,
                    },
                    SdlEvent::MouseMotion { x, y, .. } => {
                        let (x, y) = at(x, y);
                        let hover = layout.hit(x, y);
                        if hover != interaction.hover {
                            interaction.hover = hover;
                            dirty = true;
                        }
                    }
                    SdlEvent::MouseButtonDown {
                        mouse_btn: MouseButton::Left,
                        x,
                        y,
                        ..
                    } => {
                        let (x, y) = at(x, y);
                        interaction.pressed = layout.hit(x, y);
                        interaction.hover = interaction.pressed;
                        keyboard_focus = false;
                        dirty = true;
                    }
                    SdlEvent::MouseButtonUp {
                        mouse_btn: MouseButton::Left,
                        x,
                        y,
                        ..
                    } => {
                        let (x, y) = at(x, y);
                        let released = layout.hit(x, y);
                        if let Some(action) = interaction.pressed.take()
                            && released == Some(action)
                        {
                            commands.push_back(machine.act(action));
                        }
                        dirty = true;
                    }
                    SdlEvent::KeyDown {
                        keycode: Some(key),
                        keymod,
                        repeat: false,
                        ..
                    } => match key {
                        Keycode::Escape => commands.push_back(machine.escape()),
                        Keycode::Return | Keycode::KpEnter => {
                            let action = if keyboard_focus {
                                interaction.focus
                            } else {
                                machine.view(&context).primary()
                            };
                            if let Some(action) = action {
                                commands.push_back(machine.act(action));
                            }
                        }
                        Keycode::Space if keyboard_focus => {
                            if let Some(action) = interaction.focus {
                                commands.push_back(machine.act(action));
                            }
                        }
                        Keycode::Tab => {
                            let order = layout.order();
                            if !order.is_empty() {
                                let current = interaction
                                    .focus
                                    .filter(|_| keyboard_focus)
                                    .and_then(|focus| order.iter().position(|a| *a == focus));
                                let back = keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD);
                                let next = match (current, back) {
                                    (None, false) => 0,
                                    (None, true) => order.len() - 1,
                                    (Some(index), false) => (index + 1) % order.len(),
                                    (Some(index), true) => (index + order.len() - 1) % order.len(),
                                };
                                interaction.focus = Some(order[next]);
                                keyboard_focus = true;
                                dirty = true;
                            }
                        }
                        Keycode::C
                            if keymod.intersects(
                                Mod::LGUIMOD | Mod::RGUIMOD | Mod::LCTRLMOD | Mod::RCTRLMOD,
                            ) =>
                        {
                            commands.push_back(machine.act(Action::Copy));
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }

    /// Follow the host's signed relay presence while not connected; its
    /// turning online is a [`Signal::HostOnline`].
    fn watch_presence(&self, options: &Options) -> Option<(Abort<()>, Abort<()>)> {
        let relay = options.relay.clone()?;
        let (pairing, _) = options.credential().ok()?;
        let endpoint = crate::relay::Endpoint {
            url: relay,
            fingerprint: options.relay_fingerprint.clone(),
            key: options.relay_key.clone(),
        };
        let (sender, mut receiver) = tokio::sync::watch::channel(crate::presence::State::Unknown);
        let watch = self.runtime.spawn(crate::presence::watch(
            endpoint,
            pairing.fingerprint,
            sender,
        ));
        let signals = self.signal_sender.clone();
        let forward = self.runtime.spawn(async move {
            while receiver.changed().await.is_ok() {
                if *receiver.borrow_and_update() == crate::presence::State::Online {
                    if signals.send(crate::connection::Signal::HostOnline).is_err() {
                        break;
                    }
                    wake_render_loop();
                }
            }
        });
        Some((Abort(watch), Abort(forward)))
    }
}

/// Present the card: over the retained Metal frame as a UI layer, or on the
/// SDL canvas over the last frame's pixels.
fn draw_between(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    creator: &sdl2::render::TextureCreator<sdl2::video::WindowContext>,
    backdrop: &mut Backdrop,
    pixels: Option<&mut sdl2::render::Texture<'_>>,
    image: &crate::connection_card::Image,
    theme: crate::appearance::Theme,
) -> Result<()> {
    let output = canvas.output_size().map_err(anyhow::Error::msg)?;
    if let Backdrop::Metal { presenter, frame } = backdrop {
        let (width, height) = image.size();
        let outcome = image.surface.with_lock(|rgba| {
            presenter.set_layer(
                crate::hdr_present::UiLayer::Card,
                Some(&crate::hdr_present::Overlay {
                    rect: Rect::new(0, 0, width, height),
                    width,
                    height,
                    stride: image.surface.pitch() as usize,
                    rgba,
                }),
            )
        });
        let destination = fit(frame.width, frame.height, output);
        let presented = outcome.and_then(|()| match &frame.surface {
            Some(surface) => presenter.present_surface(surface, destination, &[], output),
            None => {
                let hdr = frame
                    .hdr
                    .as_ref()
                    .context("missing high-precision planes")?;
                presenter.present(
                    &crate::hdr_present::P010Frame {
                        width: frame.width,
                        height: frame.height,
                        y: &hdr.y,
                        uv: &hdr.uv,
                        y_stride: hdr.y_stride,
                        uv_stride: hdr.uv_stride,
                    },
                    destination,
                    &[],
                    output,
                )
            }
        });
        match presented {
            Ok(_) => return Ok(()),
            Err(error) => {
                // Without its layer the SDL canvas below shows the card.
                tracing::info!(
                    error = format!("{error:#}"),
                    "last frame dropped from the card"
                );
                *backdrop = Backdrop::None;
            }
        }
    }
    canvas.set_logical_size(0, 0)?;
    canvas.set_draw_color(if pixels.is_some() {
        sdl2::pixels::Color::RGB(12, 15, 20)
    } else {
        theme.surface
    });
    canvas.clear();
    if let Some(texture) = pixels {
        canvas
            .copy(texture, None, None)
            .map_err(anyhow::Error::msg)?;
    }
    let mut overlay = creator.create_texture_from_surface(&image.surface)?;
    overlay.set_blend_mode(sdl2::render::BlendMode::Blend);
    canvas
        .copy(&overlay, None, None)
        .map_err(anyhow::Error::msg)?;
    // Test hook: the window exactly as drawn, for checking the card in the
    // real window (HiDPI, theme) without screen capture.
    if let Some(path) = std::env::var_os("TELEPORT_CARD_SNAPSHOT") {
        let (width, height) = output;
        let mut rgb = canvas
            .read_pixels(None, PixelFormatEnum::RGB24)
            .map_err(anyhow::Error::msg)?;
        save_bmp(std::path::Path::new(&path), width, height, &mut rgb)?;
    }
    canvas.present();
    Ok(())
}

/// The largest rectangle of the frame's aspect centred in `output`.
fn fit(width: u32, height: u32, output: (u32, u32)) -> Rect {
    let scale = (output.0 as f64 / width.max(1) as f64).min(output.1 as f64 / height.max(1) as f64);
    let w = (width as f64 * scale).round().max(1.0) as u32;
    let h = (height as f64 * scale).round().max(1.0) as u32;
    Rect::new(
        ((output.0 - w.min(output.0)) / 2) as i32,
        ((output.1 - h.min(output.1)) / 2) as i32,
        w,
        h,
    )
}

/// How a session ended.
enum SessionEnd {
    Closed,
    /// The toolbar's Reconnect.
    Reconnect,
    /// The Stream settings panel applies settings fixed at connect; the
    /// status for the connection card.
    Restart(String),
    /// The connection dropped or the host ended the session; the window
    /// stays open.
    Stopped(Box<Stopped>),
}

struct Stopped {
    ended: crate::connection::Ended,
    /// The technical reason, behind the card's Details.
    detail: String,
    backdrop: Backdrop,
}

/// What the connection card is drawn over: the session's last frame.
enum Backdrop {
    None,
    /// The window as it last showed the video (SDL presentation).
    Pixels {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// Metal presentation: its layer and the last frame stay; the card is a
    /// UI layer over them.
    Metal {
        presenter: Box<crate::hdr_present::HdrPresenter>,
        frame: Box<media::Image>,
    },
}

/// Checks and decoder probes before connecting (with `options` as they are
/// for this connection).
fn prepare(options: &Options) -> Result<()> {
    // Hardware probing can take several seconds. Do it before opening the remote
    // session, whose safety watchdog requires an input heartbeat every 3 seconds.
    ensure!(
        options.dynamic_range != protocol::DynamicRange::Hdr10
            || options.codec != stream_settings::CodecChoice::H264,
        "HDR10 requires --codec h265"
    );
    ensure!(
        options.dynamic_range == protocol::DynamicRange::Sdr
            || options.headless_frames.is_some()
            || cfg!(target_os = "macos"),
        "HDR presentation currently requires macOS; select an SDR stream on Linux"
    );
    options.effective_route()?;
    // `auto` may fall back to the requested codec (H.264 for SDR), so that
    // one must decode; the H.265 probe only informs the choice.
    media::prepare_decoder(
        options.software_decoder,
        media::VideoFormat {
            codec: options.codec.requested(options.dynamic_range),
            dynamic_range: options.dynamic_range,
            chroma444: false,
            ten_bit: false,
        },
    )?;
    client_decoders(options);
    Ok(())
}

/// When each `Update::Pong` arrived, stamped by the update reader so the
/// clock-offset estimate does not include render-loop scheduling.
#[derive(Clone, Default)]
struct PongArrivals(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(u64, Instant)>>>);

impl PongArrivals {
    fn record(&self, id: u64) {
        let mut arrivals = self.0.lock().unwrap();
        arrivals.push_back((id, Instant::now()));
        while arrivals.len() > 64 {
            arrivals.pop_front();
        }
    }

    /// When probe `id`'s answer arrived (now, if it was not recorded).
    fn take(&self, id: u64) -> Instant {
        let mut arrivals = self.0.lock().unwrap();
        match arrivals.iter().position(|(seen, _)| *seen == id) {
            Some(index) => arrivals
                .remove(index)
                .map_or_else(Instant::now, |(_, at)| at),
            None => Instant::now(),
        }
    }
}

async fn receive_updates(
    mut track: moq_net::track::Subscriber,
    sender: mpsc::Sender<Update>,
    pong_arrivals: PongArrivals,
) -> Result<()> {
    let mut sequence = 0;
    let mut pending = std::collections::BTreeMap::new();
    loop {
        let mut group = protocol::ordered_group(&mut track, &mut pending, sequence).await?;
        sequence += 1;
        let bytes = tokio::time::timeout(
            Duration::from_secs(3),
            protocol::read_frame(&mut group, protocol::MAX_CONTROL),
        )
        .await
        .context("host update timed out")??
        .context("empty host update")?;
        let update: Update = serde_json::from_slice(&bytes)?;
        update.validate()?;
        if let Update::Pong { id, .. } = &update {
            pong_arrivals.record(*id);
        }
        sender.send(update).await.context("session window closed")?;
        media::wake_presenter();
    }
}

type SessionWindow = (
    sdl2::Sdl,
    sdl2::VideoSubsystem,
    sdl2::render::Canvas<sdl2::video::Window>,
);

/// "<desktop> - Teleport - Remote Desktop": the desktop first, so Mission
/// Control, Cmd+Tab and task bars tell sessions apart.
fn window_title(options: &Options) -> String {
    let label = options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&options.address);
    let label: String = label.chars().filter(|c| !c.is_control()).take(80).collect();
    format!("{label} - Teleport - Remote Desktop")
}

fn session_window(options: &Options) -> Result<SessionWindow> {
    let (sdl, video) = crate::windowing::init()?;
    // Offscreen benchmarks must draw the entire stream at native size.
    let (width, height) = if video.current_video_driver() == "offscreen"
        && let Ok(size) = std::env::var("TELEPORT_BENCH_SIZE")
    {
        let display =
            stream_settings::parse_display(&format!("{size}@60000")).map_err(anyhow::Error::msg)?;
        protocol::validate_video_size(display.width, display.height)?;
        (display.width, display.height)
    } else {
        (1280, 720)
    };
    let make_window = || -> Result<sdl2::video::Window> {
        let mut window = video
            .window(&window_title(options), width, height)
            .position_centered()
            .resizable()
            .allow_highdpi()
            .build()?;
        crate::windowing::set_icon(&mut window);
        window
            .set_minimum_size(700, 240)
            .map_err(anyhow::Error::msg)?;
        Ok(window)
    };
    let canvas = if options.software_renderer {
        crate::windowing::software(make_window()?)?
    } else {
        match make_window()?.into_canvas().accelerated().build() {
            Ok(canvas) => canvas,
            Err(error) => {
                tracing::warn!(%error, "Accelerated window renderer unavailable; trying software presentation");
                crate::windowing::software(make_window()?)?
            }
        }
    };
    tracing::info!(
        backend = video.current_video_driver(),
        renderer = canvas.info().name,
        accelerated = renderer_accelerated(&canvas),
        "session window renderer"
    );
    Ok((sdl, video, canvas))
}

/// Sync of the session window's presents. By default frames are shown as
/// they arrive, so a variable-refresh display (FreeSync/G-Sync, enabled by
/// the compositor for fullscreen windows that present promptly) refreshes in
/// step with the stream and nothing queues behind a fixed vsync: adaptive
/// vsync (swap interval -1: synced when on time, a late frame tears instead
/// of waiting a refresh) where the GL driver offers it (GLX with
/// EXT_swap_control_tear), otherwise no wait at all (EGL, as on Wayland,
/// rejects -1). `--vsync` waits for every refresh instead (no tearing on
/// fixed-refresh displays). Whether VRR is active is up to the display and
/// compositor and is not visible here.
fn configure_presentation(
    video: &sdl2::VideoSubsystem,
    canvas: &sdl2::render::Canvas<sdl2::video::Window>,
    vsync: bool,
) -> &'static str {
    if vsync {
        // Any renderer; SDL maps it to the swap interval or Metal/D3D present.
        return if unsafe { sdl2::sys::SDL_RenderSetVSync(canvas.raw(), 1) } == 0 {
            "vsync (--vsync)"
        } else {
            "vsync unavailable; immediate"
        };
    }
    // SDL created the renderer without PRESENTVSYNC (interval 0). Swap
    // intervals apply to the current context, which is the renderer's.
    let gl = canvas.info().name.starts_with("opengl")
        && !unsafe { sdl2::sys::SDL_GL_GetCurrentContext() }.is_null();
    if gl
        && video
            .gl_set_swap_interval(sdl2::video::SwapInterval::LateSwapTearing)
            .is_ok()
    {
        return "adaptive vsync (late frames tear)";
    }
    if gl {
        let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);
    }
    "immediate (no vsync wait)"
}

fn renderer_accelerated(canvas: &sdl2::render::Canvas<sdl2::video::Window>) -> bool {
    canvas.info().flags & sdl2::sys::SDL_RendererFlags::SDL_RENDERER_ACCELERATED as u32 != 0
}

fn graphics_renderer(video: &sdl2::VideoSubsystem) -> Option<String> {
    // ACCELERATED describes the renderer API, not the physical GPU. Never take
    // ownership of this context: SDL's renderer owns and destroys it.
    #[cfg(target_os = "linux")]
    unsafe {
        if sdl2::sys::SDL_GL_GetCurrentContext().is_null() {
            return None;
        }
        let address = video.gl_get_proc_address("glGetString");
        if address.is_null() {
            return None;
        }
        let get_string: unsafe extern "system" fn(u32) -> *const u8 = std::mem::transmute(address);
        let renderer = get_string(0x1F01); // GL_RENDERER with SDL's current context.
        if renderer.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(renderer.cast())
                .to_string_lossy()
                .into_owned(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = video;
        None
    }
}

fn supports_nv12(canvas: &sdl2::render::Canvas<sdl2::video::Window>) -> bool {
    if !renderer_accelerated(canvas)
        || !canvas
            .info()
            .texture_formats
            .contains(&PixelFormatEnum::NV12)
    {
        return false;
    }
    set_nv12_conversion();
    let creator = canvas.texture_creator();
    let probe = (|| -> Result<()> {
        let mut texture = creator.create_texture_streaming(PixelFormatEnum::NV12, 16, 16)?;
        update_nv12(
            &mut texture,
            &media::Nv12Image {
                y: vec![16; 256],
                uv: vec![128; 128],
                y_stride: 16,
                uv_stride: 16,
            },
            16,
            16,
        )
    })();
    if let Err(error) = probe {
        tracing::warn!(%error, "NV12 texture upload unavailable; retaining RGB presentation");
        false
    } else {
        true
    }
}

pub(crate) fn set_nv12_conversion() {
    // SDL2-compat can attach colorspace at texture creation, so set this before
    // creating the texture as well as before uploading it.
    unsafe {
        sdl2::sys::SDL_SetYUVConversionMode(
            sdl2::sys::SDL_YUV_CONVERSION_MODE::SDL_YUV_CONVERSION_BT709,
        );
    }
}

fn update_nv12(
    texture: &mut sdl2::render::Texture<'_>,
    frame: &media::Nv12Image,
    width: u32,
    height: u32,
) -> Result<()> {
    protocol::validate_video_size(width, height)?;
    ensure!(
        width.is_multiple_of(2) && height.is_multiple_of(2),
        "NV12 requires even dimensions"
    );
    for (plane, stride, rows) in [
        (&frame.y, frame.y_stride, height as usize),
        (&frame.uv, frame.uv_stride, height as usize / 2),
    ] {
        let required = stride
            .checked_mul(rows - 1)
            .and_then(|size| size.checked_add(width as usize))
            .context("NV12 plane size overflow")?;
        ensure!(
            stride >= width as usize && stride <= i32::MAX as usize && plane.len() >= required,
            "invalid NV12 plane layout"
        );
    }
    let query = texture.query();
    ensure!(
        query.format == PixelFormatEnum::NV12 && query.width == width && query.height == height,
        "NV12 texture does not match the frame"
    );
    // Decoder output explicitly negotiates limited-range BT.709. SDL's AUTO
    // heuristic chooses by dimensions, which is wrong for resized HD sources.
    // Safety: the live texture and both checked, stride-aware planes outlive
    // this synchronous upload; SDL receives no pointers to temporary storage.
    let result = unsafe {
        sdl2::sys::SDL_SetYUVConversionMode(
            sdl2::sys::SDL_YUV_CONVERSION_MODE::SDL_YUV_CONVERSION_BT709,
        );
        sdl2::sys::SDL_UpdateNVTexture(
            texture.raw(),
            std::ptr::null(),
            frame.y.as_ptr(),
            frame.y_stride as i32,
            frame.uv.as_ptr(),
            frame.uv_stride as i32,
        )
    };
    ensure!(result == 0, "NV12 upload failed: {}", sdl2::get_error());
    Ok(())
}

/// Save the host's wake info (G23) on the saved desktop at this address,
/// if that desktop pins the identity this session authenticated.
fn remember_wake(options: &Options, desktop: &Desktop) {
    let Some(wake) = &desktop.wake else {
        return;
    };
    let result = (|| {
        anyhow::ensure!(
            options.ticket_file.is_none(),
            "ticket sessions are not saved"
        );
        let pairing = Pairing::read(options.pairing_file.as_ref().context("no saved sign-in")?)?;
        let mut profiles = crate::profiles::load()?;
        crate::profiles::set_wake(&options.address, &pairing.fingerprint, wake, &mut profiles)
    })();
    match result {
        Ok(true) => tracing::info!(summary = wake.summary(), "saved how to wake this desktop"),
        Ok(false) => (),
        Err(error) => tracing::debug!(error = format!("{error:#}"), "wake info not saved"),
    }
}

fn metal_candidate(setting: Option<&str>, direct: bool, format: media::VideoFormat) -> bool {
    // The legacy backend cannot switch a running decoder to CPU frames.
    // Keep it and unverified codecs opt-in. Unknown overrides fail closed.
    let requested = match setting {
        None => {
            direct
                && matches!(
                    format.codec,
                    protocol::VideoCodec::H264 | protocol::VideoCodec::H265
                )
        }
        Some("1") => true,
        Some(_) => false,
    };
    requested
        && format.dynamic_range == protocol::DynamicRange::Sdr
        && !format.ten_bit
        && !format.chroma444
}

#[test]
fn metal_default_requires_a_recoverable_sdr_path() {
    let mut format = media::VideoFormat::default();
    assert!(metal_candidate(None, true, format));
    assert!(!metal_candidate(Some("0"), true, format));
    assert!(!metal_candidate(None, false, format));
    assert!(metal_candidate(Some("1"), false, format));
    format.codec = protocol::VideoCodec::H265;
    assert!(metal_candidate(None, true, format));
    format.ten_bit = true;
    assert!(!metal_candidate(Some("1"), true, format));
    format.ten_bit = false;
    format.chroma444 = true;
    assert!(!metal_candidate(None, true, format));
    format.chroma444 = false;
    format.dynamic_range = protocol::DynamicRange::Hdr10;
    assert!(!metal_candidate(Some("1"), true, format));
    format.dynamic_range = protocol::DynamicRange::Sdr;
    format.codec = protocol::VideoCodec::Av1;
    assert!(!metal_candidate(None, true, format));
}

fn native_surface_enabled(options: &Options, format: media::VideoFormat) -> Result<bool> {
    if !cfg!(target_os = "macos")
        || options.software_decoder
        || options.software_renderer
        || !metal_candidate(
            std::env::var("TELEPORT_MAC_GPU_VIDEO").ok().as_deref(),
            crate::ffmpeg::enabled()?,
            format,
        )
    {
        return Ok(false);
    }
    if !matches!(
        media::hardware_decoder(format)?.as_deref(),
        Some("videotoolbox" | "vtdec_hw")
    ) {
        tracing::warn!("VideoToolbox unavailable; using SDL upload");
        return Ok(false);
    }
    Ok(true)
}

fn fallback_from_metal(pipeline: &media::Pipeline, error: anyhow::Error) -> Result<()> {
    if !crate::ffmpeg::enabled()? {
        return Err(error);
    }
    tracing::warn!(error = %error, "Metal surface unavailable; switching this window to SDL upload");
    pipeline.download_gpu_frames()
}

fn sdr_presenter(
    window: &sdl2::video::Window,
    pipeline: &media::Pipeline,
) -> Result<Option<crate::hdr_present::HdrPresenter>> {
    match crate::hdr_present::HdrPresenter::new_sdr(window) {
        Ok(presenter) => Ok(Some(presenter)),
        Err(error) => {
            fallback_from_metal(pipeline, error)?;
            Ok(None)
        }
    }
}

/// One session in the window (none for headless runs). The window outlives
/// it: a dropped connection returns [`SessionEnd::Stopped`] with the last
/// frame, and the caller shows the connection card in the same window.
fn run_session(
    options: &mut Options,
    runtime: &Runtime,
    link: Link,
    layout: &mut multi_display::Layout,
    window: Option<&mut SessionWindow>,
) -> Result<SessionEnd> {
    let session_path = link.path;
    tracing::info!(path = session_path.as_str(), width = link.desktop.width, height = link.desktop.height, source = %link.desktop.source, "desktop connected; Ctrl+Alt+Q quits locally");
    if options.headless_frames.is_none() {
        remember_wake(options, &link.desktop);
    }
    // Choose the presentation format from the actual renderer, not the decoder
    // name. NV12 is useful only when SDL can convert it with its GPU renderer.
    let mut window_state = window;
    let prefer_nv12 = if let Some((_, _, canvas)) = window_state.as_mut() {
        // Any accelerated renderer that passes the NV12 probe (OpenGL on Linux,
        // Metal on macOS) converts on the GPU; RGB24 would cost a CPU
        // conversion of every frame (6-9 ms at 1080p).
        let enabled =
            link.desktop.dynamic_range == protocol::DynamicRange::Sdr && supports_nv12(canvas);
        tracing::info!(
            renderer = canvas.info().name,
            accelerated = renderer_accelerated(canvas),
            nv12 = enabled,
            "local video presentation"
        );
        enabled
    } else {
        // Headless runs measure the path an accelerated window uses.
        link.desktop.dynamic_range == protocol::DynamicRange::Sdr
    };
    let stream_stats = std::sync::Arc::new(crate::stats::StreamStats::default());
    crate::prometheus::client::attach(&stream_stats);
    stream_stats
        .stream_fps
        .store(link.desktop.fps.into(), Ordering::Relaxed);
    let session_codec = link.desktop.codec;
    let codec_reason = link.codec_reason.clone();
    let format = media::VideoFormat {
        codec: link.desktop.codec,
        dynamic_range: link.desktop.dynamic_range,
        chroma444: link.desktop.chroma_444,
        ten_bit: link.desktop.ten_bit,
    };
    #[cfg(target_os = "linux")]
    let zero_copy = window_state
        .as_mut()
        .and_then(|(_, _, canvas)| ZeroCopy::new(canvas, options, prefer_nv12));
    #[cfg(target_os = "linux")]
    let gpu_decoder = zero_copy.as_ref().map(ZeroCopy::decoder_name);
    #[cfg(target_os = "linux")]
    tracing::info!(
        presenter_available = zero_copy.is_some(),
        decoder = zero_copy.as_ref().map(ZeroCopy::decoder_name),
        "GPU presentation probe"
    );
    #[cfg(windows)]
    let d3d11 = window_state.as_ref().and_then(|(_, _, canvas)| {
        if !prefer_nv12
            || options.software_decoder
            || options.software_renderer
            || format.ten_bit
            || format.chroma444
            || format.dynamic_range != protocol::DynamicRange::Sdr
            || std::env::var("TELEPORT_ZERO_COPY").as_deref() == Ok("0")
        {
            return None;
        }
        crate::ffmpeg::d3d11::Presenter::new(canvas)
    });
    #[cfg(windows)]
    let gpu_decoder = d3d11.as_ref().map(|_| "d3d11va".to_owned());
    #[cfg(not(any(windows, target_os = "linux")))]
    let gpu_decoder: Option<String> = None;
    let native_surface = window_state.is_some() && native_surface_enabled(options, format)?;
    let (pipeline, source, image) = if native_surface {
        tracing::info!("requesting GPU-resident VideoToolbox / Metal video");
        media::decoder_with_stats_presentation(
            false,
            stream_stats.clone(),
            format,
            prefer_nv12,
            true,
        )?
    } else if let Some(decoder) = gpu_decoder {
        media::decoder_with_gpu_frames(stream_stats.clone(), format, &decoder)?
    } else if prefer_nv12 {
        media::decoder_with_stats_output(
            options.software_decoder,
            stream_stats.clone(),
            format,
            true,
        )?
    } else {
        media::decoder_with_stats(options.software_decoder, stream_stats.clone(), format)?
    };
    let (events, receiver) = mpsc::channel(256);
    let feedback = events.clone();
    let mut desktop = link.desktop.clone();
    ensure!(
        !options.smoke_audio || desktop.audio,
        "host did not offer audio"
    );
    let (updates_sender, mut updates) = mpsc::channel(32);
    let mut decoded_audio = None;
    // With a microphone, host audio coming out of the speakers can reach it:
    // the player then feeds the microphone's echo canceller.
    let echo_cancel = options.mic && options.echo_cancel && desktop.microphone;
    let mut audio = if link.audio.is_some() {
        if options.headless_frames.is_some() {
            let (pipeline, source, counter) =
                crate::audio::decoder_for_headless(link.audio_settings)?;
            decoded_audio = Some(counter);
            Some((pipeline, source))
        } else {
            Some(crate::audio::decoder(echo_cancel, link.audio_settings)?)
        }
    } else {
        None
    };
    if let Some((pipeline, _)) = &audio {
        pipeline.set_audio_muted(options.mute)?;
    }
    let mut link = link;
    let mut microphone = match link.microphone.take() {
        Some(track) if desktop.microphone => {
            match crate::audio::Microphone::start(
                options.mic_device.as_deref(),
                echo_cancel && audio.is_some() && options.headless_frames.is_none(),
                options.mic_muted,
                track,
            ) {
                Ok(microphone) => {
                    tracing::info!(
                        echo_cancel = microphone.echo_cancel(),
                        muted = microphone.muted(),
                        "sending the microphone to the host"
                    );
                    Some(microphone)
                }
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "microphone unavailable");
                    let _ = updates_sender.try_send(Update::Notice {
                        text: format!("Microphone unavailable: {error:#}"),
                    });
                    None
                }
            }
        }
        Some(_) => {
            // A guest's microphone needs the host's permission (docs/guests.md).
            let text = if desktop
                .access
                .is_some_and(|access| access.role == protocol::Role::Guest)
            {
                "The host has not allowed you to send your microphone"
            } else {
                "This host does not take a microphone (teleport host --microphone)"
            };
            tracing::warn!("{text}");
            let _ = updates_sender.try_send(Update::Notice { text: text.into() });
            None
        }
        None => None,
    };
    let audio_source = audio.as_ref().map(|(_, source)| source.clone());
    if let Some(text) = link.audio_notice.take() {
        let _ = updates_sender.try_send(Update::Notice { text });
    }
    if let Some(text) = link.video_notice.take() {
        let _ = updates_sender.try_send(Update::Notice { text });
    }
    let audio_settings = link.audio_settings;
    let audio_notices = updates_sender.clone();
    let local_notices = updates_sender.clone();
    let network_stats = stream_stats.clone();
    let keyframe_requests = desktop.keyframe_requests;
    let network_feedback = desktop.network_feedback;
    // IETF MoQ Transport sessions (provider relays) deliver no datagrams.
    let pointer_datagrams =
        desktop.pointer_datagrams && !options.reliable_pointer && link.session.version().is_lite();
    let remote = link.remote.clone();
    let pong_arrivals = PongArrivals::default();
    let update_pongs = pong_arrivals.clone();
    // Host stamps on video frames and its clock on probe answers (G3).
    let frame_timing = desktop.frame_timing;
    let mut clock = crate::stats::ClockSync::default();
    let mut e2e_latency = crate::stats::LatencyStats::default();
    // G4: frames go through the pacer between the decoder and the screen.
    // Smooth pacing needs the host's capture times.
    let pacing = if frame_timing {
        options.pacing
    } else {
        crate::pacing::Pacing::Latency
    };
    let mut pacer = crate::pacing::Pacer::new(pacing);
    let mut pace = crate::pacing::PaceStats::default();
    let mut network = Network(runtime.spawn(async move {
        let mut ssh_agent = link.ssh_agent;
        let _origin = link._origin;
        let _broadcast = link._broadcast;
        let result = tokio::select! {
            result = crate::ssh_agent::closed(&mut ssh_agent) => result,
            result = media::receive_video_with_stats(link.video, source, feedback, network_stats, keyframe_requests, network_feedback) => result,
            result = send_input(link.input, link.pointer, pointer_datagrams, receiver, link.input_sequence) => result,
            result = receive_updates(link.updates, updates_sender, update_pongs) => result,
            result = async {
                if let (Some(track), Some(source)) = (link.audio, audio_source)
                    && let Err(error) = crate::audio::receive(track, source, audio_settings).await {
                        tracing::warn!(%error, "remote audio stopped; desktop remains connected");
                        let _ = audio_notices.send(Update::Notice { text: "Audio stopped; reconnect to retry audio".into() }).await;
                        media::wake_presenter();
                }
                std::future::pending::<Result<()>>().await
            } => result,
            error = link.session.closed() => Err(anyhow::anyhow!("connection closed: {error}")),
        };
        // The render loop sleeps until woken; let it see the session end now.
        media::wake_presenter();
        result
    }));
    // The host restarts its video without the pointer once we opt in. That
    // extra `Update::Desktop` is not counted as an expected initial update
    // (it may never come if the host cannot watch its cursor); readiness
    // still waits for the requested monitor and video configuration.
    let local_cursor = desktop.local_cursor && !options.embedded_cursor;
    // macOS hosts take keyframe requests from no one, but privacy mode
    // from the features message.
    if sends_features(&desktop, options.privacy) {
        send(
            &events,
            Event::ClientFeatures {
                keyframe_requests: desktop.keyframe_requests,
                pointer_datagrams,
                local_cursor,
                // Played on the local controller (headless runs log it).
                rumble: desktop.gamepads,
                // PlayStation pads' lightbar, player LEDs and trigger effects.
                gamepad_lights: desktop.gamepad_offer().ds4 || desktop.gamepad_offer().dualsense,
                // Where to put the pointer when relative mode ends.
                cursor_positions: local_cursor,
                frame_timing,
                privacy: options.privacy && desktop.privacy_mode,
                virtual_monitor: options.virtual_monitor && desktop.virtual_monitor,
                microphone: microphone.is_some(),
                guests: desktop.guests,
                // Checked against a shared stream's format in connect_via.
                video_formats: !options.smoke_legacy_formats,
                // Removed on purpose: Update::SessionEnded says why.
                session_end: true,
            },
        )?;
    }
    if options.privacy
        && let Some(text) = privacy_refusal(&desktop)
    {
        tracing::warn!("{text}");
        let _ = local_notices.try_send(Update::Notice { text: text.into() });
    }
    if options.virtual_monitor && !desktop.virtual_monitor {
        tracing::warn!("this host cannot add a virtual monitor");
    }
    if let Some(index) = options.monitor {
        send(&events, Event::SelectMonitor { index })?;
    }
    // Stream size and rate: negotiated from this window's display with hosts
    // that support it, computed here (and clamped) for older hosts.
    let legacy_host = |desktop: &mut Desktop| {
        if options.smoke_legacy_host {
            desktop.max_fps = 0;
            desktop.display_negotiation = false;
        }
    };
    legacy_host(&mut desktop);
    let mut negotiation =
        stream_settings::Negotiation::new(options.width, options.fps, options.bitrate, &desktop);
    let mut local_display = match &window_state {
        Some((_, _, canvas)) => stream_settings::LocalDisplay::of_window(canvas),
        None => options.smoke_display.first().copied().unwrap_or_default(),
    };
    let mut requested_configuration = None;
    let expected_initial_updates =
        usize::from(options.monitor.is_some()) + usize::from(negotiation.is_some());
    if let Some(negotiation) = negotiation.as_mut() {
        ensure!(
            desktop.configurable_video,
            "this host does not support video quality settings; update the host or omit --width/--fps/--bitrate"
        );
        let outgoing = negotiation.outgoing(&desktop, local_display);
        if let Some(text) = outgoing.notice {
            tracing::warn!(%text, "host limits the frame rate");
            let _ = local_notices.try_send(Update::Notice { text });
        }
        requested_configuration = outgoing.requested;
        send(&events, outgoing.event)?;
        negotiation.sent(local_display);
    }
    // `--record-metrics`: one file for this session (docs/performance.md,
    // "Recording metrics"). Dropped unfinished, it still gets a summary.
    let mut recorder = if options.record_metrics || options.metrics_dir.is_some() {
        let session = crate::metrics::Session {
            transport: session_path.as_str(),
            headless: options.headless_frames.is_some(),
            source: &desktop.source,
        };
        match crate::metrics::Recorder::start(options.metrics_dir.as_deref(), session) {
            Ok(recorder) => Some(recorder),
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "not recording metrics");
                None
            }
        }
    } else {
        None
    };
    if let Some(frames) = options.headless_frames {
        ensure!(frames > 0, "headless frame count must be positive");
        // Long network-condition runs get ~3x real time at 30 FPS.
        let deadline = Instant::now()
            + Duration::from_secs(20).max(Duration::from_millis(u64::from(frames) * 100));
        let mut count = 0;
        // Delivery timing for network-condition tests: span, longest stall and
        // freezes (gaps over 100 ms: count and total time).
        let mut freezes = 0_u64;
        let mut freeze_ms = 0_u64;
        // Received bytes and time at the halfway frame: the tail is the steady state.
        let mut halfway: Option<(u64, Instant)> = None;
        let mut first_frame_at: Option<Instant> = None;
        let mut last_frame_at: Option<Instant> = None;
        let mut max_frame_gap = Duration::ZERO;
        let mut switched = false;
        let mut clipboard_ok = false;
        // --smoke-display with a second display: the host's answer to it.
        let mut display_changed_at: Option<Desktop> = None;
        let mut frames_after_display_change = 0_u32;
        // --smoke-input-latency: probe send times by id, and completed round trips.
        let mut probes_in_flight = std::collections::BTreeMap::<u64, Instant>::new();
        // --smoke-flash: click→changed frame against a --flash-on-input host.
        let mut flash = options.smoke_flash.then(FlashTimer::default);
        // Session warnings, logged once a second like the window shows them.
        let mut warnings = crate::overlay::Warnings::new(false);
        let mut health = HealthSampler::default();
        let mut last_health = Instant::now();
        let mut warning_count = 0_usize;
        let (mut host_encode_us, mut host_encoder) = (0_u64, String::new());
        let mut probe_rtts = Vec::<Duration>::new();
        let mut next_probe = Instant::now();
        let mut probe_id = 0_u64;
        let mut motion_step = 0_u32;
        let mut last_reconfigure = Instant::now();
        let mut initial_updates = expected_initial_updates;
        let mut initial_ready = expected_initial_updates == 0;
        const CLIPBOARD_SMOKE: &str = "Teleport clipboard smoke ✓\nline 2";
        while count < frames {
            pipeline.error()?;
            if let Some((pipeline, _)) = &audio {
                pipeline.error()?;
            }
            if let Some(microphone) = &microphone {
                microphone.error()?;
            }
            check_network(&mut network, runtime)?;
            ensure!(
                Instant::now() < deadline,
                "timed out decoding frames ({count}/{frames})"
            );
            while let Ok(update) = updates.try_recv() {
                match update {
                    Update::Desktop { desktop: next } => {
                        ensure!(
                            next.version == protocol::VERSION && next.monitors.len() <= 64,
                            "invalid monitor metadata"
                        );
                        protocol::validate_video_size(next.width, next.height)?;
                        ensure!(
                            next.codec == session_codec
                                && next.dynamic_range == options.dynamic_range,
                            "host changed codec during an active session; reconnect to change codec"
                        );
                        desktop = next;
                        legacy_host(&mut desktop);
                        stream_stats
                            .stream_fps
                            .store(desktop.fps.into(), Ordering::Relaxed);
                        *image.lock().unwrap() = None;
                        pacer.clear();
                        initial_updates = initial_updates.saturating_sub(1);
                        if initial_updates == 0
                            && configuration_matches(&desktop, requested_configuration)
                            && options
                                .monitor
                                .is_none_or(|index| index == desktop.active_monitor)
                        {
                            initial_ready = true;
                        }
                    }
                    Update::Clipboard { text } => clipboard_ok = text == CLIPBOARD_SMOKE,
                    Update::Telemetry {
                        encode_us, encoder, ..
                    } => (host_encode_us, host_encoder) = (encode_us, encoder),
                    Update::Pong { id, host_us } => {
                        let arrived = pong_arrivals.take(id);
                        if let Some(sent) = probes_in_flight.remove(&id) {
                            probe_rtts.push(arrived.saturating_duration_since(sent));
                            if let Some(host_us) = host_us {
                                clock.observe(sent, arrived, host_us);
                            }
                        }
                    }
                    Update::Notice { text } => tracing::info!(%text, "host notice"),
                    Update::Cursor {
                        cursor: Some(image),
                    } => {
                        tracing::info!("remote cursor {}x{}", image.width, image.height)
                    }
                    Update::Cursor { cursor: None } => tracing::info!("remote cursor hidden"),
                    Update::CursorPosition { monitor, x, y } => {
                        tracing::debug!(monitor, x, y, "remote cursor position")
                    }
                    Update::Rumble {
                        pad,
                        low,
                        high,
                        duration_ms,
                    } => tracing::info!(pad, low, high, duration_ms, "host rumble"),
                    Update::GamepadLights {
                        pad,
                        red,
                        green,
                        blue,
                        player,
                    } => tracing::info!(pad, red, green, blue, player, "host gamepad lights"),
                    Update::GamepadTriggers { pad, right, left } => {
                        tracing::info!(pad, ?right, ?left, "host gamepad triggers")
                    }
                    Update::Access { access } => {
                        tracing::info!(role = access.role.label(), permissions = %access.permissions.label(), control = access.control.label(), others = access.others, "session access changed")
                    }
                    Update::GuestRequest { id, name, .. } => {
                        tracing::info!(request = id, guest = %name, "a guest asks to join");
                        if let Some(answer) = options.smoke_answer_guests {
                            send(
                                &events,
                                Event::ApproveGuest {
                                    id,
                                    allow: answer == SmokeAnswer::Allow,
                                },
                            )?;
                        }
                    }
                    Update::GuestRequestClosed { id } => {
                        tracing::info!(request = id, "guest request closed")
                    }
                    _ => (),
                }
            }
            // Never hold the decoder's latest-frame lock during rendering or
            // subsequent network work: it would backpressure raw frame delivery.
            let decoded = { image.lock().unwrap().take() };
            if let Some(frame) = decoded {
                let capture = frame.latency.map(|latency| latency.host.capture_us);
                pacer.push(frame, Instant::now(), capture, desktop.fps);
            }
            let next_frame = pacer.pop(Instant::now()).map(|(frame, held)| {
                pace.presented(Instant::now(), held);
                frame
            });
            if let Some(frame) = next_frame.filter(|frame| {
                initial_ready
                    && frame.decoder_recovery
                        == stream_stats
                            .decoder_recoveries
                            .load(std::sync::atomic::Ordering::Relaxed)
                    && frame.width == desktop.width
                    && frame.height == desktop.height
                    && video_generation_matches(desktop.video_start_group, frame.video_group)
            }) {
                ensure!(
                    !frame.data.is_empty()
                        || frame
                            .nv12
                            .as_ref()
                            .is_some_and(|nv12| !nv12.y.is_empty() && !nv12.uv.is_empty())
                        || frame
                            .hdr
                            .as_ref()
                            .is_some_and(|hdr| !hdr.y.is_empty() && !hdr.uv.is_empty()),
                    "empty decoded frame"
                );
                protocol::validate_video_size(frame.width, frame.height)?;
                count += 1;
                let now = Instant::now();
                if let Some(frame_latency) = &frame.latency {
                    // Headless: "presented" is when this loop takes the frame.
                    e2e_latency.presented(frame_latency, now, &clock);
                }
                health.frame(now, frame.latency.as_ref());
                if let Some(flash) = flash.as_mut() {
                    flash.frame(&frame, now);
                }
                if let Some(last) = last_frame_at {
                    max_frame_gap = max_frame_gap.max(now - last);
                    if now - last > Duration::from_millis(100) {
                        freezes += 1;
                        freeze_ms += (now - last).as_millis() as u64;
                    }
                }
                first_frame_at.get_or_insert(now);
                last_frame_at = Some(now);
                if count == frames / 2 {
                    halfway = Some((stream_stats.received_bytes.load(Ordering::Relaxed), now));
                }
                if options.smoke_clipboard && count == 5 {
                    ensure!(
                        options.clipboard && desktop.clipboard,
                        "clipboard must be enabled on both ends"
                    );
                    runtime.block_on(events.send(Event::Clipboard {
                        text: CLIPBOARD_SMOKE.into(),
                    }))?;
                    runtime.block_on(events.send(Event::ClipboardRequest))?;
                }
                if let (Some(&changed), Some(negotiation)) =
                    (options.smoke_display.get(1), negotiation.as_mut())
                {
                    if count == frames / 2 {
                        // As if the window moved to another display.
                        let outgoing = negotiation.outgoing(&desktop, changed);
                        send(&events, outgoing.event)?;
                        negotiation.sent(changed);
                        display_changed_at = Some(desktop.clone());
                    } else if display_changed_at.as_ref().is_some_and(|before| {
                        desktop.video_start_group != before.video_start_group
                            || (desktop.width, desktop.fps) != (before.width, before.fps)
                    }) && frame.width == desktop.width
                    {
                        frames_after_display_change += 1;
                    }
                }
                if options.smoke_switch_monitor {
                    if count == 5 {
                        runtime.block_on(events.send(Event::SelectMonitor { index: 1 }))?;
                    }
                    if count > 5 && frame.height > frame.width {
                        switched = true;
                    }
                }
                if options.smoke_take_control && count == 5 {
                    ensure!(desktop.guests, "this host does not share sessions");
                    send(&events, Event::TakeControl { take: true })?;
                }
                if options.smoke_secure_attention && count == 5 {
                    send(&events, Event::SecureAttention)?;
                }
                if options.smoke_guest_input && count >= 5 && count % 10 == 5 {
                    for event in [
                        Event::Motion { x: 0.25, y: 0.75 },
                        Event::Key {
                            code: 30,
                            down: true,
                        },
                        Event::Key {
                            code: 30,
                            down: false,
                        },
                        Event::Button {
                            button: 1,
                            down: true,
                        },
                        Event::Button {
                            button: 1,
                            down: false,
                        },
                        Event::GamepadConnected {
                            pad: 0,
                            name: "Smoke guest pad".into(),
                            kind: protocol::GamepadType::Xbox,
                        },
                        Event::GamepadButton {
                            pad: 0,
                            button: 0,
                            down: true,
                        },
                        Event::GamepadButton {
                            pad: 0,
                            button: 0,
                            down: false,
                        },
                        Event::GamepadDisconnected { pad: 0 },
                    ] {
                        // Real hosts would create a system-wide pad: test hosts only.
                        let pad = matches!(
                            event,
                            Event::GamepadConnected { .. }
                                | Event::GamepadButton { .. }
                                | Event::GamepadDisconnected { .. }
                        );
                        if !pad || (desktop.gamepads && desktop.source == "test") {
                            send(&events, event)?;
                        }
                    }
                }
                if options.smoke_input && count == 5 {
                    // Exercise several control group rotations before key events.
                    for _ in 0..600 {
                        runtime.block_on(events.send(Event::Ping))?;
                    }
                    let relative = desktop
                        .relative_pointer
                        .then_some(Event::RelativeMotion { dx: 25, dy: -15 });
                    // The test host accepts pad events as no-ops; a host that
                    // rejected them would end this session. Real hosts would
                    // create a system-wide uinput pad (visible to the host
                    // user's games), so smoke runs never press one there.
                    let gamepad = if desktop.gamepads && desktop.source == "test" {
                        let mut events = vec![
                            Event::GamepadConnected {
                                pad: 0,
                                name: "Smoke pad".into(),
                                kind: crate::protocol::GamepadType::Xbox,
                            },
                            Event::GamepadButton {
                                pad: 0,
                                button: 0,
                                down: true,
                            },
                            Event::GamepadAxis {
                                pad: 0,
                                axis: 0,
                                value: -12000,
                            },
                            Event::GamepadButton {
                                pad: 0,
                                button: 0,
                                down: false,
                            },
                            Event::GamepadDisconnected { pad: 0 },
                        ];
                        // A DualSense (hosts offering it) with touch and motion.
                        if desktop.gamepad_offer().dualsense {
                            events.extend([
                                Event::GamepadConnected {
                                    pad: 1,
                                    name: "Smoke DualSense".into(),
                                    kind: protocol::GamepadType::DualSense,
                                },
                                Event::GamepadTouch {
                                    pad: 1,
                                    finger: 0,
                                    down: true,
                                    x: 0.5,
                                    y: 0.25,
                                },
                                Event::GamepadMotion {
                                    pad: 1,
                                    gyro: [0.5, 0.0, -0.5],
                                    accel: [0.0, 9.8, 0.0],
                                },
                                Event::GamepadButton {
                                    pad: 1,
                                    button: 20,
                                    down: true,
                                },
                                Event::GamepadButton {
                                    pad: 1,
                                    button: 20,
                                    down: false,
                                },
                                Event::GamepadTouch {
                                    pad: 1,
                                    finger: 0,
                                    down: false,
                                    x: 0.5,
                                    y: 0.25,
                                },
                                Event::GamepadDisconnected { pad: 1 },
                            ]);
                        }
                        events
                    } else {
                        Vec::new()
                    };
                    // Back and forward, pressed and released at the centre.
                    let side_buttons = if desktop.extra_mouse_buttons {
                        [protocol::BUTTON_BACK, protocol::BUTTON_FORWARD]
                            .into_iter()
                            .flat_map(|button| {
                                [true, false].map(|down| Event::Button { button, down })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    // A wheel notch, then a trackpad gesture (smooth pixels
                    // to hosts that take them, else whole notches) and its end,
                    // through the same translation as SDL wheel events.
                    let scroll = {
                        use crate::scroll::{Scroller, Target};
                        let mut scroller = Scroller::new(
                            desktop.smooth_scroll,
                            options.scroll_speed,
                            options.scroll_direction,
                        )
                        .with_device(options.scroll_device);
                        let start = Instant::now();
                        let at = |ms| start + Duration::from_millis(ms);
                        let centre = Target::Desktop(0.5, 0.5);
                        let mut batch =
                            scroller.wheel((0, 1), (0.0, 1.0), false, centre, None, start)?;
                        for step in 0..12 {
                            batch.extend(scroller.wheel(
                                (0, 0),
                                (0.0, -0.5),
                                false,
                                centre,
                                None,
                                at(200 + step * 10),
                            )?);
                        }
                        batch.extend(scroller.poll(at(500)));
                        batch
                    };
                    for event in [Event::Motion { x: 0.5, y: 0.5 }]
                        .into_iter()
                        .chain(scroll)
                        .chain(side_buttons)
                        .chain([
                            Event::Key {
                                code: 30,
                                down: true,
                            },
                            Event::Key {
                                code: 30,
                                down: false,
                            },
                            Event::Key {
                                code: 29,
                                down: true,
                            },
                        ])
                        .chain(relative)
                        .chain(gamepad)
                    {
                        runtime.block_on(events.send(event))?;
                    }
                }
            }
            if options.smoke_reconfigure
                && count > 0
                && last_reconfigure.elapsed() >= Duration::from_millis(1500)
            {
                last_reconfigure = Instant::now();
                send(
                    &events,
                    Event::ConfigureVideo {
                        width: if desktop.width == 640 { 960 } else { 640 },
                        fps: desktop.fps,
                        bitrate: desktop.bitrate,
                    },
                )?;
            }
            if options.smoke_input_latency && count > 0 {
                // ~500 Hz motion like a gaming mouse, plus a timed probe every
                // 50 ms riding the same input path as key events.
                motion_step = motion_step.wrapping_add(1);
                let x = f64::from(motion_step % 1000) / 1000.0;
                send(&events, Event::Motion { x, y: 1.0 - x })?;
                if Instant::now() >= next_probe {
                    next_probe = Instant::now() + Duration::from_millis(50);
                    probe_id += 1;
                    probes_in_flight.insert(probe_id, Instant::now());
                    send(&events, Event::Probe { id: probe_id })?;
                }
            }
            probes_in_flight.retain(|_, sent| sent.elapsed() < Duration::from_secs(3));
            if frame_timing
                && !options.smoke_input_latency
                && Instant::now() >= next_probe
                && probes_in_flight.is_empty()
            {
                // Clock-offset samples for the end-to-end breakdown.
                next_probe = Instant::now() + clock.probe_interval();
                probe_id += 1;
                probes_in_flight.insert(probe_id, Instant::now());
                send(&events, Event::Probe { id: probe_id })?;
            }
            if let Some(flash) = flash.as_mut()
                && let Some(event) = flash.click(Instant::now())
            {
                send(&events, event)?;
            }
            if count > 0 && last_health.elapsed() >= Duration::from_secs(1) {
                last_health = Instant::now();
                let sample = health.sample(&stream_stats, &desktop, host_encode_us, &host_encoder);
                let raised = warnings.observe(&sample, last_health);
                for text in &raised {
                    warning_count += 1;
                    tracing::warn!(%text, "session warning");
                }
                crate::prometheus::client::second(count as u64, probe_rtts.last().copied());
                if let Some(recorder) = recorder.as_mut() {
                    recorder.stream(stream_description(
                        &desktop,
                        &stream_stats,
                        &host_encoder,
                        "headless",
                    ));
                    recorder.second(crate::metrics::Second {
                        snapshot: &stream_stats.snapshot(),
                        displayed_frames: count as u64,
                        rtt: probe_rtts.last().copied(),
                        queue_delay_ms: sample.queue_delay_ms,
                        host_encode_us,
                        stall_ms: sample.stall_ms,
                        e2e: (!e2e_latency.is_empty()).then(|| e2e_latency.percentiles(false)),
                        warnings: &raised,
                    });
                }
            }
            // Wake for the next paced frame on time.
            std::thread::sleep(pacer.next_due().map_or(Duration::from_millis(2), |due| {
                due.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(2))
            }));
        }
        ensure!(
            !options.smoke_switch_monitor || switched,
            "monitor switch did not produce portrait frames"
        );
        ensure!(
            !options.smoke_audio
                || decoded_audio
                    .is_some_and(|counter| counter.load(std::sync::atomic::Ordering::Relaxed) > 0),
            "no network audio decoded"
        );
        ensure!(
            !options.smoke_clipboard || clipboard_ok,
            "clipboard did not roundtrip"
        );
        ensure!(
            options.smoke_display.len() < 2 || frames_after_display_change > 0,
            "host did not follow the display change"
        );
        let snapshot = stream_stats.snapshot();
        let (mean_ready_us, mean_queue_us, mean_decode_us, mean_convert_us) =
            stream_stats.mean_timings_us();
        probe_rtts.sort();
        let probe_percentile = |p: usize| {
            probe_rtts
                .get((probe_rtts.len() * p / 100).min(probe_rtts.len().saturating_sub(1)))
                .map_or(0, |rtt| rtt.as_micros() as u64)
        };
        let (probe_p50_us, probe_p95_us) = (probe_percentile(50), probe_percentile(95));
        let probe_max_us = probe_rtts.last().map_or(0, |rtt| rtt.as_micros() as u64);
        let (latency_p50_us, latency_p95_us, latency_max_us) = stream_stats.capture_to_ready_us();
        // End to end from host stamps and the clock estimate: stage p50/p95
        // pairs in µs, `capture_encode=p50/p95 ...`.
        let stages = e2e_latency.percentiles(true);
        let stage = |index: usize| format!("{}/{}", stages[index].0, stages[index].1);
        let (clock_offset_us, clock_rtt_us) = clock.offset().unwrap_or_default();
        let (clock_checked, clock_error_p50_us, clock_error_max_us) = e2e_latency.clock_error();
        let (frame_time_mean_us, frame_time_sd_us, frame_time_p95_us) = pace.frame_time_us();
        let (paced_held_p50_us, paced_held_p95_us) = pace.held_us();
        let (flash_presses, flash_p50_us, flash_p95_us) =
            flash.as_ref().map_or((0, 0, 0), FlashTimer::summary);
        let span_ms = first_frame_at
            .zip(last_frame_at)
            .map_or(0, |(first, last)| (last - first).as_millis() as u64);
        let (tail_bytes, tail_ms) =
            halfway
                .zip(last_frame_at)
                .map_or((0, 0), |((bytes, at), last)| {
                    (
                        snapshot.received_bytes.saturating_sub(bytes),
                        (last - at).as_millis() as u64,
                    )
                });
        tracing::info!(
            frames = count,
            span_ms,
            max_frame_gap_ms = max_frame_gap.as_millis() as u64,
            freezes,
            freeze_ms,
            tail_bytes,
            tail_ms,
            latency_p50_us,
            latency_p95_us,
            latency_max_us,
            e2e_frames = e2e_latency.frames(),
            e2e_capture_encode_us = stage(0),
            e2e_encode_send_us = stage(1),
            e2e_network_us = stage(2),
            e2e_receive_decode_us = stage(3),
            e2e_decode_present_us = stage(4),
            e2e_total_us = stage(5),
            clock_offset_us,
            clock_rtt_us,
            clock_checked,
            clock_error_p50_us,
            clock_error_max_us,
            flash_presses,
            flash_p50_us,
            flash_p95_us,
            warnings = warning_count,
            pacing = ?pacer.mode(),
            frame_time_mean_us,
            frame_time_sd_us,
            frame_time_p95_us,
            paced_held_p50_us,
            paced_held_p95_us,
            paced_late = pacer.late,
            paced_dropped = pacer.dropped,
            probes = probe_rtts.len(),
            probe_p50_us,
            probe_p95_us,
            probe_max_us,
            mean_ready_us,
            mean_queue_us,
            mean_decode_us,
            mean_convert_us,
            width = desktop.width,
            height = desktop.height,
            fps = desktop.fps,
            bitrate = desktop.bitrate,
            frames_after_display_change,
            received_bytes = snapshot.received_bytes,
            received_frames = snapshot.received_frames,
            decoded_frames = snapshot.decoded_frames,
            receive_to_decode_us = snapshot.decode_us,
            input_queue_us = snapshot.queue_us,
            parse_decode_download_us = snapshot.decoder_us,
            conversion_copy_us = snapshot.conversion_us,
            decoder_recoveries = snapshot.decoder_recoveries,
            stale_frames = snapshot.stale_frames,
            decode_errors = snapshot.decode_errors,
            skipped_groups = snapshot.skipped_groups,
            overwritten_frames = snapshot.overwritten_frames,
            unmatched_frames = snapshot.unmatched_frames,
            codec = desktop.codec.label(),
            codec_reason = %codec_reason,
            dynamic_range = desktop.dynamic_range.label(),
            decoder = %stream_stats.decoder.lock().unwrap(),
            "SMOKE PASS: authenticated MoQ video decoded"
        );
        if let Some(recorder) = recorder.take() {
            recorder.finish(crate::metrics::Summary {
                snapshot: &snapshot,
                displayed_frames: count as u64,
                e2e: (e2e_latency.frames() > 0).then(|| e2e_latency.percentiles(true)),
                e2e_frames: e2e_latency.frames(),
                frame_time_us: pace.frame_time_us(),
                warnings: warning_count,
                reason: "closed",
            });
        }
        return Ok(SessionEnd::Closed);
    }
    let (sdl, video, canvas) = window_state.take().context("session window missing")?;
    let (sdl, video) = (&*sdl, &*video);
    // Rebind after moving the canvas so the presenter always drops first,
    // while its SDL window and renderer-owned GL context are still alive.
    #[cfg(target_os = "linux")]
    let mut zero_copy = zero_copy;
    #[cfg(windows)]
    let mut d3d11 = d3d11;
    let presentation = configure_presentation(video, canvas, options.vsync);
    tracing::info!(presentation, "session presentation sync");
    // Dropped with the session: the host removes its pads when it ends.
    let mut controllers = controllers::Controllers::new(sdl, options.gamepad_type);
    #[cfg(target_os = "macos")]
    let mut receiver = controllers
        .available()
        .then(xow::Bridge::installed)
        .flatten();
    let mut graphics_name =
        graphics_renderer(video).unwrap_or_else(|| "Not exposed by this backend".into());
    tracing::info!(graphics = %graphics_name, "local graphics device");
    if ["llvmpipe", "softpipe", "software rasterizer"]
        .iter()
        .any(|name| graphics_name.to_ascii_lowercase().contains(name))
    {
        tracing::warn!("OpenGL is running on the CPU; check local graphics driver integration");
    }
    let ttf = sdl2::ttf::init().map_err(anyhow::Error::msg)?;
    let mut session_fonts = SessionFonts {
        ttf: &ttf,
        fonts: std::collections::HashMap::new(),
    };
    let creator = canvas.texture_creator();
    let mut hdr_presenter = if native_surface {
        sdr_presenter(canvas.window(), &pipeline)?
    } else if desktop.dynamic_range == protocol::DynamicRange::Hdr10 {
        Some(crate::hdr_present::HdrPresenter::new(canvas.window())?)
    } else {
        None
    };
    if let Some(presenter) = &hdr_presenter {
        #[cfg(target_os = "macos")]
        presenter.set_vsync(options.vsync);
        graphics_name = presenter.device_name();
        tracing::info!(graphics = %graphics_name, "native Metal presentation device");
    }
    let mut hdr_frame: Option<media::Image> = None;
    let mut hdr_frame_pending = false;
    let mut hdr_headroom: Option<f64> = None;
    let mut metal_chrome = None;
    let mut metal_notices = None;
    let mut metal_stats = None;
    let mut metal_cursor_visible = false;
    let mut cursor_dirty = false;
    let mut page_key = None;
    let mut page_lines = Vec::new();
    let mut text_cache = std::collections::HashMap::new();
    let mut texture = None;
    // Newest GPU-resident frame (zero-copy path), redrawn until replaced.
    let mut gpu_frame: Option<crate::ffmpeg::GpuFrame> = None;
    let mut gpu_presented = 0_u64;
    let mut size = (0, 0);
    let mut event_pump = sdl.event_pump().map_err(anyhow::Error::msg)?;
    let mut last_frame = Instant::now();
    let mut frames = 0;
    let mut total_frames = 0;
    let mut stats = Instant::now();
    let mut muted = options.mute;
    let mut reconnect = false;
    let mut notice = String::new();
    // Shared sessions: guests asking to join, access changes (docs/guests.md).
    let mut guest_panel = crate::overlay::GuestPanel::default();
    let mut access = desktop.access;
    let mut control_taken = false;
    let mut previous_notice = String::new();
    let mut notice_at = Instant::now();
    let mut clipboard_requested = false;
    let mut switching = expected_initial_updates > 0;
    let mut initial_updates = expected_initial_updates;
    let mut awaiting_initial = expected_initial_updates > 0;
    let initial_settings_started = Instant::now();
    let mut switch_ack = false;
    let mut first_draw = true;
    // F8: 0 hidden, 1 summary, 2 details.
    let mut stats_page: u8 = u8::from(options.stats);
    // Ctrl+Alt+S: images of the window and of the next decoded frame.
    let mut snapshot_request = Snapshot::default();
    // Test hook: open F8 and take the Ctrl+Alt+S snapshots once this many
    // frames are shown (rendering checks without key injection).
    let mut snapshot_after: Option<u64> = std::env::var("TELEPORT_SNAPSHOT_AFTER_FRAMES")
        .ok()
        .and_then(|frames| frames.parse().ok());
    // Overlay layers drawn in the last presented frame (F8 diagnostics).
    let mut last_layers = String::new();
    let mut previous_bytes = 0;
    let mut previous_received = 0_u64;
    let mut previous_decoded = 0_u64;
    let mut wheel = crate::scroll::Scroller::new(
        desktop.smooth_scroll,
        options.scroll_speed,
        options.scroll_direction,
    )
    .with_device(options.scroll_device);
    // macOS trackpad phases (momentum, touch); none elsewhere.
    let _scroll_phases = crate::scroll::platform::Monitor::install();
    let mut scroll_window = canvas.window().id();
    let mut scroll_queue = ScrollQueue::default();
    let mut probe_id = 0_u64;
    let mut pending_probe: Option<(u64, Instant)> = None;
    let mut last_probe = Instant::now() - Duration::from_secs(1);
    let mut rtt: Option<Duration> = None;
    let mut decoded_age = Duration::ZERO;
    let mut stats_lines = Vec::new();
    let mut host_encode_us = 0;
    let mut host_bitrate = desktop.bitrate;
    let mut host_encoder = "Waiting / unavailable".to_owned();
    let mut displays =
        multi_display::Displays::new(remote, options, &desktop, events.clone(), layout);
    let mut requested_primary = None;
    let mut keyboard_capture = crate::keyboard_capture::Capture::default();
    // Pointer lock for games; the guard releases it on every exit path.
    let mut pointer_lock = PointerLock::default();
    // Host cursor shapes (X11 hosts); dropped before the video subsystem.
    let mut remote_cursor = RemoteCursor::default();
    // Relative mode hides the OS cursor. Composite the host pointer instead.
    let mut cursor_image = None;
    let mut cursor_texture = None;
    // Automatic pointer lock (`--relative-mouse`) and where the host pointer
    // is (`Update::CursorPosition`), to put the local one there on release.
    let mut auto_lock = AutoLock::new(options.relative_mouse);
    let mut host_pointer: Option<(usize, f64, f64)> = None;
    let mut shortcuts = crate::keyboard_capture::Shortcuts::default();
    let mut key_options =
        crate::key_options::KeyOptions::new(options.swap_ctrl_cmd, options.keep_local.clone());
    let mut theme = crate::appearance::Theme::system();
    let mut theme_refresh = None;
    let mut local_buttons = Vec::new();
    let session_name = window_title(options);
    let session_name = session_name.trim_end_matches(" - Teleport - Remote Desktop");
    let mut chrome = crate::fullscreen::Chrome::new();
    chrome.pixel_perfect = options.pixel_perfect;
    let mut placement: Option<crate::fullscreen::Placement> = None;
    if displays.wanted() && desktop.multimonitor {
        placement = Some(crate::fullscreen::Placement::capture(canvas.window()));
        let restore = displays.reconnect(video, canvas.window_mut());
        if let Err(error) = restore {
            displays.stop();
            if let Some(saved) = placement.take() {
                saved.restore(canvas.window_mut())?;
            }
            notice = format!("Could not restore fullscreen displays: {error}");
        } else {
            chrome.set_fullscreen(true);
        }
    }
    // Input-only redraws (pointer motion, hover) are capped so a 1000 Hz mouse
    // cannot drive a full present per event; new video frames never wait.
    let mut deferred_redraw = false;
    let mut last_present: Option<Instant> = None;
    // Decoded frames, host updates and the session ending push a wake event,
    // so the loop blocks between them instead of polling every millisecond.
    let woken = register_render_wake();
    let mut present_timer = PresentTimer::new();
    // The window's display, re-read every DISPLAY_POLL for renegotiation
    // and the stats overlay.
    let mut last_display_poll = Instant::now();
    // Decoder store time of the frame drawn by the next present.
    let mut frame_decoded_at: Option<Instant> = None;
    // Its host stamps, for the end-to-end breakdown.
    let mut frame_latency: Option<crate::stats::FrameLatency> = None;
    // G22: on-screen warnings and the F8 graph.
    let mut warnings = crate::overlay::Warnings::new(!options.no_warnings);
    let mut warning_count = 0_usize;
    let mut health = HealthSampler::default();
    let mut graph = crate::overlay::Graph::default();
    let mut last_video_present: Option<Instant> = None;
    let mut bitrate_sample = (Instant::now(), 0_u64);
    // Refreshed with the stats lines, once a second.
    let mut graph_labels: [String; 3] = Default::default();
    // How long the frame drawn next waited in the pacer.
    let mut frame_held = Duration::ZERO;
    // The Stream settings panel (Ctrl+Alt+O): changes to this session.
    let mut settings = live_settings::Panel::new(live_values(
        options,
        &desktop,
        muted,
        stats_page,
        chrome.pixel_perfect,
        microphone
            .as_ref()
            .is_some_and(crate::audio::Microphone::muted),
    ));
    settings.note(
        live_settings::Item::Codec,
        format!(
            "in use: {}",
            stream_settings::format_label(session_codec, desktop.chroma_444, desktop.ten_bit)
        ),
    );
    let mut host_requests = live_settings::HostRequests::default();
    let mut settings_changes = Vec::new();
    // Where the panel was drawn, and its first setting row shown.
    let mut settings_view: Option<(Rect, usize)> = None;
    // Settings that need a reconnect, applied: the connecting window's status.
    let mut restart: Option<String> = None;
    // The connection dropped, or the host ended the session on purpose.
    let mut stopped: Option<anyhow::Error> = None;
    let mut host_ended: Option<(protocol::EndReason, Option<String>)> = None;
    if options.resume_keyboard_capture {
        notice = toggle_keyboard_capture(&mut keyboard_capture, Some(canvas.window().clone()));
    }
    'running: loop {
        if snapshot_after.is_some_and(|after| total_frames as u64 >= after) {
            snapshot_after = None;
            snapshot_request = Snapshot::requested();
            stats_page = 2;
        }
        present_timer.iterations += 1;
        WAKE_QUEUED.store(false, Ordering::Release);
        let mut redraw = first_draw || deferred_redraw;
        let mut new_frame = false;
        let was_bound = keyboard_capture.active();
        keyboard_capture.follow(displays.focused_window(canvas.window()));
        if was_bound && !keyboard_capture.active() {
            controllers.release_all();
            send(&events, Event::ReleaseAll)?;
            notice = "Keyboard released after leaving session focus".into();
            redraw = true;
        }
        let mouse = event_pump.mouse_state();
        // SDL mouse coordinates are relative to its mouse-focus window, not
        // necessarily this primary display in a multi-window session.
        let mouse_focus = unsafe { sdl2::sys::SDL_GetMouseFocus() };
        let pointer_here = mouse_focus == canvas.window().raw();
        if let Some(refresh) = &theme_refresh {
            let refresh: &std::sync::mpsc::Receiver<crate::appearance::Theme> = refresh;
            if let Ok(next) = refresh.try_recv() {
                theme = next;
                theme_refresh = None;
                redraw = true;
            }
        }
        let toolbar_pointer = if pointer_lock.active() {
            locked_point(
                cursor_image.as_ref(),
                host_pointer,
                desktop.active_monitor,
                chrome.rect(canvas.window().size(), size),
            )
        } else {
            pointer_here.then_some((mouse.x(), mouse.y()))
        };
        redraw |= chrome.update(
            canvas.window().size().0,
            toolbar_pointer,
            pointer_here && (mouse.left() || mouse.middle() || mouse.right()),
        );
        // Auxiliary monitor windows are all video; the primary has a toolbar.
        let over_video = !mouse_focus.is_null()
            && (!pointer_here
                || chrome
                    .pointer(mouse.x(), mouse.y(), canvas.window().size(), size)
                    .is_some());
        if let Some(lock) = auto_lock.decide(
            desktop.relative_pointer,
            displays.owns_keyboard_focus(canvas.window()),
            over_video,
            pointer_lock.active(),
        ) {
            redraw = true;
            if !lock {
                pointer_lock.set(false);
                // Continue from where the game left the host pointer.
                if let Some((monitor, x, y)) = host_pointer
                    && monitor == desktop.active_monitor
                {
                    let rect = chrome.rect(canvas.window().size(), size);
                    // Safety: plain SDL call on the thread owning the window.
                    unsafe {
                        sdl2::sys::SDL_WarpMouseInWindow(
                            canvas.window().raw(),
                            rect.x() + (x * f64::from(rect.width())) as i32,
                            rect.y() + (y * f64::from(rect.height())) as i32,
                        );
                    }
                }
                notice = "Mouse released: the host pointer is back".into();
            } else if pointer_lock.set(true) {
                notice = lock_notice(options.relative_mouse == RelativeMouse::Auto);
            } else {
                // Do not retry every frame on a display without relative mode.
                auto_lock.released_by_user();
                notice = "Mouse lock unavailable on this display".into();
            }
        }
        remote_cursor.apply(over_video, pointer_lock.active());
        if !switching
            && let Err(error) = displays.rebuild_if_due(video, canvas.window(), &desktop, runtime)
        {
            displays.stop();
            notice = format!("Could not restore additional displays: {error}");
        }
        displays.draw(runtime, &mut session_fonts, theme)?;
        first_draw = false;
        pipeline.error()?;
        if let Some((pipeline, _)) = &audio
            && let Err(error) = pipeline.error()
        {
            tracing::warn!(%error, "audio output unavailable; desktop remains connected");
            notice = "Audio output unavailable; reconnect to retry".into();
            audio = None;
        }
        if let Some(Err(error)) = microphone.as_ref().map(crate::audio::Microphone::error) {
            tracing::warn!(%error, "microphone stopped; desktop remains connected");
            notice = "Microphone stopped; reconnect to retry".into();
            microphone = None;
        }
        // The window stays either way: the caller shows the connection card
        // over the last frame.
        match network_end(&mut network, &mut updates, runtime) {
            None => (),
            Some(NetworkEnd::ByHost(reason, text)) => {
                tracing::info!(
                    ?reason,
                    text = text.as_deref().unwrap_or_default(),
                    "the host ended this session"
                );
                host_ended = Some((reason, text));
                break 'running;
            }
            Some(NetworkEnd::Lost(error)) => {
                stopped = Some(error);
                break 'running;
            }
        }
        // A failure bound, not a wait: the host acknowledges the settings
        // with `Update::Desktop`; one that never does is the host's doing
        // (the card says it can't stream them), not this device's.
        if awaiting_initial && initial_settings_started.elapsed() >= Duration::from_secs(15) {
            return Err(anyhow::anyhow!(
                "host did not apply the requested display/video settings within 15 seconds"
            )
            .context(crate::connection::Failure::Unsupported));
        }
        if last_display_poll.elapsed() >= DISPLAY_POLL {
            last_display_poll = Instant::now();
            local_display = stream_settings::LocalDisplay::of_window(canvas);
            // Moved to another display, mode changed, resized or fullscreen
            // toggled: follow it once it settles and only if the stream changes.
            if let Some(negotiation) = negotiation.as_mut()
                && !awaiting_initial
                && let Some(changed) = negotiation.poll(&desktop, local_display, last_display_poll)
            {
                let outgoing = negotiation.outgoing(&desktop, changed);
                tracing::info!(client = ?changed, "renegotiating the stream for this window");
                notice = outgoing
                    .notice
                    .unwrap_or_else(|| "Matching the stream to this window…".into());
                send(&events, outgoing.event)?;
                negotiation.sent(changed);
            }
        }
        // Every second, faster while the clock estimate is still forming.
        let probe_interval = if frame_timing {
            clock.probe_interval()
        } else {
            Duration::from_secs(1)
        };
        if desktop.telemetry && last_probe.elapsed() >= probe_interval {
            if pending_probe.is_some_and(|(_, sent)| sent.elapsed() >= Duration::from_secs(3)) {
                pending_probe = None;
                rtt = None;
            }
            if pending_probe.is_none() {
                probe_id = probe_id.wrapping_add(1);
                send(&events, Event::Probe { id: probe_id })?;
                pending_probe = Some((probe_id, Instant::now()));
                last_probe = Instant::now();
            }
        }
        while let Ok(update) = updates.try_recv() {
            redraw = true;
            match update {
                Update::MonitorStream { index, desktop } => displays.update(index, desktop)?,
                // A queued close acknowledgement may arrive after a new mapping
                // has started. Local close already removed the old consumer.
                Update::MonitorStreamStopped {
                    index,
                    reason,
                    requested: false,
                } => displays.stopped(index, reason),
                Update::MonitorStreamStopped {
                    requested: true, ..
                } => (),
                Update::Telemetry {
                    encode_us,
                    bitrate,
                    encoder,
                } => {
                    host_encode_us = encode_us;
                    host_bitrate = bitrate;
                    host_encoder = encoder.chars().take(48).collect();
                }
                Update::Pong { id, host_us } => {
                    let arrived = pong_arrivals.take(id);
                    if let Some((expected, sent)) = pending_probe
                        && id == expected
                    {
                        rtt = Some(arrived.saturating_duration_since(sent));
                        pending_probe = None;
                        if let Some(host_us) = host_us {
                            clock.observe(sent, arrived, host_us);
                        }
                    }
                }
                Update::Desktop { desktop: next } => {
                    ensure!(
                        next.version == protocol::VERSION && next.monitors.len() <= 64,
                        "invalid monitor metadata"
                    );
                    protocol::validate_video_size(next.width, next.height)?;
                    ensure!(
                        next.codec == session_codec && next.dynamic_range == options.dynamic_range,
                        "host changed codec during an active session; reconnect to change codec"
                    );
                    if next.access.is_some() {
                        access = next.access;
                    }
                    displays.remote_change(&desktop, &next);
                    if requested_primary == Some(next.active_monitor) {
                        displays.remember_primary(&next);
                        requested_primary = None;
                    }
                    if desktop.active_monitor != next.active_monitor
                        || desktop.smooth_scroll != next.smooth_scroll
                    {
                        scroll_queue.send(&events, wheel.reset())?;
                        wheel = crate::scroll::Scroller::new(
                            next.smooth_scroll,
                            options.scroll_speed,
                            options.scroll_direction,
                        )
                        .with_device(options.scroll_device);
                    }
                    desktop = next;
                    for (item, text) in host_requests.desktop(&desktop) {
                        settings.note(item, text);
                    }
                    stream_stats
                        .stream_fps
                        .store(desktop.fps.into(), Ordering::Relaxed);
                    host_bitrate = desktop.bitrate;
                    tracing::info!(
                        requested_kbps = ?options.bitrate,
                        accepted_cap_kbps = desktop.bitrate,
                        width = desktop.width,
                        height = desktop.height,
                        fps = desktop.fps,
                        "host acknowledged video configuration"
                    );
                    *image.lock().unwrap() = None;
                    pacer.clear();
                    hdr_frame = None;
                    hdr_frame_pending = false;
                    frame_decoded_at = None;
                    frame_latency = None;
                    initial_updates = initial_updates.saturating_sub(1);
                    switch_ack = !awaiting_initial
                        || (initial_updates == 0
                            && configuration_matches(&desktop, requested_configuration)
                            && options
                                .monitor
                                .is_none_or(|index| index == desktop.active_monitor));
                    notice = format!("Monitor {}", desktop.active_monitor + 1);
                }
                Update::Clipboard { text }
                    if clipboard_enabled(options, &desktop, access) && clipboard_requested =>
                {
                    Event::Clipboard { text: text.clone() }.validate()?;
                    video
                        .clipboard()
                        .set_clipboard_text(&text)
                        .map_err(anyhow::Error::msg)?;
                    clipboard_requested = false;
                    notice = "Host text copied to this clipboard".into();
                }
                Update::Notice { text } => {
                    tracing::info!(%text, "host notice");
                    notice = text.chars().take(160).collect();
                }
                Update::SessionEnded { reason, text } => {
                    tracing::info!(
                        ?reason,
                        text = text.as_deref().unwrap_or_default(),
                        "the host ended this session"
                    );
                    host_ended = Some((reason, text));
                    break 'running;
                }
                Update::Cursor { cursor } => {
                    auto_lock.host_cursor(cursor.is_none());
                    remote_cursor.set_shape(cursor.as_ref());
                    cursor_dirty = true;
                    cursor_image = cursor.filter(|image| image.validate().is_ok());
                    cursor_texture = None;
                }
                Update::CursorPosition { monitor, x, y } => {
                    host_pointer = Some((monitor, x, y));
                    // KWin can send positions before the first bitmap.
                    if cursor_image.is_none() && !auto_lock.host_hidden {
                        cursor_image = Some(fallback_pointer());
                    }
                }
                Update::Rumble {
                    pad,
                    low,
                    high,
                    duration_ms,
                } => controllers.rumble(pad, low, high, duration_ms),
                Update::GamepadLights {
                    pad,
                    red,
                    green,
                    blue,
                    player,
                } => controllers.lights(pad, [red, green, blue], player),
                Update::GamepadTriggers { pad, right, left } => {
                    controllers.triggers(pad, &right, &left)
                }
                Update::Access { access: next } => {
                    guest_panel.access_changed(access.as_ref(), &next, Instant::now());
                    tracing::info!(role = next.role.label(), permissions = %next.permissions.label(), control = next.control.label(), "session access changed");
                    access = Some(next);
                }
                Update::GuestRequest {
                    id,
                    name,
                    timeout_s,
                } => {
                    tracing::info!(request = id, guest = %name, "a guest asks to join");
                    guest_panel.request(id, &name, timeout_s, Instant::now());
                }
                Update::GuestRequestClosed { id } => guest_panel.closed(id),
                _ => (),
            }
        }
        let permitted = access.is_none_or(|a| a.permissions.gamepad);
        let gamepads = if permitted {
            desktop.gamepad_offer()
        } else {
            protocol::GamepadOffer::default()
        };
        let can_forward = controllers.available() && gamepads.any();
        let mut settings_context = live_settings::Context::of(&desktop);
        settings_context.microphone_running = microphone.is_some();
        if settings.open {
            let mic_muted = microphone
                .as_ref()
                .is_some_and(crate::audio::Microphone::muted);
            let monitor_pending = host_requests.waiting(live_settings::Item::Monitor);
            settings.sync(|values| {
                values.muted = muted;
                values.stats = stats_page;
                values.pixel_perfect = chrome.pixel_perfect;
                values.mic_muted = mic_muted;
                if !monitor_pending {
                    values.monitor = desktop.active_monitor;
                }
            });
        }
        let mut motion = None;
        let mut relative = (0_i32, 0_i32);
        #[cfg(target_os = "macos")]
        if let Some(receiver) = &mut receiver {
            receiver.poll();
        }
        for mut event in event_pump.poll_iter() {
            if matches!(event, SdlEvent::User { type_, .. } if type_ == WAKE_EVENT.load(Ordering::Relaxed))
            {
                continue;
            }
            redraw = true;
            keyboard_capture.follow(displays.focused_window(canvas.window()));
            displays.route_pointer(&mut event, canvas.window());
            // Consume the matching macOS record even when this wheel event is
            // ignored (e.g. while switching monitors or waiting for a frame).
            let device = if matches!(event, SdlEvent::MouseWheel { .. }) {
                let (markers, device) = crate::scroll::platform::take(true);
                for marker in markers {
                    if scroll_window == canvas.window().id() {
                        scroll_queue.send(&events, wheel.marker(marker, Instant::now()))?;
                    } else {
                        displays.scroll_marker(scroll_window, marker, Instant::now())?;
                    }
                }
                device
            } else {
                None
            };
            if matches!(
                event,
                SdlEvent::MouseMotion { .. }
                    | SdlEvent::MouseButtonDown { .. }
                    | SdlEvent::MouseButtonUp { .. }
                    | SdlEvent::MouseWheel { .. }
            ) && let Some(id) = event.get_window_id()
                && scroll_window != id
            {
                // Scrolling follows one host pointer across all windows. End
                // the previous gesture before moving it to a different monitor.
                if scroll_window == canvas.window().id() {
                    scroll_queue.send(&events, wheel.reset())?;
                } else {
                    displays.reset_scroll(scroll_window)?;
                }
                scroll_window = id;
            }
            if matches!(event, SdlEvent::KeyDown { .. } | SdlEvent::KeyUp { .. }) {
                // A queued Ctrl+wheel delta must precede Ctrl-up, including
                // when a local shortcut consumes the key or releases all keys.
                let now = Instant::now();
                scroll_queue.send(&events, wheel.before_key(now))?;
                displays.flush_scroll(now)?;
            }
            // Moving focus between session windows must not release a remote
            // drag or held modifier. Leaving the entire session still must.
            if matches!(
                event,
                SdlEvent::Window {
                    win_event: WindowEvent::FocusLost,
                    ..
                }
            ) && !displays.owns_keyboard_focus(canvas.window())
            {
                motion = None;
                scroll_queue.send(&events, wheel.reset())?;
                displays.reset_scroll(scroll_window)?;
                if pointer_lock.set(false) {
                    notice = "Mouse released after leaving the session window".into();
                }
                local_buttons.clear();
                auto_lock.focus_lost();
                shortcuts = crate::keyboard_capture::Shortcuts::default();
                key_options.reset();
                // Also centres and releases every host gamepad.
                controllers.release_all();
                send(&events, Event::ReleaseAll)?;
            }
            // SDL delivers controller input only while a session window has
            // focus (SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS is off by default).
            if controllers.event(&event, &events, gamepads)? {
                continue;
            }
            if let Some(action) = shortcuts.event(&event, keyboard_capture.active()) {
                use crate::keyboard_capture::Action;
                match action {
                    Action::Toggle => {
                        motion = None;
                        controllers.release_all();
                        send(&events, Event::ReleaseAll)?;
                        notice = toggle_keyboard_capture(
                            &mut keyboard_capture,
                            displays.focused_window(canvas.window()),
                        );
                    }
                    Action::PointerLock => {
                        motion = None;
                        relative = (0, 0);
                        notice = pointer_lock.toggle(&mut auto_lock, desktop.relative_pointer);
                    }
                    Action::Microphone => {
                        notice = match &microphone {
                            Some(microphone) => {
                                microphone.set_muted(!microphone.muted());
                                if microphone.muted() {
                                    "Microphone muted"
                                } else {
                                    "Microphone on"
                                }
                            }
                            None if options.mic => "Microphone unavailable in this session",
                            None => "Microphone off (start the client with --mic)",
                        }
                        .into();
                    }
                    Action::SecureAttention => {
                        if desktop.secure_attention {
                            send(&events, Event::SecureAttention)?;
                        } else if desktop
                            .access
                            .is_some_and(|access| access.role == protocol::Role::Guest)
                        {
                            notice =
                                "Only the host's owner can lock or unlock it (Ctrl+Alt+End)".into();
                        } else {
                            notice =
                                "Host cannot lock or unlock its session (Ctrl+Alt+End); update it"
                                    .into();
                        }
                    }
                    Action::Disconnect => break 'running,
                    Action::Stats => {
                        stats_page = (stats_page + 1) % (crate::overlay::STATS_PAGES + 1)
                    }
                    Action::AllowGuest | Action::DenyGuest => {
                        let allow = action == Action::AllowGuest;
                        notice = match guest_panel.first(Instant::now()) {
                            Some(id) if desktop.guests => {
                                send(&events, Event::ApproveGuest { id, allow })?;
                                guest_panel.closed(id);
                                if allow {
                                    "Guest allowed"
                                } else {
                                    "Guest denied"
                                }
                                .into()
                            }
                            _ => "No guest is waiting for approval".into(),
                        };
                        guest_panel.notice(notice.clone(), Instant::now());
                    }
                    Action::TakeControl => {
                        notice = if !desktop.guests
                            || access.is_none_or(|access| access.role != protocol::Role::Owner)
                        {
                            "Only the host's owner can take keyboard and mouse control".into()
                        } else {
                            control_taken = !control_taken;
                            send(
                                &events,
                                Event::TakeControl {
                                    take: control_taken,
                                },
                            )?;
                            if control_taken {
                                "Keyboard and mouse locked to you; Ctrl+Alt+T lets guests take them again"
                            } else {
                                "Guests may take keyboard and mouse control again"
                            }
                            .into()
                        };
                        guest_panel.notice(notice.clone(), Instant::now());
                    }
                    Action::Snapshot => {
                        snapshot_request = Snapshot::requested();
                        notice = "Saving snapshots (window now, video at the next frame)…".into();
                    }
                    Action::Settings => {
                        settings.toggle();
                        if settings.open {
                            // Arrow keys and Esc stay here while it is open.
                            motion = None;
                            controllers.release_all();
                            send(&events, Event::ReleaseAll)?;
                        }
                        redraw = true;
                    }
                    Action::Swallow => (),
                }
                continue;
            }
            // The open Stream settings panel takes the arrows, Enter, Space
            // and Esc (presses and releases).
            if settings.open
                && let SdlEvent::KeyDown {
                    keycode: Some(key), ..
                }
                | SdlEvent::KeyUp {
                    keycode: Some(key), ..
                } = event
                && let Some(panel_key) = settings_key(key)
            {
                if matches!(event, SdlEvent::KeyDown { .. }) {
                    settings_changes.push(settings.key(panel_key, &settings_context));
                    redraw = true;
                }
                continue;
            }
            // Kept hotkeys stay here; Ctrl and Command may swap (all windows).
            let Some(event) = key_options.filter(event) else {
                continue;
            };
            // Flush primary motion before an auxiliary event, preserving the
            // cross-monitor drag order instead of dropping its last position.
            if event
                .get_window_id()
                .is_some_and(|id| id != canvas.window().id())
                && let Some(pending) = motion.take()
            {
                send(&events, pending)?;
            }
            if displays.event(&event, &desktop, runtime, device)? {
                continue;
            }
            if let Some(id) = event.get_window_id()
                && id != canvas.window().id()
            {
                continue;
            }
            if let SdlEvent::MouseMotion {
                x, y, mousestate, ..
            } = event
                && !pointer_lock.active()
            {
                redraw |= chrome.update(
                    canvas.window().size().0,
                    Some((x, y)),
                    mousestate.left() || mousestate.right() || mousestate.middle(),
                );
            }
            // Keep both halves of every local gesture here, even if hiding
            // the toolbar or changing fullscreen geometry moves its target.
            if !local_buttons.is_empty() && matches!(event, SdlEvent::MouseMotion { .. }) {
                continue;
            }
            if let SdlEvent::MouseButtonUp { mouse_btn, .. } = event
                && let Some(i) = local_buttons.iter().position(|&b| b == mouse_btn)
            {
                local_buttons.swap_remove(i);
                continue;
            }
            if settings.open
                && !pointer_lock.active()
                && let SdlEvent::MouseButtonDown {
                    mouse_btn, x, y, ..
                } = event
                && let Some((rect, first)) = settings_view
                && rect.contains_point((x, y))
            {
                if !local_buttons.contains(&mouse_btn) {
                    local_buttons.push(mouse_btn);
                }
                let line =
                    ((y - rect.y() - 14).max(0) / crate::overlay::STATS_LINE as i32) as usize;
                let line = if line == 0 { 0 } else { line + first };
                settings_changes.push(settings.click(
                    line,
                    mouse_btn != MouseButton::Right,
                    &settings_context,
                ));
                redraw = true;
                continue;
            }
            if let SdlEvent::MouseButtonDown {
                mouse_btn, x, y, ..
            } = event
                && let Some((x, y)) = (if pointer_lock.active() {
                    // Never act on SDL's frozen pre-lock position.
                    locked_point(
                        cursor_image.as_ref(),
                        host_pointer,
                        desktop.active_monitor,
                        chrome.rect(canvas.window().size(), size),
                    )
                } else {
                    Some((x, y))
                })
                && chrome.blocks_pointer(x, y, canvas.window().size().0)
            {
                if !local_buttons.contains(&mouse_btn) {
                    local_buttons.push(mouse_btn);
                }
                let control = toolbar::hit(x, y, canvas.window().size().0, can_forward);
                if !(mouse_btn == MouseButton::Left
                    || (mouse_btn == MouseButton::Right && control == Some(Control::Gamepad)))
                    || !chrome.visible()
                    || !crate::fullscreen::toolbar(canvas.window().size().0).contains_point((x, y))
                {
                    continue;
                }
                // Do not forward a toolbar click or disconnect on a delayed position.
                if pointer_lock.active() && control != Some(Control::Mouse) {
                    notice = shortcut!("Release mouse to use controls", "M").into();
                    continue;
                }
                // Toolbar is local UI. Release held modifiers before actions.
                motion = None;
                scroll_queue.send(&events, wheel.reset())?;
                controllers.release_all();
                send(&events, Event::ReleaseAll)?;
                if control == Some(Control::Keyboard) {
                    notice = toggle_keyboard_capture(
                        &mut keyboard_capture,
                        Some(canvas.window().clone()),
                    );
                    continue;
                }
                if control == Some(Control::Displays) {
                    if chrome.fullscreen() && displays.wanted() {
                        displays.stop();
                        notice = "Using this local display only".into();
                    } else if desktop.multimonitor
                        && desktop.monitors.len() > 1
                        && video.num_video_displays().map_err(anyhow::Error::msg)? > 1
                    {
                        let local = canvas
                            .window()
                            .display_index()
                            .map_err(anyhow::Error::msg)?;
                        if !chrome.fullscreen() {
                            placement =
                                Some(crate::fullscreen::Placement::capture(canvas.window()));
                            crate::fullscreen::enter(canvas.window_mut(), video, local)?;
                            chrome.set_fullscreen(true);
                        }
                        if let Err(error) = displays.start(video, local, &desktop, runtime) {
                            displays.stop();
                            notice = format!("Additional displays unavailable: {error}");
                        }
                    } else {
                        notice = if !desktop.multimonitor {
                            "Update the host to enable independent monitor streams"
                        } else {
                            "Connect another local display and share another remote monitor"
                        }
                        .into();
                    }
                    continue;
                }
                match control {
                    Some(Control::Monitor) if !switching && desktop.monitors.len() > 1 => {
                        let index = (desktop.active_monitor + 1) % desktop.monitors.len();
                        send(&events, Event::SelectMonitor { index })?;
                        requested_primary = Some(index);
                        switching = true;
                        switch_ack = false;
                        notice = "Switching monitor…".into();
                    }
                    Some(Control::Audio) => {
                        muted = !muted;
                        if let Some((pipeline, _)) = &audio {
                            pipeline.set_audio_muted(muted)?;
                        }
                        notice = if !desktop.audio {
                            "Host audio is disabled"
                        } else if muted {
                            "Audio muted"
                        } else {
                            "Audio on"
                        }
                        .into();
                    }
                    Some(Control::Send) if clipboard_enabled(options, &desktop, access) => {
                        match video.clipboard().clipboard_text() {
                            Ok(text) => {
                                let event = Event::Clipboard { text };
                                match event.validate() {
                                    Ok(()) => {
                                        send(&events, event)?;
                                        notice = "Sending clipboard…".into();
                                    }
                                    Err(error) => notice = error.to_string(),
                                }
                            }
                            Err(error) => notice = error,
                        }
                    }
                    Some(Control::Get) if clipboard_enabled(options, &desktop, access) => {
                        send(&events, Event::ClipboardRequest)?;
                        clipboard_requested = true;
                        notice = "Fetching clipboard…".into();
                    }
                    Some(Control::Send | Control::Get) => {
                        notice =
                            "Clipboard requires permission and --clipboard on both sides".into()
                    }
                    Some(Control::Fullscreen) => {
                        if chrome.fullscreen() {
                            displays.stop();
                            if let Some(saved) = placement.take() {
                                saved.restore(canvas.window_mut())?;
                            }
                            chrome.set_fullscreen(false);
                        } else {
                            placement =
                                Some(crate::fullscreen::Placement::capture(canvas.window()));
                            let local = canvas
                                .window()
                                .display_index()
                                .map_err(anyhow::Error::msg)?;
                            crate::fullscreen::enter(canvas.window_mut(), video, local)?;
                            chrome.set_fullscreen(true);
                            if desktop.multimonitor
                                && let Err(error) = displays.start(video, local, &desktop, runtime)
                            {
                                displays.stop();
                                notice = format!("Additional displays unavailable: {error}");
                            }
                        }
                    }
                    Some(Control::ActualSize) => {
                        chrome.pixel_perfect = !chrome.pixel_perfect;
                        displays.set_pixel_perfect(chrome.pixel_perfect);
                        let output = canvas.output_size().map_err(anyhow::Error::msg)?;
                        notice = if !chrome.pixel_perfect {
                            "Fitting video to the window"
                        } else if size.0 > output.0 || size.1 > output.1 {
                            "1:1 selected. Video is larger than the window, so it is scaled down to fit."
                        } else {
                            "Showing video at 1:1 physical pixels"
                        }.into();
                    }
                    Some(Control::Reconnect) => {
                        reconnect = true;
                        break 'running;
                    }
                    Some(Control::Disconnect) => break 'running,
                    Some(Control::Stats) => {
                        stats_page = (stats_page + 1) % (crate::overlay::STATS_PAGES + 1)
                    }
                    Some(Control::Gamepad) => {
                        controllers.toggle(&events, gamepads, mouse_btn == MouseButton::Right)?;
                        notice = controllers.status();
                    }
                    Some(Control::Mouse) => {
                        relative = (0, 0);
                        notice = pointer_lock.toggle(&mut auto_lock, desktop.relative_pointer);
                    }
                    Some(Control::Hide) => chrome.hide(),
                    Some(Control::Settings) => settings.toggle(),
                    _ => (),
                }
                continue;
            }
            if switching
                && matches!(
                    event,
                    SdlEvent::MouseMotion { .. }
                        | SdlEvent::MouseButtonDown { .. }
                        | SdlEvent::MouseButtonUp { .. }
                        | SdlEvent::MouseWheel { .. }
                        | SdlEvent::KeyDown { .. }
                        | SdlEvent::KeyUp { .. }
                )
            {
                continue;
            }
            let event = match event {
                SdlEvent::Quit { .. } => break 'running,
                SdlEvent::KeyDown {
                    keycode: Some(Keycode::Q),
                    keymod,
                    ..
                } if keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                    && keymod.intersects(Mod::LALTMOD | Mod::RALTMOD) =>
                {
                    break 'running;
                }
                SdlEvent::KeyDown {
                    scancode: Some(code),
                    repeat: false,
                    ..
                } => protocol::evdev(code).map(|code| Event::Key { code, down: true }),
                SdlEvent::KeyUp {
                    scancode: Some(code),
                    ..
                } => protocol::evdev(code).map(|code| Event::Key { code, down: false }),
                SdlEvent::MouseMotion { xrel, yrel, .. } if pointer_lock.active() => {
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    relative.0 = relative.0.saturating_add(xrel);
                    relative.1 = relative.1.saturating_add(yrel);
                    None
                }
                SdlEvent::MouseButtonDown { mouse_btn, .. } if pointer_lock.active() => {
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    flush_relative(&events, &mut relative)?;
                    button(mouse_btn, desktop.extra_mouse_buttons)
                        .map(|button| Event::Button { button, down: true })
                }
                SdlEvent::MouseButtonUp { mouse_btn, .. } if pointer_lock.active() => {
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    flush_relative(&events, &mut relative)?;
                    button(mouse_btn, desktop.extra_mouse_buttons).map(|button| Event::Button {
                        button,
                        down: false,
                    })
                }
                SdlEvent::MouseMotion { x, y, .. } => {
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    motion = chrome
                        .pointer(x, y, canvas.window().size(), size)
                        .map(|(x, y)| Event::Motion { x, y });
                    None
                }
                SdlEvent::MouseButtonDown {
                    mouse_btn, x, y, ..
                } => {
                    motion = None;
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    if let Some((x, y)) = chrome.pointer(x, y, canvas.window().size(), size) {
                        send_pointer_input(&events, Event::Motion { x, y })?;
                        button(mouse_btn, desktop.extra_mouse_buttons)
                            .map(|button| Event::Button { button, down: true })
                    } else {
                        None
                    }
                }
                SdlEvent::MouseButtonUp {
                    mouse_btn, x, y, ..
                } => {
                    motion = None;
                    scroll_queue.send(&events, wheel.flush(Instant::now()))?;
                    if let Some((x, y)) = chrome.pointer(x, y, canvas.window().size(), size) {
                        send_pointer_input(&events, Event::Motion { x, y })?;
                    }
                    button(mouse_btn, desktop.extra_mouse_buttons).map(|button| Event::Button {
                        button,
                        down: false,
                    })
                }
                SdlEvent::MouseWheel {
                    x,
                    y,
                    precise_x,
                    precise_y,
                    mouse_x,
                    mouse_y,
                    direction,
                    ..
                } => {
                    // Use this event's cursor position, not the end-of-batch
                    // mouse state. Never let a coalesced motion follow a wheel
                    // event and rewind the remote pointer after scrolling.
                    let now = Instant::now();
                    let target = if pointer_lock.active() {
                        scroll_queue.target = None;
                        flush_relative(&events, &mut relative)?;
                        crate::scroll::Target::Locked
                    } else {
                        motion = None;
                        chrome
                            .pointer(mouse_x, mouse_y, canvas.window().size(), size)
                            .map_or(crate::scroll::Target::Outside, |(x, y)| {
                                crate::scroll::Target::Desktop(x, y)
                            })
                    };
                    scroll_queue.send(
                        &events,
                        wheel.wheel(
                            (x, y),
                            (precise_x, precise_y),
                            direction == sdl2::mouse::MouseWheelDirection::Flipped,
                            target,
                            device,
                            now,
                        )?,
                    )?;
                    None
                }
                SdlEvent::Window {
                    win_event: focus @ (WindowEvent::FocusLost | WindowEvent::FocusGained),
                    ..
                } => {
                    if focus == WindowEvent::FocusGained && theme_refresh.is_none() {
                        // Portal and OS appearance queries must not block video.
                        let (sender, receiver) = std::sync::mpsc::channel();
                        theme_refresh = Some(receiver);
                        runtime.spawn_blocking(move || {
                            let _ = sender.send(crate::appearance::Theme::system());
                        });
                    }
                    motion = None;
                    scroll_queue.send(&events, wheel.reset())?;
                    None
                }
                SdlEvent::RenderTargetsReset { .. } | SdlEvent::RenderDeviceReset { .. } => {
                    texture = None;
                    size = (0, 0);
                    text_cache.clear();
                    None
                }
                SdlEvent::Window {
                    win_event: WindowEvent::Close,
                    ..
                } => break 'running,
                _ => None,
            };
            if let Some(event) = event {
                send(&events, event)?;
            }
        }
        // Phases after the batch's last wheel event (a lift, a touch that
        // stops coasting, momentum's end).
        for marker in crate::scroll::platform::take(false).0 {
            if scroll_window == canvas.window().id() {
                scroll_queue.send(&events, wheel.marker(marker, Instant::now()))?;
            } else {
                displays.scroll_marker(scroll_window, marker, Instant::now())?;
            }
        }
        scroll_queue.send(&events, wheel.poll(Instant::now()))?;
        displays.poll_scroll(Instant::now())?;
        flush_relative(&events, &mut relative)?;
        // Stream settings panel changes (src/live_settings.rs).
        let now = Instant::now();
        for (item, text) in host_requests.expired(now) {
            settings.note(item, text);
            redraw = true;
        }
        for change in std::mem::take(&mut settings_changes) {
            use live_settings::{Change, Expect, Item, PresetRoute};
            redraw = true;
            let item = match change {
                Change::Live(item) => item,
                Change::Reconnect => {
                    let changed: Vec<_> =
                        settings.pending().iter().map(|item| item.label()).collect();
                    apply_staged(options, &settings.staged);
                    // What this session shows now, for the next one.
                    options.mute = muted;
                    options.stats = stats_page != 0;
                    options.pixel_perfect = chrome.pixel_perfect;
                    options.mic_muted = options.mic
                        && microphone
                            .as_ref()
                            .is_some_and(crate::audio::Microphone::muted);
                    tracing::info!(changed = ?changed, "reconnecting with new stream settings");
                    restart = Some(format!(
                        "Applying new stream settings ({}): reconnecting…",
                        changed.join(", ")
                    ));
                    continue;
                }
                Change::None | Change::Close => continue,
            };
            let values = settings.current.clone();
            tracing::info!(setting = item.label(), value = %values.text(item), "stream setting changed in session");
            match item {
                Item::Width | Item::Fps | Item::Bitrate => {
                    options.width = values.width;
                    options.fps = values.fps;
                    options.bitrate = values.bitrate;
                    if awaiting_initial {
                        settings.note(item, "not applied yet: the session is still starting");
                        continue;
                    }
                    match stream_settings::renegotiate(
                        &mut negotiation,
                        options.width,
                        options.fps,
                        options.bitrate,
                        &desktop,
                    ) {
                        Ok(negotiation) => {
                            let outgoing = negotiation.outgoing(&desktop, local_display);
                            send(&events, outgoing.event)?;
                            negotiation.sent(local_display);
                            if let Some(text) = outgoing.notice {
                                notice = text;
                            }
                            host_requests.sent(item, Expect::Stream, now);
                            settings.note(item, "sent to the host…");
                        }
                        Err(reason) => settings.note(item, format!("not applied: {reason}")),
                    }
                }
                Item::EncoderPreset => {
                    let Some(preset) = values.encoder_preset else {
                        continue;
                    };
                    // Also what the next connection asks for.
                    options.encoder_preset = Some(preset);
                    match live_settings::preset_route(&desktop, preset) {
                        PresetRoute::Send(event) => {
                            send(&events, event)?;
                            host_requests.sent(item, Expect::Preset(preset), now);
                            settings.note(item, "sent to the host…");
                        }
                        PresetRoute::NotApplied(reason) => settings.note(item, reason),
                    }
                }
                Item::Monitor => {
                    let index = values.monitor;
                    if switching {
                        settings.note(item, "not applied: a switch is in progress");
                    } else if index != desktop.active_monitor && index < desktop.monitors.len() {
                        send(&events, Event::SelectMonitor { index })?;
                        requested_primary = Some(index);
                        switching = true;
                        switch_ack = false;
                        notice = "Switching monitor…".into();
                        host_requests.sent(item, Expect::Monitor(index), now);
                    }
                }
                Item::Pacing => {
                    options.pacing = values.pacing;
                    pacer = crate::pacing::Pacer::new(if frame_timing {
                        values.pacing
                    } else {
                        crate::pacing::Pacing::Latency
                    });
                }
                Item::Mute => {
                    muted = values.muted;
                    if let Some((pipeline, _)) = &audio {
                        pipeline.set_audio_muted(muted)?;
                    }
                }
                Item::MicrophoneMuted => {
                    if let Some(microphone) = &microphone {
                        microphone.set_muted(values.mic_muted);
                    }
                }
                Item::RelativeMouse => {
                    options.relative_mouse = values.relative_mouse;
                    auto_lock.set_mode(values.relative_mouse);
                }
                Item::ScrollDirection | Item::ScrollDevice | Item::ScrollSpeed => {
                    options.scroll_direction = values.scroll_direction;
                    options.scroll_device = values.scroll_device;
                    options.scroll_speed = values.scroll_speed;
                    scroll_queue.send(&events, wheel.reset())?;
                    wheel = crate::scroll::Scroller::new(
                        desktop.smooth_scroll,
                        options.scroll_speed,
                        options.scroll_direction,
                    )
                    .with_device(options.scroll_device);
                }
                Item::GamepadType => {
                    options.gamepad_type = values.gamepad_type;
                    controllers.set_choice(values.gamepad_type, &events, gamepads)?;
                    notice = controllers.status();
                }
                Item::SwapCtrlCmd | Item::KeepLocal => {
                    options.swap_ctrl_cmd = values.swap_ctrl_cmd;
                    options.keep_local = values.keep_local.clone();
                    // Keys held under the old mapping are released first.
                    send(&events, Event::ReleaseAll)?;
                    key_options = crate::key_options::KeyOptions::new(
                        options.swap_ctrl_cmd,
                        options.keep_local.clone(),
                    );
                }
                Item::Clipboard => options.clipboard = values.clipboard,
                Item::Stats => {
                    stats_page = values.stats;
                    options.stats = stats_page != 0;
                }
                Item::Warnings => {
                    options.no_warnings = !values.warnings;
                    warnings.set_enabled(values.warnings);
                }
                Item::PixelPerfect => {
                    chrome.pixel_perfect = values.pixel_perfect;
                    displays.set_pixel_perfect(values.pixel_perfect);
                }
                // Staged for a reconnect, never applied live.
                Item::Codec
                | Item::Chroma444
                | Item::TenBit
                | Item::DynamicRange
                | Item::Decoder
                | Item::VSync
                | Item::AudioQuality
                | Item::Speakers
                | Item::Microphone => (),
            }
        }
        if restart.is_some() {
            break 'running;
        }
        if let Some(event) = motion {
            send(&events, event)?;
        }
        controllers.flush(&events, gamepads)?;
        if let Some(text) = controllers.take_notice() {
            notice = text;
            redraw = true;
        }
        // Decoded frames go through the pacer (G4): at once for lowest
        // latency, or held until their even-cadence slot.
        let decoded = { image.lock().unwrap().take() };
        if let Some(frame) = decoded {
            let capture = frame.latency.map(|latency| latency.host.capture_us);
            pacer.push(frame, Instant::now(), capture, desktop.fps);
        }
        let next_frame = pacer.pop(Instant::now()).map(|(frame, held)| {
            frame_held = held;
            frame
        });
        if let Some(mut frame) = next_frame.filter(|frame| {
            (frame.surface.is_none() || hdr_presenter.is_some())
                && frame.decoder_recovery
                    == stream_stats
                        .decoder_recoveries
                        .load(std::sync::atomic::Ordering::Relaxed)
                && video_generation_matches(desktop.video_start_group, frame.video_group)
        }) {
            redraw = true;
            new_frame = true;
            decoded_age = frame.decoded_at.elapsed();
            frame_decoded_at = Some(frame.decoded_at);
            frame_latency = frame.latency;
            present_timer.picked_up(frame.decoded_at);
            protocol::validate_video_size(frame.width, frame.height)?;
            if snapshot_request.video {
                snapshot_request.video = false;
                notice = match save_video_snapshot(&frame) {
                    Ok(Some(path)) => format!("Video frame saved: {}", path.display()),
                    Ok(None) => "Video stays on the GPU here; only the window was saved".into(),
                    Err(error) => format!("Video snapshot failed: {error:#}"),
                };
                tracing::info!(%notice, "snapshot");
            }
            'frame: {
                if let Some(gpu) = frame.gpu.take() {
                    #[cfg(windows)]
                    {
                        // A queued surface can still arrive after the fallback.
                        let Some(presenter) = &mut d3d11 else {
                            continue 'running;
                        };
                        set_nv12_conversion();
                        let next_size = (frame.width, frame.height);
                        if let Err(error) =
                            presenter.transfer(&creator, &mut texture, next_size, &gpu)
                        {
                            tracing::warn!(%error, "D3D11 presentation unavailable; switching to SDL upload");
                            pipeline.download_gpu_frames()?;
                            d3d11 = None;
                            texture = None;
                            gpu_frame = None;
                            frame_decoded_at = None;
                            frame_latency = None;
                            pacer.clear();
                            continue 'running;
                        }
                        if gpu_frame.is_none() {
                            tracing::info!("D3D11VA GPU-resident NV12 presentation active");
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        texture = None;
                    }
                    size = (frame.width, frame.height);
                    gpu_frame = Some(gpu);
                    break 'frame;
                }
                #[cfg(windows)]
                {
                    d3d11 = None;
                    // A streaming texture is required even on same-size CPU recovery.
                    if gpu_frame.is_some() {
                        texture = None;
                    }
                }
                let native_frame = frame.hdr.is_some() || frame.surface.is_some();
                if !native_frame && hdr_presenter.is_some() {
                    // A stale hardware probe or runtime decoder recovery can
                    // switch VideoToolbox to software before the first draw.
                    hdr_presenter = None;
                    hdr_frame = None;
                    hdr_frame_pending = false;
                }
                // Software recovery can switch away from a GPU surface at
                // the same size. Never draw it over the new SDL texture.
                #[cfg(target_os = "linux")]
                if zero_copy.is_some() {
                    // Release device registrations while the previous
                    // decoder surface and the renderer are still alive.
                    zero_copy = None;
                }
                gpu_frame = None;
                if (texture.is_none() || size != (frame.width, frame.height)) && !native_frame {
                    size = (frame.width, frame.height);
                    if frame.nv12.is_some() {
                        set_nv12_conversion();
                    }
                    texture = Some(creator.create_texture_streaming(
                        if frame.nv12.is_some() {
                            PixelFormatEnum::NV12
                        } else {
                            PixelFormatEnum::RGB24
                        },
                        size.0,
                        size.1,
                    )?);
                }
                if let Some(nv12) = &frame.nv12 {
                    update_nv12(
                        texture.as_mut().context("missing NV12 texture")?,
                        nv12,
                        frame.width,
                        frame.height,
                    )?;
                } else if !native_frame {
                    texture.as_mut().context("missing SDR texture")?.update(
                        None,
                        &frame.data,
                        frame.stride,
                    )?;
                } else {
                    ensure!(
                        hdr_presenter.is_some(),
                        "received native video without a Metal presenter"
                    );
                    size = (frame.width, frame.height);
                }
                last_frame = Instant::now();
                if native_frame {
                    hdr_frame = Some(frame);
                    hdr_frame_pending = true;
                } else {
                    if switch_ack && frame.width == desktop.width && frame.height == desktop.height
                    {
                        switching = false;
                        awaiting_initial = false;
                        switch_ack = false;
                    }
                    frames += 1;
                    total_frames += 1;
                }
            }
        }
        ensure!(
            total_frames > 0 || last_frame.elapsed() < Duration::from_secs(15),
            "no initial decoded video for 15 seconds"
        );
        let throttled = redraw
            && !new_frame
            && last_present.is_some_and(|at| at.elapsed() < Duration::from_millis(4));
        if (!redraw || throttled) && stats.elapsed() < Duration::from_secs(1) {
            deferred_redraw = throttled;
            // Input, decoded frames, host updates and the session ending all
            // wake this at once. The timeout only paces throttled input redraws
            // and polled state (stats, probes, toolbar hiding, pipeline errors).
            // A null event only peeks, so poll_iter still sees every event.
            let wait = if !woken {
                Duration::from_millis(1)
            } else if throttled {
                Duration::from_millis(4)
                    .saturating_sub(last_present.map_or(Duration::ZERO, |at| at.elapsed()))
            } else {
                IDLE_WAIT
            }
            .min(Duration::from_secs(1).saturating_sub(stats.elapsed()))
            // Coalesced trackpad deltas and the gesture's end are on time.
            .min(
                wheel
                    .deadline()
                    .into_iter()
                    .chain(displays.scroll_deadline())
                    .min()
                    .map_or(Duration::MAX, |due| {
                        due.saturating_duration_since(Instant::now())
                    }),
            );
            // A paced frame due within ~2 ms: sleep exactly instead of
            // SDL's millisecond wait, so the cadence stays even.
            if let Some(due) = pacer.next_due() {
                let until = due.saturating_duration_since(Instant::now());
                if until < Duration::from_millis(2) {
                    std::thread::sleep(until);
                    continue;
                }
                if until < wait {
                    let wait_ms = (until.as_micros() / 1000) as i32 - 1;
                    unsafe {
                        sdl2::sys::SDL_WaitEventTimeout(std::ptr::null_mut(), wait_ms.max(1));
                    }
                    continue;
                }
            }
            // SDL backends that poll for user events can leave a decoded
            // frame waiting for a millisecond (a quarter of a 240 Hz frame).
            // Wake directly while streaming. Pump native input at least once
            // per millisecond and return to SDL's idle wait on a static screen.
            #[cfg(target_os = "linux")]
            if woken
                && desktop.fps >= 120
                && last_video_present.is_some_and(|at| at.elapsed() < Duration::from_millis(20))
            {
                let guard = FRAME_LOCK.lock().unwrap();
                let _wake = FRAME_READY
                    .wait_timeout_while(guard, wait.min(Duration::from_millis(1)), |_| {
                        !WAKE_QUEUED.load(Ordering::Acquire)
                    })
                    .unwrap();
                continue;
            }
            let wait_ms = wait.as_micros().div_ceil(1000).clamp(1, 1000) as i32;
            unsafe {
                sdl2::sys::SDL_WaitEventTimeout(std::ptr::null_mut(), wait_ms);
            }
            continue;
        }
        deferred_redraw = false;
        let mut layers: Vec<&str> = Vec::new();
        let window_size = canvas.window().size();
        // Video is placed in drawable pixels. Logical UI coordinates alone
        // cannot represent a single physical pixel margin on a Retina panel.
        let output_size = canvas.output_size().map_err(anyhow::Error::msg)?;
        let destination = chrome.video_rect(output_size, size);
        let metal = hdr_presenter.is_some() && hdr_frame.is_some();
        if !metal {
            canvas.set_logical_size(0, 0)?;
            canvas.set_draw_color(sdl2::pixels::Color::RGB(12, 15, 20));
            canvas.clear();
            if let Some(texture) = &texture {
                canvas
                    .copy(texture, None, destination)
                    .map_err(anyhow::Error::msg)?;
                layers.push("video (SDL texture)");
            }
            #[cfg(any(target_os = "linux", windows))]
            if let Some(_frame) = gpu_frame.as_ref() {
                #[cfg(target_os = "linux")]
                if !ZeroCopy::draw_or_download(
                    &mut zero_copy,
                    canvas,
                    _frame,
                    destination,
                    &pipeline,
                )? {
                    canvas.set_logical_size(window_size.0.max(1), window_size.1.max(1))?;
                    gpu_frame = None;
                    frame_decoded_at = None;
                    frame_latency = None;
                    pacer.clear();
                    continue;
                }
                if new_frame {
                    if total_frames == 0 {
                        tracing::info!(
                            width = destination.width(),
                            height = destination.height(),
                            "GPU video viewport"
                        );
                    }
                    last_frame = Instant::now();
                    if switch_ack && size == (desktop.width, desktop.height) {
                        switching = false;
                        awaiting_initial = false;
                        switch_ack = false;
                    }
                    frames += 1;
                    total_frames += 1;
                }
                #[cfg(target_os = "linux")]
                layers.push("video (zero-copy GL)");
            }
            canvas.set_logical_size(window_size.0.max(1), window_size.1.max(1))?;
        }
        if metal {
            layers.push("video (Metal layer; UI composited on it)");
        }
        if stats.elapsed() >= Duration::from_secs(1) || stats_lines.is_empty() {
            let snapshot = stream_stats.snapshot();
            let elapsed = stats.elapsed().as_secs_f64().max(0.001);
            // The first HUD paint is not a rate sample: wait for a full interval.
            let fps = if elapsed >= 1.0 {
                frames as f64 / elapsed
            } else {
                0.0
            };
            let mbps = if elapsed >= 1.0 {
                snapshot.received_bytes.saturating_sub(previous_bytes) as f64 * 8.0
                    / elapsed
                    / 1_000_000.0
            } else {
                0.0
            };
            previous_bytes = snapshot.received_bytes;
            let received_fps = if elapsed >= 1.0 {
                snapshot.received_frames.saturating_sub(previous_received) as f64 / elapsed
            } else {
                0.0
            };
            let decoded_fps = if elapsed >= 1.0 {
                snapshot.decoded_frames.saturating_sub(previous_decoded) as f64 / elapsed
            } else {
                0.0
            };
            previous_received = snapshot.received_frames;
            previous_decoded = snapshot.decoded_frames;
            let latency = rtt.map_or_else(
                || "Waiting / unavailable".into(),
                |rtt| format!("{:.1} ms", rtt.as_secs_f64() * 1000.0),
            );
            let timing = |microseconds: u64| {
                if microseconds == 0 {
                    "Unavailable".into()
                } else {
                    format!("{:.2} ms (latest frame)", microseconds as f64 / 1000.0)
                }
            };
            // End to end over the recent frames, p50 / p95 per stage.
            let stages = e2e_latency.percentiles(false);
            let e2e = |index: usize| {
                format!(
                    "{:.1} / {:.1} ms",
                    stages[index].0 as f64 / 1000.0,
                    stages[index].1 as f64 / 1000.0
                )
            };
            let end_to_end = if e2e_latency.is_empty() {
                vec![format!(
                    "Capture to present    {}",
                    if !frame_timing {
                        "not supported by this host"
                    } else if clock.offset().is_none() {
                        "waiting for clock samples"
                    } else {
                        "waiting for frames"
                    }
                )]
            } else {
                vec![
                    format!(
                        "Capture to present    {} p50/p95 (clock ±{:.1} ms)",
                        e2e(5),
                        clock.offset().map_or(0, |(_, rtt)| rtt) as f64 / 2000.0
                    ),
                    format!("  capture→encode      {}", e2e(0)),
                    format!("  encode→send         {}", e2e(1)),
                    format!("  network             {}", e2e(2)),
                    format!("  receive→decode      {}", e2e(3)),
                    format!("  decode→present      {}", e2e(4)),
                ]
            };
            let encode = if host_encode_us == 0 {
                "Unavailable".into()
            } else {
                format!("{:.2} ms (latest frame)", host_encode_us as f64 / 1000.0)
            };
            stats_lines = vec![
                if keyboard_capture.active() {
                    "STATS FOR NERDS                 Stats button to hide (F8 goes remote)"
                } else {
                    "STATS FOR NERDS                                     F8 to hide"
                }
                .into(),
                format!(
                    "Video                 {} x {}   |   {} / {}",
                    size.0,
                    size.1,
                    desktop.dynamic_range.label(),
                    desktop.codec.label()
                ),
                format!(
                    "Codec                 {}{}{}   |   {codec_reason}",
                    desktop.codec.label(),
                    if desktop.chroma_444 {
                        " 4:4:4"
                    } else {
                        " 4:2:0"
                    },
                    if desktop.ten_bit { " 10-bit" } else { "" }
                ),
                format!(
                    "Encoder preset        {}",
                    if desktop.encoder_presets {
                        options
                            .encoder_preset
                            .unwrap_or(desktop.encoder_preset)
                            .label()
                    } else {
                        "host default (older host)"
                    }
                ),
                format!(
                    "Relative mouse        {}   |   {}",
                    options.relative_mouse.label(),
                    if desktop.relative_pointer {
                        auto_lock.state(pointer_lock.active())
                    } else {
                        "host cannot lock"
                    }
                ),
                format!(
                    "Scrolling             {:?}   |   {}   |   direction {}",
                    options.scroll_device,
                    if desktop.smooth_scroll
                        && options.scroll_device != crate::scroll::DeviceMode::Wheel
                    {
                        format!("smooth pixels x{:.1}", options.scroll_speed)
                    } else {
                        "whole notches".to_owned()
                    },
                    options.scroll_direction.label()
                ),
                format!(
                    "Keys                  Ctrl/Command {}   |   kept here: {}",
                    if key_options.swap_ctrl_cmd() {
                        "swapped"
                    } else {
                        "as is"
                    },
                    if key_options.local().is_empty() {
                        "none".to_owned()
                    } else {
                        key_options
                            .local()
                            .iter()
                            .map(crate::key_options::Hotkey::label)
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ),
                format!(
                    "Audio                 {}",
                    if !desktop.audio {
                        "host sends none".to_owned()
                    } else {
                        format!(
                            "{}{}",
                            audio_settings.label(),
                            match (
                                options.audio_format,
                                options.audio_bitrate,
                                options.audio_channels
                            ) {
                                (None, None, None) if desktop.audio_options =>
                                    "   |   host default",
                                _ if !desktop.audio_options => "   |   older host: fixed",
                                _ => "",
                            }
                        )
                    }
                ),
                format!(
                    "Microphone            {}",
                    match &microphone {
                        Some(microphone) => format!(
                            "{}{}   |   Ctrl+Alt+V {}",
                            if microphone.muted() { "muted" } else { "on" },
                            if microphone.echo_cancel() {
                                ", echo cancellation"
                            } else {
                                ""
                            },
                            if microphone.muted() {
                                "unmutes"
                            } else {
                                "mutes"
                            }
                        ),
                        None if !options.mic => "off".into(),
                        None if !desktop.microphone => "host does not take one".into(),
                        None => "unavailable".into(),
                    }
                ),
                format!("Presented             {fps:.1} fps"),
                format!(
                    "Stream                {} x {} at {} fps   |   {}",
                    desktop.width,
                    desktop.height,
                    desktop.fps,
                    match (&negotiation, desktop.display_negotiation) {
                        (None, _) => "host settings",
                        (Some(_), true) => "negotiated with host",
                        (Some(_), false) => "requested (older host)",
                    }
                ),
                match desktop.stepped_down {
                    Some(step) => format!(
                        "Quality adjustment     from {} wide at {} fps   |   target {:.1} Mbps",
                        step.width,
                        step.fps,
                        f64::from(step.kbps) / 1000.0
                    ),
                    None if desktop.network_feedback => {
                        "Quality adjustment     none (full negotiated stream)".into()
                    }
                    None => "Quality adjustment     not supported by host".into(),
                },
                format!(
                    "Local display         {} x {} px at {}   |   {presentation}",
                    local_display.width,
                    local_display.height,
                    match local_display.refresh_mhz {
                        0 => "unknown refresh".to_owned(),
                        mhz => format!("{} Hz", protocol::refresh_hz(mhz)),
                    }
                ),
                {
                    // HiDPI diagnostics: points, GL drawable, renderer output.
                    let window = canvas.window().size();
                    let drawable = canvas.window().drawable_size();
                    let output = canvas.output_size().unwrap_or((0, 0));
                    format!(
                        "Window                {}x{} pt | drawable {}x{} | output {}x{} ({:.2}x)",
                        window.0,
                        window.1,
                        drawable.0,
                        drawable.1,
                        output.0,
                        output.1,
                        f64::from(output.0) / f64::from(window.0.max(1))
                    )
                },
                format!(
                    "Video viewport        {}x{} px | {}",
                    destination.width(),
                    destination.height(),
                    if size == (destination.width(), destination.height()) {
                        "1:1"
                    } else if chrome.pixel_perfect {
                        "reduced to fit"
                    } else {
                        "fit window"
                    }
                ),
                format!(
                    "Layers (last frame)   {}",
                    if last_layers.is_empty() {
                        "none"
                    } else {
                        &last_layers
                    }
                ),
                {
                    let (_, deviation, _) = pace.frame_time_us();
                    let detail = if pacer.mode() != options.pacing {
                        " (smooth needs an updated host)".to_owned()
                    } else if pacer.mode() == crate::pacing::Pacing::Smooth {
                        format!(
                            ", buffer {:.1} ms",
                            pacer.buffer_us(desktop.fps) as f64 / 1000.0
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "Frame pacing          {}{detail}   |   frame time ±{:.1} ms",
                        pacer.mode().label(),
                        deviation as f64 / 1000.0
                    )
                },
                format!("Video payload (main)  {mbps:.2} Mbps (not wire bitrate)"),
                format!(
                    "Request / accepted cap {} / {:.2} Mbps",
                    match options.bitrate {
                        None => "host default".into(),
                        Some(stream_settings::Setting::Match) => "auto".into(),
                        Some(stream_settings::Setting::Value(rate)) =>
                            format!("{:.2}", f64::from(rate) / 1000.0),
                    },
                    desktop.bitrate as f64 / 1000.0
                ),
                format!("Path                  {}", session_path.description()),
                format!(
                    "Access                {}",
                    access.as_ref().map_or_else(
                        || "full (single-session host)".into(),
                        protocol::SessionAccess::label
                    )
                ),
                format!("Control round trip    {latency}"),
                format!("Host encoder          {host_encoder}"),
                format!(
                    "Client decoder        {}",
                    stream_stats.decoder.lock().unwrap()
                ),
                format!(
                    "Renderer              {}",
                    if hdr_presenter.is_some() {
                        "Metal"
                    } else {
                        canvas.info().name
                    }
                ),
                format!("Graphics device       {graphics_name}"),
                format!(
                    "Pixel path            {}",
                    if hdr_frame
                        .as_ref()
                        .is_some_and(|frame| frame.surface.is_some())
                    {
                        "VideoToolbox surface / Metal (no video CPU copy)"
                    } else if gpu_frame.is_some() {
                        #[cfg(target_os = "linux")]
                        {
                            zero_copy.as_ref().map_or("", ZeroCopy::pixel_path)
                        }
                        #[cfg(windows)]
                        {
                            "D3D11VA / D3D11 NV12 (no video CPU copy)"
                        }
                        #[cfg(not(any(windows, target_os = "linux")))]
                        ""
                    } else if desktop.dynamic_range == protocol::DynamicRange::Hdr10 {
                        "P010 CPU copy / Metal upload"
                    } else if texture
                        .as_ref()
                        .is_some_and(|t| t.query().format == PixelFormatEnum::NV12)
                    {
                        "NV12 upload / renderer color conversion"
                    } else if texture.is_some() {
                        "RGB CPU conversion / upload"
                    } else {
                        "Waiting for decoded frame"
                    }
                ),
                format!(
                    "Encoder target        {:.2} Mbps",
                    host_bitrate as f64 / 1000.0
                ),
                format!("Host encode           {encode}"),
                format!("Receive to ready      {}", timing(snapshot.decode_us)),
                format!("Compressed queue      {}", timing(snapshot.queue_us)),
                format!("Parse/decode/download {}", timing(snapshot.decoder_us)),
                format!("Convert / copy        {}", timing(snapshot.conversion_us)),
                format!(
                    "Decoded frame wait    {:.2} ms (latest frame)",
                    decoded_age.as_secs_f64() * 1000.0
                ),
                format!(
                    "Decoder queue         {} bytes",
                    snapshot.decoder_queue_bytes
                ),
                format!("Received / decoded    {received_fps:.1} / {decoded_fps:.1} fps"),
                format!(
                    "Skipped groups        {}   |   Superseded frames  {}",
                    snapshot.skipped_groups, snapshot.overwritten_frames
                ),
                format!("Unmatched timestamps  {}", snapshot.unmatched_frames),
                format!(
                    "Decoder recoveries    {}   |   Stale frames {}   |   Decode errors {}",
                    snapshot.decoder_recoveries, snapshot.stale_frames, snapshot.decode_errors
                ),
                "Decode includes scheduling/download, not pure GPU time.".into(),
                "RTT includes control scheduling, not just network transit.".into(),
                "Present = buffer swap; scanout and display lag unmeasured.".into(),
            ];
            stats_lines.splice(1..1, end_to_end);
            let refresh = protocol::refresh_hz(local_display.refresh_mhz);
            if refresh > 0 && refresh < desktop.fps {
                stats_lines.push(format!(
                    "Display refreshes at {refresh} Hz, below the {} fps stream",
                    desktop.fps
                ));
            }
            if let Some(headroom) = hdr_headroom {
                stats_lines.push(format!("HDR display headroom  {headroom:.2} × SDR white"));
            }
            let mean = |series: &std::collections::VecDeque<f32>| {
                series.iter().sum::<f32>() / series.len().max(1) as f32
            };
            graph_labels = [
                format!("Frame time {:.1} ms", mean(&graph.frame_ms)),
                if graph.latency_ms.is_empty() {
                    "Latency unavailable".into()
                } else {
                    format!("Latency {:.1} ms", mean(&graph.latency_ms))
                },
                format!("Video {:.1} Mbps", mean(&graph.mbps)),
            ];
            if total_frames > 0 {
                let sample = health.sample(&stream_stats, &desktop, host_encode_us, &host_encoder);
                let raised = warnings.observe(&sample, Instant::now());
                for text in &raised {
                    warning_count += 1;
                    tracing::warn!(%text, "session warning");
                }
                crate::prometheus::client::second(total_frames as u64, rtt);
                if let Some(recorder) = recorder.as_mut() {
                    recorder.stream(stream_description(
                        &desktop,
                        &stream_stats,
                        &host_encoder,
                        &graphics_name,
                    ));
                    recorder.second(crate::metrics::Second {
                        snapshot: &snapshot,
                        displayed_frames: total_frames as u64,
                        rtt,
                        queue_delay_ms: sample.queue_delay_ms,
                        host_encode_us,
                        stall_ms: sample.stall_ms,
                        e2e: (!e2e_latency.is_empty()).then(|| e2e_latency.percentiles(false)),
                        warnings: &raised,
                    });
                }
            }
            stats = Instant::now();
            frames = 0;
        }
        use sdl2::pixels::Color;
        // Hints and notices float below the controls without resizing video.
        if previous_notice != notice {
            previous_notice.clone_from(&notice);
            notice_at = Instant::now();
        }
        let notice_fresh = !notice.is_empty() && notice_at.elapsed() < Duration::from_secs(5);
        let mut hint = None;
        let mut toolbar_content = None;
        if chrome.visible() {
            layers.push("toolbar");
            let mouse = event_pump.mouse_state();
            let state = toolbar::State {
                hover: if pointer_lock.active() {
                    locked_point(
                        cursor_image.as_ref(),
                        host_pointer,
                        desktop.active_monitor,
                        chrome.rect(window_size, size),
                    )
                    .and_then(|(x, y)| toolbar::hit(x, y, window_size.0, can_forward))
                    .filter(|control| *control == Control::Mouse)
                } else if pointer_here {
                    toolbar::hit(mouse.x(), mouse.y(), window_size.0, can_forward)
                } else {
                    None
                },
                monitor: desktop.active_monitor + 1,
                pixel_perfect: chrome.pixel_perfect,
                can_switch: desktop.monitors.len() > 1 && !switching,
                audio: audio.is_some(),
                muted,
                stats: stats_page != 0,
                settings: settings.open,
                keyboard: keyboard_capture.active(),
                mouse_locked: pointer_lock.active(),
                can_lock: desktop.relative_pointer,
                can_forward,
                gamepad: can_forward && controllers.forwarding(),
                displays: displays.wanted(),
                clipboard: clipboard_enabled(options, &desktop, access),
                fullscreen: chrome.fullscreen(),
            };
            hint = if state.hover == Some(Control::Gamepad) {
                Some(controllers.status())
            } else {
                state.hint().map(str::to_owned)
            };
            toolbar_content = Some((state, rtt.map(|value| value.as_millis())));
        } else {
            layers.push("reveal strip");
        }
        let chrome_key = (toolbar_content, window_size, output_size, theme);
        let chrome_changed = metal && metal_chrome != Some(chrome_key);
        if !metal || chrome_changed || snapshot_request.window {
            if metal {
                canvas.set_logical_size(window_size.0.max(1), window_size.1.max(1))?;
                canvas.set_draw_color(Color::RGB(12, 15, 20));
                canvas.clear();
            }
            if let Some((state, _)) = toolbar_content {
                let latency =
                    rtt.map_or_else(|| "— ms".into(), |v| format!("{} ms", v.as_millis()));
                state.draw(
                    canvas,
                    window_size.0,
                    theme,
                    |canvas, label, rect, color| {
                        session_text(
                            canvas,
                            &creator,
                            &mut session_fonts,
                            &mut text_cache,
                            label,
                            rect,
                            color,
                        )
                    },
                    session_name,
                    &latency,
                )?;
            } else {
                crate::appearance::rounded(canvas, reveal_rect(window_size.0), theme.accent, 2)?;
            }
        }
        let mut toast_text = if notice_fresh {
            notice.clone()
        } else {
            hint.unwrap_or_default()
        };
        if options.forward_ssh_agent {
            toast_text = format!("SSH AGENT SHARED   {toast_text}");
        }
        if keyboard_capture.active() {
            toast_text = format!("{}   {toast_text}", shortcut!("Release keyboard", "K"));
        }
        // Overlays, laid out so none covers another (src/overlay.rs).
        let shown = warnings.visible(Instant::now());
        let guest_lines = guest_panel.lines(Instant::now());
        let page = (stats_page != 0).then_some((stats, stats_page, keyboard_capture.active()));
        if page_key != page {
            page_lines = match page {
                Some((_, index, captured)) => {
                    crate::overlay::stats_page(&stats_lines, index, captured)
                }
                None => Vec::new(),
            };
            page_key = page;
        }
        let toast = !toast_text.is_empty();
        // The Stream settings panel takes the F8 slot while open.
        let settings_lines = if settings.open {
            settings.lines()
        } else {
            Vec::new()
        };
        let placed = crate::overlay::layout(
            window_size,
            chrome.rect(window_size, size),
            if chrome.visible() { TOOLBAR_HEIGHT } else { 0 },
            &crate::overlay::Overlays {
                toast,
                guest_lines: guest_lines.len(),
                stats_lines: if settings.open {
                    settings_lines.len()
                } else {
                    page_lines.len()
                },
                stats_extra: if stats_page == 1 && !settings.open {
                    GRAPH_HEIGHT
                } else {
                    0
                },
                wide_stats: settings.open,
                warning_lines: shown.len(),
            },
        );
        // A window too short for every row scrolls with the selection.
        let (settings_shown, first_row) =
            live_settings::visible(&settings_lines, placed.stats_lines, settings.selected());
        settings_view = placed
            .stats
            .filter(|_| settings.open)
            .map(|rect| (rect, first_row));
        use crate::hdr_present::UiLayer;
        let panels = [placed.warnings, placed.guests, placed.toast];
        let notices = (metal && panels.iter().any(Option::is_some)).then(|| {
            (
                panels,
                window_size,
                output_size,
                theme,
                shown
                    .iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>(),
                guest_lines.clone(),
                toast_text.clone(),
            )
        });
        let notices_changed = metal && metal_notices != notices;
        let draw_notices =
            !metal || snapshot_request.window || (notices_changed && notices.is_some());
        if placed.toast.is_some() {
            layers.push("notice toast");
        }
        if placed.warnings.is_some() {
            layers.push("warnings");
        }
        if placed.guests.is_some() {
            layers.push("guest/notice panel");
        }
        if draw_notices {
            let line_height = crate::overlay::PANEL_LINE as i32;
            let mut text_panel = |canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
                                  panel: Rect,
                                  fill: Color,
                                  border: Color,
                                  ink: Color,
                                  lines: &[&str]|
             -> Result<()> {
                canvas.set_draw_color(fill);
                canvas.fill_rect(panel).map_err(anyhow::Error::msg)?;
                canvas.set_draw_color(border);
                canvas.draw_rect(panel).map_err(anyhow::Error::msg)?;
                for (index, text) in lines.iter().enumerate() {
                    session_text(
                        canvas,
                        &creator,
                        &mut session_fonts,
                        &mut text_cache,
                        text,
                        Rect::new(
                            panel.x() + 10,
                            panel.y() + 6 + index as i32 * line_height,
                            panel.width().saturating_sub(20),
                            20,
                        ),
                        ink,
                    )?;
                }
                Ok(())
            };
            // Notices and control hints share one slot.
            if let Some(panel) = placed.toast {
                text_panel(
                    canvas,
                    panel,
                    theme.background,
                    theme.border,
                    theme.ink,
                    &[toast_text.as_str()],
                )?;
            }
            // G22: concise warnings over the top left of the video.
            if let Some(panel) = placed.warnings {
                text_panel(
                    canvas,
                    panel,
                    Color::RGB(48, 26, 18),
                    Color::RGB(214, 128, 60),
                    Color::RGB(255, 196, 120),
                    &shown,
                )?;
            }
            // Shared sessions: approval prompts and access changes, top right.
            if let Some(panel) = placed.guests {
                let lines: Vec<&str> = guest_lines.iter().map(String::as_str).collect();
                text_panel(
                    canvas,
                    panel,
                    Color::RGB(16, 30, 50),
                    Color::RGB(88, 160, 232),
                    Color::RGB(196, 224, 255),
                    &lines,
                )?;
            }
        }
        let stats_key = placed.stats.map(|rect| {
            (
                page,
                rect,
                placed.stats_graph,
                placed.stats_lines,
                window_size,
                output_size,
                settings.open.then_some(settings.generation),
            )
        });
        let stats_panel = StatsPanel {
            lines: if settings.open {
                &settings_shown
            } else {
                &page_lines
            },
            fit: placed.stats_lines,
            show_graph: stats_page == 1 && placed.stats_graph && !settings.open,
            graph: &graph,
            labels: &graph_labels,
        };
        if let Some(panel) = placed.stats {
            layers.push(if settings.open {
                "stream settings"
            } else {
                "F8 stats"
            });
            if !metal || snapshot_request.window {
                stats_panel.draw(canvas, &creator, &mut session_fonts, &mut text_cache, panel)?;
            }
        }
        let mut metal_cursor = None;
        if pointer_lock.active()
            && let Some(image) = cursor_image.as_ref()
            && let Some((x, y)) = locked_point(
                Some(image),
                host_pointer,
                desktop.active_monitor,
                chrome.rect(window_size, size),
            )
        {
            let w = u32::from(image.width);
            let h = u32::from(image.height);
            let rect = Rect::new(x - i32::from(image.hot_x), y - i32::from(image.hot_y), w, h);
            if metal {
                metal_cursor = Some(crate::hdr_present::Overlay {
                    rect: text_pixel_rect(rect, window_size, output_size),
                    width: w,
                    height: h,
                    stride: w as usize * 4,
                    rgba: &image.rgba,
                });
            } else {
                if cursor_texture.is_none() {
                    let mut texture =
                        creator.create_texture_static(PixelFormatEnum::RGBA32, w, h)?;
                    texture.update(None, &image.rgba, w as usize * 4)?;
                    texture.set_blend_mode(sdl2::render::BlendMode::Blend);
                    cursor_texture = Some(texture);
                }
                if let Some(texture) = &cursor_texture {
                    canvas
                        .copy(texture, None, rect)
                        .map_err(anyhow::Error::msg)?;
                }
            }
        }
        if snapshot_request.window {
            snapshot_request.window = false;
            notice = match save_window_snapshot(canvas) {
                Ok(path) => format!(
                    "Window saved ({}x{} pt, {}x{} px): {}",
                    window_size.0,
                    window_size.1,
                    canvas.output_size().unwrap_or_default().0,
                    canvas.output_size().unwrap_or_default().1,
                    path.display()
                ),
                Err(error) => format!("Window snapshot failed: {error:#}"),
            };
            tracing::info!(%notice, "snapshot");
        }
        last_layers = layers.join(", ");
        if let (Some(presenter), Some(frame)) = (&mut hdr_presenter, &hdr_frame) {
            let composed = (|| -> Result<_> {
                if chrome_changed {
                    let rect = if chrome.visible() {
                        crate::fullscreen::toolbar(window_size.0)
                    } else {
                        reveal_rect(window_size.0)
                    };
                    let pixels = read_hdr_overlay(canvas, rect, window_size)?;
                    presenter.set_layer(UiLayer::Chrome, Some(&pixels.overlay()))?;
                    metal_chrome = Some(chrome_key);
                }
                if notices_changed {
                    for (layer, rect) in [UiLayer::Warnings, UiLayer::Guests, UiLayer::Toast]
                        .into_iter()
                        .zip(panels)
                    {
                        let pixels = rect
                            .map(|r| read_hdr_overlay(canvas, r, window_size))
                            .transpose()?;
                        presenter.set_layer(
                            layer,
                            pixels.as_ref().map(HdrOverlayPixels::overlay).as_ref(),
                        )?;
                    }
                    metal_notices = notices;
                }
                if chrome_changed || draw_notices {
                    canvas.present();
                }
                // Sample the rolling graph together with the one-second HUD counters.
                if metal_stats != stats_key {
                    if let Some(rect) = placed.stats {
                        stats_panel.upload(
                            presenter,
                            &mut session_fonts,
                            rect,
                            text_pixel_rect(rect, window_size, output_size),
                        )?;
                    } else {
                        presenter.set_layer(UiLayer::Stats, None)?;
                    }
                    metal_stats = stats_key;
                }
                if cursor_dirty || metal_cursor_visible != metal_cursor.is_some() {
                    presenter.set_layer(UiLayer::Cursor, metal_cursor.as_ref())?;
                    metal_cursor_visible = metal_cursor.is_some();
                    cursor_dirty = false;
                } else if let Some(cursor) = metal_cursor {
                    presenter.move_cursor(cursor.rect);
                }
                if let Some(surface) = &frame.surface {
                    presenter.present_surface(surface, destination, &[], output_size)
                } else {
                    let hdr = frame
                        .hdr
                        .as_ref()
                        .context("missing high-precision planes")?;
                    presenter.present(
                        &crate::hdr_present::P010Frame {
                            width: frame.width,
                            height: frame.height,
                            y: &hdr.y,
                            uv: &hdr.uv,
                            y_stride: hdr.y_stride,
                            uv_stride: hdr.uv_stride,
                        },
                        destination,
                        &[],
                        output_size,
                    )
                }
            })();
            let outcome = match composed {
                Ok(outcome) => outcome,
                Err(error) if frame.surface.is_some() => {
                    fallback_from_metal(&pipeline, error)?;
                    hdr_presenter = None;
                    hdr_frame = None;
                    hdr_frame_pending = false;
                    frame_decoded_at = None;
                    frame_latency = None;
                    pacer.clear();
                    continue;
                }
                Err(error) => return Err(error),
            };
            match outcome {
                crate::hdr_present::PresentOutcome::Presented { headroom } => {
                    if desktop.dynamic_range == protocol::DynamicRange::Hdr10 {
                        hdr_headroom = Some(headroom);
                    }
                    if hdr_frame_pending {
                        frames += 1;
                        total_frames += 1;
                        hdr_frame_pending = false;
                        if switch_ack
                            && frame.width == desktop.width
                            && frame.height == desktop.height
                        {
                            switching = false;
                            awaiting_initial = false;
                            switch_ack = false;
                        }
                    }
                }
                crate::hdr_present::PresentOutcome::DrawableUnavailable => {
                    // Keep the pending frame and its timings for the next
                    // successful presentation (or replacement by a fresher one).
                    deferred_redraw = hdr_frame_pending;
                }
            }
        } else {
            canvas.present();
        }
        if !hdr_frame_pending && let Some(decoded_at) = frame_decoded_at.take() {
            gpu_presented += u64::from(gpu_frame.is_some());
            present_timer.presented(decoded_at);
            let now = Instant::now();
            let stages = frame_latency.and_then(|frame| e2e_latency.presented(&frame, now, &clock));
            health.frame(now, frame_latency.as_ref());
            pace.presented(now, frame_held);
            if let Some(last) = last_video_present {
                graph.frame(
                    now.saturating_duration_since(last).as_secs_f32() * 1000.0,
                    stages.map(|stages| stages.total as f32 / 1000.0),
                );
            }
            last_video_present = Some(now);
            frame_latency = None;
        }
        if bitrate_sample.0.elapsed() >= Duration::from_millis(250) {
            let bytes = stream_stats.received_bytes.load(Ordering::Relaxed);
            graph.bitrate(
                bytes.saturating_sub(bitrate_sample.1) as f32 * 8.0
                    / bitrate_sample.0.elapsed().as_secs_f32()
                    / 1_000_000.0,
            );
            bitrate_sample = (Instant::now(), bytes);
        }
        if options
            .exit_after_frames
            .is_some_and(|limit| total_frames >= limit)
        {
            break;
        }
        last_present = Some(Instant::now());
    }
    present_timer.log();
    log_end_to_end(&e2e_latency, &clock);
    if let Some(recorder) = recorder.take() {
        recorder.finish(crate::metrics::Summary {
            snapshot: &stream_stats.snapshot(),
            displayed_frames: total_frames as u64,
            e2e: (e2e_latency.frames() > 0).then(|| e2e_latency.percentiles(true)),
            e2e_frames: e2e_latency.frames(),
            frame_time_us: pace.frame_time_us(),
            warnings: warning_count,
            reason: if reconnect || restart.is_some() {
                "reconnect"
            } else {
                "closed"
            },
        });
    }
    let (frame_time_mean_us, frame_time_sd_us, frame_time_p95_us) = pace.frame_time_us();
    let (held_p50_us, held_p95_us) = pace.held_us();
    tracing::info!(
        pacing = ?pacer.mode(),
        gpu_presented,
        frame_time_mean_us,
        frame_time_sd_us,
        frame_time_p95_us,
        held_p50_us,
        held_p95_us,
        late = pacer.late,
        dropped = pacer.dropped,
        "frame pacing summary"
    );
    let _ = events.try_send(Event::ReleaseAll);
    // Nothing stays pressed locally either; the next session in this window
    // takes the keyboard again if it had it.
    controllers.release_all();
    options.resume_keyboard_capture = keyboard_capture.active();
    if stopped.is_some() || host_ended.is_some() {
        let backdrop = match (hdr_presenter.take(), hdr_frame.take()) {
            (Some(presenter), Some(frame)) => Backdrop::Metal {
                presenter: Box::new(presenter),
                frame: Box::new(frame),
            },
            _ => (|| -> Result<Backdrop> {
                // Draw the last frame alone and keep a copy of it.
                canvas.set_logical_size(0, 0)?;
                canvas.set_draw_color(sdl2::pixels::Color::RGB(12, 15, 20));
                canvas.clear();
                let output = canvas.output_size().map_err(anyhow::Error::msg)?;
                let destination = chrome.video_rect(output, size);
                #[allow(unused_mut)]
                let mut drawn = false;
                if let Some(texture) = &texture {
                    canvas
                        .copy(texture, None, destination)
                        .map_err(anyhow::Error::msg)?;
                    drawn = true;
                }
                #[cfg(target_os = "linux")]
                if let Some(frame) = gpu_frame.as_ref() {
                    drawn |= ZeroCopy::draw_or_download(
                        &mut zero_copy,
                        canvas,
                        frame,
                        destination,
                        &pipeline,
                    )?;
                }
                if !drawn {
                    return Ok(Backdrop::None);
                }
                let rgba = canvas
                    .read_pixels(None, PixelFormatEnum::RGBA32)
                    .map_err(anyhow::Error::msg)?;
                Ok(Backdrop::Pixels {
                    width: output.0,
                    height: output.1,
                    rgba,
                })
            })()
            .unwrap_or_else(|error| {
                tracing::debug!(error = format!("{error:#}"), "last frame not kept");
                Backdrop::None
            }),
        };
        let ended = stopped_by(host_ended);
        let detail = stopped.map_or_else(
            || "the host ended this session".to_owned(),
            |error| format!("{error:#}"),
        );
        tracing::warn!(%detail, "session stopped; the window stays open");
        return Ok(SessionEnd::Stopped(Box::new(Stopped {
            ended,
            detail,
            backdrop,
        })));
    }
    // Disconnect also triggers host-side release of every held key/button.
    Ok(match restart {
        Some(status) => SessionEnd::Restart(status),
        None if reconnect => SessionEnd::Reconnect,
        None => SessionEnd::Closed,
    })
}

/// The settings a session runs with, for its Stream settings panel.
fn live_values(
    options: &Options,
    desktop: &Desktop,
    muted: bool,
    stats: u8,
    pixel_perfect: bool,
    mic_muted: bool,
) -> live_settings::Values {
    live_settings::Values {
        width: options.width,
        fps: options.fps,
        bitrate: options.bitrate,
        // Unchosen: what the host uses.
        encoder_preset: options
            .encoder_preset
            .or(desktop.encoder_presets.then_some(desktop.encoder_preset)),
        monitor: desktop.active_monitor,
        codec: options.codec,
        chroma_444: options.chroma_444,
        ten_bit: options.ten_bit,
        dynamic_range: options.dynamic_range,
        software_decoder: options.software_decoder,
        vsync: options.vsync,
        pacing: options.pacing,
        audio: (options.audio_format, options.audio_bitrate),
        speakers: options.audio_channels,
        muted,
        mic: options.mic,
        mic_muted,
        relative_mouse: options.relative_mouse,
        scroll_direction: options.scroll_direction,
        scroll_device: options.scroll_device,
        scroll_speed: options.scroll_speed,
        gamepad_type: options.gamepad_type,
        swap_ctrl_cmd: options.swap_ctrl_cmd,
        keep_local: options.keep_local.clone(),
        clipboard: options.clipboard,
        stats,
        warnings: !options.no_warnings,
        pixel_perfect,
    }
}

/// The settings fixed at connect, from the panel's staged values, for the
/// reconnect that applies them.
fn apply_staged(options: &mut Options, staged: &live_settings::Values) {
    options.codec = staged.codec;
    options.chroma_444 = staged.chroma_444;
    options.ten_bit = staged.ten_bit;
    options.dynamic_range = staged.dynamic_range;
    options.software_decoder = staged.software_decoder;
    options.vsync = staged.vsync;
    (options.audio_format, options.audio_bitrate) = staged.audio;
    options.audio_channels = staged.speakers;
    options.mic = staged.mic;
}

/// The keys the open Stream settings panel takes.
fn settings_key(key: Keycode) -> Option<live_settings::Key> {
    use live_settings::Key;
    Some(match key {
        Keycode::Up => Key::Up,
        Keycode::Down => Key::Down,
        Keycode::Left => Key::Left,
        Keycode::Right => Key::Right,
        Keycode::Return | Keycode::KpEnter | Keycode::Space => Key::Activate,
        Keycode::Escape => Key::Close,
        _ => return None,
    })
}

const TOOLBAR_HEIGHT: u32 = crate::fullscreen::HEIGHT;
/// The F8 graph: three rows under the title line.
const GRAPH_ROW: i32 = 40;
const GRAPH_HEIGHT: u32 = 3 * GRAPH_ROW as u32 + 8;

/// Longest render-loop sleep when nothing wakes it: bounds how late polled
/// state (pipeline errors, toolbar hiding, probes) is noticed.
const IDLE_WAIT: Duration = Duration::from_millis(10);
/// How often the window's size and display are re-read (cheap SDL queries).
const DISPLAY_POLL: Duration = Duration::from_millis(250);

/// SDL user event type that wakes the session render loop (decoded frame,
/// host update or session end); 0 until registered.
static WAKE_EVENT: AtomicU32 = AtomicU32::new(0);
/// At most one wake event is queued; the loop clears this before it looks for
/// new work, so a frame stored after that always queues another wake.
static WAKE_QUEUED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
static FRAME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(target_os = "linux")]
static FRAME_READY: std::sync::Condvar = std::sync::Condvar::new();

fn wake_render_loop() {
    let kind = WAKE_EVENT.load(Ordering::Acquire);
    if kind == 0 || WAKE_QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Pair with the predicate check under the lock so notification cannot
    // fall between that check and the render thread going to sleep.
    #[cfg(target_os = "linux")]
    {
        let _guard = FRAME_LOCK.lock().unwrap();
        FRAME_READY.notify_one();
    }
    // SAFETY: an all-zero SDL_Event is valid; only its type is set.
    let mut event: sdl2::sys::SDL_Event = unsafe { std::mem::zeroed() };
    event.type_ = kind;
    // SAFETY: SDL_PushEvent is thread-safe and copies the event.
    if unsafe { sdl2::sys::SDL_PushEvent(&mut event) } != 1 {
        WAKE_QUEUED.store(false, Ordering::Release);
    }
}

/// Registers the wake event (once per process) and routes decoder frame
/// notifications to it. False when SDL has no user event types left; the
/// loop then keeps its 1 ms poll.
fn register_render_wake() -> bool {
    if WAKE_EVENT.load(Ordering::Acquire) == 0 {
        // SAFETY: called on the SDL thread after SDL_Init.
        let kind = unsafe { sdl2::sys::SDL_RegisterEvents(1) };
        if kind == u32::MAX {
            return false;
        }
        WAKE_EVENT.store(kind, Ordering::Release);
    }
    media::set_presenter_wake(wake_render_loop);
    true
}

/// Decoder-ready → presented latency and render-loop cost, logged when the
/// window closes so loop scheduling changes can be compared (H9).
struct PresentTimer {
    started: Instant,
    cpu_start: Duration,
    iterations: u64,
    /// Microseconds from a frame being stored by the decoder to its present.
    samples: Vec<u32>,
    /// Microseconds from a frame being stored to the loop taking it.
    pickups: Vec<u32>,
}

impl PresentTimer {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            cpu_start: thread_cpu_time(),
            iterations: 0,
            samples: Vec::new(),
            pickups: Vec::new(),
        }
    }
    fn picked_up(&mut self, decoded_at: Instant) {
        Self::sample(&mut self.pickups, decoded_at);
    }
    fn presented(&mut self, decoded_at: Instant) {
        Self::sample(&mut self.samples, decoded_at);
    }
    fn sample(samples: &mut Vec<u32>, since: Instant) {
        if samples.len() < 1 << 20 {
            samples.push(since.elapsed().as_micros().min(u32::MAX as u128) as u32);
        }
    }
    fn log(self) {
        let wall = self.started.elapsed().as_secs_f64().max(1e-3);
        let cpu = thread_cpu_time()
            .saturating_sub(self.cpu_start)
            .as_secs_f64();
        // Mean, p50, p95 and max in microseconds.
        let summary = |mut samples: Vec<u32>| {
            samples.sort_unstable();
            let at = |p: usize| {
                samples
                    .get((samples.len() * p / 100).min(samples.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or(0)
            };
            let mean = samples.iter().map(|&us| u64::from(us)).sum::<u64>()
                / (samples.len() as u64).max(1);
            format!(
                "{mean}/{}/{}/{}",
                at(50),
                at(95),
                samples.last().copied().unwrap_or(0)
            )
        };
        tracing::info!(
            frames = self.samples.len(),
            ready_to_pickup_us = summary(self.pickups),
            ready_to_present_us = summary(self.samples),
            loop_iterations_per_s = (self.iterations as f64 / wall).round() as u64,
            loop_cpu_percent = format!("{:.1}", cpu * 100.0 / wall),
            "video presentation summary (mean/p50/p95/max)"
        );
    }
}

/// Builds the once-a-second session health sample for the warnings
/// (`overlay::Warnings`) from the stream counters and host telemetry.
#[derive(Default)]
struct HealthSampler {
    skipped_groups: u64,
    recoveries: u64,
    /// Arrival of the previous frame (client `clock_us`).
    last_arrival_us: Option<u64>,
    /// Lowest arrival − host capture this session (offset included).
    fastest_transit_us: Option<i64>,
    /// This second's longest arrival gap, and how late (µs) the frame
    /// ending it was against the fastest transit.
    stall: (u64, Option<u64>),
}

impl HealthSampler {
    /// A frame was taken for display at `now`; tracks arrival gaps and
    /// whether the frame ending one was held up on the way.
    fn frame(&mut self, now: Instant, latency: Option<&crate::stats::FrameLatency>) {
        let arrival = latency.map_or_else(|| protocol::clock_us(now), |frame| frame.received_us);
        let late = latency.map(|frame| {
            let transit = frame.received_us as i64 - frame.host.capture_us as i64;
            let fastest = self.fastest_transit_us.get_or_insert(transit);
            *fastest = (*fastest).min(transit);
            (transit - *fastest) as u64
        });
        if let Some(last) = self.last_arrival_us {
            let gap = arrival.saturating_sub(last);
            if gap > self.stall.0 {
                self.stall = (gap, late);
            }
        }
        self.last_arrival_us = Some(arrival);
    }

    fn sample(
        &mut self,
        stats: &crate::stats::StreamStats,
        desktop: &Desktop,
        host_encode_us: u64,
        host_encoder: &str,
    ) -> crate::overlay::Sample {
        let snapshot = stats.snapshot();
        let delta = |now: u64, previous: &mut u64| {
            let delta = now.saturating_sub(*previous);
            *previous = now;
            delta
        };
        let queue_delay_ms = stats.queue_delay_ms.load(Ordering::Relaxed);
        let (stall_us, late_us) = std::mem::take(&mut self.stall);
        crate::overlay::Sample {
            stream_fps: desktop.fps,
            skipped_groups: delta(snapshot.skipped_groups, &mut self.skipped_groups),
            decoder_recoveries: delta(snapshot.decoder_recoveries, &mut self.recoveries),
            queue_delay_ms: u32::try_from(queue_delay_ms).ok(),
            stepped_down: desktop.stepped_down,
            decode_us: snapshot.decode_us,
            software_decoder_fallback: stats.software_fallback.load(Ordering::Relaxed),
            host_encode_us,
            host_software_encoder: crate::overlay::software_encoder(host_encoder),
            stall_ms: stall_us / 1000,
            stall_late_ms: late_us.map(|late| late / 1000),
        }
    }
}

/// The stream as a metrics file describes it (`metrics::Recorder::stream`).
fn stream_description(
    desktop: &Desktop,
    stats: &crate::stats::StreamStats,
    encoder: &str,
    renderer: &str,
) -> crate::metrics::Stream {
    crate::metrics::Stream {
        codec: desktop.codec.label().to_owned(),
        dynamic_range: desktop.dynamic_range.label().to_owned(),
        width: desktop.width,
        height: desktop.height,
        fps: desktop.fps,
        bitrate_kbps: desktop.bitrate,
        decoder: stats.decoder.lock().unwrap().clone(),
        encoder: encoder.to_owned(),
        renderer: renderer.to_owned(),
    }
}

/// Whole-session end-to-end stages (p50/p95 µs), logged when the window
/// closes; nothing for hosts without frame timing.
fn log_end_to_end(latency: &crate::stats::LatencyStats, clock: &crate::stats::ClockSync) {
    if latency.frames() == 0 {
        return;
    }
    let stages = latency.percentiles(true);
    let stage = |index: usize| format!("{}/{}", stages[index].0, stages[index].1);
    let (clock_offset_us, clock_rtt_us) = clock.offset().unwrap_or_default();
    tracing::info!(
        frames = latency.frames(),
        capture_encode_us = stage(0),
        encode_send_us = stage(1),
        network_us = stage(2),
        receive_decode_us = stage(3),
        decode_present_us = stage(4),
        total_us = stage(5),
        clock_offset_us,
        clock_rtt_us,
        "end-to-end latency summary (p50/p95)"
    );
}

/// `--smoke-flash`: clicks against a `--flash-on-input` host and times each
/// click until a frame shows the other colour (software click→frame,
/// without display scanout; docs/performance.md).
#[derive(Default)]
struct FlashTimer {
    /// Last seen picture: white or black.
    white: Option<bool>,
    /// Press time while its flip has not been seen.
    pressed: Option<Instant>,
    /// Release due for the press in flight.
    release_at: Option<Instant>,
    next_press: Option<Instant>,
    samples: Vec<Duration>,
}

impl FlashTimer {
    const INTERVAL: Duration = Duration::from_millis(400);

    /// The next click event due, if any.
    fn click(&mut self, now: Instant) -> Option<Event> {
        if self.release_at.is_some_and(|at| now >= at) {
            self.release_at = None;
            return Some(Event::Button {
                button: 1,
                down: false,
            });
        }
        // Start once a frame was seen; one press in flight at a time.
        let due = self.white.is_some()
            && self.pressed.is_none()
            && self.release_at.is_none()
            && self.next_press.is_none_or(|at| now >= at);
        if !due {
            return None;
        }
        self.pressed = Some(now);
        self.release_at = Some(now + Duration::from_millis(30));
        self.next_press = Some(now + Self::INTERVAL);
        Some(Event::Button {
            button: 1,
            down: true,
        })
    }

    fn frame(&mut self, frame: &media::Image, now: Instant) {
        let (width, height) = (frame.width as usize, frame.height as usize);
        let luma = if let Some(nv12) = &frame.nv12 {
            nv12.y.get(height / 2 * nv12.y_stride + width / 2).copied()
        } else {
            frame
                .data
                .get(height / 2 * frame.stride + width / 2 * 3)
                .copied()
        };
        let Some(luma) = luma else {
            return;
        };
        let white = luma > 128;
        if self.white.is_some_and(|seen| seen != white)
            && let Some(pressed) = self.pressed.take()
        {
            self.samples.push(now.saturating_duration_since(pressed));
        }
        self.white = Some(white);
        // A press whose flip never came (lost or late) does not block forever.
        if self
            .pressed
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(2))
        {
            self.pressed = None;
        }
    }

    /// (presses timed, p50 µs, p95 µs).
    fn summary(&self) -> (usize, i64, i64) {
        let mut micros: Vec<i64> = self
            .samples
            .iter()
            .map(|sample| sample.as_micros() as i64)
            .collect();
        (
            micros.len(),
            crate::stats::percentile(&mut micros, 50),
            crate::stats::percentile(&mut micros, 95),
        )
    }
}

/// CPU time consumed by the calling thread (the render loop).
#[cfg(windows)]
fn thread_cpu_time() -> Duration {
    crate::windows::thread_cpu_time()
}

/// CPU time consumed by the calling thread (the render loop).
#[cfg(not(windows))]
fn thread_cpu_time() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out-pointer; the clock is supported on Linux and macOS.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

fn clipboard_enabled(
    options: &Options,
    desktop: &Desktop,
    access: Option<protocol::SessionAccess>,
) -> bool {
    options.clipboard && desktop.clipboard && access.is_none_or(|a| a.permissions.clipboard)
}

/// Ctrl+Alt+S: what to save next (docs/ux-audit.md, "Double overlapping
/// text"). Comparing the window with the unscaled decoded frame tells a
/// host/encoder artefact from a client presentation one.
#[derive(Default)]
struct Snapshot {
    window: bool,
    video: bool,
}

impl Snapshot {
    fn requested() -> Self {
        Self {
            window: true,
            video: true,
        }
    }
}

/// `~/Downloads/teleport-<time>-<kind>.bmp`, else the temporary directory.
fn snapshot_path(kind: &str) -> PathBuf {
    let directory = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .filter(|path| path.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis());
    directory.join(format!("teleport-{stamp}-{kind}.bmp"))
}

fn save_bmp(path: &std::path::Path, width: u32, height: u32, rgb: &mut [u8]) -> Result<()> {
    let surface =
        sdl2::surface::Surface::from_data(rgb, width, height, width * 3, PixelFormatEnum::RGB24)
            .map_err(anyhow::Error::msg)?;
    surface.save_bmp(path).map_err(anyhow::Error::msg)
}

/// The decoded frame before any scaling; `None` when it never reaches the
/// CPU (zero-copy, native Mac surfaces, HDR planes).
fn save_video_snapshot(frame: &media::Image) -> Result<Option<PathBuf>> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let mut rgb = vec![0_u8; width * height * 3];
    if let Some(nv12) = &frame.nv12 {
        // Luma only: enough to see doubled edges.
        for row in 0..height {
            let line = &nv12.y[row * nv12.y_stride..][..width];
            for (pixel, &luma) in rgb[row * width * 3..][..width * 3]
                .chunks_exact_mut(3)
                .zip(line)
            {
                pixel.fill(luma);
            }
        }
    } else if frame.gpu.is_none()
        && frame.hdr.is_none()
        && frame.surface.is_none()
        && frame.data.len() >= frame.stride * height.saturating_sub(1) + width * 3
    {
        for row in 0..height {
            rgb[row * width * 3..][..width * 3]
                .copy_from_slice(&frame.data[row * frame.stride..][..width * 3]);
        }
    } else {
        return Ok(None);
    }
    let path = snapshot_path("video");
    save_bmp(&path, frame.width, frame.height, &mut rgb)?;
    Ok(Some(path))
}

/// Everything the SDL renderer drew this frame, at drawable resolution.
fn save_window_snapshot(canvas: &mut sdl2::render::Canvas<sdl2::video::Window>) -> Result<PathBuf> {
    let logical = canvas.logical_size();
    canvas.set_logical_size(0, 0)?;
    let (width, height) = canvas.output_size().map_err(anyhow::Error::msg)?;
    let pixels = canvas.read_pixels(None, PixelFormatEnum::RGB24);
    canvas.set_logical_size(logical.0, logical.1)?;
    let mut pixels = pixels.map_err(anyhow::Error::msg)?;
    let path = snapshot_path("window");
    save_bmp(&path, width, height, &mut pixels)?;
    Ok(path)
}

struct HdrOverlayPixels {
    rect: Rect,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl HdrOverlayPixels {
    fn overlay(&self) -> crate::hdr_present::Overlay<'_> {
        crate::hdr_present::Overlay {
            rect: self.rect,
            width: self.width,
            height: self.height,
            stride: self.width as usize * 4,
            rgba: &self.pixels,
        }
    }
}

fn read_hdr_overlay(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    rect: Rect,
    window: (u32, u32),
) -> Result<HdrOverlayPixels> {
    let rect = rect
        .intersection(Rect::new(0, 0, window.0, window.1))
        .context("HDR overlay is outside the window")?;
    let (output_width, output_height) = canvas.output_size().map_err(anyhow::Error::msg)?;
    let sx = f64::from(output_width) / f64::from(window.0.max(1));
    let sy = f64::from(output_height) / f64::from(window.1.max(1));
    let x = (f64::from(rect.x()) * sx).floor() as i32;
    let y = (f64::from(rect.y()) * sy).floor() as i32;
    let right = (f64::from(rect.right()) * sx)
        .ceil()
        .min(f64::from(output_width)) as i32;
    let bottom = (f64::from(rect.bottom()) * sy)
        .ceil()
        .min(f64::from(output_height)) as i32;
    let pixels_rect = Rect::new(x, y, (right - x).max(1) as u32, (bottom - y).max(1) as u32);
    // ReadPixels uses physical coordinates but clips to the renderer viewport.
    // Remove logical-size letterboxing during readback so fractional scaling
    // cannot leave a clipped, uninitialized edge in SDL's returned buffer.
    let logical = canvas.logical_size();
    canvas.set_logical_size(0, 0)?;
    let pixels = canvas.read_pixels(pixels_rect, PixelFormatEnum::RGBA32);
    canvas.set_logical_size(logical.0, logical.1)?;
    let pixels = pixels.map_err(anyhow::Error::msg)?;
    Ok(HdrOverlayPixels {
        rect: pixels_rect,
        width: pixels_rect.width(),
        height: pixels_rect.height(),
        pixels,
    })
}

fn configuration_matches(desktop: &Desktop, requested: Option<(u32, u32, u32)>) -> bool {
    requested.is_none_or(|(width, fps, bitrate)| {
        let width = if width == 0 {
            desktop.native_width
        } else {
            width
        } / 2
            * 2;
        desktop.width == width && desktop.fps == fps && desktop.bitrate == bitrate
    })
}

fn video_generation_matches(start_group: u64, frame_group: Option<u64>) -> bool {
    // A legacy host has no generation barrier. New hosts require positively
    // attributed frames; unknown PTS/group metadata must never unlock input.
    start_group == 0 || frame_group.is_some_and(|group| group >= start_group)
}

fn toggle_keyboard_capture(
    capture: &mut crate::keyboard_capture::Capture,
    window: Option<sdl2::video::Window>,
) -> String {
    if capture.active() {
        capture.release();
        "Keyboard released locally".into()
    } else if window.is_some_and(|window| capture.bind(window)) {
        format!(
            "{} · {}",
            shortcut!("Release keyboard", "K"),
            shortcut!("Disconnect", "Q")
        )
    } else {
        "Keyboard capture unavailable on this window/backend".into()
    }
}

struct SessionFonts<'ttf> {
    ttf: &'ttf sdl2::ttf::Sdl2TtfContext,
    fonts: std::collections::HashMap<u16, sdl2::ttf::Font<'ttf, 'static>>,
}

impl SessionFonts<'_> {
    fn get(&mut self, points: u16) -> Result<&sdl2::ttf::Font<'_, 'static>> {
        if !self.fonts.contains_key(&points) {
            if self.fonts.len() >= 16 {
                self.fonts.clear();
            }
            self.fonts.insert(
                points,
                self.ttf
                    .load_font(crate::launcher::font_path()?, points)
                    .map_err(anyhow::Error::msg)?,
            );
        }
        Ok(self.fonts.get(&points).unwrap())
    }
}

struct StatsPanel<'a> {
    lines: &'a [String],
    fit: usize,
    show_graph: bool,
    graph: &'a crate::overlay::Graph,
    labels: &'a [String; 3],
}

impl StatsPanel<'_> {
    // Rasterize directly into CPU memory. Reading a Retina-sized panel back
    // from the window stalls both the Metal command queue and the event loop.
    fn upload(
        &self,
        presenter: &mut crate::hdr_present::HdrPresenter,
        fonts: &mut SessionFonts<'_>,
        panel: Rect,
        pixels: Rect,
    ) -> Result<()> {
        let surface =
            sdl2::surface::Surface::new(pixels.width(), pixels.height(), PixelFormatEnum::RGBA32)
                .map_err(anyhow::Error::msg)?;
        let mut canvas = surface.into_canvas().map_err(anyhow::Error::msg)?;
        canvas.set_logical_size(panel.width(), panel.height())?;
        let creator = canvas.texture_creator();
        self.draw(
            &mut canvas,
            &creator,
            fonts,
            &mut Default::default(),
            Rect::new(0, 0, panel.width(), panel.height()),
        )?;
        canvas.present();
        let surface = canvas.surface();
        surface.with_lock(|rgba| {
            presenter.set_layer(
                crate::hdr_present::UiLayer::Stats,
                Some(&crate::hdr_present::Overlay {
                    rect: pixels,
                    width: pixels.width(),
                    height: pixels.height(),
                    stride: surface.pitch() as usize,
                    rgba,
                }),
            )
        })
    }

    fn draw<'a, T: sdl2::render::RenderTarget>(
        &self,
        canvas: &mut sdl2::render::Canvas<T>,
        creator: &'a sdl2::render::TextureCreator<T::Context>,
        session_fonts: &mut SessionFonts<'_>,
        text_cache: &mut std::collections::HashMap<String, sdl2::render::Texture<'a>>,
        panel: Rect,
    ) -> Result<()> {
        use sdl2::pixels::Color;
        let panel_width = panel.width();
        canvas.set_draw_color(Color::RGB(16, 23, 33));
        canvas.fill_rect(panel).map_err(anyhow::Error::msg)?;
        canvas.set_draw_color(Color::RGB(67, 103, 114));
        canvas.draw_rect(panel).map_err(anyhow::Error::msg)?;
        let graph_height = if self.show_graph {
            // Rolling graph under the title: frame time, latency, bitrate.
            let series = [
                (&self.graph.frame_ms, 20.0, Color::RGB(99, 218, 193)),
                (&self.graph.latency_ms, 20.0, Color::RGB(240, 190, 90)),
                (&self.graph.mbps, 5.0, Color::RGB(130, 170, 250)),
            ];
            for (row, ((values, floor, color), label)) in
                series.into_iter().zip(self.labels).enumerate()
            {
                let top = panel.y() + 40 + row as i32 * GRAPH_ROW;
                session_text(
                    canvas,
                    creator,
                    session_fonts,
                    text_cache,
                    label,
                    Rect::new(panel.x() + 14, top + 8, 200, 20),
                    color,
                )?;
                let area = Rect::new(
                    panel.x() + 220,
                    top,
                    panel_width.saturating_sub(234).max(1),
                    GRAPH_ROW as u32 - 6,
                );
                canvas.set_draw_color(Color::RGB(28, 38, 52));
                canvas.fill_rect(area).map_err(anyhow::Error::msg)?;
                let (points, _) = crate::overlay::Graph::points(values, area, floor);
                if points.len() > 1 {
                    canvas.set_draw_color(color);
                    canvas.draw_lines(&points[..]).map_err(anyhow::Error::msg)?;
                }
            }
            GRAPH_HEIGHT as i32
        } else {
            0
        };
        // Lines cut by a short window say so on the last one shown.
        let fit = self.fit;
        let cut = self.lines.len() - fit;
        for (index, line) in self.lines.iter().take(fit).enumerate() {
            let more;
            let line = if cut > 0 && index + 1 == fit && index > 0 {
                more = format!("… {} more lines: enlarge the window", cut + 1);
                &more
            } else {
                line
            };
            let offset = if index == 0 { 0 } else { graph_height };
            session_text(
                canvas,
                creator,
                session_fonts,
                text_cache,
                line,
                Rect::new(
                    panel.x() + 14,
                    panel.y() + 14 + index as i32 * crate::overlay::STATS_LINE as i32 + offset,
                    panel_width.saturating_sub(28),
                    20,
                ),
                if index == 0 {
                    Color::RGB(99, 218, 193)
                } else {
                    Color::RGB(207, 220, 234)
                },
            )?;
        }
        Ok(())
    }
}

fn session_text<'a, T: sdl2::render::RenderTarget>(
    canvas: &mut sdl2::render::Canvas<T>,
    creator: &'a sdl2::render::TextureCreator<T::Context>,
    fonts: &mut SessionFonts<'_>,
    cache: &mut std::collections::HashMap<String, sdl2::render::Texture<'a>>,
    text: &str,
    rect: Rect,
    color: sdl2::pixels::Color,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let logical = canvas.logical_size();
    let logical = if logical.0 == 0 {
        canvas.output_size().map_err(anyhow::Error::msg)?
    } else {
        logical
    };
    let output = canvas.output_size().map_err(anyhow::Error::msg)?;
    let scale =
        (output.0 as f64 / logical.0.max(1) as f64).min(output.1 as f64 / logical.1.max(1) as f64);
    let points = (14.0 * scale).round().clamp(1.0, 256.0) as u16;
    let key = format!("{points}:{text}");
    if !cache.contains_key(&key) {
        if cache.len() >= 128 {
            cache.clear();
        }
        let font = fonts.get(points)?;
        let surface = font.render(text).blended(sdl2::pixels::Color::WHITE)?;
        cache.insert(key.clone(), creator.create_texture_from_surface(&surface)?);
    }
    let texture = cache.get_mut(&key).unwrap();
    texture.set_color_mod(color.r, color.g, color.b);
    let query = texture.query();
    let destination = text_pixel_rect(rect, logical, output);
    let width = query.width.min(destination.width());
    let height = query.height.min(destination.height());
    if width == 0 || height == 0 {
        return Ok(());
    }
    // Rasterize at the actual drawable DPI and copy 1:1 onto pixel-aligned
    // coordinates. Do not downsample a fixed 2x font or stretch at fractional DPI.
    let saved_logical = canvas.logical_size();
    canvas.set_logical_size(0, 0)?;
    let result = canvas.copy(
        texture,
        Rect::new(0, 0, width, height),
        Rect::new(destination.x(), destination.y(), width, height),
    );
    canvas.set_logical_size(saved_logical.0, saved_logical.1)?;
    result.map_err(anyhow::Error::msg)
}

fn text_pixel_rect(rect: Rect, logical: (u32, u32), output: (u32, u32)) -> Rect {
    let scale =
        (output.0 as f64 / logical.0.max(1) as f64).min(output.1 as f64 / logical.1.max(1) as f64);
    let offset_x = (output.0 as f64 - logical.0 as f64 * scale) / 2.0;
    let offset_y = (output.1 as f64 - logical.1 as f64 * scale) / 2.0;
    Rect::new(
        (offset_x + rect.x() as f64 * scale).round() as i32,
        (offset_y + rect.y() as f64 * scale).round() as i32,
        (rect.width() as f64 * scale).floor() as u32,
        (rect.height() as f64 * scale).floor() as u32,
    )
}

/// An error once the session's network task ended: always marked
/// [`crate::connection::Lost`], so the window reconnects rather than giving up.
fn check_network(network: &mut Network, runtime: &Runtime) -> Result<()> {
    if network.0.is_finished() {
        let result = match runtime.block_on(&mut network.0) {
            Ok(Ok(())) => Err(anyhow::anyhow!("network session ended")),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.into()),
        };
        return result.context(crate::connection::Lost);
    }
    Ok(())
}

/// How a session's network task ended, once it has.
#[derive(Debug)]
enum NetworkEnd {
    /// It received `Update::SessionEnded` before the connection went.
    ByHost(protocol::EndReason, Option<String>),
    /// Without a word from the host: a drop ([`check_network`]).
    Lost(anyhow::Error),
}

/// [`check_network`] for the session loop, which checks the network before
/// it reads the update queue: a host that ends a session publishes
/// `SessionEnded` and then closes, so the network task may already have
/// ended with the host's word still queued. Every update the task received
/// is in the queue once it has ended (it sends before it reads on), so the
/// queue is read to the end here and a `SessionEnded` in it decides.
fn network_end(
    network: &mut Network,
    updates: &mut mpsc::Receiver<Update>,
    runtime: &Runtime,
) -> Option<NetworkEnd> {
    let error = check_network(network, runtime).err()?;
    while let Ok(update) = updates.try_recv() {
        if let Update::SessionEnded { reason, text } = update {
            return Some(NetworkEnd::ByHost(reason, text));
        }
    }
    Some(NetworkEnd::Lost(error))
}

/// Zero-copy presenter bound to the session window's GL context: CUDA→GL on
/// an NVIDIA context, or VA-API dma-buf→EGLImage on an EGL context (Wayland,
/// or X11 with `TELEPORT_X11_EGL=1`), with the VA-API decoder opened on that
/// EGL display's own render node. GLX contexts never get the VA-API path.
/// Other windows (monitor windows) create their own renderer contexts, so
/// the session context is made current explicitly before every GL use.
#[cfg(target_os = "linux")]
struct ZeroCopy {
    presenter: crate::ffmpeg::GlPresenter,
    decoder: String,
    interop: crate::ffmpeg::GpuInterop,
    window: *mut sdl2::sys::SDL_Window,
    context: sdl2::sys::SDL_GLContext,
}

#[cfg(target_os = "linux")]
impl ZeroCopy {
    /// Must run right after the session renderer is created, while its GL
    /// context is current.
    fn new(
        canvas: &sdl2::render::Canvas<sdl2::video::Window>,
        options: &Options,
        prefer_nv12: bool,
    ) -> Option<Self> {
        if !prefer_nv12
            || options.software_decoder
            || !crate::ffmpeg::enabled().ok()?
            || canvas.info().name != "opengl"
            || std::env::var("TELEPORT_ZERO_COPY").as_deref() == Ok("0")
        {
            return None;
        }
        let context = unsafe { sdl2::sys::SDL_GL_GetCurrentContext() };
        if context.is_null()
            || unsafe { sdl2::sys::SDL_GL_GetCurrentWindow() } != canvas.window().raw()
        {
            return None;
        }
        let get = sdl2::sys::SDL_GL_GetProcAddress;
        let presenter = crate::ffmpeg::GlPresenter::cuda(get)
            .or_else(|| crate::ffmpeg::GlPresenter::vaapi(get))?;
        Some(Self {
            decoder: presenter.decoder_name(),
            interop: presenter.interop(),
            presenter,
            window: canvas.window().raw(),
            context,
        })
    }

    /// The decoder whose frames this presenter draws ("cuda" or
    /// "vaapi@<render node>").
    fn decoder_name(&self) -> String {
        self.decoder.clone()
    }

    fn pixel_path(&self) -> &'static str {
        match self.interop {
            crate::ffmpeg::GpuInterop::Cuda => {
                "CUDA surface / OpenGL zero-copy (no video CPU copy)"
            }
            crate::ffmpeg::GpuInterop::Vaapi => {
                "VA-API DMA-BUF / EGLImage zero-copy (no video CPU copy)"
            }
        }
    }

    /// A failed import affects this window only. Keep its decoder and
    /// switch subsequent frames to CPU upload without a reconnect.
    fn draw_or_download(
        presenter: &mut Option<Self>,
        canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
        frame: &crate::ffmpeg::GpuFrame,
        rect: Rect,
        pipeline: &media::Pipeline,
    ) -> Result<bool> {
        let Some(active) = presenter else {
            // Already queued before a previous draw disabled interop.
            return Ok(false);
        };
        if let Err(error) = active.draw(canvas, frame, rect) {
            tracing::warn!(
                window = canvas.window().id(),
                error = format!("{error:#}"),
                "GPU import failed; switching this window to CPU upload"
            );
            pipeline.download_gpu_frames()?;
            *presenter = None;
            return Ok(false);
        }
        Ok(true)
    }

    /// Draw `frame` at `rect` (drawable pixels), after SDL has flushed what it
    /// queued so far; SDL then draws the toolbar and overlays on top.
    fn draw(
        &mut self,
        canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
        frame: &crate::ffmpeg::GpuFrame,
        rect: Rect,
    ) -> Result<()> {
        let output = canvas.output_size().map_err(anyhow::Error::msg)?;
        unsafe {
            sdl2::sys::SDL_RenderFlush(canvas.raw());
            ensure!(
                sdl2::sys::SDL_GL_MakeCurrent(self.window, self.context) == 0,
                "session GL context unavailable"
            );
        }
        self.presenter.draw(
            frame,
            (rect.x(), rect.y(), rect.width(), rect.height()),
            output.1,
        )
    }
}

#[cfg(target_os = "linux")]
impl Drop for ZeroCopy {
    fn drop(&mut self) {
        // Release GL objects in the context that owns them.
        if unsafe { sdl2::sys::SDL_GL_MakeCurrent(self.window, self.context) } != 0 {
            // A lost context cannot safely run GL deletion calls, especially
            // when SDL has an auxiliary window's context current instead.
            tracing::warn!(error = %sdl2::get_error(), "unable to release GL presenter in its context");
            self.presenter.context_lost();
        }
    }
}

/// SDL relative mouse mode (pointer lock) for games. Never traps the user:
/// released on focus loss, by the same shortcut, and on drop.
#[derive(Default)]
struct PointerLock {
    active: bool,
}

fn lock_notice(hidden: bool) -> String {
    let reason = if hidden {
        "Host hid its pointer"
    } else {
        "Mouse locked"
    };
    format!("{reason} — {}", shortcut!("Release mouse", "M"))
}

impl PointerLock {
    fn toggle(&mut self, auto: &mut AutoLock, supported: bool) -> String {
        if self.active() {
            self.set(false);
            auto.released_by_user();
            "Mouse released".into()
        } else if !supported {
            "Host does not support mouse lock".into()
        } else if self.set(true) {
            lock_notice(false)
        } else {
            "Mouse lock unavailable on this display".into()
        }
    }

    fn active(&self) -> bool {
        self.active
    }

    /// Returns whether the state changed.
    fn set(&mut self, on: bool) -> bool {
        if on == self.active {
            return false;
        }
        let bool = if on {
            sdl2::sys::SDL_bool::SDL_TRUE
        } else {
            sdl2::sys::SDL_bool::SDL_FALSE
        };
        // Safety: plain SDL state call on the thread that owns the video
        // subsystem (the session event loop).
        let applied = unsafe { sdl2::sys::SDL_SetRelativeMouseMode(bool) } == 0;
        self.active = on && applied;
        applied || !on
    }
}

/// `--smoke-answer-guests`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmokeAnswer {
    Allow,
    Deny,
}

/// When to lock the pointer without being asked (`--relative-mouse`).
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelativeMouse {
    /// While the host hides its pointer (a game took the mouse).
    #[default]
    Auto,
    /// Whenever a session window has focus (Parsec's "Always Relative").
    Always,
    /// Only by the toolbar or shortcut.
    Never,
}

impl RelativeMouse {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

/// Automatic pointer lock. Pure decisions; the session loop applies them
/// with [`PointerLock`], whose never-trap rules (focus loss, Ctrl+Alt+M,
/// drop) still hold.
#[derive(Debug)]
struct AutoLock {
    mode: RelativeMouse,
    /// The host pointer is hidden (`Update::Cursor { cursor: None }`).
    host_hidden: bool,
    /// The user released an automatic lock: stay unlocked until the host
    /// pointer reappears (auto) or focus leaves and returns (always).
    suppressed: bool,
    /// The current lock was taken automatically (a manual one is left alone).
    engaged: bool,
}

impl AutoLock {
    fn new(mode: RelativeMouse) -> Self {
        Self {
            mode,
            host_hidden: false,
            suppressed: false,
            engaged: false,
        }
    }

    /// A new `--relative-mouse` choice (the Stream settings panel); an
    /// automatic lock the new mode does not want is released next frame.
    fn set_mode(&mut self, mode: RelativeMouse) {
        self.mode = mode;
        self.suppressed = false;
    }

    fn host_cursor(&mut self, hidden: bool) {
        if self.host_hidden && !hidden && self.mode == RelativeMouse::Auto {
            self.suppressed = false;
        }
        self.host_hidden = hidden;
    }

    fn focus_lost(&mut self) {
        self.engaged = false;
        if self.mode == RelativeMouse::Always {
            self.suppressed = false;
        }
    }

    /// Ctrl+Alt+M while locked: an automatic lock stays off until the next
    /// trigger.
    fn released_by_user(&mut self) {
        if self.engaged || self.wanted(true, true) {
            self.suppressed = true;
        }
        self.engaged = false;
    }

    fn wanted(&self, supported: bool, focused: bool) -> bool {
        supported
            && focused
            && !self.suppressed
            && match self.mode {
                RelativeMouse::Auto => self.host_hidden,
                RelativeMouse::Always => true,
                RelativeMouse::Never => false,
            }
    }

    /// `Some(true)` to lock, `Some(false)` to release an automatic lock.
    /// Locks only with the pointer over remote video.
    fn decide(
        &mut self,
        supported: bool,
        focused: bool,
        over_video: bool,
        locked: bool,
    ) -> Option<bool> {
        let wanted = self.wanted(supported, focused);
        if wanted && !locked && over_video {
            self.engaged = true;
            return Some(true);
        }
        if !wanted && locked && self.engaged {
            self.engaged = false;
            return Some(false);
        }
        None
    }

    fn state(&self, locked: bool) -> &'static str {
        match (locked, self.engaged, self.suppressed) {
            (true, true, _) if self.mode == RelativeMouse::Always => {
                shortcut!("locked: always", "M")
            }
            (true, true, _) => shortcut!("locked: host pointer hidden", "M"),
            (true, false, _) => shortcut!("locked", "M"),
            (false, _, true) => "released by user",
            (false, _, false) if self.mode == RelativeMouse::Auto && self.host_hidden => {
                "waiting (focus video)"
            }
            _ => "unlocked",
        }
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        self.set(false);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum CursorState {
    /// SDL's default arrow (toolbar, letterbox, before any host shape).
    #[default]
    System,
    Remote,
    Hidden,
}

/// Host pointer drawn by the local window system from `Update::Cursor`, so it
/// moves with no network or encode latency. Shown only over remote video;
/// local UI keeps the default arrow. Pointer lock hides it independently.
#[derive(Default)]
struct RemoteCursor {
    /// Latest host shape: `Some(None)` is a hidden host pointer.
    shape: Option<Option<sdl2::mouse::Cursor>>,
    applied: CursorState,
    /// A new shape must be applied even if the state is unchanged.
    stale: bool,
}

impl RemoteCursor {
    fn set_shape(&mut self, image: Option<&protocol::CursorImage>) {
        let cursor = match image.map(color_cursor).transpose() {
            Ok(cursor) => cursor,
            Err(error) => {
                // Better the local arrow than no pointer at all.
                tracing::warn!(%error, "could not create the host cursor; using the local arrow");
                self.shape = None;
                self.stale = true;
                return;
            }
        };
        let previous = self.shape.replace(cursor);
        self.stale = true;
        // Swap a visible host cursor before freeing the old one, so SDL never
        // falls back to its arrow in between.
        if self.applied == CursorState::Remote {
            self.apply(true, false);
        }
        drop(previous);
    }

    fn desired(&self, over_video: bool) -> CursorState {
        match (over_video, &self.shape) {
            (true, Some(Some(_))) => CursorState::Remote,
            (true, Some(None)) => CursorState::Hidden,
            _ => CursorState::System,
        }
    }

    /// `over_video`: the pointer is over remote video in a session window.
    fn apply(&mut self, over_video: bool, locked: bool) {
        // Relative mode hides the pointer itself and restores it on release.
        if locked {
            return;
        }
        let desired = self.desired(over_video);
        if desired == self.applied && !self.stale {
            return;
        }
        self.stale = false;
        self.applied = desired;
        // Safety: plain SDL cursor calls on the thread that owns the video
        // subsystem (the session event loop); cursors outlive their use.
        unsafe {
            match desired {
                CursorState::Remote => {
                    if let Some(Some(cursor)) = &self.shape {
                        cursor.set();
                    }
                    sdl2::sys::SDL_ShowCursor(sdl2::sys::SDL_ENABLE as i32);
                }
                CursorState::Hidden => {
                    sdl2::sys::SDL_ShowCursor(sdl2::sys::SDL_DISABLE as i32);
                }
                CursorState::System => {
                    sdl2::sys::SDL_SetCursor(sdl2::sys::SDL_GetDefaultCursor());
                    sdl2::sys::SDL_ShowCursor(sdl2::sys::SDL_ENABLE as i32);
                }
            }
        }
    }
}

impl Drop for RemoteCursor {
    fn drop(&mut self) {
        // Leave the launcher (or a reconnect) with a normal visible arrow
        // before the host cursor is freed.
        if self.applied != CursorState::System {
            self.shape = None;
            self.stale = true;
            self.apply(false, false);
        }
    }
}

// Position and hit testing must use the same letterboxed video rectangle.
fn locked_point(
    image: Option<&protocol::CursorImage>,
    position: Option<(usize, f64, f64)>,
    active: usize,
    video: Rect,
) -> Option<(i32, i32)> {
    image?;
    let (monitor, x, y) = position?;
    if monitor != active || !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        return None;
    }
    let offset =
        |v: f64, length: u32| (v * f64::from(length)).floor().min(f64::from(length - 1)) as i32;
    Some((
        video.x() + offset(x, video.width()),
        video.y() + offset(y, video.height()),
    ))
}

fn fallback_pointer() -> protocol::CursorImage {
    // Small high-contrast pointer until a portal sends its first shape.
    let mut rgba = vec![0; 12 * 16 * 4];
    for y in 0..16 {
        for x in 0..=y.min(11) {
            if y > 11 && x > 15 - y {
                continue;
            }
            let i = (y * 12 + x) * 4;
            let shade = if x == 0 || x == y || y == 11 && x >= 4 || x + y == 15 && y > 11 {
                0
            } else {
                255
            };
            rgba[i..i + 4].copy_from_slice(&[shade, shade, shade, 255]);
        }
    }
    protocol::CursorImage {
        width: 12,
        height: 16,
        hot_x: 0,
        hot_y: 0,
        rgba,
    }
}

fn color_cursor(image: &protocol::CursorImage) -> Result<sdl2::mouse::Cursor> {
    image.validate()?;
    // SDL_CreateColorCursor copies the pixels; the surface is temporary.
    let mut pixels = image.rgba.clone();
    let width = u32::from(image.width);
    let surface = sdl2::surface::Surface::from_data(
        &mut pixels,
        width,
        u32::from(image.height),
        width * 4,
        sdl2::pixels::PixelFormatEnum::RGBA32,
    )
    .map_err(anyhow::Error::msg)?;
    sdl2::mouse::Cursor::from_surface(&surface, image.hot_x.into(), image.hot_y.into())
        .map_err(anyhow::Error::msg)
}

/// Send coalesced pointer-lock movement, split into protocol-sized steps.
fn flush_relative(events: &mpsc::Sender<Event>, relative: &mut (i32, i32)) -> Result<()> {
    let max = protocol::MAX_RELATIVE_MOTION as i32;
    while *relative != (0, 0) {
        let dx = relative.0.clamp(-max, max);
        let dy = relative.1.clamp(-max, max);
        send(events, Event::RelativeMotion { dx, dy })?;
        relative.0 -= dx;
        relative.1 -= dy;
    }
    Ok(())
}

fn parse_scroll_speed(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(speed) if (0.1..=10.0).contains(&speed) => Ok(speed),
        _ => Err("expected a number from 0.1 to 10".into()),
    }
}

/// A click cannot be allowed through without its preceding position.
fn send_pointer_input(events: &mpsc::Sender<Event>, event: Event) -> Result<()> {
    event.validate()?;
    events.try_send(event)?;
    Ok(())
}

/// A gesture that reached the host must be able to end, even if the input
/// queue fills. Hold one slot until its finish. No waits on the UI thread.
#[derive(Default)]
struct ScrollQueue {
    finish: Option<mpsc::OwnedPermit<Event>>,
    target: Option<Event>,
}

impl ScrollQueue {
    fn send(
        &mut self,
        events: &mpsc::Sender<Event>,
        batch: impl IntoIterator<Item = Event>,
    ) -> Result<()> {
        for event in batch {
            event.validate()?;
            match event {
                Event::Motion { .. } | Event::MonitorMotion { .. } => {
                    self.target = Some(event);
                    continue;
                }
                Event::ScrollSmooth { finish: true, .. } => {
                    if let Some(permit) = self.finish.take() {
                        // Drop a final delta if its new position cannot be
                        // queued, but always send the reserved axis stop.
                        let moved = self
                            .target
                            .take()
                            .is_none_or(|target| events.try_send(target).is_ok());
                        permit.send(if moved {
                            event
                        } else {
                            Event::ScrollSmooth {
                                dx: 0.,
                                dy: 0.,
                                finish: true,
                            }
                        });
                    }
                    self.target = None;
                    continue;
                }
                _ => {}
            }
            let start = matches!(event, Event::ScrollSmooth { .. }) && self.finish.is_none();
            let finish = if start {
                match events.clone().try_reserve_owned() {
                    Ok(permit) => Some(permit),
                    Err(mpsc::error::TrySendError::Full(_)) => continue,
                    Err(_) => anyhow::bail!("input queue disconnected"),
                }
            } else {
                None
            };
            // Never enqueue a step on its own if its target was dropped.
            // Retry the latest target with the next delta after congestion.
            let mut slots = match events.try_reserve_many(1 + usize::from(self.target.is_some())) {
                Ok(slots) => slots,
                Err(mpsc::error::TrySendError::Full(_)) => continue,
                Err(_) => anyhow::bail!("input queue disconnected"),
            };
            if let Some(target) = self.target.take() {
                slots.next().unwrap().send(target);
            }
            slots.next().unwrap().send(event);
            if start {
                self.finish = finish;
            }
        }
        Ok(())
    }
}

fn send(events: &mpsc::Sender<Event>, event: Event) -> Result<()> {
    event.validate()?;
    match events.try_send(event) {
        Ok(()) => Ok(()),
        // A network stall must not end the session over pointer motion or a
        // wheel burst; those are superseded or harmless to lose.
        Err(mpsc::error::TrySendError::Full(event)) if event.is_lossy() => {
            tracing::debug!(?event, "input queue full; dropping superseded event");
            Ok(())
        }
        // The network task is gone or stalled: the connection is lost.
        Err(error) => Err(anyhow::anyhow!(
            "input queue full or disconnected; ending session rather than losing key events: {error}"
        )
        .context(crate::connection::Lost)),
    }
}
/// Wire number of a mouse button (X11 numbering). Back and forward only go
/// to hosts advertising `Desktop::extra_mouse_buttons`.
fn button(button: MouseButton, extra_buttons: bool) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Middle => Some(2),
        MouseButton::Right => Some(3),
        MouseButton::X1 if extra_buttons => Some(protocol::BUTTON_BACK),
        MouseButton::X2 if extra_buttons => Some(protocol::BUTTON_FORWARD),
        _ => None,
    }
}

/// Whether to send `Event::ClientFeatures`: hosts taking keyframe requests
/// (every Linux host) read it, macOS hosts read privacy mode from it, and
/// hosts advertising `session_end` (macOS, Windows) read that from it.
fn sends_features(desktop: &Desktop, privacy: bool) -> bool {
    desktop.keyframe_requests || desktop.session_end || (privacy && desktop.privacy_mode)
}

/// Why a session that asked for privacy mode (`--privacy`, launcher "Host
/// screen: private") does not get it; `None` if the host offers it.
fn privacy_refusal(desktop: &Desktop) -> Option<&'static str> {
    if desktop.privacy_mode {
        return None;
    }
    Some(
        if desktop.guests
            && desktop
                .access
                .is_some_and(|access| access.role == protocol::Role::Guest)
        {
            "Host screen stays visible: only the desktop's owner can make it private"
        } else if desktop.guests {
            "Host screen stays visible: privacy mode is for the session leading the stream, or this host does not allow it (--privacy-mode request)"
        } else {
            "Host screen stays visible: this host does not allow privacy mode (an administrator can turn it on: Privacy mode setting, or --privacy-mode request)"
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_surface_renders_at_retina_scale_without_a_window() -> Result<()> {
        let _guard = crate::test_env::lock_sdl();
        let ttf = sdl2::ttf::init().map_err(anyhow::Error::msg)?;
        let mut fonts = SessionFonts {
            ttf: &ttf,
            fonts: Default::default(),
        };
        let panel = StatsPanel {
            lines: &[],
            fit: 0,
            show_graph: true,
            graph: &Default::default(),
            labels: &Default::default(),
        };
        let mut canvas = sdl2::surface::Surface::new(1000, 500, PixelFormatEnum::RGBA32)
            .map_err(anyhow::Error::msg)?
            .into_canvas()
            .map_err(anyhow::Error::msg)?;
        canvas.set_logical_size(500, 250)?;
        let creator = canvas.texture_creator();
        panel.draw(
            &mut canvas,
            &creator,
            &mut fonts,
            &mut Default::default(),
            Rect::new(0, 0, 500, 250),
        )?;
        canvas.present();
        let surface = canvas.surface();
        surface.with_lock(|bytes| {
            let pixel = |x: usize, y: usize| {
                let start = y * surface.pitch() as usize + x * 4;
                &bytes[start..start + 4]
            };
            assert_eq!(pixel(100, 100), &[16, 23, 33, 255]);
            assert_eq!(pixel(800, 100), &[28, 38, 52, 255]);
            assert_eq!(pixel(800, 400), &[16, 23, 33, 255]);
        });
        Ok(())
    }

    #[test]
    fn scroll_finish_and_target_survive_a_full_input_queue() -> Result<()> {
        let (sender, mut receiver) = mpsc::channel(3);
        let mut queue = ScrollQueue::default();
        let target = Event::Motion { x: 0.25, y: 0.5 };
        let delta = Event::ScrollSmooth {
            dx: 0.0,
            dy: 3.0,
            finish: false,
        };
        sender.try_send(Event::Ping)?;
        queue.send(&sender, [target, delta.clone()])?;
        assert!(matches!(receiver.try_recv(), Ok(Event::Ping)));
        assert!(receiver.try_recv().is_err());
        queue.send(&sender, [delta])?;
        assert_eq!(sender.capacity(), 0);
        queue.send(
            &sender,
            [
                Event::Motion { x: 0.75, y: 0.5 },
                Event::ScrollSmooth {
                    dx: 0.,
                    dy: -2.,
                    finish: true,
                },
            ],
        )?;
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Motion { x: 0.25, .. })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::ScrollSmooth {
                dy: 3.,
                finish: false,
                ..
            })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::ScrollSmooth {
                dy: 0.,
                finish: true,
                ..
            })
        ));
        assert_eq!(sender.capacity(), 3);
        Ok(())
    }

    #[test]
    fn side_mouse_buttons_only_go_to_hosts_that_take_them() {
        assert_eq!(button(MouseButton::X1, true), Some(protocol::BUTTON_BACK));
        assert_eq!(
            button(MouseButton::X2, true),
            Some(protocol::BUTTON_FORWARD)
        );
        assert_eq!(button(MouseButton::X1, false), None);
        assert_eq!(button(MouseButton::X2, false), None);
        assert_eq!(button(MouseButton::Right, false), Some(3));
        assert_eq!(button(MouseButton::Unknown, true), None);
        for extra in [false, true] {
            for mouse in [MouseButton::Left, MouseButton::X1, MouseButton::X2] {
                if let Some(button) = button(mouse, extra) {
                    Event::Button { button, down: true }.validate().unwrap();
                }
            }
        }
    }

    #[test]
    fn locked_pointer_respects_visibility_monitor_and_letterboxing() {
        let image = fallback_pointer();
        image.validate().unwrap();
        let video = Rect::new(15, 40, 800, 600);
        let point = Some((1, 0.5, 1.0));
        assert_eq!(
            locked_point(Some(&image), point, 1, video),
            Some((415, 639))
        );
        assert_eq!(locked_point(None, point, 1, video), None);
        assert_eq!(locked_point(Some(&image), None, 1, video), None);
        assert_eq!(locked_point(Some(&image), point, 0, video), None);
    }

    #[test]
    fn mouse_release_label_names_client_keys() {
        let chord = if cfg!(target_os = "macos") {
            "Control+Option+M"
        } else {
            "Ctrl+Alt+M"
        };
        for hidden in [false, true] {
            assert!(lock_notice(hidden).contains(chord));
        }
        assert!(
            AutoLock::new(RelativeMouse::Never)
                .state(true)
                .contains(chord)
        );
    }

    #[test]
    fn auto_lock_follows_the_host_pointer_and_never_traps() {
        let mut lock = AutoLock::new(RelativeMouse::Auto);
        // Visible pointer: nothing happens.
        assert_eq!(lock.decide(true, true, true, false), None);
        // A game hides it: lock, but only over video and with focus.
        lock.host_cursor(true);
        assert_eq!(lock.decide(true, true, false, false), None);
        assert_eq!(lock.decide(true, false, true, false), None);
        assert_eq!(lock.decide(false, true, true, false), None);
        assert_eq!(lock.decide(true, true, true, false), Some(true));
        assert_eq!(lock.decide(true, true, false, true), None);
        // The pointer reappears (a menu): release.
        lock.host_cursor(false);
        assert_eq!(lock.decide(true, true, true, true), Some(false));
        // Hidden again, then the user releases with the hotkey: stays off
        // until the pointer reappears and hides again.
        lock.host_cursor(true);
        assert_eq!(lock.decide(true, true, true, false), Some(true));
        lock.released_by_user();
        assert_eq!(lock.decide(true, true, true, false), None);
        assert_eq!(lock.state(false), "released by user");
        lock.host_cursor(false);
        lock.host_cursor(true);
        assert_eq!(lock.decide(true, true, true, false), Some(true));
        // Focus loss: the loop releases; returning to the window re-locks.
        lock.focus_lost();
        assert_eq!(lock.decide(true, true, true, false), Some(true));
        // A manual lock is never released automatically.
        let mut manual = AutoLock::new(RelativeMouse::Auto);
        assert_eq!(manual.decide(true, true, true, true), None);
        assert_eq!(manual.state(true), shortcut!("locked", "M"));
        manual.host_cursor(true);
        manual.released_by_user();
        assert_eq!(manual.decide(true, true, true, false), None);
    }

    #[test]
    fn always_and_never_relative_modes() {
        let mut always = AutoLock::new(RelativeMouse::Always);
        assert_eq!(always.decide(true, true, true, false), Some(true));
        always.released_by_user();
        assert_eq!(always.decide(true, true, true, false), None);
        // Leaving and returning to the window re-arms it.
        always.focus_lost();
        assert_eq!(always.decide(true, true, true, false), Some(true));
        let mut never = AutoLock::new(RelativeMouse::Never);
        never.host_cursor(true);
        assert_eq!(never.decide(true, true, true, false), None);
    }

    #[test]
    fn large_pointer_lock_movement_is_split_without_loss() {
        let (sender, mut receiver) = mpsc::channel(16);
        let max = protocol::MAX_RELATIVE_MOTION as i32;
        let mut relative = (2 * max + 7, -max - 1);
        flush_relative(&sender, &mut relative).unwrap();
        assert_eq!(relative, (0, 0));
        let (mut dx, mut dy) = (0, 0);
        while let Ok(event) = receiver.try_recv() {
            let Event::RelativeMotion { dx: x, dy: y } = event else {
                panic!("unexpected {event:?}")
            };
            assert!(event.validate().is_ok());
            dx += x;
            dy += y;
        }
        assert_eq!((dx, dy), (2 * max + 7, -max - 1));
    }

    #[test]
    fn session_text_maps_to_native_pixels_at_integer_and_fractional_dpi() {
        let rect = Rect::new(10, 20, 100, 20);
        assert_eq!(text_pixel_rect(rect, (800, 600), (800, 600)), rect);
        assert_eq!(
            text_pixel_rect(rect, (800, 600), (1600, 1200)),
            Rect::new(20, 40, 200, 40)
        );
        assert_eq!(
            text_pixel_rect(rect, (800, 600), (1000, 750)),
            Rect::new(13, 25, 125, 25)
        );
        assert_eq!(
            text_pixel_rect(rect, (800, 600), (1000, 600)),
            Rect::new(110, 20, 100, 20)
        );
    }

    #[test]
    #[ignore = "requires an isolated X11 display and SDL OpenGL renderer"]
    fn nv12_renderer_upload_preserves_color_and_rejects_invalid_planes() -> Result<()> {
        let _sdl_guard = crate::test_env::lock_sdl();
        let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
        let video = sdl.video().map_err(anyhow::Error::msg)?;
        let window = video
            .window("Teleport NV12 test", 16, 16)
            .hidden()
            .build()?;
        let mut canvas = window.into_canvas().accelerated().build()?;
        // Some software GL stacks (e.g. CI runners' Mesa) offer no NV12
        // textures; that is the environment, not a client bug.
        if crate::test_env::skip_unless(
            "nv12_renderer_upload_preserves_color_and_rejects_invalid_planes",
            supports_nv12(&canvas),
            "an SDL renderer with native NV12 textures",
        ) {
            return Ok(());
        }
        let creator = canvas.texture_creator();
        set_nv12_conversion();
        let mut texture = creator.create_texture_streaming(PixelFormatEnum::NV12, 16, 16)?;
        let mut frame = media::Nv12Image {
            y: vec![63; 32 * 15 + 16],
            uv: [102, 240].repeat((32 * 7 + 16) / 2),
            y_stride: 32,
            uv_stride: 32,
        };
        update_nv12(&mut texture, &frame, 16, 16)?;
        canvas
            .copy(&texture, None, None)
            .map_err(anyhow::Error::msg)?;
        let pixels = canvas
            .read_pixels(None, PixelFormatEnum::RGB24)
            .map_err(anyhow::Error::msg)?;
        for pixel in pixels.chunks_exact(3) {
            ensure!(
                pixel[0] > 240 && pixel[1] < 15 && pixel[2] < 15,
                "BT709 red rendered incorrectly: {pixel:?}"
            );
        }
        // Borrowing the GL diagnostic context must not destroy it.
        let _ = graphics_renderer(&video);
        canvas
            .copy(&texture, None, None)
            .map_err(anyhow::Error::msg)?;
        frame.uv.pop();
        assert!(update_nv12(&mut texture, &frame, 16, 16).is_err());
        frame.uv.push(240);
        frame.y_stride = usize::MAX;
        assert!(update_nv12(&mut texture, &frame, 16, 16).is_err());
        assert!(update_nv12(&mut texture, &frame, 15, 16).is_err());
        Ok(())
    }
    #[test]
    fn letterbox_coordinates() {
        let mut chrome = crate::fullscreen::Chrome::new();
        chrome.set_fullscreen(true);
        assert!(chrome.pointer(0, 0, (1000, 1000), (1920, 1080)).is_none());
        let (x, y) = chrome
            .pointer(500, 500, (1000, 1000), (1920, 1080))
            .unwrap();
        assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01);
    }

    #[test]
    fn session_chrome_never_maps_to_remote_desktop() {
        let chrome = crate::fullscreen::Chrome::new();
        for y in crate::fullscreen::toolbar(700).y()..TOOLBAR_HEIGHT as i32 {
            assert!(chrome.pointer(350, y, (700, 600), (1920, 1080)).is_none());
        }
        let rect = chrome.rect((700, 600), (1920, 1080));
        let (x, y) = chrome
            .pointer(
                rect.center().x(),
                rect.center().y(),
                (700, 600),
                (1920, 1080),
            )
            .unwrap();
        assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01);
    }

    #[test]
    fn video_configuration_ack_matches_native_even_width_and_quality() {
        let desktop: Desktop = serde_json::from_value(serde_json::json!({
            "version": protocol::VERSION, "width": 1920, "height": 1080,
            "fps": 60, "source": "test", "monitors": [], "active_monitor": 0,
            "audio": false, "clipboard": false, "native_width": 1921,
            "native_height": 1080, "bitrate": 20000
        }))
        .unwrap();
        assert_eq!(desktop.codec, protocol::VideoCodec::H264);
        assert!(desktop.codecs.is_empty());
        assert!(configuration_matches(&desktop, None));
        assert!(configuration_matches(&desktop, Some((0, 60, 20000))));
        assert!(configuration_matches(&desktop, Some((1921, 60, 20000))));
        assert!(!configuration_matches(&desktop, Some((1280, 60, 20000))));
        assert!(!configuration_matches(&desktop, Some((0, 120, 20000))));
        assert!(!configuration_matches(&desktop, Some((0, 60, 8000))));
    }

    #[test]
    fn video_generation_barrier_rejects_old_and_unattributed_frames() {
        assert!(video_generation_matches(0, None));
        assert!(video_generation_matches(0, Some(0)));
        assert!(!video_generation_matches(42, None));
        assert!(!video_generation_matches(42, Some(41)));
        assert!(video_generation_matches(42, Some(42)));
        assert!(video_generation_matches(42, Some(100)));
        assert!(!video_generation_matches(u64::MAX, Some(u64::MAX - 1)));
        assert!(video_generation_matches(u64::MAX, Some(u64::MAX)));
    }

    #[test]
    fn codec_cli_defaults_to_auto_and_accepts_explicit_codecs() {
        use clap::Parser;
        #[derive(Parser)]
        struct Arguments {
            #[command(flatten)]
            options: Options,
        }
        let base = ["test", "localhost:4443", "--pairing-file", "unused.json"];
        let parsed = Arguments::try_parse_from(base).unwrap();
        assert_eq!(parsed.options.codec, stream_settings::CodecChoice::Auto);
        assert!(!parsed.options.forward_ssh_agent);
        assert!(
            Arguments::try_parse_from(
                base.into_iter()
                    .chain(["--forward-ssh-agent", "--reconnect"])
            )
            .is_err()
        );
        let parsed =
            Arguments::try_parse_from(base.into_iter().chain(["--codec", "h265"])).unwrap();
        assert_eq!(parsed.options.codec, stream_settings::CodecChoice::H265);
        let parsed = Arguments::try_parse_from(base.into_iter().chain(["--codec", "av1"])).unwrap();
        assert_eq!(parsed.options.codec, stream_settings::CodecChoice::Av1);
        assert!(Arguments::try_parse_from(base.into_iter().chain(["--codec", "vp9"])).is_err());
        assert_eq!(
            parsed.options.chroma_444,
            stream_settings::FormatChoice::Off
        );
        assert_eq!(parsed.options.ten_bit, stream_settings::FormatChoice::Off);
        let parsed =
            Arguments::try_parse_from(base.into_iter().chain(["--chroma-444", "auto"])).unwrap();
        assert_eq!(
            parsed.options.chroma_444,
            stream_settings::FormatChoice::Auto
        );
    }

    #[test]
    fn route_defaults_keep_existing_behaviour_and_relay_routes_need_a_relay() {
        use crate::relay::Route;
        use clap::Parser;
        #[derive(Parser)]
        struct Arguments {
            #[command(flatten)]
            options: Options,
        }
        let parse = |extra: &[&str]| {
            Arguments::try_parse_from(
                ["test", "localhost:4443", "--pairing-file", "unused.json"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap()
            .options
        };
        let relay = ["--relay", "moqt://relay.example:4444"];
        // Skip if a developer's environment supplies a relay.
        if std::env::var_os("TELEPORT_RELAY_URL").is_none() {
            assert_eq!(parse(&[]).effective_route().unwrap(), Route::Direct);
            assert!(parse(&["--route", "auto"]).effective_route().is_err());
            assert!(parse(&["--route", "relay"]).effective_route().is_err());
            assert_eq!(parse(&[]).connect_timeout(), CONNECT_TIMEOUT);
        }
        assert_eq!(parse(&relay).effective_route().unwrap(), Route::Relay);
        let auto = parse(&[relay[0], relay[1], "--route", "auto"]);
        assert_eq!(auto.effective_route().unwrap(), Route::Auto);
        // The peer-to-peer attempt runs alongside the direct one.
        assert_eq!(
            auto.connect_timeout(),
            CONNECT_TIMEOUT + crate::p2p::ATTEMPT_TIMEOUT
        );
        let without_p2p = parse(&[relay[0], relay[1], "--route", "auto", "--no-p2p"]);
        assert_eq!(
            without_p2p.connect_timeout(),
            CONNECT_TIMEOUT + DIRECT_ATTEMPT
        );
        let direct = parse(&[relay[0], relay[1], "--route", "direct"]);
        assert_eq!(direct.effective_route().unwrap(), Route::Direct);
        // Auto falls back only on the marked transport failure.
        let unreachable = anyhow::anyhow!("timeout").context(DirectUnreachable);
        assert!(unreachable.downcast_ref::<DirectUnreachable>().is_some());
        assert!(
            anyhow::anyhow!("host rejected")
                .downcast_ref::<DirectUnreachable>()
                .is_none()
        );
    }

    #[test]
    fn privacy_reaches_macos_hosts_and_refusals_say_why() {
        // A macOS direct host: no keyframe requests, privacy offered.
        let mac = Desktop {
            privacy_mode: true,
            ..Default::default()
        };
        assert!(sends_features(&mac, true));
        assert!(!sends_features(&mac, false), "nothing to say");
        assert_eq!(privacy_refusal(&mac), None);
        let linux = Desktop {
            keyframe_requests: true,
            ..Default::default()
        };
        assert!(sends_features(&linux, false));
        // Not offered: one viewer (direct host) or a shared desktop's guest.
        let off = privacy_refusal(&Desktop::default()).unwrap();
        assert!(off.contains("--privacy-mode request"), "{off}");
        let guest = Desktop {
            guests: true,
            access: Some(protocol::SessionAccess {
                role: protocol::Role::Guest,
                permissions: Default::default(),
                control: protocol::ControlHolder::Host,
                others: 0,
            }),
            ..Default::default()
        };
        assert!(privacy_refusal(&guest).unwrap().contains("owner"));
    }

    /// The host side of [`desktop_metadata`]: a `desktop` broadcast on the
    /// origin the client reads, with `metadata` as its metadata.
    fn announce(
        origin: &moq_net::origin::Producer,
        metadata: &[u8],
    ) -> Result<(moq_net::broadcast::Producer, moq_net::track::Producer)> {
        let mut broadcast = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let mut track = broadcast.create_track("desktop", None)?;
        let mut group = track.append_group()?;
        group.write_frame(moq_net::Timestamp::now(), metadata.to_vec())?;
        group.finish()?;
        broadcast.set_route(moq_net::broadcast::Route::announced())?;
        Ok((broadcast, track))
    }

    #[tokio::test]
    async fn only_a_typed_refusal_asks_for_a_sign_in() -> Result<()> {
        use crate::connection::{Failure, Kind, Machine, State, failure};
        use protocol::Refusal;
        let auto = Kind {
            auto: true,
            single_use: false,
            agent: false,
        };
        for (refusal, state) in [
            (Refusal::AuthRejected, State::SignIn),
            (Refusal::Expired, State::SignIn),
            (Refusal::SingleUseSpent, State::SignIn),
            (Refusal::NotApproved, State::Declined(Refusal::NotApproved)),
            (Refusal::Full, State::Declined(Refusal::Full)),
            (Refusal::Unsupported, State::Incompatible { version: false }),
        ] {
            // As a host sends it (src/refusal.rs).
            let origin = moq_net::Origin::random().produce();
            let _published = crate::refusal::publish(
                &origin,
                &protocol::Refused::new(refusal, Some("Ask the host")),
            )?;
            let error = desktop_metadata(&origin, std::future::pending::<String>())
                .await
                .err()
                .context("a refusal must fail the connection")?;
            assert_eq!(failure(&error), Some(Failure::Refused(refusal)));
            assert!(format!("{error:#}").contains("Ask the host"), "{error:#}");
            let (mut machine, _) = Machine::start(auto);
            machine.failed(failure(&error), format!("{error:#}"), Instant::now());
            assert_eq!(machine.state(), &state, "{refusal:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_close_without_a_refusal_is_a_drop_and_tried_again() -> Result<()> {
        use crate::connection::{Command, Failure, Kind, Machine, Signal, State, failure};
        // An older host turning the connection away, restarting or losing
        // the network: the connection closes before the desktop, no reason.
        let origin = moq_net::Origin::random().produce();
        let error = desktop_metadata(&origin, async { "closed by peer: unauthorized" })
            .await
            .err()
            .context("a close must fail the connection")?;
        assert_eq!(failure(&error), Some(Failure::Unreachable));
        let now = Instant::now();
        let (mut machine, _) = Machine::start(Kind {
            auto: true,
            single_use: false,
            agent: false,
        });
        machine.failed(failure(&error), format!("{error:#}"), now);
        assert_eq!(machine.state(), &State::Unreachable);
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            Command::Attempt
        );
        // Announced, then closed before the metadata arrived: the same.
        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let _track = broadcast.create_track("desktop", None)?;
        broadcast.set_route(moq_net::broadcast::Route::announced())?;
        let error = desktop_metadata(&origin, async { "connection lost" })
            .await
            .err()
            .context("a close must fail the connection")?;
        assert_eq!(failure(&error), Some(Failure::Unreachable));
        Ok(())
    }

    #[tokio::test]
    async fn a_desktop_reads_as_one() -> Result<()> {
        let origin = moq_net::Origin::random().produce();
        let desktop = Desktop {
            version: protocol::VERSION,
            width: 1920,
            height: 1080,
            session_end: true,
            ..Default::default()
        };
        let _host = announce(&origin, &serde_json::to_vec(&desktop)?)?;
        let (_, read) = desktop_metadata(&origin, std::future::pending::<String>()).await?;
        assert_eq!((read.width, read.height), (1920, 1080));
        // Hosts that send SessionEnded only when told hear about it.
        assert!(sends_features(&read, false));
        Ok(())
    }

    /// A host that predates `SessionEnded` kicking this client: it sends a
    /// notice and closes. The window cannot tell that from a drop, so it
    /// reconnects (or offers to): the documented limitation
    /// (docs/reconnecting.md). Nothing in the client fails on the way.
    #[test]
    fn an_older_host_kicking_this_client_reads_as_a_drop() -> Result<()> {
        use crate::connection::{Command, Context as Card, Ended, Kind, Machine, State, Why};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        // Broadcasts start their own tasks on the runtime.
        let _runtime = runtime.enter();
        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let mut updates = broadcast.create_track(
            "updates",
            moq_net::track::Info::default().with_ordered(true),
        )?;
        broadcast.set_route(moq_net::broadcast::Route::announced())?;
        let track = runtime.block_on(async {
            origin
                .consume()
                .announced_broadcast("desktop")
                .await
                .context("not announced")?
                .track("updates")?
                .subscribe(None)
                .await
                .map_err(anyhow::Error::from)
        })?;
        let (sender, mut received) = mpsc::channel(4);
        let (stopped, stop) = tokio::sync::oneshot::channel();
        let mut network = Network(runtime.spawn(async move {
            let result = receive_updates(track, sender, PongArrivals(Default::default())).await;
            let _ = stopped.send(());
            result
        }));
        // The kick, as such a host does it: a notice, then the connection
        // goes (its tracks with it).
        let mut group = updates.append_group()?;
        group.write_frame(
            moq_net::Timestamp::now(),
            serde_json::to_vec(&Update::Notice {
                text: "You were disconnected by the host".into(),
            })?,
        )?;
        group.finish()?;
        drop((updates, broadcast, origin));
        // The network task's own signal that it ended.
        runtime.block_on(stop)?;
        let mut host_ended = None;
        while let Ok(update) = received.try_recv() {
            match update {
                Update::SessionEnded { reason, text } => host_ended = Some((reason, text)),
                Update::Notice { text } => assert!(text.contains("disconnected")),
                other => panic!("unexpected {other:?}"),
            }
        }
        let error = check_network(&mut network, &runtime)
            .err()
            .context("the ended network task must stop the session")?;
        // The windowed path (`run_session`) and the error path agree.
        assert_eq!(stopped_by(host_ended), Ended::Dropped);
        assert_eq!(session_error(&error), Ended::Dropped);
        let card = Card {
            name: "Studio".into(),
            wake: false,
            relay: false,
        };
        for (auto, state) in [
            (true, State::Reconnecting(Why::Dropped)),
            (false, State::Lost),
        ] {
            let kind = Kind {
                auto,
                single_use: false,
                agent: false,
            };
            let (mut machine, _) = Machine::start(kind);
            machine.connected();
            let command = machine.ended(Ended::Dropped, Some(format!("{error:#}")));
            assert_eq!(command == Command::Attempt, auto);
            assert_eq!(machine.state(), &state);
            let view = machine.view(&card);
            assert!(!view.title.is_empty() && !view.buttons.is_empty());
        }
        Ok(())
    }

    /// A host that ends this session on purpose: `SessionEnded`, then the
    /// connection goes. The session loop (`run_session`) checks the network
    /// before it reads its update queue, so the task has ended with the
    /// host's word still queued; that word decides, as in the loop.
    #[test]
    fn a_session_ended_then_closed_is_the_hosts_end_not_a_drop() -> Result<()> {
        use crate::connection::{Command, Ended, Kind, Machine};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _runtime = runtime.enter();
        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let mut updates = broadcast.create_track(
            "updates",
            moq_net::track::Info::default().with_ordered(true),
        )?;
        broadcast.set_route(moq_net::broadcast::Route::announced())?;
        let track = runtime.block_on(async {
            origin
                .consume()
                .announced_broadcast("desktop")
                .await
                .context("not announced")?
                .track("updates")?
                .subscribe(None)
                .await
                .map_err(anyhow::Error::from)
        })?;
        let (sender, mut received) = mpsc::channel(4);
        let (stopped, stop) = tokio::sync::oneshot::channel();
        let mut network = Network(runtime.spawn(async move {
            let result = receive_updates(track, sender, PongArrivals(Default::default())).await;
            let _ = stopped.send(());
            result
        }));
        for update in [
            Update::Notice {
                text: "Someone at the host disconnected you".into(),
            },
            Update::SessionEnded {
                reason: protocol::EndReason::ByHost,
                text: Some("Someone at the host disconnected you".into()),
            },
        ] {
            let mut group = updates.append_group()?;
            group.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(&update)?)?;
            group.finish()?;
        }
        // The host keeps the track until the client has left (host.rs
        // `close_after_notice`): its last word is delivered, then the
        // connection goes.
        updates.finish()?;
        drop((updates, broadcast, origin));
        runtime.block_on(stop)?;
        // Nothing read from the queue yet: the loop's order.
        let Some(NetworkEnd::ByHost(reason, text)) =
            network_end(&mut network, &mut received, &runtime)
        else {
            panic!("the host's SessionEnded must decide");
        };
        assert_eq!(reason, protocol::EndReason::ByHost);
        let ended = stopped_by(Some((reason, text)));
        assert!(matches!(ended, Ended::ByHost { .. }), "{ended:?}");
        let (mut machine, _) = Machine::start(Kind {
            auto: true,
            single_use: false,
            agent: false,
        });
        machine.connected();
        assert_ne!(machine.ended(ended, None), Command::Attempt);
        Ok(())
    }

    /// The same close without `SessionEnded` stays a drop.
    #[test]
    fn a_network_end_without_the_hosts_word_is_lost() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (stopped, stop) = tokio::sync::oneshot::channel();
        // A current-thread runtime: the task has finished by the time its
        // signal is read.
        let mut network = Network(runtime.spawn(async move {
            let _ = stopped.send(());
            Err(anyhow::anyhow!("connection lost"))
        }));
        let (sender, mut received) = mpsc::channel(4);
        sender.try_send(Update::Notice {
            text: "hello".into(),
        })?;
        drop(sender);
        runtime.block_on(stop)?;
        let Some(NetworkEnd::Lost(error)) = network_end(&mut network, &mut received, &runtime)
        else {
            panic!("a close without the host's word is a drop");
        };
        assert_eq!(session_error(&error), crate::connection::Ended::Dropped);
        Ok(())
    }

    /// Sign in… with the launcher still there: it reads the request (and
    /// the exit status). Once it has quit, the write fails, so the window
    /// opens a launcher at this desktop's sign-in instead of vanishing.
    #[test]
    fn sign_in_reaches_a_launcher_or_opens_one() -> Result<()> {
        // Stand-ins for the launcher's pipe: a real pipe's read end can
        // outlive `drop` in a process another test forks meanwhile, so the
        // broken pipe (EPIPE, what a write to a pipe without readers gets)
        // is given directly.
        let mut told = Vec::new();
        tell_launcher(&mut told, "studio:4443")?;
        assert_eq!(told, b"sign-in requested for studio:4443\n");
        struct Gone;
        impl std::io::Write for Gone {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        let error = tell_launcher(&mut Gone, "studio:4443")
            .err()
            .context("a launcher that quit cannot be told")?;
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);

        let command = launcher_at_sign_in("teleport".into(), "studio:4443", false);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [std::ffi::OsStr::new("launcher")]
        );
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(
            std::ffi::OsStr::new(crate::launcher::SIGN_IN_ENV),
            Some(std::ffi::OsStr::new("studio:4443"))
        )));
        assert!(envs.contains(&(std::ffi::OsStr::new("TELEPORT_LAUNCHER_SESSION"), None)));
        assert!(envs.contains(&(std::ffi::OsStr::new(crate::launcher::PAIR_AGAIN_ENV), None)));
        // Pair again… opens it warning that the identity changed.
        let command = launcher_at_sign_in("teleport".into(), "studio:4443", true);
        assert!(command.get_envs().any(|(key, value)| key
            == std::ffi::OsStr::new(crate::launcher::PAIR_AGAIN_ENV)
            && value.is_some()));
        Ok(())
    }

    #[test]
    fn a_host_that_never_applied_the_settings_is_not_this_devices_failure() {
        use crate::connection::{Ended, Failure, Lost};
        let unapplied = anyhow::anyhow!("host did not apply the requested settings")
            .context(Failure::Unsupported);
        assert_eq!(session_error(&unapplied), Ended::Unsupported);
        assert_eq!(session_error(&anyhow::anyhow!("decoder")), Ended::Failed);
        assert_eq!(
            session_error(&anyhow::anyhow!("gone").context(Lost)),
            Ended::Dropped
        );
    }

    /// A Mac that has not allowed Screen Recording: its refusal, as the
    /// direct host sends it, reaches the card as "can't be shared yet",
    /// with Try again and no retry on its own.
    #[tokio::test]
    async fn a_host_without_screen_recording_says_so() -> Result<()> {
        use crate::connection::{
            Action, Context as Card, Failure, Kind, Machine, Signal, State, failure,
        };
        let origin = moq_net::Origin::random().produce();
        let mut desktop = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let mut metadata = desktop.create_track("desktop", None)?;
        let refused = protocol::Refused::new(
            protocol::Refusal::HostPermission,
            Some("This Mac does not let Teleport record its screen yet."),
        );
        crate::direct_host::refuse_session(async {}, &mut desktop, &mut metadata, &refused).await?;
        let error = desktop_metadata(&origin, std::future::pending::<String>())
            .await
            .err()
            .context("a refusal must fail the connection")?;
        assert_eq!(
            failure(&error),
            Some(Failure::Refused(protocol::Refusal::HostPermission))
        );
        assert!(
            format!("{error:#}").contains("record its screen"),
            "{error:#}"
        );
        let now = Instant::now();
        let (mut machine, _) = Machine::start(Kind {
            auto: true,
            single_use: false,
            agent: false,
        });
        machine.failed(failure(&error), format!("{error:#}"), now);
        assert_eq!(
            machine.state(),
            &State::Declined(protocol::Refusal::HostPermission)
        );
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            crate::connection::Command::Nothing
        );
        let view = machine.view(&Card {
            name: "EJ's Mac".into(),
            wake: false,
            relay: false,
        });
        assert_eq!(view.title, "EJ's Mac can't be shared yet");
        assert!(
            view.body[0].contains("Screen Recording isn't allowed"),
            "{}",
            view.body[0]
        );
        assert!(view.body[0].contains("Teleport → Settings → This Mac"));
        assert_eq!(view.primary(), Some(Action::Retry));
        Ok(())
    }
}
