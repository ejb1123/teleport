//! Direct hosting for a single authenticated guest. Every channel beyond
//! screen viewing requires its own host opt-in.
#[path = "direct_audio.rs"]
mod audio;
#[cfg(not(windows))]
use crate::mac_host as capture;
use crate::protocol::{self, Desktop, Event, Input, Update, VideoCodec};
#[cfg(windows)]
use crate::windows_host as capture;
use anyhow::{Context, Result, ensure};
use std::{net::SocketAddr, time::Duration};
use tokio::sync::oneshot;

#[derive(clap::Args)]
pub struct Options {
    /// UDP listen address. To allow LAN clients, specify this Mac or PC's LAN address and port.
    #[arg(long, default_value = "127.0.0.1:4443")]
    listen: String,
    /// Show one pairing code for a guest. Trust expires when the host exits.
    #[arg(long)]
    pair: bool,
    #[command(flatten)]
    identity: crate::portable_identity::Options,
    #[command(flatten)]
    prometheus: crate::prometheus::HostOption,
    /// Allow the authenticated guest to control the keyboard and mouse.
    #[arg(long)]
    input: bool,
    /// Allow explicit, two-way text clipboard transfers.
    #[arg(long)]
    clipboard: bool,
    /// Share system audio with the guest. Never captures the microphone.
    #[arg(long)]
    audio: bool,
    /// Target frames per second.
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u32).range(1..=60))]
    fps: u32,
    /// H.264 bitrate in kbit/s.
    #[arg(long, default_value_t=30000, value_parser=clap::value_parser!(u32).range(1000..=100000))]
    bitrate: u32,
    /// Privacy mode: black out this Mac's displays while a session lasts
    /// (the stream still shows the desktop). `request` for sessions whose
    /// client asks (`teleport client --privacy`), `always` for every session.
    #[cfg(target_os = "macos")]
    #[arg(long, value_enum, default_value_t)]
    privacy_mode: crate::screen_blank::PrivacyMode,
}

/// The session's privacy mode (macOS): the helper blanking the displays.
#[cfg(target_os = "macos")]
type Blank = Option<crate::screen_blank::Blanker>;
/// No privacy mode on other direct hosts: nothing to hold.
#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct Blank;

/// One independently decodable group per IDR. No raw frames cross this boundary.
pub struct Output {
    video: moq_net::track::Producer,
    group: Option<moq_net::group::Producer>,
    first: Option<oneshot::Sender<(u32, u32)>>,
    size: Option<(u32, u32)>,
}

impl Output {
    pub fn write(
        &mut self,
        width: u32,
        height: u32,
        keyframe: bool,
        data: bytes::Bytes,
    ) -> Result<()> {
        ensure!(
            !data.is_empty() && data.len() <= protocol::MAX_FRAME,
            "invalid encoded frame length"
        );
        if let Some(size) = self.size {
            ensure!(
                size == (width, height),
                "screen size changed, reconnect to renegotiate"
            );
        } else {
            protocol::validate_video_size(width, height)?;
            self.size = Some((width, height));
        }
        crate::prometheus::host::frame_encoded(data.len(), keyframe, None);
        if keyframe && protocol::keyframe(VideoCodec::H264, &data) {
            if let Some(mut group) = self.group.take() {
                group.finish()?;
            }
            self.group = Some(self.video.append_group()?);
        }
        if let Some(group) = &mut self.group {
            group.write_frame(moq_net::Timestamp::now(), data)?;
            if let Some(tx) = self.first.take() {
                let _ = tx.send((width, height));
            }
        }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub async fn run(options: Options) -> Result<()> {
    // Let the session destructors release held keys and stop capture on
    // a normal console shutdown, just as they do on a remote disconnect.
    tokio::select! {
        result = launch(options, crate::pairing::print_code) => result,
        result = shutdown() => result,
    }
}

#[cfg(windows)]
async fn shutdown() -> Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn shutdown() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => (),
    }
    Ok(())
}

