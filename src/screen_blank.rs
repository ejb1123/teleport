//! Privacy mode on macOS: while a session that asks for it lasts, the Mac's
//! displays show black and the stream keeps showing the real desktop. See
//! docs/virtual-display.md ("macOS").
//!
//! The displays are blanked through their gamma tables (all zeros). The
//! gamma table applies after the framebuffer, at the panel, so screen
//! capture still sees the desktop (checked on macOS 26 with ScreenCaptureKit
//! and AVFoundation capture), and the pointer goes black with everything
//! else.
//!
//! Restoring never depends on the host staying healthy. The WindowServer
//! ties a gamma change to the process that made it and undoes it when that
//! process exits, however it exits (also SIGKILL). Another process cannot
//! undo it. So the blanking lives in a helper process
//! (`teleport screen-blank`) that the host starts for the session:
//! - the host ends a session by closing the helper's stdin and waiting for it
//!   to exit, so the screens are back before the session's teardown returns;
//! - the helper exits when stdin closes (the host exited or crashed), when
//!   heartbeats stop (a hung host), and on SIGTERM, SIGINT or SIGHUP, and
//!   restores the ColorSync tables before exiting;
//! - if the helper itself dies, the WindowServer restores the screens.
//!
//! While blanked, the helper re-blanks any online display whose gamma is not
//! black: on display reconfiguration (a display plugged in, mode change,
//! wake) at once, and otherwise on its next tick (Night Shift, other apps).
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    io::{BufRead, Read, Write},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::{Duration, Instant},
};

/// `teleport host --privacy-mode`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrivacyMode {
    /// Never blank the Mac's displays.
    #[default]
    Off,
    /// For sessions whose client asks (`teleport client --privacy`).
    Request,
    /// For every session.
    Always,
}

/// The helper restores the displays when heartbeats stop for this long.
pub const GUARD_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How often the helper checks heartbeats and re-blanks displays.
const TICK: Duration = Duration::from_millis(250);

/// What the host does when a session's client declares its features.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Start,
    Refuse(&'static str),
    Nothing,
}

pub const REFUSED: &str = "Privacy mode is off on this host; its screen stays visible \
     (an administrator can allow it: Privacy mode setting, or teleport host --privacy-mode request)";

/// The direct host has one viewer, who leads the stream; the host's mode
/// decides whether it may blank the displays.
pub fn decide(mode: PrivacyMode, asks: bool, active: bool) -> Decision {
    match (mode, asks, active) {
        (_, false, _) | (_, true, true) => Decision::Nothing,
        (PrivacyMode::Off, true, false) => Decision::Refuse(REFUSED),
        (PrivacyMode::Request | PrivacyMode::Always, true, false) => Decision::Start,
    }
}

// ------------------------------------------------------------------ helper

/// The displays the helper blanks (CoreGraphics, or a fake in tests).
pub trait Displays {
    fn online(&mut self) -> Vec<u32>;
    fn is_blank(&mut self, display: u32) -> bool;
    /// Whether the display took the black gamma table.
    fn blank(&mut self, display: u32) -> bool;
    fn restore(&mut self);
}

/// What the helper reacts to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// A heartbeat from the host.
    Beat,
    /// The host's pipe closed (it exited).
    Closed,
    /// SIGTERM, SIGINT or SIGHUP.
    Stop,
    /// A display was added, removed or reconfigured.
    Reconfigured,
    /// Time passed.
    Tick,
}

/// The helper's state, driven by [`Signal`]s at given instants.
pub struct Blanking<D: Displays> {
    displays: D,
    timeout: Duration,
    last_beat: Instant,
    blanked: BTreeSet<u32>,
    failed: BTreeSet<u32>,
    restored: bool,
}

impl<D: Displays> Blanking<D> {
    pub fn new(displays: D, timeout: Duration, now: Instant) -> Self {
        Self {
            displays,
            timeout,
            last_beat: now,
            blanked: BTreeSet::new(),
            failed: BTreeSet::new(),
            restored: false,
        }
    }

