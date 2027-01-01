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
//! black whenever something may have reset it, each an OS event on the
//! helper's run loop: display reconfiguration (plugged in, mode change,
//! display wake), system wake, screen lock and unlock, screensaver start and
//! stop, and ColorSync display profile changes (Night Shift, True Tone,
//! profile switches). Another app writing gamma tables raises no event at
//! all; the host's heartbeat (below) is the only regular wake-up, and each
//! one re-checks the displays too.
//!
//! Nothing in the helper waits on a fixed tick: it sleeps on its run loop
//! until an event, a heartbeat, stdin closing or a signal wakes it. The one
//! deadline is the heartbeat timeout, which exists because a hung host emits
//! no event (exit closes the pipe; a hang closes nothing).
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    io::{BufRead, Read, Write},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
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
/// Time-based by necessity: the host's exit closes the helper's stdin (a
/// signal), but a hung host (deadlocked runtime, stopped process) closes
/// nothing and sends nothing; missing heartbeats are the only evidence.
pub const GUARD_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the host proves it is alive (see [`GUARD_TIMEOUT`]).
const HEARTBEAT: Duration = Duration::from_secs(1);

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
    /// Something may have reset a gamma table: display reconfiguration,
    /// wake, lock/unlock, screensaver, ColorSync profile change.
    Refresh,
    /// The helper woke at [`Blanking::deadline`] (no heartbeat since).
    Deadline,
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
                // Other apps' gamma writes raise no event: catch them here.
                self.apply();
                return Ok(());
            }
            Signal::Closed => "host exited",
            Signal::Stop => "stopped",
            Signal::Refresh | Signal::Deadline if now >= self.deadline() => {
                "no heartbeat from the host"
            }
            Signal::Refresh => {
                self.apply();
                return Ok(());
            }
            // Woken early (a heartbeat moved the deadline): nothing to do.
            Signal::Deadline => return Ok(()),
        };
        self.restore();
        Err(reason)
    }

    /// When the host is given up as hung, unless a heartbeat comes first.
    pub fn deadline(&self) -> Instant {
        self.last_beat + self.timeout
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
        pub fn CFRunLoopGetCurrent() -> *mut c_void;
        pub fn CFRunLoopWakeUp(run_loop: *mut c_void);
        pub fn CFRunLoopSourceCreate(
            allocator: *const c_void,
            order: isize,
            context: *mut SourceContext,
        ) -> *mut c_void;
        pub fn CFRunLoopSourceSignal(source: *mut c_void);
        pub fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
        pub fn CFNotificationCenterGetDistributedCenter() -> *mut c_void;
        pub fn CFNotificationCenterAddObserver(
            center: *mut c_void,
            observer: *const c_void,
            callback: extern "C" fn(
                *mut c_void,
                *mut c_void,
                *const c_void,
                *const c_void,
                *const c_void,
            ),
            name: *const c_void,
            object: *const c_void,
            behavior: isize,
        );
        pub fn CFStringCreateWithCString(
            allocator: *const c_void,
            text: *const std::ffi::c_char,
            encoding: u32,
        ) -> *const c_void;
    }

    /// `CFRunLoopSourceContext` (version 0).
    #[repr(C)]
    pub struct SourceContext {
        pub version: isize,
        pub info: *mut c_void,
        pub retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        pub release: Option<extern "C" fn(*const c_void)>,
        pub copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
        pub equal: Option<extern "C" fn(*const c_void, *const c_void) -> u8>,
        pub hash: Option<extern "C" fn(*const c_void) -> usize>,
        pub schedule: Option<extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
        pub cancel: Option<extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
        pub perform: Option<extern "C" fn(*mut c_void)>,
    }

    pub const RUN_FINISHED: i32 = 1;
    pub const UTF8: u32 = 0x0800_0100;
    pub const DELIVER_IMMEDIATELY: isize = 4;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        pub fn IORegisterForSystemPower(
            refcon: *mut c_void,
            port: *mut *mut c_void,
            callback: extern "C" fn(*mut c_void, u32, u32, *mut c_void),
            notifier: *mut u32,
        ) -> u32;
        pub fn IONotificationPortGetRunLoopSource(port: *mut c_void) -> *mut c_void;
        pub fn IOAllowPowerChange(root: u32, notification: isize) -> i32;
    }

    pub const CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
    pub const SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
    pub const SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;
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

