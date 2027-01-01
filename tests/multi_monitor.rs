#![cfg(target_os = "linux")]

mod support;

#[allow(dead_code)]
#[path = "../src/protocol.rs"]
mod protocol;

use anyhow::{Context, Result};
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The host's updates track, read as the client reads it
/// (`receive_updates`): from group 0, in sequence order. Each update is a
/// group on its own QUIC stream, and streams can arrive out of order under
/// load (a Desktop before the MonitorStream the host sent first).
struct Updates {
    track: moq_net::track::Subscriber,
    pending: std::collections::BTreeMap<u64, moq_net::group::Consumer>,
    sequence: u64,
}

async fn update(updates: &mut Updates) -> Result<protocol::Update> {
    loop {
        let mut group =
            protocol::ordered_group(&mut updates.track, &mut updates.pending, updates.sequence)
                .await?;
        updates.sequence += 1;
        if let Some(frame) = protocol::read_frame(&mut group, protocol::MAX_CONTROL).await? {
            return Ok(serde_json::from_slice(&frame)?);
        }
    }
}

fn send(
    track: &mut moq_net::track::Producer,
    sequence: &mut u64,
    event: protocol::Event,
) -> Result<()> {
    let mut group = track.append_group()?;
    group.write_frame(
        moq_net::Timestamp::now(),
        serde_json::to_vec(&protocol::Input {
            sequence: *sequence,
            event,
            motion: None,
        })?,
    )?;
    group.finish()?;
    *sequence += 1;
    Ok(())
}

async fn video_frame(track: &mut moq_net::track::Subscriber, floor: u64) -> Result<u64> {
    loop {
        let mut group = track.recv_group().await?.context("video ended")?;
        if group.sequence >= floor
            && protocol::read_frame(&mut group, 8 * 1024 * 1024)
                .await?
                .is_some()
        {
            return Ok(group.sequence);
        }
    }
}

#[tokio::test]
#[ignore = "requires local UDP sockets and GStreamer software encoder"]
async fn independent_monitors_share_one_authenticated_session_and_restart_safely() -> Result<()> {
    monitor_session(0).await
}

#[tokio::test]
#[ignore = "requires local UDP sockets and GStreamer software encoder"]
async fn bandwidth_budget_is_shared_and_reclaimed_when_a_monitor_closes() -> Result<()> {
    monitor_session(10_000).await
}

