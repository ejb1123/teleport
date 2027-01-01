//! Direct hosting for a single authenticated guest. Every channel beyond
//! screen viewing requires its own host opt-in.
#[path = "direct_audio.rs"]
mod audio;
#[cfg(not(windows))]
use crate::mac_host as capture;
use crate::protocol::{self, Desktop, EndReason, Event, Input, Update, VideoCodec};
#[cfg(windows)]
use crate::windows_host as capture;
use anyhow::{Context, Result, ensure};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

/// Why the host is stopping, once it is: sessions end with it.
type Ending = watch::Receiver<Option<EndReason>>;

/// Longest the host waits, after telling a client why its session ends,
/// for that client to close the connection. Its close is the signal; one
/// that never closes (a hung client) must not hold up the host's exit, and
/// nothing tells it apart from a slow one.
const END_GRACE: Duration = Duration::from_secs(2);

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

/// The session's privacy setting and the running helper's exit, watched by
/// the session so a helper that stops (crashed, killed, restored on its
/// own) never leaves the viewer believing the screen is black.
#[cfg(target_os = "macos")]
struct Privacy {
    mode: crate::screen_blank::PrivacyMode,
    current: watch::Sender<Option<Watched>>,
}

/// The running helper, as the session watches it.
#[cfg(target_os = "macos")]
#[derive(Clone)]
struct Watched {
    exited: crate::screen_blank::Exited,
    coverage: watch::Receiver<crate::screen_blank::Coverage>,
    /// The coverage the viewer was last told about.
    reported: crate::screen_blank::Coverage,
}
#[cfg(not(target_os = "macos"))]
struct Privacy;

#[cfg(target_os = "macos")]
impl Privacy {
    fn new(mode: crate::screen_blank::PrivacyMode) -> Self {
        Self {
            mode,
            current: watch::channel(None).0,
        }
    }

    /// `blanker` now keeps the screens black: watch it.
    fn watch(&self, blanker: &crate::screen_blank::Blanker) {
        // What the viewer was told at the start; a change since then
        // (even before this call) is still news.
        self.current.send_replace(Some(Watched {
            exited: blanker.exited(),
            coverage: blanker.coverage(),
            reported: blanker.started(),
        }));
    }
}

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
    let (stop, ending) = watch::channel(None);
    let launch = launch(options, ending, crate::pairing::print_code);
    tokio::pin!(launch);
    tokio::select! {
        result = &mut launch => return result,
        reason = stopping() => {
            let reason = reason?;
            tracing::info!(?reason, "stopping: ending the session");
            stop.send_replace(Some(reason));
        }
    }
    // The session tells its client why (`Update::SessionEnded`), releases
    // held keys, stops capture and restores the displays, as on a remote
    // disconnect; then the host exits.
    launch.await
}

#[cfg(windows)]
async fn stopping() -> Result<EndReason> {
    tokio::signal::ctrl_c().await?;
    Ok(EndReason::HostStopping)
}

/// SIGTERM (the sharing service stopping or restarting it) and Ctrl+C stop
/// sharing; SIGUSR1 stops it for a change of the Teleport account
/// (`daemon::Call::StopForAccount`).
#[cfg(target_os = "macos")]
async fn stopping() -> Result<EndReason> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut account = signal(SignalKind::user_defined1())?;
    Ok(tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result?;
            EndReason::HostStopping
        }
        _ = terminate.recv() => EndReason::HostStopping,
        _ = account.recv() => EndReason::AccountChanged,
    })
}

async fn launch(
    options: Options,
    mut ending: Ending,
    display: impl FnOnce(SocketAddr, &str),
) -> Result<()> {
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
    loop {
        let request = tokio::select! {
            request = server.accept() => match request {
                Some(request) => request,
                None => break,
            },
            _ = ending.wait_for(Option::is_some) => break,
        };
        if !access.authorized(request.path()) {
            refuse(request).await;
            continue;
        }
        if let Err(error) = serve(request, &options, ending.clone()).await {
            tracing::warn!(%error,"direct desktop disconnected");
        }
        if ending.borrow().is_some() {
            break;
        }
    }
    Ok(())
}

