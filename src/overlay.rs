//! On-screen warnings when the network, the decoder or the host degrades,
//! and the F8 metrics graph (parsec-comparison G22). Both read the same
//! once-a-second session data as the stats overlay.
use crate::protocol::SteppedDown;
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

/// How long a warning stays on screen.
const SHOWN_FOR: Duration = Duration::from_secs(6);
/// The same warning again only after this long.
const COOLDOWN: Duration = Duration::from_secs(30);
/// At most one new warning this often, so a bad second cannot fill the screen.
const SPACING: Duration = Duration::from_secs(2);
/// Warnings on screen at once.
const VISIBLE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    NetworkLoss,
    NetworkDelay,
    StepDown,
    DecoderBacklog,
    DecoderSlow,
    DecoderFallback,
    EncoderOverload,
    SoftwareEncoder,
    CaptureStall,
}

/// One second of session health, as deltas where noted.
#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// The stream's frame rate (0 until known).
    pub stream_fps: u32,
    /// MoQ groups skipped or abandoned during this second.
    pub skipped_groups: u64,
    /// Decoder resets during this second (backlog or decode errors).
    pub decoder_recoveries: u64,
    /// Queueing delay of video arrivals the client last reported to the
    /// host (`NetworkFeedback`), when it sends them.
    pub queue_delay_ms: Option<u32>,
    pub stepped_down: Option<SteppedDown>,
    /// Receive→ready of the latest decoded frame, µs.
    pub decode_us: u64,
    /// The client replaced its hardware decoder with software this session.
    pub software_decoder_fallback: bool,
    /// The host's encode time for its latest frame (telemetry), µs.
    pub host_encode_us: u64,
    /// The host encodes with x264/x265 rather than a GPU.
    pub host_software_encoder: bool,
    /// Longest gap between frames arriving this second, ms.
    pub stall_ms: u64,
    /// How much longer than the session's fastest the frame ending that gap
    /// took from capture to arrival, ms; `None` without host frame timing.
    /// Late: the network held it. On time: the host captured nothing.
    pub stall_late_ms: Option<u64>,
}

/// Arrival gaps from this long count as a stall (static desktops still
/// send a frame every 250 ms).
const STALL_MS: u64 = 500;

/// Raised warnings with hysteresis and rate limits.
pub struct Warnings {
    enabled: bool,
    /// Consecutive seconds each weak condition has held.
    streaks: BTreeMap<Kind, u32>,
    raised_at: BTreeMap<Kind, Instant>,
    last_raised: Option<Instant>,
    shown: VecDeque<(Instant, String)>,
    stepped_down: Option<SteppedDown>,
    fallback: bool,
    /// The previous second showed network trouble.
    network_trouble: bool,
}

/// A condition's strength this second: a strong one raises at once, a weak
/// one only after two seconds in a row.
#[derive(PartialEq)]
enum Level {
    Clear,
    Weak,
    Strong,
}