    /// Blank every online display that is not black. Returns how many
    /// displays are black and how many refused.
    pub fn apply(&mut self) -> (usize, usize) {
        let online = self.displays.online();
        self.blanked.retain(|display| online.contains(display));
        self.failed.retain(|display| online.contains(display));
        for screen in online {
            if self.displays.is_blank(screen) {
                self.blanked.insert(screen);
                continue;
            }
            if self.displays.blank(screen) {
                if self.blanked.insert(screen) {
                    tracing::debug!(display = screen, "display blanked");
                } else {
                    tracing::info!(display = screen, "display lost its blanking; blanked again");
                }
                self.failed.remove(&screen);
            } else if self.failed.insert(screen) {
                self.blanked.remove(&screen);
                tracing::warn!(display = screen, "this display cannot be blanked");
            }
        }
        (self.blanked.len(), self.failed.len())
    }

    /// React to `signal`; `Err` (the reason) once the displays are restored
    /// and the helper should exit.
    pub fn handle(&mut self, signal: Signal, now: Instant) -> Result<(), &'static str> {
        let reason = match signal {
            Signal::Beat => {
                self.last_beat = now;
                return Ok(());
            }
            Signal::Closed => "host exited",
            Signal::Stop => "stopped",
            Signal::Reconfigured | Signal::Tick
                if now.saturating_duration_since(self.last_beat) >= self.timeout =>
            {
                "no heartbeat from the host"
            }
            Signal::Reconfigured | Signal::Tick => {
                self.apply();
                return Ok(());
            }
        };
        self.restore();
        Err(reason)
    }

    pub fn restore(&mut self) {
        if !self.restored {
            self.restored = true;
            self.displays.restore();
        }
    }
}

impl<D: Displays> Drop for Blanking<D> {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(target_os = "macos")]
mod core_graphics {
    use std::ffi::c_void;

    pub const BEGIN_CONFIGURATION: u32 = 1;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGGetOnlineDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        pub fn CGSetDisplayTransferByFormula(
            display: u32,
            red_min: f32,
            red_max: f32,
            red_gamma: f32,
            green_min: f32,
            green_max: f32,
            green_gamma: f32,
            blue_min: f32,
            blue_max: f32,
            blue_gamma: f32,
        ) -> i32;
        pub fn CGGetDisplayTransferByTable(
            display: u32,
            capacity: u32,
            red: *mut f32,
            green: *mut f32,
            blue: *mut f32,
            count: *mut u32,
        ) -> i32;
        pub fn CGDisplayRestoreColorSyncSettings();
        pub fn CGDisplayRegisterReconfigurationCallback(
            callback: extern "C" fn(u32, u32, *mut c_void),
            user: *mut c_void,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFRunLoopDefaultMode: *const c_void;
        pub fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
    }
}

/// The Mac's displays, through their gamma tables.
#[cfg(target_os = "macos")]
pub struct CoreGraphics;

#[cfg(target_os = "macos")]
impl Displays for CoreGraphics {
    fn online(&mut self) -> Vec<u32> {
        let mut displays = [0u32; 32];
        let mut count = 0;
        // SAFETY: the buffer holds `max` entries; count is written back.
        let error =
            unsafe { core_graphics::CGGetOnlineDisplayList(32, displays.as_mut_ptr(), &mut count) };
        if error != 0 {
            return Vec::new();
        }
        displays[..count.min(32) as usize].to_vec()
    }

    fn is_blank(&mut self, display: u32) -> bool {
        const CAPACITY: usize = 1024;
        let (mut red, mut green, mut blue) = ([0f32; CAPACITY], [0f32; CAPACITY], [0f32; CAPACITY]);
        let mut count = 0;
        // SAFETY: each table holds `capacity` entries; count is written back.
        let error = unsafe {
            core_graphics::CGGetDisplayTransferByTable(
                display,
                CAPACITY as u32,
                red.as_mut_ptr(),
                green.as_mut_ptr(),
                blue.as_mut_ptr(),
                &mut count,
            )
        };
        let count = (count as usize).min(CAPACITY);
        error == 0
            && count > 0
            && [&red, &green, &blue]
                .iter()
                .all(|table| table[..count].iter().all(|value| *value <= 1.0 / 1024.0))
    }

