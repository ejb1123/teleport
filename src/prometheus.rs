//! Prometheus metrics for this computer only (docs/metrics.md).
//!
//! Off unless asked for: `teleport host --prometheus`, `teleport client
//! --prometheus`, `teleport relay --prometheus`, or the host setting
//! `prometheus` (Settings → This Mac → Options, or Configuration on Linux:
//! "Prometheus metrics (this computer only)"). Each process then answers
//! `GET /metrics` on a loopback address in the Prometheus text format
//! (0.0.4).
//!
//! Only loopback: an address is accepted when it is, or resolves only to,
//! 127.0.0.0/8 or ::1, when the setting is saved and again when the socket
//! is bound. A web page cannot read it either: requests must name a
//! loopback host (`Host:`), which a DNS-rebinding page cannot. There is no
//! authentication, so nothing here identifies anyone: no addresses, names,
//! fingerprints, window titles or codes, only counts. Label values come
//! from fixed lists.
//!
//! The exposition is hand-written (a writer of about 80 lines) rather than
//! taken from the `prometheus-client` crate: the families are fixed, the
//! values are atomics the processes already keep, and the crate (registry,
//! encoder, derive macros) would add to every package's offline sources
//! for no gain.
//!
//! Scrapes never wait on the capture, encode or render threads: hot paths
//! only add to atomics here, and a scrape reads them (and, for the client,
//! one [`StreamStats::snapshot`], whose locks are held for a copy).
//! A failure to bind is logged once and reported; the session goes on.
use crate::stats::StreamStats;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write as _,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The default ports, together. None is allocated on the Prometheus
/// project's "Default port allocations" list (whose 9100–10068 range is
/// taken in full; 9464 is OpenTelemetry's exporter), nor a common
/// development port, nor one of Teleport's own (4443, 4444, 3478 UDP). The
/// client comes last so the ports it tries after its own when taken
/// ([`CLIENT_SPARE`]) stay clear of the other two.
pub const HOST_ADDRESS: &str = "127.0.0.1:14480";
pub const RELAY_ADDRESS: &str = "127.0.0.1:14481";
pub const CLIENT_ADDRESS: &str = "127.0.0.1:14482";
/// Clients try this many ports after their own when it is taken (several
/// clients on one computer).
pub const CLIENT_SPARE: u16 = 10;
/// Scrapes served at once; more wait to be accepted.
const MAX_CONNECTIONS: usize = 4;
/// Longest request head read.
const MAX_REQUEST: usize = 8192;
/// A failure bound, not a schedule: a peer that connects and then sends
/// nothing (or stops reading) is dropped after this, so it cannot hold one
/// of the [`MAX_CONNECTIONS`] slots forever. Prometheus sends its request
/// at once and reads the answer at once.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(10);

// ------------------------------------------------------------- options

/// `--prometheus[=ADDRESS]` of `teleport host`. The address needs the
/// `=`, so `teleport client --prometheus DESKTOP` names the desktop.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct HostOption {
    /// Serve Prometheus metrics at http://ADDRESS/metrics, for this
    /// computer only (a loopback address: 127.0.0.1, [::1] or localhost,
    /// with a port). Default address: 127.0.0.1:14480.
    #[arg(long = "prometheus", value_name = "ADDRESS", num_args = 0..=1, require_equals = true,
          default_missing_value = HOST_ADDRESS)]
    pub prometheus: Option<String>,
}

/// `--prometheus[=ADDRESS]` of `teleport client`.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct ClientOption {
    /// Serve Prometheus metrics at http://ADDRESS/metrics, for this
    /// computer only. Default 127.0.0.1:14482; when that port is taken
    /// (another client) the next free one of the following ten is used,
    /// printed as `PROMETHEUS ADDRESS …`.
    #[arg(long = "prometheus", value_name = "ADDRESS", num_args = 0..=1, require_equals = true,
          default_missing_value = CLIENT_ADDRESS)]
    pub prometheus: Option<String>,
}

/// `--prometheus[=ADDRESS]` of `teleport relay`.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct RelayOption {
    /// Serve Prometheus metrics at http://ADDRESS/metrics, for this
    /// computer only. Default address: 127.0.0.1:14481.
    #[arg(long = "prometheus", value_name = "ADDRESS", num_args = 0..=1, require_equals = true,
          default_missing_value = RELAY_ADDRESS)]
    pub prometheus: Option<String>,
}

// ---------------------------------------------------------- loopback only

fn refuse(text: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Prometheus metrics are for this computer only, so the address must be \
         127.0.0.1, [::1] or localhost with a port (for example {HOST_ADDRESS}); \
         \u{201c}{text}\u{201d} is not one of them."
    )
}

/// Every address `text` stands for, all loopback. `resolve` looks a name
/// up (`localhost`; tests give their own answers).
fn loopback_addresses_with(
    text: &str,
    resolve: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<Vec<SocketAddr>> {
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control),
        refuse(text)
    );
    if let Ok(address) = text.parse::<SocketAddr>() {
        ensure!(address.ip().is_loopback(), refuse(text));
        return Ok(vec![address]);
    }
    let (host, port) = text.rsplit_once(':').ok_or_else(|| refuse(text))?;
    let port: u16 = port.parse().map_err(|_| refuse(text))?;
    // Only names: any other literal address parsed above.
    ensure!(
        !host.is_empty() && host.parse::<IpAddr>().is_err() && !host.contains(['[', ']', ':']),
        refuse(text)
    );
    let addresses = resolve(host, port).map_err(|_| refuse(text))?;
    ensure!(
        !addresses.is_empty() && addresses.iter().all(|a| a.ip().is_loopback()),
        refuse(text)
    );
    Ok(addresses)
}

/// [`loopback_addresses_with`] the system's resolver.
pub fn loopback_addresses(text: &str) -> Result<Vec<SocketAddr>> {
    loopback_addresses_with(text, |host, port| {
        Ok((host, port).to_socket_addrs()?.collect())
    })
}