/// Set by the run loop's event callbacks (on the helper's main thread).
static REFRESH: AtomicBool = AtomicBool::new(false);
/// `IORegisterForSystemPower`'s root port, to acknowledge sleep.
static POWER_ROOT: AtomicU32 = AtomicU32::new(0);

#[cfg(target_os = "macos")]
extern "C" fn reconfigured(_display: u32, flags: u32, _user: *mut std::ffi::c_void) {
    if flags & core_graphics::BEGIN_CONFIGURATION == 0 {
        REFRESH.store(true, Ordering::SeqCst);
    }
}

#[cfg(target_os = "macos")]
extern "C" fn notified(
    _center: *mut std::ffi::c_void,
    _observer: *mut std::ffi::c_void,
    _name: *const std::ffi::c_void,
    _object: *const std::ffi::c_void,
    _info: *const std::ffi::c_void,
) {
    REFRESH.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "macos")]
extern "C" fn power(
    _refcon: *mut std::ffi::c_void,
    _service: u32,
    message: u32,
    argument: *mut std::ffi::c_void,
) {
    use core_graphics::*;
    match message {
        // Never delay sleep: acknowledge at once.
        CAN_SYSTEM_SLEEP | SYSTEM_WILL_SLEEP => {
            // SAFETY: the root port from IORegisterForSystemPower and the
            // message's own notification id.
            unsafe { IOAllowPowerChange(POWER_ROOT.load(Ordering::SeqCst), argument as isize) };
        }
        SYSTEM_HAS_POWERED_ON => REFRESH.store(true, Ordering::SeqCst),
        _ => {}
    }
}

/// Distributed notifications after which a gamma table may be reset.
#[cfg(target_os = "macos")]
const NOTIFICATIONS: &[&std::ffi::CStr] = &[
    c"com.apple.screenIsLocked",
    c"com.apple.screenIsUnlocked",
    c"com.apple.screensaver.didstart",
    c"com.apple.screensaver.didstop",
    // kColorSyncDisplayDeviceProfilesNotification: Night Shift, True Tone
    // and profile changes reload the display's ColorSync tables.
    c"com.apple.ColorSync.DisplayProfileNotification",
    c"com.apple.ColorSync.DeviceProfilesNotification",
];

/// Register every gamma-resetting event source on this thread's run loop.
#[cfg(target_os = "macos")]
fn watch_events(run_loop: *mut std::ffi::c_void) {
    use core_graphics::*;
    // SAFETY: the callbacks only store to atomics (and acknowledge sleep);
    // they run on this thread's run loop. Strings and ports live for the
    // process (the helper exits when the session ends).
    unsafe {
        CGDisplayRegisterReconfigurationCallback(reconfigured, std::ptr::null_mut());
        let center = CFNotificationCenterGetDistributedCenter();
        for name in NOTIFICATIONS {
            let name = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            CFNotificationCenterAddObserver(
                center,
                // Any unique, non-null observer token.
                &REFRESH as *const AtomicBool as *const _,
                notified,
                name,
                std::ptr::null(),
                DELIVER_IMMEDIATELY,
            );
        }
        let mut port = std::ptr::null_mut();
        let mut notifier = 0;
        let root = IORegisterForSystemPower(std::ptr::null_mut(), &mut port, power, &mut notifier);
        if root == 0 || port.is_null() {
            tracing::warn!("cannot watch system wake; heartbeats still re-check the displays");
        } else {
            POWER_ROOT.store(root, Ordering::SeqCst);
            CFRunLoopAddSource(
                run_loop,
                IONotificationPortGetRunLoopSource(port),
                kCFRunLoopDefaultMode,
            );
        }
    }
}