impl Warnings {
    /// Show warnings on screen or only log them (the Stream settings
    /// panel); clears those shown.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.shown.clear();
        }
    }

    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            streaks: BTreeMap::new(),
            raised_at: BTreeMap::new(),
            last_raised: None,
            shown: VecDeque::new(),
            stepped_down: None,
            fallback: false,
            network_trouble: false,
        }
    }

    /// Takes one second's sample; returns the warnings raised now, which are
    /// also shown on screen for a few seconds unless disabled.
    pub fn observe(&mut self, sample: &Sample, now: Instant) -> Vec<String> {
        let interval_us = 1_000_000 / u64::from(sample.stream_fps.max(1));
        // A stream adjustment can also come from decoder backlog or a
        // shared bitrate cap. Only transport feedback indicates link trouble.
        let trouble = sample.skipped_groups > 0 || sample.queue_delay_ms.unwrap_or(0) >= 50;
        // No video for a while: the host stopped capturing only if the
        // frame that ended the gap came through as fast as usual.
        let stalled = sample.stall_ms >= STALL_MS;
        let capture_stall = stalled
            && !trouble
            && !self.network_trouble
            && sample.decoder_recoveries == 0
            && sample.stall_late_ms.is_some_and(|late| late < 100);
        let outage = stalled && !capture_stall;
        let network = trouble || self.network_trouble || outage;
        self.network_trouble = trouble;
        let mut conditions = vec![
            (
                Kind::NetworkLoss,
                match (sample.skipped_groups, sample.decoder_recoveries) {
                    _ if outage => Level::Strong,
                    (0, 0) => Level::Clear,
                    (0, _) if network => Level::Strong,
                    (0, _) => Level::Clear,
                    (1, _) => Level::Weak,
                    _ => Level::Strong,
                },
                if outage {
                    format!("Network: video stalled for {} ms", sample.stall_ms)
                } else {
                    "Network: video lost, expect stutter".to_owned()
                },
            ),
            (
                Kind::NetworkDelay,
                match sample.queue_delay_ms.unwrap_or(0) {
                    0..50 => Level::Clear,
                    50..100 => Level::Weak,
                    _ => Level::Strong,
                },
                format!(
                    "Network: delay rising ({} ms queued)",
                    sample.queue_delay_ms.unwrap_or(0)
                ),
            ),
            (
                Kind::DecoderBacklog,
                if sample.decoder_recoveries > 0 && !network {
                    Level::Strong
                } else {
                    Level::Clear
                },
                "Decoder fell behind and skipped ahead".to_owned(),
            ),
            (
                Kind::DecoderSlow,
                if sample.stream_fps > 0 && sample.decode_us > interval_us {
                    Level::Weak
                } else {
                    Level::Clear
                },
                format!(
                    "Decoding takes {:.0} ms per frame, over the {} fps budget",
                    sample.decode_us as f64 / 1000.0,
                    sample.stream_fps
                ),
            ),
            (
                Kind::EncoderOverload,
                if sample.stream_fps > 0 && sample.host_encode_us * 10 > interval_us * 9 {
                    Level::Weak
                } else {
                    Level::Clear
                },
                format!(
                    "Host encoder overloaded ({:.0} ms per frame at {} fps)",
                    sample.host_encode_us as f64 / 1000.0,
                    sample.stream_fps
                ),
            ),
            (
                Kind::SoftwareEncoder,
                if sample.host_software_encoder {
                    Level::Strong
                } else {
                    Level::Clear
                },
                "Host is encoding in software: higher latency".to_owned(),
            ),
            (
                Kind::CaptureStall,
                if capture_stall {
                    Level::Strong
                } else {
                    Level::Clear
                },
                format!("Host capture stalled for {} ms", sample.stall_ms),
            ),
        ];
        // Changes rather than states: a step-down, or the decoder fallback.
        if sample.stepped_down != self.stepped_down {
            if let Some(step) = sample.stepped_down {
                conditions.push((
                    Kind::StepDown,
                    Level::Strong,
                    format!(
                        "Stream adjusted (target {:.1} Mbps)",
                        f64::from(step.kbps) / 1000.0
                    ),
                ));
            }
            self.stepped_down = sample.stepped_down;
        }
        if sample.software_decoder_fallback && !self.fallback {
            self.fallback = true;
            conditions.push((
                Kind::DecoderFallback,
                Level::Strong,
                "Hardware decoder failed: decoding in software".to_owned(),
            ));
        }
        let mut raised = Vec::new();
        for (kind, level, text) in conditions {
            let streak = self.streaks.entry(kind).or_default();
            *streak = if level == Level::Clear {
                0
            } else {
                *streak + 1
            };
            let due = level == Level::Strong || *streak >= 2;
            if !due {
                continue;
            }
            if self
                .raised_at
                .get(&kind)
                .is_some_and(|at| now.saturating_duration_since(*at) < COOLDOWN)
                || self
                    .last_raised
                    .is_some_and(|at| now.saturating_duration_since(at) < SPACING)
            {
                continue;
            }
            self.raised_at.insert(kind, now);
            self.last_raised = Some(now);
            if self.enabled {
                self.shown.push_back((now, text.clone()));
            }
            raised.push(text);
        }
        raised
    }

    /// Warnings to draw now, oldest first.
    pub fn visible(&mut self, now: Instant) -> Vec<&str> {
        while self
            .shown
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= SHOWN_FOR)
        {
            self.shown.pop_front();
        }
        while self.shown.len() > VISIBLE {
            self.shown.pop_front();
        }
        self.shown.iter().map(|(_, text)| text.as_str()).collect()
    }
}

/// Encoder names (`ffmpeg:<name>`) that run on the CPU.
pub fn software_encoder(name: &str) -> bool {
    ["libx264", "libx265", "libsvtav1", "x264enc", "x265enc"]
        .iter()
        .any(|software| name.contains(software))
}