/// Turn away a connection whose sign-in this host does not accept, saying
/// so ([`crate::refusal`]): its client asks to sign in again rather than
/// retrying. Held in the background until the client leaves.
async fn refuse(request: moq_native::Request) {
    tracing::warn!("rejected unauthorized client");
    let Some(permit) = crate::refusal::permit() else {
        let _ = request.close(403).await;
        return;
    };
    let outgoing = moq_net::Origin::random().produce();
    let published = match crate::refusal::publish(
        &outgoing,
        &protocol::Refused::new(protocol::Refusal::AuthRejected, None),
    ) {
        Ok(published) => published,
        Err(error) => {
            tracing::warn!(%error, "refusal not published");
            let _ = request.close(403).await;
            return;
        }
    };
    tokio::spawn(async move {
        let _permit = permit;
        // The handshake and the wait share one linger.
        let deadline = crate::refusal::deadline();
        let session =
            tokio::time::timeout_at(deadline, request.with_publisher(&outgoing).ok()).await;
        if let Ok(Ok(session)) = session {
            crate::refusal::linger_until(
                published,
                async move {
                    session.closed().await;
                },
                deadline,
            )
            .await;
        }
    });
}

async fn serve(request: moq_native::Request, options: &Options, ending: Ending) -> Result<()> {
    let mut blank: Blank = Default::default();
    let session = crate::prometheus::host::Session::start("direct");
    let streaming = AtomicBool::new(false);
    let mut stopped = ending.clone();
    let result = tokio::select! {
        result = stream(request, options, &mut blank, ending, &streaming) => result,
        // Stopping before the desktop streams: nothing to tell yet. Once it
        // streams, `stream` ends the session itself.
        _ = async {
            let _ = stopped.wait_for(Option::is_some).await;
            if streaming.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
        } => Ok(()),
    };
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

async fn stream(
    request: moq_native::Request,
    options: &Options,
    blank: &mut Blank,
    ending: Ending,
    streaming: &AtomicBool,
) -> Result<()> {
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
    let result = stream_session(
        &session, outgoing, incoming, options, blank, ending, streaming,
    )
    .await;
    // However the session failed, its client hears why: dropping the
    // session would close it as "dropped (code 0)", which says nothing.
    if let Err(error) = &result {
        // As `session_close::close` does on Linux hosts: the QUIC close
        // carries the reason; a session already closed keeps its first.
        session.abort(moq_net::Error::Transport(close_reason(error)));
    }
    result
}

/// The close reason for a session that failed (the client shows it).
fn close_reason(error: &anyhow::Error) -> String {
    let reason = format!("host session failed: {error:#}");
    reason.chars().take(protocol::MAX_END_TEXT).collect()
}

/// What to say in place of the desktop when it cannot be shared: a typed
/// refusal for a failure the host marked with its [`protocol::Refusal`]
/// (the text is the error's own words), `None` for anything else (the
/// close reason then says it, and the client tries again).
fn refusal_for(error: &anyhow::Error) -> Option<protocol::Refused> {
    let refusal = *error.downcast_ref::<protocol::Refusal>()?;
    Some(protocol::Refused::new(
        refusal,
        Some(&error.root_cause().to_string()),
    ))
}

/// The notice for a session streamed view-only because input could not be
/// set up (macOS: Accessibility not allowed).
fn input_off_notice(error: &anyhow::Error) -> String {
    if cfg!(target_os = "macos") {
        "Keyboard and mouse are off: this Mac hasn't allowed Accessibility yet. Someone at the Mac can turn it on in Teleport → Settings → This Mac.".into()
    } else {
        let notice =
            format!("Keyboard and mouse are off: the host could not take control ({error:#})");
        notice.chars().take(160).collect()
    }
}

/// Say `refused` where the desktop's metadata would be and keep it until
/// the client has read it and left ([`crate::refusal::LINGER`] at most).
pub(crate) async fn refuse_session<T>(
    closed: impl std::future::Future<Output = T>,
    desktop: &mut moq_net::broadcast::Producer,
    metadata: &mut moq_net::track::Producer,
    refused: &protocol::Refused,
) -> Result<()> {
    let mut group = metadata.append_group()?;
    group.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(refused)?)?;
    group.finish()?;
    desktop.set_route(moq_net::broadcast::Route::announced())?;
    // Its close after reading is the signal; LINGER bounds a client that
    // never closes (crate::refusal).
    let _ = tokio::time::timeout(crate::refusal::LINGER, closed).await;
    Ok(())
}