/// Wakes the helper's run loop from another thread: a version-0 source
/// that is signalled, then the loop woken (the documented cross-thread
/// pattern; a source signalled while the loop is busy stays signalled for
/// its next run, so no wake-up is lost). The source also keeps the run loop
/// from finishing for lack of sources.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct Waker {
    run_loop: *mut std::ffi::c_void,
    source: *mut std::ffi::c_void,
}
#[cfg(target_os = "macos")]
// SAFETY: only used with CFRunLoopSourceSignal and CFRunLoopWakeUp, which
// are thread-safe; both objects live as long as the process.
unsafe impl Send for Waker {}
#[cfg(target_os = "macos")]
extern "C" fn woken(_info: *mut std::ffi::c_void) {}
#[cfg(target_os = "macos")]
impl Waker {
    /// For this thread's run loop.
    fn current() -> Self {
        use core_graphics::*;
        let mut context = SourceContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: None,
            release: None,
            copy_description: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(woken),
        };
        // SAFETY: CF copies the context; the source and run loop are never
        // released (the helper exits with the session).
        unsafe {
            let run_loop = CFRunLoopGetCurrent();
            let source = CFRunLoopSourceCreate(std::ptr::null(), 0, &mut context);
            CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
            Self { run_loop, source }
        }
    }
    fn wake(self) {
        // SAFETY: see the Send impl.
        unsafe {
            core_graphics::CFRunLoopSourceSignal(self.source);
            core_graphics::CFRunLoopWakeUp(self.run_loop);
        }
    }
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
    // Termination signals are taken by a thread in sigwait (no handler that
    // could not safely wake the run loop). Blocked before any thread starts,
    // so every thread inherits the mask.
    // SAFETY: plain signal-set calls on a local set.
    let stops = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        set
    };
    let waker = Waker::current();
    let (sender, signals) = std::sync::mpsc::channel();
    let beats = sender.clone();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut buffer = [0u8; 64];
        loop {
            let alive = matches!(input.read(&mut buffer), Ok(count) if count > 0);
            let signal = if alive { Signal::Beat } else { Signal::Closed };
            let sent = beats.send(signal).is_ok();
            waker.wake();
            if !sent || !alive {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: waits for one of the blocked signals.
        if unsafe { libc::sigwait(&stops, &mut signal) } == 0 {
            let _ = sender.send(Signal::Stop);
            waker.wake();
        }
    });
    let mut blanking = Blanking::new(CoreGraphics, timeout, Instant::now());
    watch_events(waker.run_loop);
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
        // Sleep until an event source fires, another thread stops the run
        // loop (heartbeat, stdin closed, signal), or the heartbeat deadline.
        let wait = blanking
            .deadline()
            .saturating_duration_since(Instant::now());
        // SAFETY: the default mode constant is a valid CFString.
        let result = unsafe {
            core_graphics::CFRunLoopRunInMode(
                core_graphics::kCFRunLoopDefaultMode,
                wait.as_secs_f64(),
                1,
            )
        };
        // Never spin: the waker's source keeps the loop from finishing.
        ensure!(
            result != core_graphics::RUN_FINISHED,
            "the helper's run loop has no sources"
        );
        let mut pending: Vec<Signal> = signals.try_iter().collect();
        if REFRESH.swap(false, Ordering::SeqCst) {
            pending.push(Signal::Refresh);
        }
        pending.push(Signal::Deadline);
        for signal in pending {
            if let Err(reason) = blanking.handle(signal, Instant::now()) {
                tracing::info!(reason, "screens restored");
                return Ok(());
            }
        }
    }
}

// -------------------------------------------------------------------- host

/// Longest [`Blanker::end`] waits for the helper to exit after closing its
/// stdin. A failure bound, not a delay: the helper restores and exits as
/// soon as stdin closes (the pipe closing wakes it at once), and its exit is
/// the signal `end` waits on. One that has not exited by then is stuck
/// (say, inside a WindowServer call), and the direct host serves sessions
/// one after another, so waiting on would keep every later viewer out. It
/// is killed instead: the WindowServer restores the gamma of a process as
/// it exits, SIGKILL included.
const END_BOUND: Duration = Duration::from_secs(5);

/// The shortest heartbeat timeout `TELEPORT_SCREEN_BLANK_GUARD_SECS` may
/// set: a few heartbeats, so a healthy host's scheduling jitter never
/// restores the screens mid-session.
const MIN_GUARD_SECS: u64 = 3;