async fn launch(options: Options, display: impl FnOnce(SocketAddr, &str)) -> Result<()> {
    let mut config = moq_native::ServerConfig::default();
    config.bind = Some(options.listen.clone());
    config.version = vec![protocol::WIRE_VERSION.parse().map_err(anyhow::Error::msg)?];
    config.quic.idle_timeout = Some(protocol::QUIC_IDLE_TIMEOUT);
    config.quic.keep_alive = Some(protocol::QUIC_KEEP_ALIVE);
    config.quic.mtu_discovery = Some(protocol::QUIC_MTU_DISCOVERY);
    let (mut server, access) =
        crate::portable_identity::start(config, &options.identity, options.pair, display).await?;
    // Before `signal_ready`, so the app finds its status once sharing runs.
    crate::prometheus::start_logged(
        crate::prometheus::Role::Host,
        options.prometheus.prometheus.as_deref(),
        0,
        options.identity.identity_dir(),
    );
    tracing::info!(
        address=%server.local_addr()?,
        input=options.input, clipboard=options.clipboard, audio=options.audio,
        "direct host ready"
    );
    #[cfg(target_os = "macos")]
    tracing::info!(privacy_mode = ?options.privacy_mode, "privacy mode");
    // Tell the agent that started this host (the macOS host service).
    #[cfg(target_os = "macos")]
    crate::daemon::signal_ready();
    while let Some(request) = server.accept().await {
        if !access.authorized(request.path()) {
            let _ = request.close(403).await;
            continue;
        }
        if let Err(error) = serve(request, &options).await {
            tracing::warn!(%error,"direct desktop disconnected");
        }
    }
    Ok(())
}

async fn serve(request: moq_native::Request, options: &Options) -> Result<()> {
    let mut blank: Blank = Default::default();
    let session = crate::prometheus::host::Session::start("direct");
    let result = stream(request, options, &mut blank).await;
    session.end(&result);
    // Awaited, so the displays are back before the next session starts.
    #[cfg(target_os = "macos")]
    if let Some(blanker) = blank.take() {
        crate::prometheus::host::privacy(false);
        match blanker.end().await {
            Ok(()) => tracing::info!("privacy mode off: displays restored"),
            Err(error) => tracing::warn!(error = format!("{error:#}"), "screen blanking helper"),
        }
    }
    result
}

async fn stream(request: moq_native::Request, options: &Options, blank: &mut Blank) -> Result<()> {
    let outgoing = moq_net::Origin::random().produce();
    let incoming = moq_net::Origin::random().produce();
    let session = tokio::time::timeout(
        Duration::from_secs(10),
        request
            .with_publisher(&outgoing)
            .with_subscriber(incoming.clone())
            .ok(),
    )
    .await??;
    let mut desktop = outgoing.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
    let video = desktop.create_track(
        VideoCodec::H264.track(),
        moq_net::track::Info::default().with_latency_max(Duration::from_millis(500)),
    )?;
    let mut metadata = desktop.create_track("desktop", None)?;
    let updates = desktop.create_track(
        "updates",
        moq_net::track::Info::default().with_ordered(true),
    )?;
    let (ready, mut first) = oneshot::channel();
    let output = Output {
        video,
        group: None,
        first: Some(ready),
        size: None,
    };
    // AVFoundation reads NSScreen on the main thread. On Windows, keep
    // encoder probing and first-frame wait off the runtime thread.
    #[cfg(not(windows))]
    let capture = capture::start(options.fps, options.bitrate, output)?;
    #[cfg(windows)]
    let capture = {
        let (fps, bitrate) = (options.fps, options.bitrate);
        tokio::task::spawn_blocking(move || capture::start(fps, bitrate, output)).await??
    };
    let (width, height) = first
        .try_recv()
        .context("capture returned without an H.264 keyframe")?;
    let mut audio = if options.audio {
        let track = desktop.create_track("opus", None)?;
        Some(tokio::task::spawn_blocking(move || audio::start(track)).await??)
    } else {
        None
    };
    let controls = options.input.then(capture::Controls::new).transpose()?;
    let mut info = Desktop {
        version: protocol::VERSION,
        width,
        height,
        native_width: width,
        native_height: height,
        fps: options.fps,
        max_fps: options.fps,
        bitrate: options.bitrate,
        source: "Main display".into(),
        audio: audio.is_some(),
        monitors: vec![protocol::Monitor {
            id: 0,
            name: "Main display".into(),
            width,
            height,
            refresh_mhz: 0,
            virtual_display: false,
        }],
        codec: VideoCodec::H264,
        codecs: vec![VideoCodec::H264],
        hardware_codecs: if capture.hardware() {
            vec![VideoCodec::H264]
        } else {
            vec![]
        },
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    {
        use crate::screen_blank::PrivacyMode;
        info.privacy_mode = options.privacy_mode != PrivacyMode::Off;
        if options.privacy_mode == PrivacyMode::Always {
            // Until the helper answers or exits; a viewer leaving meanwhile
            // cancels the start (dropping it kills the helper).
            let started = tokio::select! {
                started = crate::screen_blank::Blanker::start() => started,
                _ = session.closed() => return Ok(()),
            };
            match started {
                Ok((blanker, displays)) => {
                    tracing::info!(displays, "privacy mode on: displays black");
                    *blank = Some(blanker);
                }
                // The stream would show what the Mac's displays show.
                Err(error) => return Err(error.context("privacy mode (always) failed")),
            }
        }
        info.privacy_active = blank.is_some();
        crate::prometheus::host::privacy(blank.is_some());
    }
    advertise_access(&mut info, controls.is_some(), options.clipboard);
    let mut group = metadata.append_group()?;
    group.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(&info)?)?;
    group.finish()?;
    desktop.set_route(moq_net::broadcast::Route::announced())?;
    tracing::info!(
        width,
        height,
        hardware = capture.hardware(),
        "sharing main display with one viewer"
    );
    #[cfg(target_os = "macos")]
    let privacy = options.privacy_mode;
    #[cfg(not(target_os = "macos"))]
    let privacy = ();
    let input = receive_input(incoming, updates, controls, &info, privacy, blank);
    tokio::pin!(input);
    let mut check = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = session.closed() => return Ok(()),
            result = &mut input => return result,
            _ = check.tick() => {
                capture
                    .error()
                    .inspect_err(|_| crate::prometheus::host::capture_error())?;
                if let Some(Err(error)) = audio.as_mut().map(|audio| audio.error()) {
                    tracing::warn!(%error, "desktop audio stopped");
                    audio = None;
                }
            },
        }
    }
}