/// The host setting's value (`host-admin config prometheus on|off|ADDRESS`):
/// the address to serve on, or `None` when off. Null, false and "off" are
/// off; true and "on" the default address.
pub fn setting(value: &serde_json::Value) -> Result<Option<String>> {
    use serde_json::Value;
    Ok(match value {
        Value::Null | Value::Bool(false) => None,
        Value::Bool(true) => Some(HOST_ADDRESS.into()),
        Value::String(text) => match text.trim() {
            "off" | "" => None,
            "on" => Some(HOST_ADDRESS.into()),
            address => {
                loopback_addresses(address)?;
                Some(address.into())
            }
        },
        _ => bail!("expected on, off or a loopback address such as {HOST_ADDRESS}"),
    })
}

/// The page to scrape at `address`.
pub fn page(address: &str) -> String {
    format!("http://{address}/metrics")
}

/// Whether a request's `Host:` names this computer: `localhost` or a
/// loopback address, with or without a port. A page served from elsewhere
/// that rebinds its DNS name to 127.0.0.1 still sends its own name.
fn loopback_host(value: &str) -> bool {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        return (after.is_empty() || after.strip_prefix(':').is_some_and(is_port))
            && inside
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|ip| ip.is_loopback());
    }
    let host = match value.split_once(':') {
        Some((host, port)) if is_port(port) => host,
        Some(_) => return false,
        None => value,
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_port(text: &str) -> bool {
    !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------- primitives

/// Upper bounds (seconds) of every latency histogram: a frame at 240 Hz up
/// to a stall.
const BUCKETS: [f64; 12] = [
    0.001, 0.0025, 0.005, 0.0075, 0.01, 0.016, 0.025, 0.033, 0.05, 0.1, 0.25, 1.0,
];

pub struct Histogram {
    /// Observations in each bucket (not cumulative; summed when written).
    buckets: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    sum_us: AtomicU64,
}

impl Histogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKETS.len()],
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
        }
    }
    pub fn observe_us(&self, micros: u64) {
        let seconds = micros as f64 / 1e6;
        if let Some(slot) = BUCKETS.iter().position(|bound| seconds <= *bound) {
            self.buckets[slot].fetch_add(1, Relaxed);
        }
        self.sum_us.fetch_add(micros, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }
}

/// Counters by a label from a fixed list; the last value is "other".
pub struct Labeled<const N: usize> {
    label: &'static str,
    values: [&'static str; N],
    counts: [AtomicU64; N],
}

impl<const N: usize> Labeled<N> {
    const fn new(label: &'static str, values: [&'static str; N]) -> Self {
        Self {
            label,
            values,
            counts: [const { AtomicU64::new(0) }; N],
        }
    }
    /// Count one under `value`; unknown values count as the last.
    pub fn add(&self, value: &str) {
        let slot = self
            .values
            .iter()
            .position(|known| *known == value)
            .unwrap_or(N - 1);
        self.counts[slot].fetch_add(1, Relaxed);
    }
}

/// The text format, one family at a time.
struct Writer(String);

impl Writer {
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }
    fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl std::fmt::Display) {
        self.0.push_str(name);
        if !labels.is_empty() {
            self.0.push('{');
            for (index, (key, value)) in labels.iter().enumerate() {
                if index > 0 {
                    self.0.push(',');
                }
                let _ = write!(self.0, "{key}=\"{}\"", escape(value));
            }
            self.0.push('}');
        }
        let _ = writeln!(self.0, " {value}");
    }
    fn single(&mut self, name: &str, kind: &str, help: &str, value: impl std::fmt::Display) {
        self.family(name, kind, help);
        self.sample(name, &[], value);
    }
    fn labeled<const N: usize>(&mut self, name: &str, help: &str, counters: &Labeled<N>) {
        self.family(name, "counter", help);
        for (value, count) in counters.values.iter().zip(&counters.counts) {
            self.sample(name, &[(counters.label, value)], count.load(Relaxed));
        }
    }
    fn histogram(&mut self, name: &str, help: &str, histogram: &Histogram) {
        self.family(name, "histogram", help);
        let mut cumulative = 0;
        let bucket = format!("{name}_bucket");
        for (bound, count) in BUCKETS.iter().zip(&histogram.buckets) {
            cumulative += count.load(Relaxed);
            self.sample(&bucket, &[("le", &bound.to_string())], cumulative);
        }
        // Observed meanwhile: +Inf never falls below a bucket written above.
        let count = histogram.count.load(Relaxed).max(cumulative);
        self.sample(&bucket, &[("le", "+Inf")], count);
        self.sample(
            &format!("{name}_sum"),
            &[],
            histogram.sum_us.load(Relaxed) as f64 / 1e6,
        );
        self.sample(&format!("{name}_count"), &[], count);
    }
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

// --------------------------------------------------------------- host

pub mod host {
    use super::*;

    pub const TRANSPORTS: [&str; 4] = ["direct", "relay", "p2p", "other"];
    pub const END_REASONS: [&str; 10] = [
        "closed",
        "disconnected",
        "by_host",
        "idle",
        "owner_left",
        "replaced",
        "unsupported",
        "invalid_input",
        "error",
        "other",
    ];

    pub struct Host {
        started: OnceLock<Instant>,
        /// The Linux host's sessions and guests (`guests::Hub`); the direct
        /// hosts count their one session in `active`.
        #[cfg(target_os = "linux")]
        hub: Mutex<Option<std::sync::Weak<crate::guests::Hub>>>,
        active: [AtomicI64; TRANSPORTS.len()],
        sessions: Labeled<{ TRANSPORTS.len() }>,
        ends: Labeled<{ END_REASONS.len() }>,
        frames: AtomicU64,
        bytes: AtomicU64,
        keyframes: AtomicU64,
        encode: Histogram,
        encode_errors: AtomicU64,
        capture_errors: AtomicU64,
        dropped_groups: AtomicU64,
        privacy: AtomicI64,
    }

    static HOST: Host = Host {
        started: OnceLock::new(),
        #[cfg(target_os = "linux")]
        hub: Mutex::new(None),
        active: [const { AtomicI64::new(0) }; TRANSPORTS.len()],
        sessions: Labeled::new("transport", TRANSPORTS),
        ends: Labeled::new("reason", END_REASONS),
        frames: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        keyframes: AtomicU64::new(0),
        encode: Histogram::new(),
        encode_errors: AtomicU64::new(0),
        capture_errors: AtomicU64::new(0),
        dropped_groups: AtomicU64::new(0),
        privacy: AtomicI64::new(0),
    };