/// The helper's heartbeat timeout: [`GUARD_TIMEOUT`], or a shorter one from
/// `TELEPORT_SCREEN_BLANK_GUARD_SECS` (manual tests shorten it to see a
/// hung host restored; unit tests use an injected clock instead). Kept
/// within [`MIN_GUARD_SECS`]..=[`GUARD_TIMEOUT`]: 0 would restore between
/// heartbeats, and a longer one only leaves a hung host's screens black
/// for longer.
fn guard_secs(value: Option<&str>) -> u64 {
    let default = GUARD_TIMEOUT.as_secs();
    match value.map(|value| value.trim().parse::<u64>()) {
        None => default,
        Some(Ok(secs)) => {
            let clamped = secs.clamp(MIN_GUARD_SECS, default);
            if clamped != secs {
                tracing::warn!(
                    secs,
                    used = clamped,
                    "TELEPORT_SCREEN_BLANK_GUARD_SECS out of range"
                );
            }
            clamped
        }
        Some(Err(_)) => {
            tracing::warn!(
                used = default,
                "TELEPORT_SCREEN_BLANK_GUARD_SECS is not a number of seconds"
            );
            default
        }
    }
}

/// How many displays the helper made black, and how many would not take
/// the black gamma table (some DisplayLink, AirPlay and Sidecar displays).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub blanked: usize,
    pub failed: usize,
}

impl Coverage {
    /// Every online display is black (`--privacy-mode always` needs it).
    pub fn complete(self) -> Result<(), Unblanked> {
        match (self.blanked, self.failed) {
            (0, 0) => Err(Unblanked::NoDisplay),
            (_, 0) => Ok(()),
            (blanked, failed) => Err(Unblanked::Refused {
                failed,
                total: blanked + failed,
            }),
        }
    }

    /// What the viewer is told once privacy mode is on.
    pub fn notice(self) -> String {
        match self.failed {
            0 => "Privacy mode on: the host's screen is black while you are connected".into(),
            failed => format!(
                "Privacy mode on for {} of {} displays: {failed} could not be blanked and {} visible",
                self.blanked,
                self.blanked + failed,
                if failed == 1 { "stays" } else { "stay" },
            ),
        }
    }
}

/// Why the helper could not make the Mac's screen black, in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unblanked {
    /// macOS listed no online display (none attached, or none this login
    /// session may touch).
    NoDisplay,
    /// `failed` of the `total` online displays would not take the table.
    Refused { failed: usize, total: usize },
}

impl std::fmt::Display for Unblanked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::NoDisplay => formatter.write_str("macOS reported no display to blank"),
            Self::Refused { total: 1, .. } => {
                formatter.write_str("its display does not accept blanking")
            }
            Self::Refused { failed, total } if failed == total => {
                write!(formatter, "none of its {total} displays accept blanking")
            }
            Self::Refused { failed: 1, total } => {
                write!(
                    formatter,
                    "1 of its {total} displays does not accept blanking"
                )
            }
            Self::Refused { failed, total } => {
                write!(
                    formatter,
                    "{failed} of its {total} displays do not accept blanking"
                )
            }
        }
    }
}

impl std::error::Error for Unblanked {}

/// Why privacy mode could not start, for the viewer (the full error goes
/// to the host's log).
pub fn reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<Unblanked>() {
        Some(unblanked) => unblanked.to_string(),
        None => "the screen blanking helper did not start".into(),
    }
}

/// The refusal a viewer of a `--privacy-mode always` host gets when the
/// screen cannot be made black.
pub fn refusal_text(error: &anyhow::Error) -> String {
    let hint = match error.downcast_ref::<Unblanked>() {
        Some(Unblanked::Refused { .. }) => {
            " (DisplayLink, AirPlay and Sidecar displays may not accept it; disconnect them or change the Privacy mode setting)"
        }
        _ => "",
    };
    format!(
        "This Mac requires privacy mode, and its screen could not be blanked: {}{hint}",
        reason(error)
    )
}

/// Resolves once a helper has exited (its stdout closed), however it went:
/// crashed, killed, or restored the screens on its own. Cheap to clone; it
/// does not hold the helper.
#[derive(Clone)]
pub struct Exited(tokio::sync::watch::Receiver<bool>);