    fn blank(&mut self, display: u32) -> bool {
        // SAFETY: plain values; an unknown display returns an error.
        unsafe {
            core_graphics::CGSetDisplayTransferByFormula(
                display, 0., 0., 1., 0., 0., 1., 0., 0., 1.,
            ) == 0
        }
    }

    fn restore(&mut self) {
        // SAFETY: no arguments.
        unsafe { core_graphics::CGDisplayRestoreColorSyncSettings() };
    }
}

static RECONFIGURED: AtomicBool = AtomicBool::new(false);
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(target_os = "macos")]
extern "C" fn reconfigured(_display: u32, flags: u32, _user: *mut std::ffi::c_void) {
    if flags & core_graphics::BEGIN_CONFIGURATION == 0 {
        RECONFIGURED.store(true, Ordering::SeqCst);
    }
}

extern "C" fn stop_signal(signal: libc::c_int) {
    STOP_SIGNAL.store(signal, Ordering::SeqCst);
}

/// The first line the helper prints: `blanked <black> <refused>`.
fn ready_line(blanked: usize, failed: usize) -> String {
    format!("blanked {blanked} {failed}\n")
}

fn parse_ready(line: &str) -> Result<(usize, usize)> {
    let mut words = line.split_whitespace();
    ensure!(
        words.next() == Some("blanked"),
        "the screen blanking helper did not start"
    );
    let mut number = || -> Result<usize> {
        words
            .next()
            .context("short helper reply")?
            .parse()
            .context("invalid helper reply")
    };
    Ok((number()?, number()?))
}

/// `teleport screen-blank`: blank the displays until the host (on stdin)
/// goes away, stops sending heartbeats, or a signal arrives.
#[cfg(target_os = "macos")]
pub fn helper(timeout: Duration) -> Result<()> {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(
                signal,
                stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let (sender, beats) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut buffer = [0u8; 64];
        loop {
            let alive = matches!(input.read(&mut buffer), Ok(count) if count > 0);
            let signal = if alive { Signal::Beat } else { Signal::Closed };
            if sender.send(signal).is_err() || !alive {
                break;
            }
        }
    });
    let mut blanking = Blanking::new(CoreGraphics, timeout, Instant::now());
    // SAFETY: the callback only stores to an atomic; it runs on this
    // thread's run loop, below.
    unsafe {
        core_graphics::CGDisplayRegisterReconfigurationCallback(reconfigured, std::ptr::null_mut());
    }
    let (blanked, failed) = blanking.apply();
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(ready_line(blanked, failed).as_bytes());
    let _ = stdout.flush();
    if blanked == 0 {
        blanking.restore();
        bail!("no display could be blanked");
    }
    tracing::info!(displays = blanked, refused = failed, "screens blanked");
    loop {
        // SAFETY: the default mode constant is a valid CFString.
        unsafe {
            core_graphics::CFRunLoopRunInMode(
                core_graphics::kCFRunLoopDefaultMode,
                TICK.as_secs_f64(),
                0,
            );
        }
        let mut signals: Vec<Signal> = beats.try_iter().collect();
        if STOP_SIGNAL.load(Ordering::SeqCst) != 0 {
            signals.push(Signal::Stop);
        }
        if RECONFIGURED.swap(false, Ordering::SeqCst) {
            signals.push(Signal::Reconfigured);
        }
        signals.push(Signal::Tick);
        for signal in signals {
            if let Err(reason) = blanking.handle(signal, Instant::now()) {
                tracing::info!(reason, "screens restored");
                return Ok(());
            }
        }
    }
}

// -------------------------------------------------------------------- host