    /// The Linux host's hub: sessions by transport and guests come from it.
    #[cfg(target_os = "linux")]
    pub fn watch_hub(hub: &Arc<crate::guests::Hub>) {
        *HOST.hub.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(hub));
    }

    fn transport(kind: &str) -> usize {
        TRANSPORTS
            .iter()
            .position(|t| *t == kind)
            .unwrap_or(TRANSPORTS.len() - 1)
    }

    /// A session joined (`direct`, `relay` or `p2p`).
    pub fn session_started(kind: &str) {
        HOST.sessions.add(kind);
    }

    /// A session left; `reason` is the host's own text for it, reduced
    /// here to a fixed label (the text may hold an error's details).
    pub fn session_ended(reason: &str) {
        HOST.ends.add(end_label(reason));
    }

    /// The fixed label for a host's reason text.
    pub fn end_label(reason: &str) -> &'static str {
        match reason {
            "closed" => "closed",
            "disconnected by the host" => "by_host",
            "idle" => "idle",
            "the last owner left" => "owner_left",
            "invalid input" => "invalid_input",
            "session updates closed" | "left the relay" => "disconnected",
            "error" => "error",
            reason if reason.starts_with("replaced") => "replaced",
            reason
                if reason.starts_with("connection closed")
                    || reason.starts_with("relay connection closed") =>
            {
                "disconnected"
            }
            reason
                if reason.starts_with("client cannot")
                    || reason.starts_with("asked for another codec") =>
            {
                "unsupported"
            }
            _ => "other",
        }
    }

    /// A direct host's session (one at a time): counted while it lasts.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub struct Session(usize);
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    impl Session {
        pub fn start(kind: &str) -> Self {
            let slot = transport(kind);
            HOST.active[slot].fetch_add(1, Relaxed);
            session_started(kind);
            Self(slot)
        }
        /// It ended: `Ok` closed by the guest, `Err` an error.
        pub fn end<T>(self, result: &Result<T>) {
            session_ended(if result.is_ok() { "closed" } else { "error" });
        }
    }
    impl Drop for Session {
        fn drop(&mut self) {
            HOST.active[self.0].fetch_sub(1, Relaxed);
        }
    }

    /// One encoded frame; `encode_us` from submit to packet when known.
    pub fn frame_encoded(bytes: usize, keyframe: bool, encode_us: Option<u64>) {
        HOST.frames.fetch_add(1, Relaxed);
        HOST.bytes.fetch_add(bytes as u64, Relaxed);
        if keyframe {
            HOST.keyframes.fetch_add(1, Relaxed);
        }
        if let Some(micros) = encode_us {
            HOST.encode.observe_us(micros);
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn encode_error() {
        HOST.encode_errors.fetch_add(1, Relaxed);
    }

    pub fn capture_error() {
        HOST.capture_errors.fetch_add(1, Relaxed);
    }

    /// Video groups a client reported it dropped (`Event::Feedback`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn groups_dropped(count: u32) {
        HOST.dropped_groups.fetch_add(u64::from(count), Relaxed);
    }

    pub fn privacy(on: bool) {
        HOST.privacy.store(i64::from(on), Relaxed);
    }

    pub(super) fn mark_started() {
        HOST.started.get_or_init(Instant::now);
    }

    pub(super) fn write(out: &mut Writer) {
        let host = &HOST;
        let uptime = host
            .started
            .get()
            .map_or(0.0, |started| started.elapsed().as_secs_f64());
        out.single(
            "teleport_host_uptime_seconds",
            "gauge",
            "Seconds since the host started serving metrics (its start).",
            uptime,
        );
        let mut active = [0i64; TRANSPORTS.len()];
        for (count, atomic) in active.iter_mut().zip(&host.active) {
            *count = atomic.load(Relaxed).max(0);
        }
        #[allow(unused_mut)]
        let (mut waiting, mut guests) = (0, 0);
        #[cfg(target_os = "linux")]
        if let Some(hub) = host
            .hub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            active = [0; TRANSPORTS.len()];
            for session in hub.sessions() {
                active[transport(&session.transport)] += 1;
                guests += i64::from(session.role == crate::protocol::Role::Guest);
            }
            waiting = hub.approvals().len();
        }
        out.family(
            "teleport_host_sessions_active",
            "gauge",
            "Sessions connected now, by transport.",
        );
        for (kind, count) in TRANSPORTS.iter().zip(active) {
            out.sample(
                "teleport_host_sessions_active",
                &[("transport", kind)],
                count,
            );
        }
        out.labeled(
            "teleport_host_sessions_total",
            "Sessions that joined, by transport.",
            &host.sessions,
        );
        out.labeled(
            "teleport_host_session_ends_total",
            "Sessions that left, by reason.",
            &host.ends,
        );
        out.single(
            "teleport_host_guests_waiting",
            "gauge",
            "Guests waiting for approval.",
            waiting,
        );
        out.single(
            "teleport_host_guests_connected",
            "gauge",
            "Approved guest sessions connected now.",
            guests,
        );
        out.single(
            "teleport_host_frames_encoded_total",
            "counter",
            "Video frames encoded (rate() is the encoded frame rate).",
            host.frames.load(Relaxed),
        );
        out.single(
            "teleport_host_encoded_bytes_total",
            "counter",
            "Encoded video bytes (rate() * 8 is the bitrate).",
            host.bytes.load(Relaxed),
        );
        out.single(
            "teleport_host_keyframes_total",
            "counter",
            "Video keyframes encoded.",
            host.keyframes.load(Relaxed),
        );
        out.histogram(
            "teleport_host_encode_duration_seconds",
            "Time from a frame entering the encoder to its packet.",
            &host.encode,
        );
        out.single(
            "teleport_host_encode_errors_total",
            "counter",
            "Frames the encoder failed on.",
            host.encode_errors.load(Relaxed),
        );
        out.single(
            "teleport_host_capture_errors_total",
            "counter",
            "Screen capture failures (capture stopped or had to be recreated).",
            host.capture_errors.load(Relaxed),
        );
        out.single(
            "teleport_host_video_groups_dropped_total",
            "counter",
            "Video groups clients reported dropping (frames lost to the network or a slow decoder).",
            host.dropped_groups.load(Relaxed),
        );
        out.single(
            "teleport_host_privacy_mode",
            "gauge",
            "1 while privacy mode blanks this computer's screens.",
            host.privacy.load(Relaxed),
        );
    }
}

