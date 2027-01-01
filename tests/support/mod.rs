//! Shared by the integration tests (`mod support;`): hosts and relays that
//! pick their own port and say which one.
//!
//! Choosing a free port in the test (bind port 0, read it, drop the socket)
//! and starting the server on it later leaves a window in which another test
//! running in parallel can take that port. Instead the server binds
//! `127.0.0.1:0` itself, and the test waits for the line in which it names
//! the address it bound (`HOST ADDRESS`, `RELAY ADDRESS`), reading the
//! server's stdout as it is written: no polling and no fixed delays. A
//! server that exits first closes its stdout, which fails the wait at once.
#![allow(dead_code)]

use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStdout},
    sync::mpsc,
};

/// How long any one wait on a process's output may take before the test
/// fails with what the process printed. Not synchronisation (every wait
/// returns the moment its line arrives); a failure bound, so a line that
/// never comes fails the test with its output instead of hanging until the
/// CI job's own timeout kills it without any.
pub const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(300);

/// The listen address that makes a host or relay pick a free port.
pub const ANY_PORT: &str = "127.0.0.1:0";

/// A process's stdout, followed line by line as it is written. Tests wait
/// for the line they need ([`Self::wait_for`]) instead of polling a log
/// file; everything read is printed if the test fails.
pub struct Output {
    name: String,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Output {
    /// Follow `child`'s stdout (piped); `name` labels it when printed.
    pub fn follow(child: &mut Child, name: &str) -> Self {
        let stdout: ChildStdout = child.stdout.take().expect("stdout piped");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // Keep draining after the test stops reading: a full pipe
                // would block the process.
                let _ = sender.send(line);
            }
        });
        Self {
            name: name.to_owned(),
            lines,
            seen: Vec::new(),
        }
    }

    /// Wait for the first line (not yet waited past) that `matches`, and
    /// return it; `None` once the process has closed its stdout without one.
    pub fn wait_for(&mut self, mut matches: impl FnMut(&str) -> bool) -> Option<String> {
        let deadline = std::time::Instant::now() + WATCHDOG;
        loop {
            let line = self.next(deadline)?;
            self.seen.push(line.clone());
            if matches(&line) {
                return Some(line);
            }
        }
    }

    /// Like [`Self::wait_for`], failing the test (with the output) if the
    /// process ends first.
    pub fn expect(&mut self, what: &str, matches: impl FnMut(&str) -> bool) -> String {
        match self.wait_for(matches) {
            Some(line) => line,
            None => {
                let text = self.text();
                panic!("{} ended without {what}:\n{text}", self.name)
            }
        }
    }

    /// Wait until each of `needles` has appeared in a line (in any order;
    /// lines already received count), failing the test if the process ends
    /// first. Returns everything received by then.
    pub fn expect_all(&mut self, needles: &[&str]) -> String {
        let missing = |seen: &[String]| {
            needles
                .iter()
                .copied()
                .filter(|needle| !seen.iter().any(|line| line.contains(needle)))
                .collect::<Vec<_>>()
        };
        self.seen.extend(self.lines.try_iter());
        let deadline = std::time::Instant::now() + WATCHDOG;
        while !missing(&self.seen).is_empty() {
            match self.next(deadline).ok_or(()) {
                Ok(line) => self.seen.push(line),
                Err(_) => {
                    let missing = missing(&self.seen);
                    let text = self.text();
                    panic!("{} ended without {missing:?}:\n{text}", self.name)
                }
            }
        }
        self.text()
    }

    /// The next line; `None` once the process closed its stdout. Fails the
    /// test (with the output) past `deadline` (one [`WATCHDOG`] per wait).
    fn next(&mut self, deadline: std::time::Instant) -> Option<String> {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match self.lines.recv_timeout(left) {
            Ok(line) => Some(line),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let text = self.text();
                panic!(
                    "{}: the awaited output did not come within {WATCHDOG:?} (watchdog):\n{text}",
                    self.name
                )
            }
        }
    }

    /// Everything received so far.
    pub fn text(&mut self) -> String {
        self.seen.extend(self.lines.try_iter());
        let mut text = self.seen.join("\n");
        text.push('\n');
        text
    }

    /// Everything, waiting for the process to close its stdout (exit).
    pub fn finish(&mut self) -> String {
        let deadline = std::time::Instant::now() + WATCHDOG;
        while let Some(line) = self.next(deadline) {
            self.seen.push(line);
        }
        self.text()
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let text = self.text();
            let name = &self.name;
            eprintln!("--- {name} output ---\n{text}--- end of {name} output ---");
        }
    }
}

/// Wait for `child` to exit and return its status. The exit itself is the
/// signal (a thread blocks in `waitid` without reaping it); [`WATCHDOG`] is
/// only the failure bound: a process that never exits is killed and fails
/// the test naming `what`, and any [`Output`] being followed prints what it
/// wrote, instead of the test hanging until the CI job's timeout.
#[track_caller]
pub fn wait_exit(child: &mut Child, what: &str) -> std::process::ExitStatus {
    exit_within_watchdog(child)
        .unwrap_or_else(|| panic!("{what} did not exit within {WATCHDOG:?} (watchdog); killed it"))
}

/// `child`'s exit status, or `None` once it has run for [`WATCHDOG`]
/// (then it is killed and reaped).
fn exit_within_watchdog(child: &mut Child) -> Option<std::process::ExitStatus> {
    let pid = child.id();
    let (exited, exit) = mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY: waitid only writes the siginfo it is given. WNOWAIT
        // leaves the child to be reaped by `Child::wait` below.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
        let _ = exited.send(());
    });
    if exit.recv_timeout(WATCHDOG).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    Some(child.wait().unwrap())
}

