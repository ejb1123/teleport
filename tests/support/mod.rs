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