/// Samples kept per graph series (four seconds at 60 fps).
const GRAPH_POINTS: usize = 240;

/// Rolling series for the F8 graph: frame time and capture→present latency
/// per presented frame, and video bitrate per quarter second.
#[derive(Default)]
pub struct Graph {
    pub frame_ms: VecDeque<f32>,
    pub latency_ms: VecDeque<f32>,
    pub mbps: VecDeque<f32>,
}

impl Graph {
    fn push(series: &mut VecDeque<f32>, value: f32) {
        series.push_back(value);
        while series.len() > GRAPH_POINTS {
            series.pop_front();
        }
    }

    pub fn frame(&mut self, frame_ms: f32, latency_ms: Option<f32>) {
        Self::push(&mut self.frame_ms, frame_ms);
        if let Some(latency) = latency_ms {
            Self::push(&mut self.latency_ms, latency);
        }
    }

    pub fn bitrate(&mut self, mbps: f32) {
        Self::push(&mut self.mbps, mbps);
    }

    /// Points of `series` scaled into `rect` (x left to right, newest at
    /// the right edge; y from 0 at the bottom to `max` at the top), and the
    /// scale's top value. `floor` keeps a quiet series from filling the box.
    pub fn points(
        series: &VecDeque<f32>,
        rect: sdl2::rect::Rect,
        floor: f32,
    ) -> (Vec<sdl2::rect::Point>, f32) {
        let max = series.iter().copied().fold(floor, f32::max);
        let step = rect.width() as f32 / GRAPH_POINTS as f32;
        let start = GRAPH_POINTS - series.len();
        let points = series
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let x = rect.x() as f32 + (start + index) as f32 * step;
                let y = rect.bottom() as f32
                    - 1.0
                    - (value.max(0.0) / max) * (rect.height() as f32 - 2.0);
                sdl2::rect::Point::new(x as i32, y as i32)
            })
            .collect();
        (points, max)
    }
}

/// Shared sessions (docs/guests.md): guests asking to join, for an owner
/// to answer with Ctrl+Alt+Y / Ctrl+Alt+N, and what changed about this
/// session's access (permissions, keyboard/mouse control), over the video.
#[derive(Default)]
pub struct GuestPanel {
    /// `(id, name, deadline)`, oldest first.
    requests: Vec<(u64, String, Instant)>,
    notice: Option<(String, Instant)>,
}

impl GuestPanel {
    pub fn request(&mut self, id: u64, name: &str, timeout_s: u32, now: Instant) {
        self.requests.retain(|(other, _, _)| *other != id);
        self.requests.push((
            id,
            name.chars().take(64).collect(),
            now + Duration::from_secs(timeout_s.into()),
        ));
    }

    /// Answered (here or elsewhere) or timed out on the host.
    pub fn closed(&mut self, id: u64) {
        self.requests.retain(|(other, _, _)| *other != id);
    }

    /// The request Ctrl+Alt+Y / Ctrl+Alt+N answers: the oldest.
    pub fn first(&mut self, now: Instant) -> Option<u64> {
        self.requests.retain(|(_, _, deadline)| *deadline > now);
        self.requests.first().map(|(id, _, _)| *id)
    }

    /// Show `text` for a few seconds.
    pub fn notice(&mut self, text: impl Into<String>, now: Instant) {
        self.notice = Some((text.into(), now + SHOWN_FOR));
    }

    /// What `next` changed for the user, compared with `previous`.
    pub fn access_changed(
        &mut self,
        previous: Option<&crate::protocol::SessionAccess>,
        next: &crate::protocol::SessionAccess,
        now: Instant,
    ) {
        use crate::protocol::ControlHolder;
        let Some(previous) = previous else {
            return;
        };
        if previous.permissions != next.permissions || previous.role != next.role {
            self.notice(
                format!(
                    "The host changed what you may do: {}",
                    next.permissions.label()
                ),
                now,
            );
        } else if previous.control == ControlHolder::You && next.control != ControlHolder::You {
            self.notice(
                format!(
                    "Keyboard and mouse control taken by {}",
                    next.control.label()
                ),
                now,
            );
        }
    }