impl Exited {
    pub async fn wait(mut self) {
        // A dropped sender also means the reader saw the end of the output.
        let _ = self.0.wait_for(|gone| *gone).await;
    }

    fn gone(&self) -> bool {
        *self.0.borrow() || self.0.has_changed().is_err()
    }
}

/// One session's blanking: the helper process and its heartbeats. End it
/// with [`Blanker::end`]; dropping it also restores, blocking briefly.
pub struct Blanker {
    child: Option<std::process::Child>,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
    exited: Exited,
}

impl Blanker {
    /// Start the helper and wait until the displays are black. Fails with
    /// [`Unblanked`] when no display is black; `Coverage::failed` counts the
    /// ones that stayed visible.
    pub async fn start() -> Result<(Self, Coverage)> {
        let command = std::process::Command::new(crate::self_exe()?);
        Self::start_with(command).await
    }

    async fn start_with(mut command: std::process::Command) -> Result<(Self, Coverage)> {
        let guard = guard_secs(
            std::env::var("TELEPORT_SCREEN_BLANK_GUARD_SECS")
                .ok()
                .as_deref(),
        );
        let mut child = command
            .arg("screen-blank")
            .arg("--timeout-secs")
            .arg(guard.to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .context("starting the screen blanking helper")?;
        let stdin = child.stdin.take().context("helper stdin")?;
        let stdout = child.stdout.take().context("helper stdout")?;
        let (gone, exited) = tokio::sync::watch::channel(false);
        let mut blanker = Self {
            child: Some(child),
            heartbeat: None,
            exited: Exited(exited),
        };
        // Wait for the helper's answer (after its first pass over the
        // displays) or its exit, whichever comes first: an exit closes its
        // stdout, which ends the read with no answer. Its log lines (also on
        // stdout) pass through to the host's. A cancelled start (the viewer
        // left) drops `blanker`, which kills the helper and so ends the read.
        let reply = tokio::task::spawn_blocking(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line)? > 0 && !line.starts_with("blanked ") {
                print!("{line}");
                line.clear();
            }
            // From here on, the end of its output is the helper's exit
            // (it never closes stdout itself): `Exited` tells the session.
            std::thread::spawn(move || {
                let mut output = std::io::stdout();
                let mut buffer = [0u8; 4096];
                // Only the read decides: the host's own stdout failing
                // says nothing about the helper.
                while let Ok(count @ 1..) = reader.read(&mut buffer) {
                    let _ = output.write_all(&buffer[..count]);
                }
                let _ = gone.send(true);
            });
            Ok::<_, std::io::Error>(line)
        })
        .await
        .context("screen blanking helper reader")??;
        let (blanked, failed) = parse_ready(&reply)?;
        let coverage = Coverage { blanked, failed };
        if blanked == 0 {
            // It restores and exits on its own; `blanker` is reaped on drop.
            let unblanked = coverage.complete().expect_err("nothing is black");
            return Err(anyhow::Error::new(unblanked));
        }
        if failed > 0 {
            tracing::warn!(blanked, failed, "some displays cannot be blanked");
        }
        blanker.heartbeat = Some(tokio::spawn(async move {
            let mut stdin = stdin;
            // Time-based by necessity (GUARD_TIMEOUT): a hung host must
            // fall silent, so the host has to keep speaking while alive.
            let mut tick = tokio::time::interval(HEARTBEAT);
            loop {
                tick.tick().await;
                // One byte into a pipe the helper drains: never blocks long.
                if stdin.write_all(b".").is_err() {
                    break;
                }
            }
        }));
        Ok((blanker, coverage))
    }

    /// Resolves when the helper exits: from then on the screens show
    /// again, whatever the session believes.
    pub fn exited(&self) -> Exited {
        self.exited.clone()
    }

    /// The helper still keeps the screens black.
    pub fn running(&self) -> bool {
        !self.exited.gone()
    }

    /// Close the helper's stdin and wait for it to exit: the displays are
    /// restored when this returns. A helper stuck past [`END_BOUND`] is
    /// killed (which restores them too) and reported.
    pub async fn end(self) -> Result<()> {
        self.end_within(END_BOUND).await
    }

    async fn end_within(mut self, bound: Duration) -> Result<()> {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
            // The task (and the pipe it owns) is dropped once this resolves.
            let _ = heartbeat.await;
        }
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        // Waiting on the exit itself, on a blocking thread; past the bound
        // the helper is killed by pid, which ends that wait. The pid stays
        // this helper's until the wait reaps it, so it names no other
        // process.
        let pid = child.id() as libc::pid_t;
        let mut waiting = tokio::task::spawn_blocking(move || child.wait());
        let (status, killed) = match tokio::time::timeout(bound, &mut waiting).await {
            Ok(status) => (status, false),
            Err(_) => {
                // SAFETY: a plain signal to our own unreaped child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                (waiting.await, true)
            }
        };
        let status = status
            .context("screen blanking helper wait")?
            .context("screen blanking helper wait")?;
        ensure!(
            !killed,
            "the screen blanking helper did not exit within {bound:?} of the session's end; killed it (the displays are restored as it exits)"
        );
        ensure!(status.success(), "screen blanking helper: {status}");
        Ok(())
    }
}