/// One session's blanking: the helper process and its heartbeats. End it
/// with [`Blanker::end`]; dropping it also restores, blocking briefly.
pub struct Blanker {
    child: Option<std::process::Child>,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl Blanker {
    /// Start the helper and wait until the displays are black. Returns the
    /// number of black displays.
    pub async fn start() -> Result<(Self, usize)> {
        let command = std::process::Command::new(crate::self_exe()?);
        Self::start_with(command).await
    }

    async fn start_with(mut command: std::process::Command) -> Result<(Self, usize)> {
        let mut child = command
            .arg("screen-blank")
            .arg("--timeout-secs")
            // Manual tests shorten it to see a hung host restored.
            .arg(
                std::env::var("TELEPORT_SCREEN_BLANK_GUARD_SECS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(GUARD_TIMEOUT.as_secs())
                    .to_string(),
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .context("starting the screen blanking helper")?;
        let stdin = child.stdin.take().context("helper stdin")?;
        let stdout = child.stdout.take().context("helper stdout")?;
        let mut blanker = Self {
            child: Some(child),
            heartbeat: None,
        };
        // The helper answers right after its first pass over the displays;
        // its log lines (also on stdout) pass through to the host's. On a
        // timeout the reader is unblocked when `blanker` kills it.
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = std::io::BufReader::new(stdout);
                let mut line = String::new();
                while reader.read_line(&mut line)? > 0 && !line.starts_with("blanked ") {
                    print!("{line}");
                    line.clear();
                }
                std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::stdout()));
                Ok::<_, std::io::Error>(line)
            }),
        )
        .await
        .context("the screen blanking helper did not answer")???;
        let (blanked, failed) = parse_ready(&reply)?;
        if failed > 0 {
            tracing::warn!(failed, "some displays cannot be blanked");
        }
        blanker.heartbeat = Some(tokio::spawn(async move {
            let mut stdin = stdin;
            let mut tick = tokio::time::interval(HEARTBEAT);
            loop {
                tick.tick().await;
                // One byte into a pipe the helper drains: never blocks long.
                if stdin.write_all(b".").is_err() {
                    break;
                }
            }
        }));
        Ok((blanker, blanked))
    }

    /// Close the helper's stdin and wait for it to exit: the displays are
    /// restored when this returns.
    pub async fn end(mut self) -> Result<()> {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
            // The task (and the pipe it owns) is dropped once this resolves.
            let _ = heartbeat.await;
        }
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = tokio::task::spawn_blocking(move || child.wait())
            .await
            .context("screen blanking helper wait")??;
        ensure!(status.success(), "screen blanking helper: {status}");
        Ok(())
    }
}