// -------------------------------------------------------------- client

pub mod client {
    use super::*;
    use crate::connection::Ended;

    pub const END_REASONS: [&str; 6] = [
        "dropped",
        "by_host",
        "failed",
        "requested",
        "settings",
        "other",
    ];

    /// Counts of finished sessions, so totals keep growing across reconnects
    /// (each session has its own [`StreamStats`]).
    #[derive(Default, Clone, Copy)]
    struct Totals {
        received_bytes: u64,
        received_frames: u64,
        decoded_frames: u64,
        displayed_frames: u64,
        skipped_groups: u64,
        decoder_recoveries: u64,
        decode_errors: u64,
        stale_frames: u64,
    }

    impl Totals {
        const ZERO: Self = Self {
            received_bytes: 0,
            received_frames: 0,
            decoded_frames: 0,
            displayed_frames: 0,
            skipped_groups: 0,
            decoder_recoveries: 0,
            decode_errors: 0,
            stale_frames: 0,
        };
        fn of(stats: &StreamStats, displayed: u64) -> Self {
            let s = stats.snapshot();
            Self {
                received_bytes: s.received_bytes,
                received_frames: s.received_frames,
                decoded_frames: s.decoded_frames,
                displayed_frames: displayed,
                skipped_groups: s.skipped_groups,
                decoder_recoveries: s.decoder_recoveries,
                decode_errors: s.decode_errors,
                stale_frames: s.stale_frames,
            }
        }
        fn add(self, other: Self) -> Self {
            Self {
                received_bytes: self.received_bytes + other.received_bytes,
                received_frames: self.received_frames + other.received_frames,
                decoded_frames: self.decoded_frames + other.decoded_frames,
                displayed_frames: self.displayed_frames + other.displayed_frames,
                skipped_groups: self.skipped_groups + other.skipped_groups,
                decoder_recoveries: self.decoder_recoveries + other.decoder_recoveries,
                decode_errors: self.decode_errors + other.decode_errors,
                stale_frames: self.stale_frames + other.stale_frames,
            }
        }
    }

    struct Stream {
        current: Option<Arc<StreamStats>>,
        finished: Totals,
    }

    struct Client {
        stream: Mutex<Stream>,
        displayed: AtomicU64,
        connected: AtomicI64,
        connects: AtomicU64,
        ends: Labeled<{ END_REASONS.len() }>,
        rtt_us: AtomicU64,
        /// Interarrival jitter (RFC 3550, µs, as f64 bits) and the previous
        /// frame's transit time (µs; `i64::MIN`: none yet).
        jitter: AtomicU64,
        transit: AtomicI64,
        decode: Histogram,
        present: Histogram,
        end_to_end: Histogram,
    }

    static CLIENT: Client = Client {
        stream: Mutex::new(Stream {
            current: None,
            finished: Totals::ZERO,
        }),
        displayed: AtomicU64::new(0),
        connected: AtomicI64::new(0),
        connects: AtomicU64::new(0),
        ends: Labeled::new("reason", END_REASONS),
        rtt_us: AtomicU64::new(u64::MAX),
        jitter: AtomicU64::new(0),
        transit: AtomicI64::new(i64::MIN),
        decode: Histogram::new(),
        present: Histogram::new(),
        end_to_end: Histogram::new(),
    };

    fn lock() -> std::sync::MutexGuard<'static, Stream> {
        CLIENT.stream.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A session started with these counters: the previous session's
    /// final counts are kept in the totals.
    pub fn attach(stats: &Arc<StreamStats>) {
        let mut stream = lock();
        if let Some(old) = stream.current.take() {
            let displayed = CLIENT.displayed.swap(0, Relaxed);
            stream.finished = stream.finished.add(Totals::of(&old, displayed));
        }
        stream.current = Some(stats.clone());
        CLIENT.transit.store(i64::MIN, Relaxed);
        CLIENT.rtt_us.store(u64::MAX, Relaxed);
    }

    /// Once a second: frames shown this session and the latest round trip.
    pub fn second(displayed: u64, rtt: Option<Duration>) {
        CLIENT.displayed.store(displayed, Relaxed);
        if let Some(rtt) = rtt {
            CLIENT.rtt_us.store(rtt.as_micros() as u64, Relaxed);
        }
    }

    /// A frame arrived: `received_us` on this clock, `sent_us` on the
    /// host's. Their difference carries a constant clock offset, which the
    /// change from frame to frame cancels.
    pub fn frame_timing(received_us: u64, sent_us: u64) {
        let transit = received_us as i64 - sent_us as i64;
        let previous = CLIENT.transit.swap(transit, Relaxed);
        if previous == i64::MIN {
            return;
        }
        let change = (transit - previous).unsigned_abs() as f64;
        let jitter = f64::from_bits(CLIENT.jitter.load(Relaxed));
        CLIENT
            .jitter
            .store((jitter + (change - jitter) / 16.0).to_bits(), Relaxed);
    }

    pub fn decoded(receive_to_ready_us: u64) {
        CLIENT.decode.observe_us(receive_to_ready_us);
    }

    /// A presented frame's stages (µs): decode→present and the end-to-end
    /// total; negative estimates (clock error) are left out.
    pub fn presented(decode_present_us: i64, total_us: i64) {
        if let Ok(micros) = u64::try_from(decode_present_us) {
            CLIENT.present.observe_us(micros);
        }
        if let Ok(micros) = u64::try_from(total_us) {
            CLIENT.end_to_end.observe_us(micros);
        }
    }

    pub fn connected() {
        CLIENT.connected.store(1, Relaxed);
        CLIENT.connects.fetch_add(1, Relaxed);
    }

    /// The session stopped; the window stays (reconnects, or waits).
    pub fn ended(reason: &str) {
        CLIENT.connected.store(0, Relaxed);
        CLIENT.ends.add(reason);
    }