/// The session's keyboard and mouse, set up with `new` when `input` is on:
/// without them (a permission not granted) the session is view-only, with
/// the notice that says why.
fn session_controls<C>(
    input: bool,
    new: impl FnOnce() -> Result<C>,
) -> (Option<C>, Option<String>) {
    match input.then(new) {
        None => (None, None),
        Some(Ok(controls)) => (Some(controls), None),
        Some(Err(error)) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "keyboard and mouse unavailable; streaming view-only"
            );
            (None, Some(input_off_notice(&error)))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_session(
    session: &moq_net::Session,
    outgoing: moq_net::origin::Producer,
    incoming: moq_net::origin::Producer,
    options: &Options,
    blank: &mut Blank,
    mut ending: Ending,
    streaming: &AtomicBool,
) -> Result<()> {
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
    let mut end_updates = updates.clone();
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
    let capture = capture::start(options.fps, options.bitrate, output);
    #[cfg(windows)]
    let capture = {
        let (fps, bitrate) = (options.fps, options.bitrate);
        tokio::task::spawn_blocking(move || capture::start(fps, bitrate, output)).await?
    };
    let capture = match capture {
        Ok(capture) => capture,
        Err(error) => {
            // Screen Recording not allowed: said as such, so the viewer
            // shows how to fix it instead of retrying into the same wall.
            if let Some(refused) = refusal_for(&error) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "cannot share the screen; refusing the session"
                );
                refuse_session(session.closed(), &mut desktop, &mut metadata, &refused).await?;
            }
            return Err(error);
        }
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
    // Checked for every session, so a permission granted since the last
    // one takes effect without restarting the host. Without it the
    // session is view-only and says why, instead of failing.
    let (controls, input_off) = session_controls(options.input, capture::Controls::new);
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
            // Every display black, or no session: a display left visible
            // would show what the viewer does. A partial start is dropped,
            // which restores the others.
            let started = started.and_then(|(blanker, coverage)| {
                coverage.complete()?;
                Ok((blanker, coverage))
            });
            match started {
                Ok((blanker, coverage)) => {
                    tracing::info!(
                        displays = coverage.blanked,
                        "privacy mode on: displays black"
                    );
                    *blank = Some(blanker);
                }
                Err(error) => {
                    // Said in place of the desktop, so the viewer sees why
                    // and does not reconnect on its own into the same wall.
                    let text = crate::screen_blank::refusal_text(&error);
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "privacy mode (always) failed; refusing the session"
                    );
                    let refused =
                        protocol::Refused::new(protocol::Refusal::PrivacyUnavailable, Some(&text));
                    refuse_session(session.closed(), &mut desktop, &mut metadata, &refused).await?;
                    return Err(error.context("privacy mode (always) failed; session refused"));
                }
            }
        }
        info.privacy_active = blank.is_some();
        crate::prometheus::host::privacy(blank.is_some());
    }
    advertise_access(&mut info, controls.is_some(), options.clipboard);
    info.session_end = true;
    let mut group = metadata.append_group()?;
    group.write_frame(moq_net::Timestamp::now(), serde_json::to_vec(&info)?)?;
    group.finish()?;
    desktop.set_route(moq_net::broadcast::Route::announced())?;
    if let Some(text) = &input_off {
        publish_notice(&mut end_updates, text)?;
    }
    tracing::info!(
        width,
        height,
        hardware = capture.hardware(),
        "sharing main display with one viewer"
    );
    #[cfg(target_os = "macos")]
    let privacy = Privacy::new(options.privacy_mode);
    #[cfg(target_os = "macos")]
    if let Some(blanker) = blank.as_ref() {
        privacy.watch(blanker);
    }
    #[cfg(not(target_os = "macos"))]
    let privacy = Privacy;
    streaming.store(true, Ordering::Release);
    // The client reads `Update::SessionEnded` (`ClientFeatures`).
    let session_end = AtomicBool::new(false);
    let input = receive_input(
        incoming,
        updates,
        controls,
        &info,
        &privacy,
        blank,
        &session_end,
    );
    tokio::pin!(input);
    let mut check = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = session.closed() => return Ok(()),
            result = &mut input => return result,
            reason = async { ending.wait_for(Option::is_some).await.ok().and_then(|reason| *reason) } => {
                let reason = reason.unwrap_or(EndReason::HostStopping);
                return end_session(
                    &mut end_updates,
                    session_end.load(Ordering::Acquire),
                    reason,
                    None,
                    session.closed(),
                )
                .await;
            }
            change = privacy_changed(&privacy) => {
                if let Some(text) = privacy_react(&privacy, change, &mut end_updates)? {
                    tracing::warn!("the screen is no longer all black; ending the session (privacy mode always)");
                    return end_session(
                        &mut end_updates,
                        session_end.load(Ordering::Acquire),
                        EndReason::PrivacyStopped,
                        Some(text),
                        session.closed(),
                    )
                    .await;
                }
            }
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