impl Drop for Blanker {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        // A cancelled session (shutdown): stop the helper and wait, so the
        // displays are back before the host goes on.
        if let Some(mut child) = self.child.take() {
            // SAFETY: the child has not been waited for, so its pid is ours.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    /// Displays as gamma "levels" (0 black, 1 normal); `refuse` takes no
    /// table.
    #[derive(Default)]
    struct World {
        level: BTreeMap<u32, u8>,
        refuse: BTreeSet<u32>,
        restores: usize,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<World>>);

    impl Fake {
        fn plug(&self, display: u32) {
            self.0.borrow_mut().level.insert(display, 1);
        }
        fn levels(&self) -> Vec<u8> {
            self.0.borrow().level.values().copied().collect()
        }
    }

    impl Displays for Fake {
        fn online(&mut self) -> Vec<u32> {
            self.0.borrow().level.keys().copied().collect()
        }
        fn is_blank(&mut self, display: u32) -> bool {
            self.0.borrow().level.get(&display) == Some(&0)
        }
        fn blank(&mut self, display: u32) -> bool {
            let mut world = self.0.borrow_mut();
            if world.refuse.contains(&display) {
                return false;
            }
            world.level.insert(display, 0);
            true
        }
        fn restore(&mut self) {
            let mut world = self.0.borrow_mut();
            world.restores += 1;
            world.level.values_mut().for_each(|level| *level = 1);
        }
    }

    fn started(fake: &Fake, start: Instant) -> Blanking<Fake> {
        let mut blanking = Blanking::new(fake.clone(), Duration::from_secs(10), start);
        blanking.apply();
        blanking
    }

    #[test]
    fn only_allowed_modes_start_and_a_refusal_says_why() {
        use PrivacyMode::*;
        assert_eq!(decide(Request, true, false), Decision::Start);
        assert_eq!(decide(Always, true, false), Decision::Start);
        assert_eq!(decide(Off, true, false), Decision::Refuse(REFUSED));
        assert!(REFUSED.contains("--privacy-mode request"));
        for mode in [Off, Request, Always] {
            assert_eq!(decide(mode, false, false), Decision::Nothing);
            assert_eq!(decide(mode, true, true), Decision::Nothing, "already on");
        }
    }

    #[test]
    fn every_display_goes_black_and_refusals_are_counted() {
        let fake = Fake::default();
        fake.plug(1);
        fake.plug(2);
        fake.plug(3);
        fake.0.borrow_mut().refuse.insert(3);
        let mut blanking = Blanking::new(fake.clone(), Duration::from_secs(10), Instant::now());
        assert_eq!(blanking.apply(), (2, 1));
        assert_eq!(fake.levels(), [0, 0, 1]);
        assert_eq!(blanking.apply(), (2, 1), "idempotent");
    }

    #[test]
    fn reconfiguration_and_ticks_blank_new_or_reset_displays() {
        let fake = Fake::default();
        fake.plug(1);
        let start = Instant::now();
        let mut blanking = started(&fake, start);
        // A display plugged in: blanked on the reconfiguration callback.
        fake.plug(2);
        assert_eq!(fake.levels(), [0, 1]);
        blanking.handle(Signal::Reconfigured, start).unwrap();
        assert_eq!(fake.levels(), [0, 0]);
        // Wake (or another app) reset a gamma table: blanked on the tick.
        fake.0.borrow_mut().level.insert(1, 1);
        blanking.handle(Signal::Tick, start).unwrap();
        assert_eq!(fake.levels(), [0, 0]);
        // An unplugged display is forgotten.
        fake.0.borrow_mut().level.remove(&2);
        assert_eq!(blanking.apply(), (1, 0));
        assert_eq!(fake.0.borrow().restores, 0);
    }

    #[test]
    fn every_way_out_restores_once() {
        let start = Instant::now();
        let timeout = Duration::from_secs(10);
        for (signal, reason) in [(Signal::Closed, "host exited"), (Signal::Stop, "stopped")] {
            let fake = Fake::default();
            fake.plug(1);
            let mut blanking = started(&fake, start);
            assert_eq!(blanking.handle(signal, start), Err(reason));
            assert_eq!(fake.levels(), [1]);
            drop(blanking);
            assert_eq!(fake.0.borrow().restores, 1, "not restored twice");
        }

        // Heartbeats keep it black; silence for the timeout restores.
        let fake = Fake::default();
        fake.plug(1);
        let mut blanking = started(&fake, start);
        let mut now = start;
        for _ in 0..5 {
            now += timeout / 2;
            blanking.handle(Signal::Beat, now).unwrap();
            blanking.handle(Signal::Tick, now).unwrap();
            assert_eq!(fake.levels(), [0], "kept black while the host lives");
        }
        blanking
            .handle(Signal::Tick, now + timeout - Duration::from_millis(1))
            .unwrap();
        assert_eq!(
            blanking.handle(Signal::Reconfigured, now + timeout),
            Err("no heartbeat from the host")
        );
        assert_eq!(fake.levels(), [1]);

        // A helper that panics or is dropped restores too.
        let fake = Fake::default();
        fake.plug(1);
        drop(started(&fake, start));
        assert_eq!(fake.levels(), [1]);
    }

    #[test]
    fn ready_line_round_trips() {
        assert_eq!(parse_ready(&ready_line(2, 1)).unwrap(), (2, 1));
        assert!(parse_ready("").is_err());
        assert!(parse_ready("blanked x 0").is_err());
    }

    /// The host side against a stand-in helper (a shell script reading
    /// stdin): `end` returns only after the helper has seen EOF and exited.
    #[tokio::test(flavor = "multi_thread")]
    async fn end_waits_for_the_helper_to_restore() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("log");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg(format!(
            "echo 'a log line'; echo 'blanked 1 0'; cat >/dev/null; echo restored > '{}'; exit 0",
            log.display()
        ));
        // `start_with` appends the helper's arguments; sh takes them as $0...
        let (blanker, count) = Blanker::start_with(command).await.unwrap();
        assert_eq!(count, 1);
        assert!(!log.exists());
        blanker.end().await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "restored\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_that_cannot_blank_fails_the_start() {
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg("echo 'nope'");
        assert!(Blanker::start_with(command).await.is_err());
    }
}
