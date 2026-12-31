#![cfg(target_os = "linux")]
//! The system service end to end (docs/design/system-daemon.md, phase 1):
//! a private daemon, the session agent, and a synthetic host under them.

mod support;

use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        // SIGTERM: the agent stops its host on the way out (the daemon and
        // the agent both exit on it).
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

/// Start the daemon and wait until it serves its sockets (it says so once
/// both are bound).
fn daemon(binary: &Path, home: &Path, run: &Path) -> (Process, support::Output) {
    let mut daemon = Process(
        Command::new(binary)
            .args(["daemon", "--private", "--runtime-dir"])
            .arg(run)
            .arg("--state-dir")
            .arg(home.join("state"))
            .arg("--config")
            .arg(home.join("host.json"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = support::Output::follow(&mut daemon.0, "daemon");
    output.expect("teleport daemon ready", |line| {
        line.contains("teleport daemon ready")
    });
    (daemon, output)
}

/// The address in a host's next `HOST ADDRESS` line. The host prints it
/// once its admin socket is open: requests through the daemon reach it.
fn host_address(output: &mut support::Output) -> String {
    let line = output.expect("HOST ADDRESS", |line| line.starts_with("HOST ADDRESS "));
    line["HOST ADDRESS ".len()..].to_owned()
}

/// Poll `predicate`: only for state no process announces (the agent logs
/// nothing when it has stopped its host).
#[track_caller]
fn until(what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "requires GStreamer runtime plugins"]
fn daemon_directs_the_session_host_and_layers_its_settings() {
    let binary = std::env::var_os("TELEPORT_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into());
    let binary = std::fs::canonicalize(binary).unwrap();
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let run = home.path().join("run");
    let identity = home.path().join("identity");
    std::fs::write(
        home.path().join("host.json"),
        serde_json::to_vec(&serde_json::json!({
            "settings": { "listen": support::ANY_PORT, "max_sessions": 4 },
            "extra_args": ["--source", "test", "--encoder", "software", "--width", "320", "--fps", "30"],
        }))
        .unwrap(),
    )
    .unwrap();
    let (_daemon, _daemon_output) = daemon(&binary, home.path(), &run);
    let admin = |arguments: &[&str]| {
        let output = Command::new(&binary)
            .arg("host-admin")
            .args(arguments)
            .env("TELEPORT_DAEMON_DIR", &run)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap())
            .ok_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
    };
    // Always there: the daemon answers with nobody logged in.
    let state = admin(&["service", "status"]).unwrap();
    assert_eq!(state["accepting"], true);
    assert!(state["user"].is_null());
    assert!(
        admin(&["status"])
            .unwrap_err()
            .contains("nobody is logged in")
    );

    let mut agent = Process(
        Command::new(&binary)
            .args(["agent", "--runtime-dir"])
            .arg(&run)
            .arg("--identity-dir")
            .arg(&identity)
            .env("HOME", home.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // The agent's hosts write to its stdout.
    let mut agent_output = support::Output::follow(&mut agent.0, "agent");
    let address = host_address(&mut agent_output);
    let status = admin(&["status"]).unwrap();
    assert_eq!(status["listen"], address);
    let host_arguments = || {
        // The newest `teleport host` using this identity directory.
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
            .map(|raw| {
                raw.split(|b| *b == 0)
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect::<Vec<_>>()
            })
            .find(|arguments| {
                arguments.get(1).is_some_and(|a| a == "host")
                    && arguments.iter().any(|a| Path::new(a) == identity)
            })
    };
    let arguments = host_arguments().expect("host process");
    let after = |flag: &str, arguments: &[String]| {
        arguments
            .iter()
            .position(|a| a == flag)
            .map(|i| arguments[i + 1].clone())
    };
    assert_eq!(after("--max-sessions", &arguments).as_deref(), Some("4"));
    assert_eq!(
        after("--listen", &arguments).as_deref(),
        Some(support::ANY_PORT)
    );

    // A host request passes through to the host.
    let support = admin(&["open-support", "--view-only"]).unwrap();
    assert_eq!(support["pairing_open"], true);
    admin(&["close-support"]).unwrap();

    // A local change overrides the system's value and restarts the host.
    assert!(admin(&["config", "max_sessions", "99"]).is_err());
    assert!(admin(&["config", "no_such_setting", "1"]).is_err());
    let state = admin(&["config", "max_sessions", "2"]).unwrap();
    let setting = |state: &serde_json::Value, key: &str| {
        state["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == key)
            .unwrap()
            .clone()
    };
    assert_eq!(setting(&state, "max_sessions")["value"], 2);
    assert_eq!(setting(&state, "max_sessions")["changed"], true);
    // The agent stops the old host before it starts the new one.
    host_address(&mut agent_output);
    let arguments = host_arguments().expect("restarted host process");
    assert_eq!(after("--max-sessions", &arguments).as_deref(), Some("2"));
    admin(&["status"]).unwrap();
    let state = admin(&["config", "max_sessions", "--reset"]).unwrap();
    assert_eq!(setting(&state, "max_sessions")["value"], 4);
    assert_eq!(setting(&state, "max_sessions")["changed"], false);
    let address = host_address(&mut agent_output);
    let arguments = host_arguments().expect("restarted host process");
    assert_eq!(after("--max-sessions", &arguments).as_deref(), Some("4"));
    admin(&["status"]).unwrap();

    // Stop means "do not accept connections": the daemon stays, and can
    // start the host again.
    let state = admin(&["service", "stop"]).unwrap();
    assert_eq!(state["accepting"], false);
    until("the host stopped", || {
        host_arguments().is_none()
            && admin(&["service", "status"]).unwrap()["host_running"] == false
    });
    assert!(admin(&["status"]).unwrap_err().contains("stopped"));
    assert!(std::net::UdpSocket::bind(&address).is_ok(), "port released");
    admin(&["service", "start"]).unwrap();
    let address = host_address(&mut agent_output);
    assert_eq!(admin(&["status"]).unwrap()["listen"], address);
}

/// A computer whose daemon has no session agent, while a user still runs a
/// session host of their own (the user unit of installs older than the
/// daemon): host requests keep reaching that host.
#[test]
#[ignore = "requires GStreamer runtime plugins"]
fn own_session_host_stays_manageable_beside_an_idle_daemon() {
    let binary = std::env::var_os("TELEPORT_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into());
    let binary = std::fs::canonicalize(binary).unwrap();
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let run = home.path().join("run");
    let identity = home.path().join(".local/state/teleport/host");
    let (_daemon, _daemon_output) = daemon(&binary, home.path(), &run);
    let admin = |arguments: &[&str]| {
        let output = Command::new(&binary)
            .arg("host-admin")
            .args(arguments)
            .env("TELEPORT_DAEMON_DIR", &run)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap())
            .ok_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
    };
    assert!(
        admin(&["status"])
            .unwrap_err()
            .contains("nobody is logged in")
    );
    let mut host = Process(
        Command::new(&binary)
            .args(["host", "--listen", support::ANY_PORT])
            .args(["--source", "test", "--encoder", "software"])
            .args(["--width", "320", "--fps", "30", "--identity-dir"])
            .arg(&identity)
            .env("HOME", home.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (address, _host_output) = support::host_ready(&mut host.0);
    assert_eq!(admin(&["status"]).unwrap()["listen"], address);
    // The daemon's own requests still reach the daemon.
    let state = admin(&["service", "status"]).unwrap();
    assert!(state["user"].is_null());
    assert_eq!(state["host_running"], false);
}