    /// The label for how a session stopped.
    pub fn end_label(ended: &Ended) -> &'static str {
        match ended {
            Ended::Dropped => "dropped",
            Ended::ByHost { .. } => "by_host",
            Ended::Failed => "failed",
            Ended::Unsupported => "unsupported",
            Ended::Requested => "requested",
            Ended::Settings(_) => "settings",
        }
    }

    pub(super) fn write(out: &mut Writer) {
        let client = &CLIENT;
        let totals = {
            let stream = lock();
            let current = stream
                .current
                .as_deref()
                .map(|stats| Totals::of(stats, client.displayed.load(Relaxed)))
                .unwrap_or_default();
            stream.finished.add(current)
        };
        out.single(
            "teleport_client_connected",
            "gauge",
            "1 while a session is connected; 0 while connecting, reconnecting or stopped.",
            client.connected.load(Relaxed),
        );
        out.single(
            "teleport_client_connects_total",
            "counter",
            "Sessions connected (the first and every reconnect).",
            client.connects.load(Relaxed),
        );
        out.labeled(
            "teleport_client_disconnects_total",
            "Sessions that stopped with the window open, by reason.",
            &client.ends,
        );
        let counters = [
            (
                "teleport_client_received_bytes_total",
                "Video bytes received (rate() * 8 is the bitrate).",
                totals.received_bytes,
            ),
            (
                "teleport_client_frames_received_total",
                "Video frames received.",
                totals.received_frames,
            ),
            (
                "teleport_client_frames_decoded_total",
                "Video frames decoded.",
                totals.decoded_frames,
            ),
            (
                "teleport_client_frames_displayed_total",
                "Video frames shown (decoded, when headless); updated once a second.",
                totals.displayed_frames,
            ),
            (
                "teleport_client_video_groups_lost_total",
                "Video groups skipped because frames were lost or late (video lost events).",
                totals.skipped_groups,
            ),
            (
                "teleport_client_decoder_recoveries_total",
                "Times the decoder was flushed to recover from lost frames.",
                totals.decoder_recoveries,
            ),
            (
                "teleport_client_decode_errors_total",
                "Frames the decoder failed on.",
                totals.decode_errors,
            ),
            (
                "teleport_client_stale_frames_total",
                "Decoded frames dropped as too old to show.",
                totals.stale_frames,
            ),
        ];
        for (name, help, value) in counters {
            out.single(name, "counter", help, value);
        }
        let rtt = client.rtt_us.load(Relaxed);
        if rtt != u64::MAX {
            out.single(
                "teleport_client_rtt_seconds",
                "gauge",
                "Latest control round trip to the host.",
                rtt as f64 / 1e6,
            );
        }
        if client.transit.load(Relaxed) != i64::MIN {
            out.single(
                "teleport_client_jitter_seconds",
                "gauge",
                "Video frame interarrival jitter (RFC 3550), from the host's send times.",
                f64::from_bits(client.jitter.load(Relaxed)) / 1e6,
            );
        }
        out.histogram(
            "teleport_client_decode_duration_seconds",
            "Time from a frame's arrival to its decoded picture.",
            &client.decode,
        );
        out.histogram(
            "teleport_client_present_duration_seconds",
            "Time from a decoded picture to its presentation (render).",
            &client.present,
        );
        out.histogram(
            "teleport_client_end_to_end_seconds",
            "Host capture to presentation, with the clock offset estimated.",
            &client.end_to_end,
        );
    }
}

// --------------------------------------------------------------- relay

pub mod relay {
    use super::*;
    use std::collections::BTreeMap;

    pub const REJECTED: [&str; 3] = ["key", "namespace", "other"];

    /// Open sessions, and the bytes (sent, received) of closed ones.
    type Open = (BTreeMap<u64, moq_net::Session>, u64, u64);

    struct Relay {
        next: AtomicU64,
        connections: AtomicU64,
        rejected: Labeled<{ REJECTED.len() }>,
        open: Mutex<Open>,
    }

    static RELAY: Relay = Relay {
        next: AtomicU64::new(0),
        connections: AtomicU64::new(0),
        rejected: Labeled::new("reason", REJECTED),
        open: Mutex::new((BTreeMap::new(), 0, 0)),
    };

    fn lock() -> std::sync::MutexGuard<'static, Open> {
        RELAY.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection arrived (before its key and namespace are checked).
    pub fn connection() {
        RELAY.connections.fetch_add(1, Relaxed);
    }

    pub fn rejected(reason: &str) {
        RELAY.rejected.add(reason);
    }

    /// An open relay session: counted, and its bytes summed, until dropped.
    pub struct Tracked(u64);

    pub fn track(session: &moq_net::Session) -> Tracked {
        let id = RELAY.next.fetch_add(1, Relaxed);
        lock().0.insert(id, session.clone());
        Tracked(id)
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            let mut open = lock();
            if let Some(session) = open.0.remove(&self.0) {
                let stats = session.stats();
                open.1 += stats.bytes_sent.unwrap_or(0);
                open.2 += stats.bytes_received.unwrap_or(0);
            }
        }
    }

    pub(super) fn write(out: &mut Writer) {
        let (active, sent, received) = {
            let open = lock();
            let (mut sent, mut received) = (open.1, open.2);
            for session in open.0.values() {
                let stats = session.stats();
                sent += stats.bytes_sent.unwrap_or(0);
                received += stats.bytes_received.unwrap_or(0);
            }
            (open.0.len(), sent, received)
        };
        out.single(
            "teleport_relay_connections_total",
            "counter",
            "Connections that reached the relay.",
            RELAY.connections.load(Relaxed),
        );
        out.labeled(
            "teleport_relay_connections_rejected_total",
            "Connections refused, by reason (wrong relay key, invalid namespace).",
            &RELAY.rejected,
        );
        out.single(
            "teleport_relay_sessions_active",
            "gauge",
            "Relay sessions open now (hosts and clients).",
            active,
        );
        out.single(
            "teleport_relay_sent_bytes_total",
            "counter",
            "Bytes the relay sent, with QUIC overhead.",
            sent,
        );
        out.single(
            "teleport_relay_received_bytes_total",
            "counter",
            "Bytes the relay received, with QUIC overhead.",
            received,
        );
    }
}

// ------------------------------------------------------------- exposition

/// Which process this is: what it reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Host,
    Client,
    Relay,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Client => "client",
            Self::Relay => "relay",
        }
    }
}

/// The whole page for `role`.
pub fn render(role: Role) -> String {
    let mut out = Writer(String::with_capacity(8192));
    out.family(
        "teleport_build_info",
        "gauge",
        "Always 1; the labels say which Teleport this is.",
    );
    out.sample(
        "teleport_build_info",
        &[
            ("version", env!("CARGO_PKG_VERSION")),
            ("platform", std::env::consts::OS),
            ("role", role.name()),
        ],
        1,
    );
    match role {
        Role::Host => host::write(&mut out),
        Role::Client => client::write(&mut out),
        Role::Relay => relay::write(&mut out),
    }
    out.0
}