/// [`Command::output`](std::process::Command::output) with [`wait_exit`]'s
/// failure bound: run `command` to its exit, reading its stdout and stderr
/// to the end (at once, so neither pipe can fill and stall it). Its stdin
/// is closed, as `output` does.
#[track_caller]
pub fn run(command: &mut std::process::Command, what: &str) -> std::process::Output {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("cannot start {what}: {error}"));
    finish_output(&mut child, what)
}

/// Run `child` to its exit as [`run`] does, reading whichever of its stdout
/// and stderr are piped; a hang fails the test with what it wrote.
#[track_caller]
pub fn finish_output(child: &mut Child, what: &str) -> std::process::Output {
    use std::io::Read;
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let status = exit_within_watchdog(child);
    let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
    let Some(status) = status else {
        panic!(
            "{what} did not exit within {WATCHDOG:?} (watchdog); killed it. stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
    };
    std::process::Output {
        status,
        stdout,
        stderr,
    }
}

/// Wait for a host (`teleport host --listen 127.0.0.1:0`, stdout piped)
/// to be ready, and return the address it bound and its output. Its
/// pairing file, if it writes one, exists by then.
pub fn host_ready(child: &mut Child) -> (String, Output) {
    let mut output = Output::follow(child, "host");
    let line = output.expect("HOST ADDRESS", |line| line.starts_with("HOST ADDRESS "));
    (line["HOST ADDRESS ".len()..].to_owned(), output)
}

/// A relay's bound address and certificate fingerprint, and its output.
pub struct Relay {
    pub address: String,
    pub fingerprint: String,
    pub output: Output,
}

/// Wait for a relay (`teleport relay --listen 127.0.0.1:0`, stdout piped)
/// to print its bound address and certificate fingerprint.
pub fn relay_ready(child: &mut Child) -> Relay {
    let mut output = Output::follow(child, "relay");
    let address = output.expect("RELAY ADDRESS", |line| line.starts_with("RELAY ADDRESS "));
    let fingerprint = output.expect("RELAY FINGERPRINT", |line| {
        line.starts_with("RELAY FINGERPRINT ")
    });
    Relay {
        address: address["RELAY ADDRESS ".len()..].to_owned(),
        fingerprint: fingerprint["RELAY FINGERPRINT ".len()..].to_owned(),
        output,
    }
}

/// The next event from the X server, waiting for it to arrive (the
/// connection's socket becoming readable is the signal). Fails the test
/// once one wait has taken [`WATCHDOG`]: a failure bound, as for process
/// output, so an event that never comes fails with `what` instead of
/// hanging until the CI job's timeout.
pub fn next_x_event(
    connection: &x11rb::rust_connection::RustConnection,
    what: &str,
) -> x11rb::protocol::Event {
    use std::os::fd::AsRawFd;
    use x11rb::connection::Connection;
    let deadline = std::time::Instant::now() + WATCHDOG;
    loop {
        // Events already read from the socket come first.
        if let Some(event) = connection.poll_for_event().unwrap() {
            return event;
        }
        connection.flush().unwrap();
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !left.is_zero(),
            "no X event for {what} within {WATCHDOG:?} (watchdog)"
        );
        let mut socket = libc::pollfd {
            fd: connection.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = left.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut socket, 1, millis) };
        assert!(
            ready >= 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted,
            "poll on the X connection failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Waits on what an X screen shows, woken by the screen's own paints.
///
/// Pixels change only when a client draws, and the X DAMAGE extension
/// reports every drawing to a window and its inferiors. [`Self::until`]
/// checks its condition, then blocks until the next paint anywhere on the
/// screen and checks again: no polling interval, and no paint can slip
/// between a check and the wait (the damage is reset before each check).
/// It has its own X connection, so its events never mix with a test's.
pub struct Paints {
    connection: x11rb::rust_connection::RustConnection,
    damage: u32,
}

impl Paints {
    /// Watch every paint on `display`'s first screen.
    pub fn watch(display: &str) -> Self {
        use x11rb::{connection::Connection, protocol::damage::ConnectionExt};
        let (connection, screen) = x11rb::connect(Some(display)).unwrap();
        let root = connection.setup().roots[screen].root;
        // The extension answers nothing before its version is agreed.
        connection
            .damage_query_version(1, 1)
            .unwrap()
            .reply()
            .unwrap();
        let damage = connection.generate_id().unwrap();
        connection
            .damage_create(
                damage,
                root,
                x11rb::protocol::damage::ReportLevel::NON_EMPTY,
            )
            .unwrap()
            .check()
            .unwrap();
        Self { connection, damage }
    }

    /// Wait until `ready()` holds, checking it again after each paint.
    /// Fails the test with `what` once [`WATCHDOG`] has passed in all (a
    /// failure bound: a screen that repaints for ever without ever showing
    /// what is awaited must not hang the test).
    #[track_caller]
    pub fn until(&self, what: &str, mut ready: impl FnMut() -> bool) {
        use x11rb::{connection::Connection, protocol::damage::ConnectionExt};
        let deadline = std::time::Instant::now() + WATCHDOG;
        loop {
            // Clear the damage first: any paint from here on sends a new
            // DamageNotify (NON_EMPTY reports the first after a clear).
            self.connection
                .damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)
                .unwrap()
                .check()
                .unwrap();
            if ready() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{what}: not shown within {WATCHDOG:?} (watchdog)"
            );
            while !matches!(
                next_x_event(&self.connection, what),
                x11rb::protocol::Event::DamageNotify(_)
            ) {}
            self.connection.flush().unwrap();
        }
    }
}