fn advertise_access(info: &mut Desktop, input: bool, clipboard: bool) {
    info.clipboard = clipboard;
    info.relative_pointer = input && cfg!(windows);
    info.extra_mouse_buttons = input;
    info.smooth_scroll = input;
    info.access = Some(protocol::SessionAccess {
        role: protocol::Role::Guest,
        permissions: protocol::Permissions {
            keyboard_mouse: input,
            clipboard,
            ..Default::default()
        },
        control: if input {
            protocol::ControlHolder::You
        } else {
            protocol::ControlHolder::Host
        },
        others: 0,
    });
}

fn notice(text: &str) -> Update {
    Update::Notice { text: text.into() }
}

async fn clipboard_transfer(text: Option<String>) -> Update {
    // Native clipboard access can block. Do not leak the local clipboard
    // contents or platform diagnostics in an error message.
    // A timed-out blocking call may still be running after a disconnect.
    // Keep its permit until it actually finishes to prevent overlapping
    // writes or accumulating threads when another app hangs.
    static CLIPBOARD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = CLIPBOARD.try_acquire() else {
        return notice("Host clipboard is busy");
    };
    let transfer = tokio::task::spawn_blocking(move || -> Result<Update> {
        let _permit = permit;
        if let Some(text) = text {
            capture::clipboard_write(&text)?;
            Ok(notice("Clipboard sent to host"))
        } else {
            let text = capture::clipboard_read()?;
            ensure!(
                text.len() <= protocol::MAX_TEXT && !text.contains('\0'),
                "invalid clipboard text"
            );
            Ok(Update::Clipboard { text })
        }
    });
    match tokio::time::timeout(Duration::from_secs(2), transfer).await {
        Ok(Ok(Ok(update))) => update,
        _ => notice("Host clipboard unavailable"),
    }
}