impl Drop for Blanker {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        // A cancelled session (shutdown, the viewer leaving during start):
        // kill the helper and wait for its exit, so the displays are back
        // before the host goes on. SIGKILL cannot be ignored or stuck behind
        // a hung helper, and the WindowServer restores the gamma of a
        // process as it exits.
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A stand-in helper (a shell script) for other modules' tests.
#[cfg(test)]
pub async fn start_fake(script: &str) -> Result<(Blanker, Coverage)> {
    let mut command = std::process::Command::new("/bin/sh");
    command.arg("-c").arg(script);
    Blanker::start_with(command).await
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
        // A display plugged in: blanked on the reconfiguration event.
        fake.plug(2);
        assert_eq!(fake.levels(), [0, 1]);
        blanking.handle(Signal::Refresh, start).unwrap();
        assert_eq!(fake.levels(), [0, 0]);
        // Wake, unlock or a ColorSync change reset a table: the event
        // re-blanks it.
        fake.0.borrow_mut().level.insert(1, 1);
        blanking.handle(Signal::Refresh, start).unwrap();
        assert_eq!(fake.levels(), [0, 0]);
        // Waking for the deadline never polls the displays.
        fake.0.borrow_mut().level.insert(1, 1);
        blanking.handle(Signal::Deadline, start).unwrap();
        assert_eq!(fake.levels(), [1, 0], "only events re-blank");
        // Another app's gamma write raises no event: the next heartbeat
        // re-checks.
        blanking.handle(Signal::Beat, start).unwrap();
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
            assert_eq!(blanking.deadline(), now + timeout, "moved by the beat");
            blanking.handle(Signal::Deadline, now).unwrap();
            assert_eq!(fake.levels(), [0], "kept black while the host lives");
        }
        blanking
            .handle(Signal::Deadline, now + timeout - Duration::from_millis(1))
            .unwrap();
        assert_eq!(
            blanking.handle(Signal::Refresh, now + timeout),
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
        // `start_with` appends the helper's arguments; sh takes them as $0...
        let (blanker, coverage) = start_fake(&format!(
            "echo 'a log line'; echo 'blanked 1 0'; cat >/dev/null; echo restored > '{}'; exit 0",
            log.display()
        ))
        .await
        .unwrap();
        assert_eq!(
            coverage,
            Coverage {
                blanked: 1,
                failed: 0
            }
        );
        assert!(blanker.running());
        assert!(!log.exists());
        blanker.end().await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "restored\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_that_exits_without_answering_fails_the_start() {
        // Its exit (stdout closing) is the failure signal: no timeout.
        assert!(start_fake("echo 'some log line'; exit 1").await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_that_cannot_blank_fails_the_start() {
        assert!(start_fake("echo 'nope'").await.is_err());
    }

    /// The helper answers `blanked 0 N` before giving up (no display, the
    /// login window, displays that take no gamma table): privacy mode is
    /// not on, and the viewer is told why.
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_black_fails_the_start_with_a_reason() {
        for (reply, why) in [
            ("blanked 0 1", "its display does not accept blanking"),
            ("blanked 0 3", "none of its 3 displays accept blanking"),
            ("blanked 0 0", "macOS reported no display to blank"),
        ] {
            let error = start_fake(&format!("echo '{reply}'; exit 1"))
                .await
                .err()
                .unwrap_or_else(|| panic!("{reply}: started"));
            assert_eq!(reason(&error), why, "{reply}");
            assert!(
                refusal_text(&error).starts_with(
                    "This Mac requires privacy mode, and its screen could not be blanked: "
                ),
                "{reply}"
            );
        }
        let other = anyhow::anyhow!("spawn failed");
        assert_eq!(reason(&other), "the screen blanking helper did not start");
    }

    /// Some displays black, some not: on, with the viewer told which, and
    /// not enough for `always`.
    #[tokio::test(flavor = "multi_thread")]
    async fn partial_blanking_is_counted_and_not_complete() {
        let (blanker, coverage) = start_fake("echo 'blanked 1 2'; cat >/dev/null")
            .await
            .unwrap();
        assert_eq!(
            coverage,
            Coverage {
                blanked: 1,
                failed: 2
            }
        );
        assert_eq!(
            coverage.notice(),
            "Privacy mode on for 1 of 3 displays: 2 could not be blanked and stay visible"
        );
        let incomplete = coverage.complete().unwrap_err();
        assert_eq!(
            incomplete,
            Unblanked::Refused {
                failed: 2,
                total: 3
            }
        );
        assert_eq!(
            incomplete.to_string(),
            "2 of its 3 displays do not accept blanking"
        );
        let text = refusal_text(&anyhow::Error::new(incomplete));
        assert!(
            text.contains("2 of its 3 displays") && text.contains("DisplayLink"),
            "{text}"
        );
        assert!(
            text.len() <= crate::protocol::MAX_END_TEXT,
            "{}",
            text.len()
        );
        blanker.end().await.unwrap();

        let one = Coverage {
            blanked: 2,
            failed: 1,
        };
        assert_eq!(
            one.notice(),
            "Privacy mode on for 2 of 3 displays: 1 could not be blanked and stays visible"
        );
        assert!(
            Coverage {
                blanked: 3,
                failed: 0
            }
            .complete()
            .is_ok()
        );
        assert!(
            Coverage {
                blanked: 3,
                failed: 0
            }
            .notice()
            .contains("the host's screen is black")
        );
    }

    /// A helper that dies mid-session (crash, kill, its own restore after
    /// missed heartbeats): its exit is a signal the session gets.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_that_exits_mid_session_is_noticed() {
        // It reads the first heartbeat (sent at once), then exits.
        let (blanker, _) = start_fake("echo 'blanked 1 0'; head -c 1 >/dev/null; exit 3")
            .await
            .unwrap();
        blanker.exited().wait().await;
        assert!(!blanker.running());
        // Ending a helper that is already gone returns at once, with its
        // status.
        assert!(blanker.end().await.is_err());
    }

    /// A helper that ignores its stdin closing and termination signals does
    /// not hold the host: past the bound it is killed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stuck_helper_is_killed_at_the_end() {
        let (blanker, _) =
            start_fake("trap '' TERM HUP INT; echo 'blanked 1 0'; exec sleep 100000")
                .await
                .unwrap();
        let exited = blanker.exited();
        // The bound itself is injected: zero, so the test waits on nothing.
        let error = blanker.end_within(Duration::ZERO).await.unwrap_err();
        assert!(error.to_string().contains("killed it"), "{error:#}");
        // Killed: its output closed.
        exited.wait().await;
    }

    #[test]
    fn the_guard_override_is_bounded() {
        let default = GUARD_TIMEOUT.as_secs();
        assert_eq!(guard_secs(None), default);
        assert_eq!(guard_secs(Some("5")), 5);
        assert_eq!(guard_secs(Some("0")), MIN_GUARD_SECS);
        assert_eq!(guard_secs(Some("1")), MIN_GUARD_SECS);
        assert_eq!(guard_secs(Some("99999999999")), default);
        assert_eq!(guard_secs(Some("soon")), default);
    }
}