/// End a streaming session for `reason`: a client that reads it
/// (`declared`) is told why, so it does not reconnect against the host's
/// will, and closes the connection (`closed`) once it has; at most
/// [`END_GRACE`] is given. Older clients see the close as a drop.
async fn end_session<T>(
    updates: &mut moq_net::track::Producer,
    declared: bool,
    reason: EndReason,
    text: Option<String>,
    closed: impl std::future::Future<Output = T>,
) -> Result<()> {
    end_session_within(updates, declared, reason, text, closed, END_GRACE).await
}

async fn end_session_within<T>(
    updates: &mut moq_net::track::Producer,
    declared: bool,
    reason: EndReason,
    text: Option<String>,
    closed: impl std::future::Future<Output = T>,
    grace: Duration,
) -> Result<()> {
    if !declared {
        return Ok(());
    }
    let text = text.map(|text| text.chars().take(protocol::MAX_END_TEXT).collect());
    let mut group = updates.append_group()?;
    group.write_frame(
        moq_net::Timestamp::now(),
        serde_json::to_vec(&Update::SessionEnded { reason, text })?,
    )?;
    group.finish()?;
    let _ = tokio::time::timeout(grace, closed).await;
    Ok(())
}

/// Publish a notice on the session's updates track.
fn publish_notice(updates: &mut moq_net::track::Producer, text: &str) -> Result<()> {
    let mut group = updates.append_group()?;
    group.write_frame(
        moq_net::Timestamp::now(),
        serde_json::to_vec(&notice(text))?,
    )?;
    group.finish()?;
    Ok(())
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
/// Asking again after privacy mode stopped (the toolbar's Reconnect, or a
/// repeated `ClientFeatures`) starts it again.
#[cfg(target_os = "macos")]
async fn privacy_request(privacy: &Privacy, asks: bool, blank: &mut Blank) -> Option<Update> {
    use crate::screen_blank::{Blanker, Decision, decide};
    let active = blank.as_ref().is_some_and(Blanker::running);
    match decide(privacy.mode, asks, active) {
        Decision::Nothing => None,
        Decision::Refuse(text) => Some(notice(text)),
        Decision::Start => {
            // A helper that stopped on its own: reaped at once.
            *blank = None;
            Some(match Blanker::start().await {
                Ok((blanker, coverage)) => {
                    tracing::info!(
                        displays = coverage.blanked,
                        refused = coverage.failed,
                        "privacy mode on: displays black"
                    );
                    privacy.watch(&blanker);
                    *blank = Some(blanker);
                    crate::prometheus::host::privacy(true);
                    notice(&coverage.notice())
                }
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "privacy mode failed");
                    notice(&privacy_failed(&error))
                }
            })
        }
    }
}

/// The viewer's notice when privacy mode could not start (request mode).
#[cfg(target_os = "macos")]
fn privacy_failed(error: &anyhow::Error) -> String {
    format!(
        "Privacy mode failed: the host's screen stays visible ({}). Reconnect to try again",
        crate::screen_blank::reason(error)
    )
}

/// The viewer's notice when privacy mode stops mid-session (request mode).
#[cfg(target_os = "macos")]
const PRIVACY_STOPPED: &str =
    "Privacy mode stopped: the host's screen is visible. Reconnect to blank it again";

/// What changed about the helper keeping the screens black.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum PrivacyChange {
    /// It exited: the screens show again.
    Exited,
    /// What is black changed (a display plugged in, woken, refusing or
    /// unplugged).
    Coverage {
        from: crate::screen_blank::Coverage,
        to: crate::screen_blank::Coverage,
    },
}
#[cfg(not(target_os = "macos"))]
type PrivacyChange = std::convert::Infallible;