async fn monitor_session(cap: u32) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let pairing_path = temp.path().join("pairing.json");
    let mut host = Process(
        Command::new(env!("CARGO_BIN_EXE_teleport"))
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--bitrate",
                "20000",
                "--bandwidth-cap",
                &cap.to_string(),
                "--listen",
                support::ANY_PORT,
                "--pairing-file",
            ])
            .arg(&pairing_path)
            .stdout(Stdio::piped())
            .spawn()?,
    );
    // Written before the host says it is ready.
    let (address, _host_output) = support::host_ready(&mut host.0);
    let pairing = protocol::Pairing::read(&pairing_path)?;
    let mut config = moq_native::ClientConfig::default();
    config.version = vec![protocol::WIRE_VERSION.parse().map_err(anyhow::Error::msg)?];
    config.tls.fingerprint = vec![pairing.fingerprint];
    let outgoing = moq_net::Origin::random().produce();
    let incoming = moq_net::Origin::random().produce();
    let mut controls = outgoing.create_broadcast(
        "controls",
        moq_net::broadcast::Route::new().with_announce(true),
    )?;
    let mut input =
        controls.create_track("input", moq_net::track::Info::default().with_ordered(true))?;
    let client = config
        .init()?
        .with_publisher(&outgoing)
        .with_subscriber(incoming.clone());
    let session = client
        .connect(format!("moqt://{address}/teleport/{}?codec=h264", pairing.token).parse()?)
        .await?;
    let broadcasts = incoming.consume();
    let remote = broadcasts
        .announced_broadcast("desktop")
        .await
        .context("no desktop")?;
    let mut metadata = remote.track("desktop")?.subscribe(None).await?;
    let mut group = metadata.recv_group().await?.context("no metadata")?;
    let desktop: protocol::Desktop = serde_json::from_slice(
        &protocol::read_frame(&mut group, protocol::MAX_CONTROL)
            .await?
            .context("empty metadata")?,
    )?;
    assert!(desktop.multimonitor);
    assert_eq!(desktop.bitrate, 20_000);
    assert_eq!(desktop.active_monitor, 0);
    let mut updates = Updates {
        track: remote
            .track("updates")?
            .subscribe(
                moq_net::track::Subscription::default()
                    .with_ordered(true)
                    .with_group_start(0),
            )
            .await?,
        pending: Default::default(),
        sequence: 0,
    };
    let mut primary = remote.track("h264")?.subscribe(None).await?;
    let mut auxiliary = remote.track("monitor-1-h264")?.subscribe(None).await?;
    let mut sequence = 0;
    send(
        &mut input,
        &mut sequence,
        protocol::Event::MonitorStream {
            index: 1,
            enabled: true,
        },
    )?;
    let protocol::Update::MonitorStream {
        index,
        desktop: extra,
    } = update(&mut updates).await?
    else {
        anyhow::bail!("missing auxiliary metadata")
    };
    assert_eq!(index, 1);
    assert_eq!((extra.native_width, extra.native_height), (720, 1280));
    assert_eq!(extra.active_monitor, 1);
    assert_eq!(extra.bitrate, 20_000);
    let (_, old_group) = tokio::try_join!(
        video_frame(&mut primary, 0),
        video_frame(&mut auxiliary, extra.video_start_group)
    )?;
    send(
        &mut input,
        &mut sequence,
        protocol::Event::MonitorMotion {
            index: 1,
            x: 0.9,
            y: 0.2,
        },
    )?;
    send(
        &mut input,
        &mut sequence,
        protocol::Event::MonitorStream {
            index: 1,
            enabled: false,
        },
    )?;
    // Reopen without waiting for the old close acknowledgement. Clients can
    // identify that stale acknowledgement and keep the new consumer alive.
    send(
        &mut input,
        &mut sequence,
        protocol::Event::MonitorStream {
            index: 1,
            enabled: true,
        },
    )?;
    assert!(matches!(
        update(&mut updates).await?,
        protocol::Update::MonitorStreamStopped {
            index: 1,
            requested: true,
            ..
        }
    ));
    let protocol::Update::MonitorStream {
        desktop: restarted, ..
    } = update(&mut updates).await?
    else {
        anyhow::bail!("missing restart metadata")
    };
    assert!(restarted.video_start_group > old_group);
    tokio::try_join!(
        video_frame(&mut primary, 0),
        video_frame(&mut auxiliary, restarted.video_start_group)
    )?;
    send(
        &mut input,
        &mut sequence,
        protocol::Event::ConfigureVideo {
            width: 320,
            fps: 30,
            bitrate: 40_000,
        },
    )?;
    let protocol::Update::MonitorStream {
        desktop: resized, ..
    } = update(&mut updates).await?
    else {
        anyhow::bail!("missing auxiliary reconfigure")
    };
    let protocol::Update::Desktop { desktop: main } = update(&mut updates).await? else {
        anyhow::bail!("missing primary reconfigure")
    };
    // The host took this configuration before it said so.
    let configured = tokio::time::Instant::now();
    assert_eq!((main.width, main.active_monitor), (320, 0));
    assert_eq!((resized.width, resized.active_monitor), (320, 1));
    assert_eq!(main.bitrate, 40_000);
    assert_eq!(resized.bitrate, 40_000);
    assert!(resized.video_start_group > restarted.video_start_group);
    tokio::try_join!(
        video_frame(&mut primary, main.video_start_group),
        video_frame(&mut auxiliary, resized.video_start_group)
    )?;
    send(
        &mut input,
        &mut sequence,
        protocol::Event::MonitorStream {
            index: 63,
            enabled: true,
        },
    )?;
    assert!(matches!(
        update(&mut updates).await?,
        protocol::Update::MonitorStreamStopped {
            index: 63,
            requested: false,
            ..
        }
    ));
    send(&mut input, &mut sequence, protocol::Event::Probe { id: 99 })?;
    assert!(matches!(
        update(&mut updates).await?,
        protocol::Update::Pong {
            id: 99,
            host_us: None,
        }
    ));
    let protocol::Update::Telemetry { bitrate, .. } = update(&mut updates).await? else {
        anyhow::bail!("missing bitrate telemetry")
    };
    assert_eq!(bitrate, if cap == 0 { 40_000 } else { cap / 2 });
    if cap != 0 {
        send(
            &mut input,
            &mut sequence,
            protocol::Event::MonitorStream {
                index: 1,
                enabled: false,
            },
        )?;
        loop {
            match update(&mut updates).await? {
                protocol::Update::MonitorStreamStopped {
                    index: 1,
                    requested: true,
                    ..
                } => break,
                protocol::Update::Telemetry { .. } => continue,
                other => anyhow::bail!("unexpected update {other:?}"),
            }
        }
        let protocol::Update::Telemetry { bitrate, .. } = update(&mut updates).await? else {
            anyhow::bail!("no telemetry after closing second display");
        };
        assert_eq!(bitrate, cap);
    } else {
        // A rate-only change must update the existing auxiliary encoder
        // without rebuilding its pipeline.
        let configure = protocol::Event::ConfigureVideo {
            width: 320,
            fps: 30,
            bitrate: 8000,
        };
        send(&mut input, &mut sequence, configure.clone())?;
        // The host takes one video configuration per CONFIGURE_INTERVAL
        // (500 ms, src/host.rs) and answers a sooner one with a notice; how
        // long the steps above took decides which. On that answer the rate
        // limit under test says when to ask again: 500 ms after the host
        // took the last one, which it did before `configured`. The wait is
        // that rule, not synchronisation: the retry is never refused.
        let mut refused = false;
        loop {
            match update(&mut updates).await? {
                protocol::Update::Notice { text } if text.contains("too quickly") => {
                    assert!(!refused, "refused again after the interval: {text}");
                    refused = true;
                    tokio::time::sleep_until(configured + Duration::from_millis(500)).await;
                    send(&mut input, &mut sequence, configure.clone())?;
                }
                protocol::Update::Desktop { desktop } => {
                    assert_eq!(desktop.bitrate, 8000);
                    break;
                }
                protocol::Update::Telemetry { .. } => continue,
                other => anyhow::bail!("unexpected update {other:?}"),
            }
        }
        // Ask again for the auxiliary encoder's current metadata.
        send(
            &mut input,
            &mut sequence,
            protocol::Event::MonitorStream {
                index: 1,
                enabled: true,
            },
        )?;
        loop {
            match update(&mut updates).await? {
                protocol::Update::MonitorStream { desktop, .. } => {
                    assert_eq!(desktop.bitrate, 8000);
                    assert_eq!(desktop.video_start_group, resized.video_start_group);
                    break;
                }
                protocol::Update::Telemetry { .. } => continue,
                other => anyhow::bail!("unexpected update {other:?}"),
            }
        }
    }
    send(&mut input, &mut sequence, protocol::Event::ReleaseAll)?;
    drop(session);
    Ok(())
}