// Only the negotiated keyboard and pointer events can reach an OS adapter.
// Channel permissions are enforced here even if the guest ignores metadata.
async fn dispatch(
    controls: Option<&mut capture::Controls>,
    info: &Desktop,
    event: Event,
) -> Result<Option<Update>> {
    event.validate()?;
    let reply = match event {
        Event::Probe { id } => Update::Pong { id, host_us: None },
        Event::Clipboard { .. } | Event::ClipboardRequest if !info.clipboard => {
            notice("Host clipboard is disabled")
        }
        Event::Clipboard { text } => clipboard_transfer(Some(text)).await,
        Event::ClipboardRequest => clipboard_transfer(None).await,
        // Clients wait for a desktop acknowledgement even if the saved
        // primary monitor is the only source and already active.
        Event::SelectMonitor { index: 0 } => Update::Desktop {
            desktop: info.clone(),
        },
        Event::SelectMonitor { .. } => notice("Only the main display is available"),
        Event::ReleaseAll => {
            if let Some(controls) = controls {
                controls.release_all();
            }
            return Ok(None);
        }
        Event::Motion { .. }
        | Event::Button { .. }
        | Event::Key { .. }
        | Event::Scroll { .. }
        | Event::ScrollSmooth { .. }
        | Event::RelativeMotion { .. } => {
            if let Some(controls) = controls
                && (cfg!(windows) || !matches!(event, Event::RelativeMotion { .. }))
            {
                controls.input(&event)?;
            }
            return Ok(None);
        }
        _ => return Ok(None),
    };
    Ok(Some(reply))
}

/// A client asked for privacy mode (`ClientFeatures::privacy`): blank the
/// displays if the host allows it. The reply tells the viewer what happened.
#[cfg(target_os = "macos")]
async fn privacy_request(
    mode: crate::screen_blank::PrivacyMode,
    asks: bool,
    blank: &mut Blank,
) -> Option<Update> {
    use crate::screen_blank::{Blanker, Decision, decide};
    match decide(mode, asks, blank.is_some()) {
        Decision::Nothing => None,
        Decision::Refuse(text) => Some(notice(text)),
        Decision::Start => Some(match Blanker::start().await {
            Ok((blanker, displays)) => {
                tracing::info!(displays, "privacy mode on: displays black");
                *blank = Some(blanker);
                crate::prometheus::host::privacy(true);
                notice("Privacy mode on: the host's screen is black while you are connected")
            }
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "privacy mode failed");
                notice("Privacy mode failed: the host's screen stays visible")
            }
        }),
    }
}

