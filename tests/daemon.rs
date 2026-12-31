#![cfg(target_os = "linux")]
//! The system service end to end (docs/design/system-daemon.md, phase 1):
//! a private daemon, the session agent, and a synthetic host under them.
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        // SIGTERM first: the agent stops its host on the way out.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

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
    let reservation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap().to_string();
    drop(reservation);
    std::fs::write(
        home.path().join("host.json"),
        serde_json::to_vec(&serde_json::json!({
            "settings": { "listen": address, "max_sessions": 4 },
            "extra_args": ["--source", "test", "--encoder", "software", "--width", "320", "--fps", "30"],
        }))
        .unwrap(),
    )
    .unwrap();
    let _daemon = Process(
        Command::new(&binary)
            .args(["daemon", "--private", "--runtime-dir"])
            .arg(&run)
            .arg("--state-dir")
            .arg(home.path().join("state"))
            .arg("--config")
            .arg(home.path().join("host.json"))
            .spawn()
            .unwrap(),
    );
    until("the daemon's socket", || run.join("admin.sock").exists());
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

    let _agent = Process(
        Command::new(&binary)
            .args(["agent", "--runtime-dir"])
            .arg(&run)
            .arg("--identity-dir")
            .arg(&identity)
            .env("HOME", home.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until("the host through the daemon", || admin(&["status"]).is_ok());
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
    until("the host restarted with the change", || {
        host_arguments().is_some_and(|a| after("--max-sessions", &a).as_deref() == Some("2"))
            && admin(&["status"]).is_ok()
    });
    let state = admin(&["config", "max_sessions", "--reset"]).unwrap();
    assert_eq!(setting(&state, "max_sessions")["value"], 4);
    assert_eq!(setting(&state, "max_sessions")["changed"], false);
    until("the host restarted with the system's value", || {
        host_arguments().is_some_and(|a| after("--max-sessions", &a).as_deref() == Some("4"))
            && admin(&["status"]).is_ok()
    });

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
    until("the host started again", || admin(&["status"]).is_ok());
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
    let reservation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap().to_string();
    drop(reservation);
    let _daemon = Process(
        Command::new(&binary)
            .args(["daemon", "--private", "--runtime-dir"])
            .arg(&run)
            .arg("--state-dir")
            .arg(home.path().join("state"))
            .arg("--config")
            .arg(home.path().join("host.json"))
            .spawn()
            .unwrap(),
    );
    until("the daemon's socket", || run.join("admin.sock").exists());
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
    let _host = Process(
        Command::new(&binary)
            .args(["host", "--listen", &address])
            .args(["--source", "test", "--encoder", "software"])
            .args(["--width", "320", "--fps", "30", "--identity-dir"])
            .arg(&identity)
            .env("HOME", home.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until("the user's own host", || admin(&["status"]).is_ok());
    assert_eq!(admin(&["status"]).unwrap()["listen"], address);
    // The daemon's own requests still reach the daemon.
    let state = admin(&["service", "status"]).unwrap();
    assert!(state["user"].is_null());
    assert_eq!(state["host_running"], false);
}