// ----------------------------------------------------------------- serving

/// The answer to one request head: status line, extra headers, body.
fn respond(role: Role, head: &[u8]) -> (&'static str, &'static str, String) {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let mut parts = request.split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let host = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim());
    if !host.is_some_and(loopback_host) {
        return (
            "403 Forbidden",
            "",
            "Teleport metrics are for this computer only.\n".into(),
        );
    }
    if method != "GET" && method != "HEAD" {
        return (
            "405 Method Not Allowed",
            "Allow: GET, HEAD\r\n",
            "GET /metrics\n".into(),
        );
    }
    if target.split('?').next() != Some("/metrics") {
        return (
            "404 Not Found",
            "",
            "Teleport metrics: GET /metrics\n".into(),
        );
    }
    ("200 OK", "", render(role))
}

/// One connection: a request, an answer, closed.
async fn exchange(role: Role, mut stream: tokio::net::TcpStream) -> std::io::Result<()> {
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        head.extend_from_slice(&buffer[..read]);
        if head.len() > MAX_REQUEST {
            let answer = "HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            return stream.write_all(answer.as_bytes()).await;
        }
    }
    let (status, extra, body) = respond(role, &head);
    let content_type = if status.starts_with("200") {
        "text/plain; version=0.0.4; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    let mut answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    if !head.starts_with(b"HEAD ") {
        answer.push_str(&body);
    }
    stream.write_all(answer.as_bytes()).await?;
    stream.shutdown().await
}

async fn serve(role: Role, listener: tokio::net::TcpListener) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        // A slot first: beyond MAX_CONNECTIONS, connections wait in the
        // listen queue instead of costing memory here.
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, peer)) if peer.ip().is_loopback() => stream,
            Ok(_) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "Prometheus metrics stopped: cannot accept connections");
                return;
            }
        };
        tokio::spawn(async move {
            let _slot = slot;
            let _ = tokio::time::timeout(EXCHANGE_DEADLINE, exchange(role, stream)).await;
        });
    }
}

fn bind(address: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Bind `address` (loopback only) and serve it on the current Tokio
/// runtime, for as long as the process runs. `spare`: ports after the
/// given one to try when it is taken. Returns the page's address.
pub fn start(role: Role, address: &str, spare: u16) -> Result<SocketAddr> {
    let addresses = loopback_addresses(address)?;
    let mut taken: Option<SocketAddr> = None;
    for offset in 0..=spare {
        let mut bound = Vec::new();
        for address in &addresses {
            let mut address = *address;
            if address.port() != 0 {
                let Some(port) = address.port().checked_add(offset) else {
                    continue;
                };
                address.set_port(port);
            }
            match bind(address) {
                Ok(listener) => bound.push(listener),
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                    taken.get_or_insert(address);
                }
                // `localhost` may name ::1 on a computer without IPv6.
                Err(_) if addresses.len() > 1 => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("Prometheus metrics: cannot listen on {address}")
                    });
                }
            }
        }
        if bound.is_empty() {
            continue;
        }
        let mut first = None;
        for listener in bound {
            let local = listener.local_addr()?;
            // Checked again on the socket itself.
            ensure!(local.ip().is_loopback(), refuse(&local.to_string()));
            first.get_or_insert(local);
            tokio::spawn(serve(role, tokio::net::TcpListener::from_std(listener)?));
        }
        if role == Role::Host {
            host::mark_started();
        }
        return first.context("no address");
    }
    match taken {
        Some(taken) => Err(anyhow::Error::new(PortTaken(taken.port())).context(format!(
            "Prometheus metrics: port {} on this computer is already used by another program. \
             Choose another port, for example 127.0.0.1:{}.",
            taken.port(),
            taken.port().wrapping_add(100)
        ))),
        None => bail!("Prometheus metrics: cannot listen on {address}"),
    }
}

/// [`start`] as the host, client and relay do it: nothing when `address`
/// is `None`; otherwise the page's address is printed and logged, or the
/// reason it could not start is logged once. Never fails the caller.
/// `status`: the host's identity directory, where the app reads how it
/// went ([`Status`]); a host started without metrics removes it.
pub fn start_logged(
    role: Role,
    address: Option<&str>,
    spare: u16,
    status: Option<&Path>,
) -> Option<SocketAddr> {
    let Some(address) = address else {
        if let Some(directory) = status {
            let _ = std::fs::remove_file(status_file(directory));
        }
        return None;
    };
    let result = start(role, address, spare).map_err(|error| {
        let taken = error.downcast_ref::<PortTaken>().map(|taken| taken.0);
        (format!("{error:#}"), taken)
    });
    match &result {
        Ok(local) => {
            let url = page(&local.to_string());
            tracing::info!(%url, "Prometheus metrics for this computer");
            println!("PROMETHEUS ADDRESS {url}");
        }
        Err((error, _)) => tracing::warn!(%error, "Prometheus metrics are not available"),
    }
    if let Some(directory) = status {
        let status = Status {
            url: result.as_ref().ok().map(|a| page(&a.to_string())),
            error: result.as_ref().err().map(|(text, _)| text.clone()),
            port_taken: result.as_ref().err().and_then(|(_, port)| *port),
        };
        if let Err(error) = write_status(directory, &status) {
            tracing::debug!(error = format!("{error:#}"), "Prometheus status not saved");
        }
    }
    result.ok()
}

/// How the host's metrics page started, for the app (`prometheus.json` in
/// the host's identity directory).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Status {
    pub url: Option<String>,
    pub error: Option<String>,
    /// The error was this port being taken by another program: the app
    /// offers another (older hosts leave it out).
    #[serde(default)]
    pub port_taken: Option<u16>,
}

/// [`start`] failed because every port it tried was taken; the first.
#[derive(Debug)]
struct PortTaken(u16);
impl std::fmt::Display for PortTaken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "port {} is in use", self.0)
    }
}
impl std::error::Error for PortTaken {}

fn status_file(directory: &Path) -> PathBuf {
    directory.join("prometheus.json")
}

