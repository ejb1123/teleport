//! Direct, view-only hosting on platforms without the Linux session manager.
//! No input injection, clipboard, file transfer, relay or persistent grants.
#[cfg(not(windows))]
use crate::mac_host as capture;
use crate::protocol::{self, Desktop, Event, Input, Pairing, VideoCodec};
#[cfg(windows)]
use crate::windows_host as capture;
use anyhow::{Context, Result, ensure};
use std::{net::SocketAddr, time::Duration};
use subtle::ConstantTimeEq;
use tokio::sync::oneshot;

#[derive(clap::Args)]
pub struct Options {
    /// UDP listen address. To allow LAN clients, specify this Mac or PC's LAN address and port.
    #[arg(long, default_value = "127.0.0.1:4443")]
    listen: String,
    /// Show one pairing code for a view-only guest. Trust expires when the host exits.
    #[arg(long, required = true)]
    pair: bool,
    /// Target frames per second.
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u32).range(1..=60))]
    fps: u32,
    /// H.264 bitrate in kbit/s.
    #[arg(long, default_value_t=30000, value_parser=clap::value_parser!(u32).range(1000..=100000))]
    bitrate: u32,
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

fn authorized(path: &str, token: &str) -> bool {
    path.strip_prefix("/teleport/").is_some_and(|value| {
        !token.is_empty() && bool::from(value.as_bytes().ct_eq(token.as_bytes()))
    })
}

#[cfg(any(windows, target_os = "macos"))]
pub async fn run(options: Options) -> Result<()> {
    launch(options, crate::pairing::print_code).await
}

async fn launch(options: Options, display: impl FnOnce(SocketAddr, &str)) -> Result<()> {
    ensure!(options.pair, "start the view-only host with --pair");
    let mut config = moq_native::ServerConfig::default();
    config.bind = Some(options.listen.clone());
    config.version = vec![protocol::WIRE_VERSION.parse().map_err(anyhow::Error::msg)?];
    config.quic.idle_timeout = Some(protocol::QUIC_IDLE_TIMEOUT);
    config.quic.keep_alive = Some(protocol::QUIC_KEEP_ALIVE);
    config.quic.mtu_discovery = Some(protocol::QUIC_MTU_DISCOVERY);
    config.tls.generate = vec!["teleport.local".into()];
    let mut server = config.init()?;
    let pairing = Pairing {
        token: crate::identity::token(),
        fingerprint: server
            .certificates()
            .fingerprints()
            .first()
            .context("no certificate")?
            .clone(),
        device_key: None,
    };
    let address = server.local_addr()?;
    let _enrollment =
        crate::pairing::enroll(address, pairing.clone(), |code| display(address, code)).await?;
    tracing::info!(address=%server.local_addr()?, "direct view-only host ready");
    while let Some(request) = server.accept().await {
        if !authorized(request.path(), &pairing.token) {
            let _ = request.close(403).await;
            continue;
        }
        if let Err(error) = serve(request, &options).await {
            tracing::warn!(%error,"view-only desktop disconnected");
        }
    }
    Ok(())
}

async fn serve(request: moq_native::Request, options: &Options) -> Result<()> {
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
    let info = Desktop {
        version: protocol::VERSION,
        width,
        height,
        native_width: width,
        native_height: height,
        fps: options.fps,
        max_fps: options.fps,
        bitrate: options.bitrate,
        source: "Main display (view only)".into(),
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
        access: Some(protocol::SessionAccess {
            role: protocol::Role::Guest,
            permissions: Default::default(),
            control: protocol::ControlHolder::Host,
            others: 0,
        }),
        ..Default::default()
    };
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
    let input = heartbeat(incoming, updates);
    tokio::pin!(input);
    let mut check = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = session.closed() => return Ok(()),
            result = &mut input => return result,
            _ = check.tick() => capture.error()?,
        }
    }
}

// Consume only heartbeats and latency probes. No remote command is dispatched.
async fn heartbeat(
    incoming: moq_net::origin::Producer,
    mut updates: moq_net::track::Producer,
) -> Result<()> {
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
    while let Some(mut group) =
        tokio::time::timeout(protocol::INPUT_TIMEOUT, input.recv_group()).await??
    {
        while let Some(frame) = tokio::time::timeout(
            protocol::INPUT_TIMEOUT,
            protocol::read_frame(&mut group, protocol::MAX_CONTROL),
        )
        .await??
        {
            if let Event::Probe { id } = serde_json::from_slice::<Input>(&frame)?.event {
                let mut reply = updates.append_group()?;
                reply.write_frame(
                    moq_net::Timestamp::now(),
                    serde_json::to_vec(&protocol::Update::Pong { id, host_us: None })?,
                )?;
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
    fn credentials_are_exact_and_scoped() {
        assert!(authorized("/teleport/secret", "secret"));
        for path in [
            "/teleport/",
            "/other/secret",
            "/teleport/secret/",
            "/teleport/SECRET",
            "/teleport/secre",
        ] {
            assert!(!authorized(path, "secret"));
        }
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
            fps: 30,
            bitrate: 2000,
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
        "10",
    ])?;
    let Some(crate::Command::Client(options)) = cli.command else {
        unreachable!()
    };
    let result = crate::client::run(*options, &runtime);
    host.abort();
    result
}