/// Resolves when the helper keeping the screens black exits or reports
/// new coverage; follows a helper started later in the session, and never
/// resolves without one. Each change is reported once ([`privacy_react`]
/// records it).
#[cfg(target_os = "macos")]
async fn privacy_changed(privacy: &Privacy) -> PrivacyChange {
    let mut current = privacy.current.subscribe();
    loop {
        let watched = current.borrow_and_update().clone();
        let Some(mut watched) = watched else {
            if current.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            continue;
        };
        let now = *watched.coverage.borrow_and_update();
        if now != watched.reported {
            return PrivacyChange::Coverage {
                from: watched.reported,
                to: now,
            };
        }
        tokio::select! {
            // A replacement first: the news of the helper it replaced is
            // old news.
            biased;
            changed = current.changed() => {
                if changed.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            () = watched.exited.clone().wait() => return PrivacyChange::Exited,
            changed = watched.coverage.changed() => {
                // Its reader is gone only once the helper's output ended.
                if changed.is_err() {
                    return PrivacyChange::Exited;
                }
            }
        }
    }
}
#[cfg(not(target_os = "macos"))]
async fn privacy_changed(_privacy: &Privacy) -> PrivacyChange {
    std::future::pending().await
}

/// The text ending an `always` session whose screen is no longer black.
#[cfg(target_os = "macos")]
const ALWAYS_STOPPED: &str = "This Mac requires privacy mode, and its screen stopped being blanked, so it ended the session to keep it private";
#[cfg(target_os = "macos")]
const ALWAYS_NEW_DISPLAY: &str = "This Mac requires privacy mode, and a display attached during the session could not be blanked, so it ended the session to keep it private";

/// The viewer's notice when `new` displays appeared mid-session and
/// could not be blanked (request mode).
#[cfg(target_os = "macos")]
fn new_displays_visible(new: usize) -> String {
    if new == 1 {
        "Privacy mode: 1 new display could not be blanked and is visible".into()
    } else {
        format!("Privacy mode: {new} new displays could not be blanked and are visible")
    }
}

/// React to a [`PrivacyChange`]. In `request` mode the viewer is told
/// (and may ask again after an exit); in `always` mode a screen that is no
/// longer all black ends the session: the returned text says why.
#[cfg(target_os = "macos")]
fn privacy_react(
    privacy: &Privacy,
    change: PrivacyChange,
    updates: &mut moq_net::track::Producer,
) -> Result<Option<String>> {
    let always = privacy.mode == crate::screen_blank::PrivacyMode::Always;
    let text = match change {
        PrivacyChange::Exited => {
            privacy.current.send_replace(None);
            crate::prometheus::host::privacy(false);
            tracing::warn!("privacy mode stopped: the screen blanking helper exited");
            if always {
                return Ok(Some(ALWAYS_STOPPED.into()));
            }
            PRIVACY_STOPPED.to_owned()
        }
        PrivacyChange::Coverage { from, to } => {
            privacy.current.send_modify(|watched| {
                if let Some(watched) = watched {
                    watched.reported = to;
                }
            });
            crate::prometheus::host::privacy(to.blanked > 0);
            tracing::info!(
                blanked = to.blanked,
                refused = to.failed,
                "privacy mode: displays changed"
            );
            if to.failed > from.failed {
                tracing::warn!(
                    refused = to.failed,
                    "privacy mode: a new display cannot be blanked"
                );
                if always {
                    return Ok(Some(ALWAYS_NEW_DISPLAY.into()));
                }
                new_displays_visible(to.failed - from.failed)
            } else if from.failed > 0 && to.failed == 0 && to.blanked > 0 {
                "Privacy mode: every display is black again".to_owned()
            } else {
                return Ok(None);
            }
        }
    };
    let mut group = updates.append_group()?;
    group.write_frame(
        moq_net::Timestamp::now(),
        serde_json::to_vec(&notice(&text))?,
    )?;
    group.finish()?;
    Ok(None)
}
#[cfg(not(target_os = "macos"))]
fn privacy_react(
    _privacy: &Privacy,
    change: PrivacyChange,
    _updates: &mut moq_net::track::Producer,
) -> Result<Option<String>> {
    match change {}
}

// The adapter owns pressed keys and buttons. Its Drop releases them on
// session closure, cancellation, a sequence gap or a heartbeat timeout.
async fn receive_input(
    incoming: moq_net::origin::Producer,
    mut updates: moq_net::track::Producer,
    mut controls: Option<capture::Controls>,
    info: &Desktop,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] privacy: &Privacy,
    blank: &mut Blank,
    session_end: &AtomicBool,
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
            if let Event::ClientFeatures {
                session_end: declared,
                ..
            } = &message.event
            {
                session_end.store(*declared, Ordering::Release);
            }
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

    /// An `updates` track and the client's subscription to it.
    async fn updates() -> Result<(
        moq_net::broadcast::Producer,
        moq_net::track::Producer,
        moq_net::track::Subscriber,
    )> {
        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("desktop", moq_net::broadcast::Route::new())?;
        let track = broadcast.create_track(
            "updates",
            moq_net::track::Info::default().with_ordered(true),
        )?;
        broadcast.set_route(moq_net::broadcast::Route::announced())?;
        let subscriber = origin
            .consume()
            .announced_broadcast("desktop")
            .await
            .context("not announced")?
            .track("updates")?
            .subscribe(None)
            .await?;
        Ok((broadcast, track, subscriber))
    }

    /// Accessibility not allowed: the session goes on view-only and says
    /// why, instead of ending (checked per session, so a grant since the
    /// last one takes effect without a restart).
    #[test]
    fn without_control_the_session_is_view_only_and_says_why() {
        let (controls, notice) = session_controls::<()>(true, || {
            anyhow::bail!("allow Accessibility for Teleport in macOS Privacy & Security")
        });
        assert!(controls.is_none());
        let notice = notice.expect("the viewer is told");
        assert!(notice.starts_with("Keyboard and mouse are off"), "{notice}");
        if cfg!(target_os = "macos") {
            assert!(
                notice.contains("Teleport → Settings → This Mac"),
                "{notice}"
            );
        }
        assert_eq!(session_controls(true, || Ok(7)), (Some(7), None));
        assert_eq!(
            session_controls::<()>(false, || unreachable!()),
            (None, None)
        );
        // The view-only session advertises no control.
        let mut info = Desktop::default();
        advertise_access(&mut info, controls.is_some(), false);
        let access = info.access.unwrap();
        assert!(!access.permissions.keyboard_mouse);
        assert_eq!(access.control, protocol::ControlHolder::Host);
    }

    /// A failure the host marked with a refusal becomes that refusal, in
    /// the host's own words; anything else is a close with its reason.
    #[test]
    fn marked_failures_are_refusals_and_others_close_with_their_reason() {
        let error = anyhow::anyhow!("This Mac does not let Teleport record its screen yet.")
            .context(protocol::Refusal::HostPermission);
        let refused = refusal_for(&error).expect("typed");
        assert_eq!(refused.refused, protocol::Refusal::HostPermission);
        assert_eq!(
            refused.text.as_deref(),
            Some("This Mac does not let Teleport record its screen yet.")
        );
        let other = anyhow::anyhow!("no encoded keyframe from screen capture");
        assert!(refusal_for(&other).is_none());
        let reason = close_reason(&other);
        assert!(reason.contains("no encoded keyframe"), "{reason}");
        assert!(
            close_reason(&anyhow::anyhow!("x".repeat(1000)))
                .chars()
                .count()
                <= protocol::MAX_END_TEXT
        );
    }

    #[tokio::test]
    async fn every_stop_reason_reaches_a_client_that_reads_it() -> Result<()> {
        for reason in [EndReason::HostStopping, EndReason::AccountChanged] {
            let (_broadcast, mut track, mut subscriber) = updates().await?;
            // The client closes the connection once it has read why: the
            // host goes on at once.
            let (closed, close) = oneshot::channel::<()>();
            let ended = tokio::spawn({
                let mut track = track.clone();
                async move { end_session(&mut track, true, reason, None, close).await }
            });
            let mut group = subscriber.recv_group().await?.context("no update")?;
            let frame = protocol::read_frame(&mut group, protocol::MAX_CONTROL)
                .await?
                .context("empty update")?;
            let update: Update = serde_json::from_slice(&frame)?;
            update.validate()?;
            assert!(
                matches!(update, Update::SessionEnded { reason: got, text: None } if got == reason),
                "{update:?}"
            );
            drop(closed);
            ended.await??;
            track.finish()?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_older_client_is_told_nothing() -> Result<()> {
        let (_broadcast, mut track, mut subscriber) = updates().await?;
        end_session(&mut track, false, EndReason::HostStopping, None, async {}).await?;
        track.finish()?;
        // The track ends without an update: the client sees the close.
        assert!(subscriber.recv_group().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_client_that_never_closes_does_not_hold_the_host() -> Result<()> {
        let (_broadcast, mut track, mut subscriber) = updates().await?;
        // The bound applies without the client's close: with none, at once.
        end_session_within(
            &mut track,
            true,
            EndReason::HostStopping,
            None,
            std::future::pending::<()>(),
            Duration::ZERO,
        )
        .await?;
        // It was still told.
        assert!(subscriber.recv_group().await?.is_some());
        Ok(())
    }

    /// The signals that stop the host, as the sharing service sends them.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn stop_signals_carry_their_reason() -> Result<()> {
        use futures_util::FutureExt;
        for (signal, reason) in [
            (libc::SIGUSR1, EndReason::AccountChanged),
            (libc::SIGTERM, EndReason::HostStopping),
        ] {
            let stop = stopping();
            tokio::pin!(stop);
            // The first poll installs the handlers; only then is the
            // signal sent (to this process, which they now catch).
            assert!((&mut stop).now_or_never().is_none());
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert_eq!(stop.await?, reason);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_client_declares_it_reads_session_ends() -> Result<()> {
        let incoming = moq_net::Origin::random().produce();
        let mut controls =
            incoming.create_broadcast("controls", moq_net::broadcast::Route::new())?;
        let mut input =
            controls.create_track("input", moq_net::track::Info::default().with_ordered(true))?;
        controls.set_route(moq_net::broadcast::Route::announced())?;
        let mut send = |sequence: u64, event: &str| -> Result<()> {
            let mut group = input.append_group()?;
            group.write_frame(
                moq_net::Timestamp::now(),
                format!(r#"{{"sequence":{sequence},"event":{event}}}"#).into_bytes(),
            )?;
            group.finish()?;
            Ok(())
        };
        send(0, r#"{"type":"client_features","session_end":true}"#)?;
        // Answered in order: its reply says the declaration was read.
        send(1, r#"{"type":"probe","id":7}"#)?;
        let (_broadcast, track, mut replies) = updates().await?;
        let declared = AtomicBool::new(false);
        let mut blank: Blank = Default::default();
        let info = Desktop::default();
        #[cfg(target_os = "macos")]
        let privacy = Privacy::new(crate::screen_blank::PrivacyMode::Off);
        #[cfg(not(target_os = "macos"))]
        let privacy = Privacy;
        let receiving = receive_input(
            incoming.clone(),
            track,
            None,
            &info,
            &privacy,
            &mut blank,
            &declared,
        );
        let reply = tokio::select! {
            result = receiving => anyhow::bail!("input stopped: {result:?}"),
            group = replies.recv_group() => {
                let mut group = group?.context("no reply")?;
                protocol::read_frame(&mut group, protocol::MAX_CONTROL)
                    .await?
                    .context("empty reply")?
            }
        };
        assert!(matches!(
            serde_json::from_slice(&reply)?,
            Update::Pong { id: 7, .. }
        ));
        assert!(declared.load(Ordering::Acquire));
        Ok(())
    }

    /// The first update a client reads from `subscriber`.
    #[cfg(target_os = "macos")]
    async fn first_update(subscriber: &mut moq_net::track::Subscriber) -> Result<Update> {
        let mut group = subscriber.recv_group().await?.context("no update")?;
        let frame = protocol::read_frame(&mut group, protocol::MAX_CONTROL)
            .await?
            .context("empty update")?;
        let update: Update = serde_json::from_slice(&frame)?;
        update.validate()?;
        Ok(update)
    }

    /// A helper that dies mid-session: `request` tells the viewer (who may
    /// ask again), `always` ends the session with a reason.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_exit_is_never_silent() -> Result<()> {
        use crate::screen_blank::{PrivacyMode, start_fake};
        for mode in [PrivacyMode::Request, PrivacyMode::Always] {
            let privacy = Privacy::new(mode);
            // It reads the first heartbeat (sent at once), then exits.
            let (blanker, _) =
                start_fake("echo 'blanked 1 0'; head -c 1 >/dev/null; exit 3").await?;
            privacy.watch(&blanker);
            assert_eq!(privacy_changed(&privacy).await, PrivacyChange::Exited);
            let (_broadcast, mut track, mut subscriber) = updates().await?;
            let ended = privacy_react(&privacy, PrivacyChange::Exited, &mut track)?;
            match mode {
                PrivacyMode::Request => {
                    assert_eq!(ended, None);
                    let update = first_update(&mut subscriber).await?;
                    assert!(
                        matches!(&update, Update::Notice { text } if text == PRIVACY_STOPPED),
                        "{update:?}"
                    );
                    assert!(
                        PRIVACY_STOPPED.contains("visible")
                            && PRIVACY_STOPPED.contains("Reconnect")
                    );
                    // Asking again is allowed: the dead helper is not "on".
                    assert!(!blanker.running());
                }
                _ => {
                    let text = ended.context("always mode must end the session")?;
                    end_session(
                        &mut track,
                        true,
                        EndReason::PrivacyStopped,
                        Some(text),
                        async {},
                    )
                    .await?;
                    let update = first_update(&mut subscriber).await?;
                    assert!(
                        matches!(&update, Update::SessionEnded { reason: EndReason::PrivacyStopped, text: Some(text) } if text.contains("stopped being blanked")),
                        "{update:?}"
                    );
                }
            }
            // Reported once: nothing is watched any more.
            assert!(privacy.current.borrow().is_none());
            let _ = blanker.end().await;
        }
        Ok(())
    }

    /// A helper replaced by a new one (privacy asked again): only the
    /// running one is watched.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_helper_is_not_reported() -> Result<()> {
        use crate::screen_blank::{PrivacyMode, start_fake};
        use futures_util::FutureExt;
        let privacy = Privacy::new(PrivacyMode::Request);
        let (old, _) = start_fake("echo 'blanked 1 0'; exit 0").await?;
        privacy.watch(&old);
        old.exited().wait().await;
        let (new, _) = start_fake("echo 'blanked 1 0'; cat >/dev/null").await?;
        privacy.watch(&new);
        // The old exit has happened; the running helper has not exited.
        assert!(privacy_changed(&privacy).now_or_never().is_none());
        assert!(new.running());
        new.end().await?;
        let _ = old.end().await;
        Ok(())
    }

    /// A display plugged in (or woken) mid-session that refuses blanking:
    /// the helper says so on its output, and the session is never silent
    /// about it. `request` tells the viewer; `always` ends the session.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_display_that_stays_visible_is_never_silent() -> Result<()> {
        use crate::screen_blank::{Coverage, PrivacyMode, start_fake};
        let coverage = |blanked, failed| Coverage { blanked, failed };
        for mode in [PrivacyMode::Request, PrivacyMode::Always] {
            let privacy = Privacy::new(mode);
            // A log line, a new display that refuses, then (once the test
            // opens the FIFO) that display unplugged.
            let directory = tempfile::tempdir()?;
            let go = directory.path().join("go");
            let (blanker, started) = start_fake(&format!(
                "mkfifo '{go}'; echo 'blanked 1 0'; echo 'a log line'; echo 'coverage 1 1'; \
                 read line < '{go}'; echo 'coverage 1 0'; cat >/dev/null",
                go = go.display()
            ))
            .await?;
            assert_eq!(started, coverage(1, 0));
            privacy.watch(&blanker);
            let (_broadcast, mut track, mut subscriber) = updates().await?;
            let change = privacy_changed(&privacy).await;
            assert_eq!(
                change,
                PrivacyChange::Coverage {
                    from: coverage(1, 0),
                    to: coverage(1, 1)
                }
            );
            let ended = privacy_react(&privacy, change, &mut track)?;
            if mode == PrivacyMode::Always {
                let text = ended.context("always mode must end the session")?;
                assert!(text.contains("could not be blanked"), "{text}");
                // Let the script go on to reading stdin, whose close ends it.
                std::fs::write(&go, b"go\n")?;
                blanker.end().await?;
                continue;
            }
            assert_eq!(ended, None);
            let update = first_update(&mut subscriber).await?;
            assert!(
                matches!(&update, Update::Notice { text } if text == "Privacy mode: 1 new display could not be blanked and is visible"),
                "{update:?}"
            );
            // Reported once.
            use futures_util::FutureExt;
            assert!(privacy_changed(&privacy).now_or_never().is_none());
            // The refusing display goes away: every display is black again.
            std::fs::write(&go, b"go\n")?;
            let change = privacy_changed(&privacy).await;
            assert_eq!(
                change,
                PrivacyChange::Coverage {
                    from: coverage(1, 1),
                    to: coverage(1, 0)
                }
            );
            assert_eq!(privacy_react(&privacy, change, &mut track)?, None);
            let update = first_update(&mut subscriber).await?;
            assert!(
                matches!(&update, Update::Notice { text } if text.contains("every display is black again")),
                "{update:?}"
            );
            blanker.end().await?;
        }
        assert_eq!(
            new_displays_visible(2),
            "Privacy mode: 2 new displays could not be blanked and are visible"
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_start_says_why_and_how_to_retry() {
        let error = anyhow::Error::new(crate::screen_blank::Unblanked::NoDisplay);
        let text = privacy_failed(&error);
        assert!(
            text.contains("stays visible (macOS reported no display to blank)"),
            "{text}"
        );
        assert!(text.contains("Reconnect"), "{text}");
        // Clients show notices up to 160 characters.
        let worst = privacy_failed(&anyhow::Error::new(
            crate::screen_blank::Unblanked::Refused {
                failed: 30,
                total: 32,
            },
        ));
        assert!(worst.chars().count() <= 160, "{worst}");
    }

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
    let (_stop, ending) = watch::channel(None);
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
        ending,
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