fn write_status(directory: &Path, status: &Status) -> Result<()> {
    let path = status_file(directory);
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(status)?)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

/// The last host start's [`Status`], if it served metrics or tried to.
pub fn read_status(directory: &Path) -> Option<Status> {
    let data = std::fs::read(status_file(directory)).ok()?;
    serde_json::from_slice(&data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(
        addresses: &[&str],
    ) -> impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>> + use<> {
        let addresses: Vec<SocketAddr> = addresses.iter().map(|a| a.parse().unwrap()).collect();
        move |_, port| {
            Ok(addresses
                .into_iter()
                .map(|mut a| {
                    a.set_port(port);
                    a
                })
                .collect())
        }
    }

    #[test]
    fn only_loopback_addresses_are_accepted() {
        for good in [
            "127.0.0.1:14480",
            "[::1]:14480",
            "127.8.9.10:1",
            "127.0.0.1:0",
        ] {
            assert!(loopback_addresses(good).is_ok(), "{good}");
        }
        for bad in [
            "0.0.0.0:14480",
            "[::]:14480",
            "192.168.1.20:14480",
            "10.0.0.1:14480",
            "[fe80::1]:14480",
            "127.0.0.1",
            "localhost",
            "",
            "127.0.0.1:99999",
            "[::1:14480",
        ] {
            let error = loopback_addresses(bad).unwrap_err().to_string();
            assert!(error.contains("this computer only"), "{bad}: {error}");
        }
        // A name counts only when every address it resolves to is loopback.
        let ok = loopback_addresses_with("localhost:14480", resolved(&["127.0.0.1:0", "[::1]:0"]))
            .unwrap();
        assert_eq!(ok.len(), 2);
        assert!(ok.iter().all(|a| a.port() == 14480));
        for answer in [
            &["127.0.0.1:0", "192.168.1.5:0"][..],
            &["93.184.215.14:0"],
            &[],
        ] {
            assert!(loopback_addresses_with("metrics.example:14480", resolved(answer)).is_err());
        }
        assert!(
            loopback_addresses_with("nowhere:14480", |_, _| Err(std::io::Error::other("nx")))
                .is_err()
        );
    }

    #[test]
    fn the_setting_is_on_off_or_a_loopback_address() {
        use serde_json::json;
        assert_eq!(setting(&json!(null)).unwrap(), None);
        assert_eq!(setting(&json!(false)).unwrap(), None);
        assert_eq!(setting(&json!("off")).unwrap(), None);
        assert_eq!(
            setting(&json!(true)).unwrap().as_deref(),
            Some(HOST_ADDRESS)
        );
        assert_eq!(
            setting(&json!("on")).unwrap().as_deref(),
            Some(HOST_ADDRESS)
        );
        assert_eq!(
            setting(&json!("[::1]:9999")).unwrap().as_deref(),
            Some("[::1]:9999")
        );
        assert!(setting(&json!("0.0.0.0:14480")).is_err());
        assert!(setting(&json!("192.168.0.2:14480")).is_err());
        assert!(setting(&json!(14480)).is_err());
    }

    #[test]
    fn requests_must_name_this_computer() {
        for good in [
            "localhost",
            "LOCALHOST:14480",
            "127.0.0.1",
            "127.0.0.1:14480",
            "[::1]",
            "[::1]:14480",
        ] {
            assert!(loopback_host(good), "{good}");
        }
        for bad in [
            "",
            "evil.example",
            "evil.example:14480",
            "localhost.evil.example",
            "foo.localhost",
            "192.168.1.2:14480",
            "0.0.0.0:14480",
            "[::]:14480",
            "[::1]x",
            "localhost:x",
            "127.0.0.1:14480:1",
        ] {
            assert!(!loopback_host(bad), "{bad}");
        }
        let request = |head: &str| respond(Role::Relay, head.as_bytes()).0;
        assert_eq!(
            request("GET /metrics HTTP/1.1\r\nHost: 127.0.0.1:14481\r\n\r\n"),
            "200 OK"
        );
        assert_eq!(
            request("GET /metrics HTTP/1.1\r\nHost: rebound.example:14481\r\n\r\n"),
            "403 Forbidden"
        );
        assert_eq!(request("GET /metrics HTTP/1.0\r\n\r\n"), "403 Forbidden");
        assert_eq!(
            request("POST /metrics HTTP/1.1\r\nhost: localhost\r\n\r\n"),
            "405 Method Not Allowed"
        );
        assert_eq!(
            request("GET /secrets HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            "404 Not Found"
        );
        assert_eq!(
            request("HEAD /metrics?x=1 HTTP/1.1\r\nHost: [::1]:14481\r\n\r\n"),
            "200 OK"
        );
    }

    #[test]
    fn exposition_format() {
        let mut out = Writer(String::new());
        let counters = Labeled::new("reason", ["a", "b\"c", "other"]);
        counters.add("a");
        counters.add("a");
        counters.add("nonsense");
        out.labeled("t_total", "Help.", &counters);
        let histogram = Histogram::new();
        histogram.observe_us(500);
        histogram.observe_us(20_000);
        histogram.observe_us(2_000_000);
        out.histogram("t_seconds", "Latency.", &histogram);
        out.single("t_gauge", "gauge", "A gauge.", 0.25);
        let golden = "\
# HELP t_total Help.
# TYPE t_total counter
t_total{reason=\"a\"} 2
t_total{reason=\"b\\\"c\"} 0
t_total{reason=\"other\"} 1
# HELP t_seconds Latency.
# TYPE t_seconds histogram
t_seconds_bucket{le=\"0.001\"} 1
t_seconds_bucket{le=\"0.0025\"} 1
t_seconds_bucket{le=\"0.005\"} 1
t_seconds_bucket{le=\"0.0075\"} 1
t_seconds_bucket{le=\"0.01\"} 1
t_seconds_bucket{le=\"0.016\"} 1
t_seconds_bucket{le=\"0.025\"} 2
t_seconds_bucket{le=\"0.033\"} 2
t_seconds_bucket{le=\"0.05\"} 2
t_seconds_bucket{le=\"0.1\"} 2
t_seconds_bucket{le=\"0.25\"} 2
t_seconds_bucket{le=\"1\"} 2
t_seconds_bucket{le=\"+Inf\"} 3
t_seconds_sum 2.0205
t_seconds_count 3
# HELP t_gauge A gauge.
# TYPE t_gauge gauge
t_gauge 0.25
";
        assert_eq!(out.0, golden);
    }

    /// Every family is declared once, HELP and TYPE before its samples,
    /// names follow the conventions, and labels hold only fixed values.
    #[test]
    fn every_page_is_well_formed() {
        for role in [Role::Host, Role::Client, Role::Relay] {
            let page = render(role);
            let mut declared = std::collections::BTreeSet::new();
            let mut current = String::new();
            for line in page.lines() {
                if let Some(rest) = line.strip_prefix("# TYPE ") {
                    let (name, kind) = rest.split_once(' ').unwrap();
                    assert!(declared.insert(name.to_owned()), "{name} twice");
                    assert!(name.starts_with("teleport_"), "{name}");
                    match kind {
                        "counter" => assert!(name.ends_with("_total"), "{name}"),
                        "histogram" => assert!(name.ends_with("_seconds"), "{name}"),
                        "gauge" => assert!(!name.ends_with("_total"), "{name}"),
                        other => panic!("{other}"),
                    }
                    current = name.to_owned();
                } else if !line.starts_with('#') {
                    assert!(line.starts_with(&current), "{line} outside {current}");
                    let value = line.rsplit_once(' ').unwrap().1;
                    assert!(value.parse::<f64>().is_ok(), "{line}");
                }
            }
            assert!(page.contains(&format!(
                "teleport_build_info{{version=\"{}\",platform=\"{}\",role=\"{}\"}} 1",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                role.name()
            )));
        }
    }

    /// `--prometheus` takes its address only after `=`: a desktop after
    /// it stays the desktop.
    #[test]
    fn the_flag_does_not_swallow_the_desktop() {
        use clap::Parser;
        #[derive(Parser)]
        struct Client {
            address: String,
            #[command(flatten)]
            prometheus: ClientOption,
        }
        let parsed = Client::parse_from(["client", "--prometheus", "home"]);
        assert_eq!(
            (
                parsed.address.as_str(),
                parsed.prometheus.prometheus.as_deref()
            ),
            ("home", Some(CLIENT_ADDRESS))
        );
        let parsed = Client::parse_from(["client", "--prometheus=[::1]:9000", "home"]);
        assert_eq!(parsed.prometheus.prometheus.as_deref(), Some("[::1]:9000"));
        let parsed = Client::parse_from(["client", "home"]);
        assert_eq!(parsed.prometheus.prometheus, None);
    }

    #[test]
    fn end_reasons_are_reduced_to_labels() {
        assert_eq!(
            host::end_label("connection closed: timed out"),
            "disconnected"
        );
        assert_eq!(
            host::end_label("relay connection closed: reset by 10.0.0.2"),
            "disconnected"
        );
        assert_eq!(host::end_label("disconnected by the host"), "by_host");
        assert_eq!(
            host::end_label("replaced by a new connection with the same credential"),
            "replaced"
        );
        assert_eq!(host::end_label("permission denied for alice"), "other");
        use crate::connection::Ended;
        assert_eq!(client::end_label(&Ended::Dropped), "dropped");
        assert_eq!(client::end_label(&Ended::Settings("x".into())), "settings");
    }

    async fn get(address: SocketAddr, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        // The server closes the connection after its answer.
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn a_scrape_over_a_socket() {
        let address = start(Role::Host, "127.0.0.1:0", 0).unwrap();
        assert!(address.ip().is_loopback() && address.port() != 0);
        host::frame_encoded(1000, true, Some(4000));
        let answer = get(
            address,
            &format!("GET /metrics HTTP/1.1\r\nHost: {address}\r\nAccept: */*\r\n\r\n"),
        )
        .await;
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Content-Type: text/plain; version=0.0.4"));
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        for family in [
            "teleport_build_info",
            "teleport_host_uptime_seconds",
            "teleport_host_sessions_active",
            "teleport_host_sessions_total",
            "teleport_host_session_ends_total",
            "teleport_host_guests_waiting",
            "teleport_host_guests_connected",
            "teleport_host_frames_encoded_total",
            "teleport_host_encoded_bytes_total",
            "teleport_host_keyframes_total",
            "teleport_host_encode_duration_seconds",
            "teleport_host_encode_errors_total",
            "teleport_host_capture_errors_total",
            "teleport_host_video_groups_dropped_total",
            "teleport_host_privacy_mode",
        ] {
            assert!(body.contains(&format!("# TYPE {family} ")), "{family}");
        }
        // Other tests may encode frames too; this one's are there.
        let frames: u64 = body
            .lines()
            .find_map(|l| l.strip_prefix("teleport_host_frames_encoded_total "))
            .unwrap()
            .parse()
            .unwrap();
        assert!(frames >= 1);
        // A page that rebinds its name to 127.0.0.1 is refused.
        let refused = get(
            address,
            "GET /metrics HTTP/1.1\r\nHost: attacker.example\r\n\r\n",
        )
        .await;
        assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
        let head = get(address, "HEAD /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(head.starts_with("HTTP/1.1 200") && head.ends_with("\r\n\r\n"));
    }

    #[tokio::test]
    async fn a_taken_port_is_reported_or_skipped() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let address = format!("127.0.0.1:{port}");
        let error = start(Role::Host, &address, 0).unwrap_err().to_string();
        assert!(error.contains("already used by another program"), "{error}");
        // The client moves on to a free port after it (the next may be
        // someone else's too: ten are tried).
        match start(Role::Client, &address, CLIENT_SPARE) {
            Ok(other) => assert!(other.port() > port && other.port() <= port + CLIENT_SPARE),
            Err(error) => assert!(error.to_string().contains("already used")),
        }
        // Logged and reported, never an error for the caller.
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            start_logged(Role::Host, Some(&address), 0, Some(directory.path())),
            None
        );
        let status = read_status(directory.path()).unwrap();
        assert!(status.url.is_none() && status.error.unwrap().contains("already used"));
        // Typed, for the app's "Use port N".
        assert_eq!(status.port_taken, Some(port));
        assert!(start_logged(Role::Host, Some("0.0.0.0:14480"), 0, None).is_none());
        // Off removes the old status.
        start_logged(Role::Host, None, 0, Some(directory.path()));
        assert_eq!(read_status(directory.path()), None);
    }
}