    /// The lines to draw now (nothing when there is nothing to show).
    pub fn lines(&mut self, now: Instant) -> Vec<String> {
        self.requests.retain(|(_, _, deadline)| *deadline > now);
        if self.notice.as_ref().is_some_and(|(_, until)| *until <= now) {
            self.notice = None;
        }
        let mut lines: Vec<String> = self
            .requests
            .iter()
            .take(2)
            .map(|(_, name, deadline)| {
                format!(
                    "Guest \u{201c}{name}\u{201d} asks to join \u{2014} Ctrl+Alt+Y allow, Ctrl+Alt+N deny ({} s)",
                    deadline.saturating_duration_since(now).as_secs()
                )
            })
            .collect();
        if self.requests.len() > 2 {
            lines.push(format!("{} more waiting", self.requests.len() - 2));
        }
        if let Some((text, _)) = &self.notice {
            lines.push(text.clone());
        }
        lines
    }
}

use sdl2::rect::Rect;

/// F8 line height, and the panel's padding (title margin and bottom).
pub const STATS_LINE: u32 = 24;
pub const STATS_PADDING: u32 = 28;
/// Overlay row height of the warnings, guest and toast panels.
pub const PANEL_LINE: u32 = 26;

/// Lines on F8's first page (the rest are on the second): what a stream
/// looks like now. Matched by label prefix; end-to-end stage lines start
/// with two spaces.
const SUMMARY: &[&str] = &[
    "Capture to present",
    "  ",
    "Video  ",
    "Stream ",
    "Quality adjustment",
    "Path ",
    "Control round trip",
    "Presented ",
    "Video payload",
    "Frame pacing",
    "Local display",
    "Display refreshes",
    "HDR display headroom",
];

/// F8 pages: 1 summary (with the graph), 2 session, 3 pipeline; title first. `lines`
/// is the full list, its title first.
pub fn stats_page(lines: &[String], page: u8, captured: bool) -> Vec<String> {
    let summary = |line: &String| SUMMARY.iter().any(|prefix| line.starts_with(prefix));
    let key = if captured { "Stats" } else { "F8" };
    let next = if page < STATS_PAGES { "more" } else { "hide" };
    let title = format!(
        "STATS FOR NERDS  {page}/{STATS_PAGES}{:>44}",
        format!("{key}: {next}")
    );
    // Details: the session (page 2), then the video pipeline (page 3).
    let mut pipeline = false;
    std::iter::once(title)
        .chain(
            lines
                .iter()
                .skip(1)
                .filter(|line| {
                    pipeline |= line.starts_with(PIPELINE_START);
                    match page {
                        1 => summary(line),
                        2 => !summary(line) && !pipeline,
                        _ => !summary(line) && pipeline,
                    }
                })
                .cloned(),
        )
        .collect()
}

/// F8 pages before it hides again.
pub const STATS_PAGES: u8 = 3;
/// The first line of the third page (encoder, decoder and timings).
const PIPELINE_START: &str = "Host encoder";

/// Where the session overlays go (window logical coordinates).
#[derive(Debug, Default, PartialEq)]
pub struct Layout {
    pub toast: Option<Rect>,
    pub guests: Option<Rect>,
    pub stats: Option<Rect>,
    /// F8 has room for its graph.
    pub stats_graph: bool,
    /// Lines of the F8 page that fit (title included).
    pub stats_lines: usize,
    pub warnings: Option<Rect>,
}

/// What to place: line counts, zero when the overlay is hidden.
pub struct Overlays {
    pub toast: bool,
    pub guest_lines: usize,
    pub stats_lines: usize,
    /// Extra F8 height (the graph on the first page).
    pub stats_extra: u32,
    /// The F8 slot shows the wider Stream settings panel.
    pub wide_stats: bool,
    pub warning_lines: usize,
}