// The adapter owns pressed keys and buttons. Its Drop releases them on
// session closure, cancellation, a sequence gap or a heartbeat timeout.
async fn receive_input(
    incoming: moq_net::origin::Producer,
    mut updates: moq_net::track::Producer,
    mut controls: Option<capture::Controls>,
    info: &Desktop,
    #[cfg(target_os = "macos")] privacy: crate::screen_blank::PrivacyMode,
    #[cfg(not(target_os = "macos"))] _privacy: (),
    blank: &mut Blank,
) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    let _ = blank;
    let mut input = tokio::time::timeout(Duration::from_secs(10), async {
        let remote = incoming
            .consume()
            .announced_broadcast("controls")
            .await
            .context("missing controls")?;
        Ok::<_, anyhow::Error>(
            remote
                .track("input")?
                .subscribe(
                    moq_net::track::Subscription::default()
                        .with_ordered(true)
                        .with_priority(255)
                        .with_latency_max(protocol::INPUT_TIMEOUT)
                        .with_group_start(0),
                )
                .await?,
        )
    })
    .await??;
    let mut pending = std::collections::BTreeMap::new();
    let mut sequence = 0;
    let mut deadline = tokio::time::Instant::now() + protocol::INPUT_TIMEOUT;
    for index in 0.. {
        let mut group = tokio::time::timeout_at(
            deadline,
            protocol::ordered_group(&mut input, &mut pending, index),
        )
        .await
        .context("input group missing or heartbeat expired")??;
        while let Some(frame) = tokio::time::timeout_at(
            deadline,
            protocol::read_frame(&mut group, protocol::MAX_CONTROL),
        )
        .await
        .context("input heartbeat expired")??
        {
            let message: Input = serde_json::from_slice(&frame)?;
            ensure!(message.sequence == sequence, "input sequence gap");
            sequence += 1;
            ensure!(
                message.motion.is_none() || matches!(message.event, Event::Motion { .. }),
                "motion ID on non-motion event"
            );
            deadline = tokio::time::Instant::now() + protocol::INPUT_TIMEOUT;
            #[cfg(target_os = "macos")]
            if let Event::ClientFeatures { privacy: asks, .. } = &message.event
                && let Some(update) = privacy_request(privacy, *asks, blank).await
            {
                let mut reply = updates.append_group()?;
                reply.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(&update)?)?;
                reply.finish()?;
            }
            if let Some(update) = dispatch(controls.as_mut(), info, message.event).await? {
                let mut reply = updates.append_group()?;
                reply.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(&update)?)?;
                reply.finish()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_channels_are_independent() {
        for input in [false, true] {
            for clipboard in [false, true] {
                let mut info = Desktop::default();
                advertise_access(&mut info, input, clipboard);
                let access = info.access.unwrap();
                assert_eq!(access.role, protocol::Role::Guest);
                assert_eq!(access.permissions.keyboard_mouse, input);
                assert_eq!(access.permissions.clipboard, clipboard);
                assert_eq!(access.control == protocol::ControlHolder::You, input);
                assert_eq!(info.clipboard, clipboard);
                assert_eq!(info.smooth_scroll, input);
                assert_eq!(info.extra_mouse_buttons, input);
                assert_eq!(info.relative_pointer, input && cfg!(windows));
                assert!(!access.permissions.gamepad && !access.permissions.microphone);
            }
        }
    }

    #[tokio::test]
    async fn view_only_rejects_clipboard_and_invalid_input() -> Result<()> {
        let info = Desktop::default();
        for event in [
            Event::ClipboardRequest,
            Event::Clipboard {
                text: "unused".into(),
            },
        ] {
            assert!(matches!(
                dispatch(None, &info, event).await?,
                Some(Update::Notice { .. })
            ));
        }
        assert!(
            dispatch(
                None,
                &Desktop {
                    clipboard: true,
                    ..Default::default()
                },
                Event::Clipboard {
                    text: "a\0b".into()
                }
            )
            .await
            .is_err()
        );
        assert!(
            dispatch(None, &info, Event::Motion { x: -1., y: 0. })
                .await
                .is_err()
        );
        assert!(
            dispatch(
                None,
                &info,
                Event::Key {
                    code: 30,
                    down: true
                }
            )
            .await?
            .is_none()
        );
        assert!(matches!(
            dispatch(None, &info, Event::Probe { id: 4 }).await?,
            Some(Update::Pong { id: 4, .. })
        ));
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires local TCP/UDP sockets and the x264 GStreamer plugin"]
fn direct_viewer_decodes_a_live_stream() -> Result<()> {
    use clap::Parser;
    gstreamer::init()?;
    let directory = tempfile::tempdir()?;
    let pairing = directory.path().join("viewer.json");
    let runtime = tokio::runtime::Runtime::new()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let host = runtime.spawn(launch(
        Options {
            listen: "127.0.0.1:0".into(),
            pair: true,
            identity: Default::default(),
            input: false,
            clipboard: true,
            audio: true,
            fps: 30,
            bitrate: 2000,
            prometheus: Default::default(),
        },
        move |address, code| {
            let _ = tx.send((address.to_string(), code.to_owned()));
        },
    ));
    let (address, code) = rx.recv_timeout(Duration::from_secs(5))?;
    let credential = runtime.block_on(crate::pairing::pair(&address, &code))?;
    ensure!(
        runtime
            .block_on(crate::pairing::pair(&address, &code))
            .is_err(),
        "the pairing code was reused"
    );
    crate::identity::write_new(&pairing, &serde_json::to_vec(&credential)?)?;
    crate::identity::private_file(&pairing)?;
    let cli = crate::Cli::try_parse_from([
        "teleport",
        "client",
        &address,
        "--pairing-file",
        pairing.to_str().unwrap(),
        "--software-decoder",
        "--headless-frames",
        "30",
        "--clipboard",
        "--smoke-clipboard",
        "--smoke-audio",
        "--monitor",
        "0",
        "--width",
        "match",
        "--fps",
        "match",
        "--bitrate",
        "auto",
    ])?;
    let Some(crate::Command::Client(options)) = cli.command else {
        unreachable!()
    };
    let result = crate::client::run(*options, &runtime);
    host.abort();
    result
}