/// Lays out the overlays so none covers another: an optional notice toast
/// at the top centre (toolbar hidden), the guest panel top right with F8
/// below it, warnings top left, or bottom left when F8 would hit them. F8
/// is cut to the lines that fit the window.
pub fn layout(window: (u32, u32), video: Rect, inset: u32, overlays: &Overlays) -> Layout {
    let width = window.0;
    let mut layout = Layout::default();
    let mut top = video.y().max(inset as i32) + 12;
    if overlays.toast {
        let toast_width = 720.min(width.saturating_sub(24)).max(1);
        let toast = Rect::new(
            (width.saturating_sub(toast_width) / 2) as i32,
            inset as i32 + 12,
            toast_width,
            PANEL_LINE + 8,
        );
        top = top.max(toast.bottom() + 8);
        layout.toast = Some(toast);
    }
    // Priority: guest prompts, then warnings; F8 (asked for) gives way.
    let mut right_top = top;
    if overlays.guest_lines > 0 {
        let guest_width = 640.min(width.saturating_sub(24)).max(1);
        let guests = Rect::new(
            (video.x() + video.width() as i32 - guest_width as i32 - 12).max(0),
            top,
            guest_width,
            overlays.guest_lines as u32 * PANEL_LINE + 8,
        );
        right_top = guests.bottom() + 12;
        layout.guests = Some(guests);
    }
    if overlays.warning_lines > 0 {
        let warning_width = 460.min(width.saturating_sub(24)).max(1);
        let height = overlays.warning_lines as u32 * PANEL_LINE + 8;
        let mut warnings = Rect::new(video.x() + 12, top, warning_width, height);
        if let Some(guests) = layout.guests
            && guests.has_intersection(warnings)
        {
            warnings.set_y(guests.bottom() + 12);
        }
        layout.warnings = Some(warnings);
    }
    if overlays.stats_lines > 0 {
        let panel_width = if overlays.wide_stats { 720 } else { 520 }
            .min(width.saturating_sub(24))
            .max(1);
        let x = width as i32 - panel_width as i32 - 12;
        if let Some(warnings) = layout.warnings
            && warnings.right() > x
        {
            right_top = right_top.max(warnings.bottom() + 12);
        }
        let available = (window.1 as i32 - right_top - 12).max(0) as u32;
        // Without room for the graph and a line, the graph goes.
        layout.stats_graph = available >= STATS_PADDING + STATS_LINE + overlays.stats_extra;
        let extra = if layout.stats_graph {
            overlays.stats_extra
        } else {
            0
        };
        let wanted = overlays.stats_lines as u32 * STATS_LINE + STATS_PADDING + extra;
        let height = wanted.min(available.max(STATS_PADDING + STATS_LINE));
        layout.stats_lines = (height.saturating_sub(STATS_PADDING + extra) / STATS_LINE)
            .clamp(1, overlays.stats_lines as u32) as usize;
        layout.stats = Some(Rect::new(x, right_top, panel_width, height));
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_stats() -> Vec<String> {
        // The client's full F8 list (labels only), as built once a second.
        [
            "STATS FOR NERDS",
            "Capture to present    1 / 2 ms",
            "  capture→encode      1 / 2 ms",
            "  encode→send         1 / 2 ms",
            "  network             1 / 2 ms",
            "  receive→decode      1 / 2 ms",
            "  decode→present      1 / 2 ms",
            "Video                 1 x 1",
            "Codec                 H.264",
            "Encoder preset        x",
            "Relative mouse        x",
            "Scrolling             x",
            "Keys                  x",
            "Audio                 x",
            "Microphone            x",
            "Presented             60 fps",
            "Stream                x",
            "Quality adjustment     x",
            "Local display         x",
            "Window                x",
            "Layers (last frame)   x",
            "Frame pacing          x",
            "Video payload (main)  x",
            "Request / accepted cap x",
            "Path                  x",
            "Access                x",
            "Control round trip    x",
            "Host encoder          x",
            "Client decoder        x",
            "Renderer              x",
            "Graphics device       x",
            "Pixel path            x",
            "Encoder target        x",
            "Host encode           x",
            "Receive to ready      x",
            "Compressed queue      x",
            "Parse/decode/download x",
            "Convert / copy        x",
            "Decoded frame wait    x",
            "Decoder queue         x",
            "Received / decoded    x",
            "Skipped groups        x",
            "Unmatched timestamps  x",
            "Decoder recoveries    x",
            "Decode includes scheduling/download, not pure GPU time.",
            "RTT includes control scheduling, not just network transit.",
            "Present = buffer swap; scanout and display lag unmeasured.",
            "Display refreshes at 30 Hz, below the 60 fps stream",
            "HDR display headroom  2.00 × SDR white",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn stats_pages_split_every_line_once_and_the_summary_fits_720p() {
        let lines = full_stats();
        let one = stats_page(&lines, 1, false);
        let two = stats_page(&lines, 2, true);
        let three = stats_page(&lines, 3, false);
        assert!(one[0].contains("1/3") && one[0].ends_with("F8: more"));
        assert!(two[0].contains("2/3") && two[0].ends_with("Stats: more"));
        assert!(three[0].contains("3/3") && three[0].ends_with("F8: hide"));
        assert_eq!(
            one.len() + two.len() + three.len() - 3,
            lines.len() - 1,
            "every line on exactly one page"
        );
        assert!(one.iter().any(|line| line.starts_with("Video  ")));
        assert!(one.iter().any(|line| line.starts_with("Video payload")));
        assert!(two.iter().any(|line| line.starts_with("Window ")));
        assert!(two.iter().any(|line| line.starts_with("Codec ")));
        assert!(three.iter().any(|line| line.starts_with("Host encoder")));
        assert!(
            three
                .iter()
                .any(|line| line.starts_with("Decoder recoveries"))
        );
        // Pages 2 and 3 fit a 720p window without the graph.
        for page in [&two, &three] {
            assert!(
                page.len() as u32 * STATS_LINE + STATS_PADDING <= 720 - 94 - 12,
                "{page:?}"
            );
        }
        // 1280x720 window, toolbar shown, graph on: every summary line fits.
        let layout = layout(
            (1280, 720),
            Rect::new(0, 82, 1280, 638),
            82,
            &Overlays {
                toast: false,
                guest_lines: 0,
                stats_lines: one.len(),
                stats_extra: 128,
                wide_stats: false,
                warning_lines: 0,
            },
        );
        assert_eq!(layout.stats_lines, one.len(), "{:?}", layout.stats);
        assert!(layout.stats.unwrap().bottom() <= 720);
    }

    #[test]
    fn overlays_never_cover_each_other() {
        for window in [(700, 400), (1000, 720), (1280, 720), (2560, 1440)] {
            let video = Rect::new(0, 82, window.0, window.1 - 82);
            let layout = layout(
                window,
                video,
                82,
                &Overlays {
                    toast: true,
                    guest_lines: 2,
                    stats_lines: 40,
                    stats_extra: 128,
                    wide_stats: false,
                    warning_lines: 2,
                },
            );
            let rects: Vec<_> = [layout.toast, layout.guests, layout.stats, layout.warnings]
                .into_iter()
                .flatten()
                .collect();
            assert_eq!(rects.len(), 4);
            for (index, a) in rects.iter().enumerate() {
                assert!(a.bottom() <= window.1 as i32, "{window:?} {a:?}");
                for b in &rects[index + 1..] {
                    assert!(!a.has_intersection(*b), "{window:?}: {a:?} {b:?}");
                }
            }
            // F8 is cut to what fits, never below one line.
            assert!((1..=40).contains(&layout.stats_lines), "{window:?}");
            assert_eq!(layout.stats_lines == 40, window.1 >= 1440, "{window:?}");
        }
    }

    fn quiet() -> Sample {
        Sample {
            stream_fps: 60,
            decode_us: 3_000,
            host_encode_us: 4_000,
            ..Sample::default()
        }
    }

    fn second(start: Instant, n: u64) -> Instant {
        start + Duration::from_secs(n)
    }

    #[test]
    fn a_healthy_session_raises_nothing() {
        let mut warnings = Warnings::new(true);
        let start = Instant::now();
        for n in 0..10 {
            assert!(warnings.observe(&quiet(), second(start, n)).is_empty());
        }
        assert!(warnings.visible(second(start, 10)).is_empty());
    }

    #[test]
    fn weak_conditions_need_two_seconds_and_strong_ones_raise_at_once() {
        let mut warnings = Warnings::new(true);
        let start = Instant::now();
        // One skipped group is weak: a single second of it is ignored.
        let lossy = Sample {
            skipped_groups: 1,
            ..quiet()
        };
        assert!(warnings.observe(&lossy, second(start, 0)).is_empty());
        assert!(warnings.observe(&quiet(), second(start, 1)).is_empty());
        assert!(warnings.observe(&lossy, second(start, 2)).is_empty());
        let raised = warnings.observe(&lossy, second(start, 3));
        assert_eq!(raised, ["Network: video lost, expect stutter"]);
        // A decoder reset is strong.
        let mut warnings = Warnings::new(true);
        let backlog = Sample {
            decoder_recoveries: 1,
            ..quiet()
        };
        assert_eq!(
            warnings.observe(&backlog, start),
            ["Decoder fell behind and skipped ahead"]
        );
    }

    #[test]
    fn every_trigger_has_its_threshold() {
        let start = Instant::now();
        let raise = |sample: Sample| {
            let mut warnings = Warnings::new(true);
            let mut raised = warnings.observe(&sample, start);
            raised.extend(warnings.observe(&sample, start + SPACING));
            raised
        };
        let delayed = |ms| Sample {
            queue_delay_ms: Some(ms),
            ..quiet()
        };
        assert!(raise(delayed(40)).is_empty());
        assert_eq!(raise(delayed(60)), ["Network: delay rising (60 ms queued)"]);
        // 60 fps leaves 16.7 ms per frame.
        let slow = Sample {
            decode_us: 17_000,
            ..quiet()
        };
        assert_eq!(
            raise(slow),
            ["Decoding takes 17 ms per frame, over the 60 fps budget"]
        );
        let busy = Sample {
            host_encode_us: 15_500,
            ..quiet()
        };
        assert_eq!(
            raise(busy),
            ["Host encoder overloaded (16 ms per frame at 60 fps)"]
        );
        let fine = Sample {
            host_encode_us: 14_000,
            ..quiet()
        };
        assert!(raise(fine).is_empty());
        let software = Sample {
            host_software_encoder: true,
            ..quiet()
        };
        assert_eq!(
            raise(software),
            ["Host is encoding in software: higher latency"]
        );
        // No video for 800 ms, and the next frame came through on time:
        // the host stopped capturing.
        let stalled = Sample {
            stall_ms: 800,
            stall_late_ms: Some(3),
            ..quiet()
        };
        assert_eq!(raise(stalled), ["Host capture stalled for 800 ms"]);
        // The same gap with the frame held up in transit, with lost groups,
        // or without host stamps to tell: the network's.
        let held = Sample {
            stall_ms: 800,
            stall_late_ms: Some(750),
            ..quiet()
        };
        assert_eq!(raise(held), ["Network: video stalled for 800 ms"]);
        let lost = Sample {
            stall_ms: 800,
            stall_late_ms: Some(3),
            skipped_groups: 3,
            ..quiet()
        };
        assert_eq!(raise(lost), ["Network: video stalled for 800 ms"]);
        let unknown = Sample {
            stall_ms: 800,
            ..quiet()
        };
        assert_eq!(raise(unknown), ["Network: video stalled for 800 ms"]);
        // A decoder reset after an outage, or a second after lost groups, is
        // the network's.
        let outage = Sample {
            stall_ms: 2_000,
            stall_late_ms: Some(3),
            decoder_recoveries: 1,
            ..quiet()
        };
        assert_eq!(raise(outage), ["Network: video stalled for 2000 ms"]);
        let mut warnings = Warnings::new(true);
        let lossy = Sample {
            skipped_groups: 1,
            ..quiet()
        };
        let reset = Sample {
            decoder_recoveries: 1,
            ..quiet()
        };
        assert!(warnings.observe(&lossy, start).is_empty());
        assert_eq!(
            warnings.observe(&reset, start + SPACING),
            ["Network: video lost, expect stutter"]
        );
    }

    #[test]
    fn decoder_pressure_and_quality_change_do_not_imply_network_loss() {
        let mut warnings = Warnings::new(true);
        let sample = Sample {
            decoder_recoveries: 1,
            stepped_down: Some(SteppedDown {
                width: 2428,
                fps: 100,
                kbps: 6126,
            }),
            ..quiet()
        };
        assert_eq!(
            warnings.observe(&sample, Instant::now()),
            ["Decoder fell behind and skipped ahead"]
        );
    }

    #[test]
    fn step_down_and_fallback_raise_once_per_change() {
        let mut warnings = Warnings::new(true);
        let start = Instant::now();
        let step = SteppedDown {
            width: 1920,
            fps: 60,
            kbps: 4_200,
        };
        let stepped = Sample {
            stepped_down: Some(step),
            ..quiet()
        };
        assert_eq!(
            warnings.observe(&stepped, start),
            ["Stream adjusted (target 4.2 Mbps)"]
        );
        // Staying stepped down is not news.
        assert!(warnings.observe(&stepped, second(start, 40)).is_empty());
        assert!(warnings.observe(&quiet(), second(start, 41)).is_empty());
        assert_eq!(warnings.observe(&stepped, second(start, 80)).len(), 1);
        let fallback = Sample {
            software_decoder_fallback: true,
            ..quiet()
        };
        assert_eq!(
            warnings.observe(&fallback, second(start, 90)),
            ["Hardware decoder failed: decoding in software"]
        );
        assert!(warnings.observe(&fallback, second(start, 200)).is_empty());
    }

    #[test]
    fn warnings_are_rate_limited_expire_and_can_be_disabled() {
        let start = Instant::now();
        let bad = Sample {
            queue_delay_ms: Some(150),
            skipped_groups: 5,
            host_software_encoder: true,
            ..quiet()
        };
        let mut warnings = Warnings::new(true);
        // Three strong conditions, one warning per SPACING.
        assert_eq!(warnings.observe(&bad, start).len(), 1);
        assert!(
            warnings
                .observe(&bad, start + Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(warnings.observe(&bad, start + SPACING).len(), 1);
        assert_eq!(warnings.observe(&bad, start + SPACING * 2).len(), 1);
        // All three are cooling down now.
        assert!(warnings.observe(&bad, start + SPACING * 3).is_empty());
        assert_eq!(warnings.visible(start + SPACING * 3).len(), VISIBLE);
        assert!(warnings.visible(start + SPACING * 2 + SHOWN_FOR).is_empty());
        assert_eq!(warnings.observe(&bad, start + COOLDOWN).len(), 1);
        // Disabled: still raised (for the log), never shown.
        let mut off = Warnings::new(false);
        assert_eq!(off.observe(&bad, start).len(), 1);
        assert!(off.visible(start).is_empty());
    }

    #[test]
    fn graph_keeps_a_window_and_scales_into_its_box() {
        let mut graph = Graph::default();
        for frame in 0..GRAPH_POINTS + 10 {
            graph.frame(16.0 + (frame % 2) as f32, Some(20.0));
        }
        assert_eq!(graph.frame_ms.len(), GRAPH_POINTS);
        let rect = sdl2::rect::Rect::new(10, 100, 240, 42);
        let (points, max) = Graph::points(&graph.frame_ms, rect, 10.0);
        assert_eq!(max, 17.0);
        assert!(points.iter().all(|point| rect.contains_point(*point)));
        assert_eq!(points.last().unwrap().x(), 10 + 239);
        // A quiet series stays low under its floor.
        let mut quiet = VecDeque::new();
        quiet.push_back(1.0);
        let (points, max) = Graph::points(&quiet, rect, 10.0);
        assert_eq!(max, 10.0);
        assert!(points[0].y() > rect.y() + 30);
        assert!(software_encoder("ffmpeg:libx264"));
        assert!(software_encoder("ffmpeg:libsvtav1"));
        assert!(!software_encoder("ffmpeg:h264_nvenc DMA-BUF zero-copy"));
    }

    #[test]
    fn guest_prompts_expire_and_access_changes_are_explained() {
        use crate::protocol::{ControlHolder, Permissions, Role, SessionAccess};
        let now = Instant::now();
        let mut panel = GuestPanel::default();
        assert!(panel.lines(now).is_empty() && panel.first(now).is_none());
        panel.request(7, "Alice", 30, now);
        panel.request(8, "Bob", 5, now);
        assert_eq!(panel.first(now), Some(7));
        let lines = panel.lines(now);
        assert!(
            lines[0].contains("Alice") && lines[0].contains("30 s"),
            "{lines:?}"
        );
        panel.closed(7);
        assert_eq!(panel.first(now), Some(8));
        // The host denies on timeout; the prompt goes with it.
        assert_eq!(panel.first(now + Duration::from_secs(6)), None);
        let owner = SessionAccess {
            role: Role::Owner,
            permissions: Permissions::ALL,
            control: ControlHolder::You,
            others: 1,
        };
        let guest = SessionAccess {
            role: Role::Guest,
            permissions: Permissions::GUEST_DEFAULT,
            control: ControlHolder::You,
            others: 1,
        };
        // The first access is no change.
        panel.access_changed(None, &guest, now);
        assert!(panel.lines(now).is_empty());
        let taken = SessionAccess {
            control: ControlHolder::Owner,
            ..guest
        };
        panel.access_changed(Some(&guest), &taken, now);
        assert_eq!(
            panel.lines(now),
            ["Keyboard and mouse control taken by the owner"]
        );
        let fewer = SessionAccess {
            permissions: Permissions::default(),
            ..taken
        };
        panel.access_changed(Some(&taken), &fewer, now);
        assert_eq!(panel.lines(now), ["The host changed what you may do: view"]);
        assert!(panel.lines(now + SHOWN_FOR).is_empty());
        panel.access_changed(Some(&owner), &owner, now);
        assert!(panel.lines(now).is_empty());
    }
}
