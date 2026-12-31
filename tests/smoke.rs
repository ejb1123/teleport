#![cfg(target_os = "linux")]

use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A host's log file, printed when the test fails: the host's side of a
/// failure (why it ended a session) is only there, and the file goes away
/// with the test's temporary directory.
struct HostLog(std::path::PathBuf);
impl HostLog {
    /// Create `path` for a host's stdout.
    fn create(path: std::path::PathBuf) -> (Self, std::fs::File) {
        let file = std::fs::File::create(&path).unwrap();
        (Self(path), file)
    }
}
impl Drop for HostLog {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = std::fs::read_to_string(&self.0).unwrap_or_else(|error| error.to_string());
            eprintln!("--- {} ---\n{log}--- end of host log ---", self.0.display());
        }
    }
}

#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn negotiated_resolution_and_native_portrait() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let (_host_log, log_file) = HostLog::create(temp.path().join("host.log"));
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--listen",
                &address,
                "--width",
                "640",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(&pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none(), "test host exited");
        assert!(Instant::now() < deadline, "test host did not become ready");
        std::thread::sleep(Duration::from_millis(30));
    }
    for (codec, width, monitor, expected_width, expected_height, software) in [
        ("h264", "1920", "0", 1920, 1080, true),
        ("h264", "0", "1", 720, 1280, true),
        ("h265", "1920", "0", 1920, 1080, true),
        ("h265", "0", "1", 720, 1280, true),
        ("h265", "640", "0", 640, 360, false),
    ] {
        let mut command = teleport();
        command
            .args(["client", &address, "--pairing-file"])
            .arg(&pairing)
            .args([
                "--headless-frames",
                "15",
                "--codec",
                codec,
                "--width",
                width,
                "--fps",
                "30",
                "--bitrate",
                "4000",
                "--monitor",
                monitor,
            ]);
        if software {
            command.arg("--software-decoder");
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "negotiation failed: {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("SMOKE PASS"),
            "video did not decode: {stdout}"
        );
        assert!(
            stdout.contains(&format!("width={expected_width}")),
            "wrong negotiated width: {stdout}"
        );
        assert!(
            stdout.contains(&format!("height={expected_height}")),
            "wrong negotiated height: {stdout}"
        );
        assert!(
            stdout.contains("receive_to_decode_us="),
            "pipeline diagnostics missing: {stdout}"
        );
    }
}

/// The client reports its display; the host picks size and rate from it and
/// follows a change mid-session (as when the window moves to a 30 Hz
/// display). Older hosts get a ConfigureVideo clamped to 120 FPS.
#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn display_negotiation_follows_the_client_and_old_hosts_are_clamped() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let log = temp.path().join("host.log");
    let (_host_log, log_file) = HostLog::create(log.clone());
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--listen",
                &address,
                "--width",
                "640",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(&pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none(), "test host exited");
        assert!(Instant::now() < deadline, "test host did not become ready");
        std::thread::sleep(Duration::from_millis(30));
    }
    let client = |args: &[&str]| {
        let output = teleport()
            .args(["client", &address, "--pairing-file"])
            .arg(&pairing)
            .args(["--headless-frames", "90", "--software-decoder"])
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && stdout.contains("SMOKE PASS"),
            "client failed: {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };
    // A 960x540 window at 120 Hz on the 1280x720 test monitor, then 640x360
    // at 30 Hz: the stream follows both, and video continues after the change.
    let stdout = client(&[
        "--width",
        "match",
        "--fps",
        "match",
        "--bitrate",
        "auto",
        "--smoke-display",
        "960x540@120000",
        "--smoke-display",
        "640x360@30000",
    ]);
    let summary = stdout
        .lines()
        .find(|line| line.contains("SMOKE PASS"))
        .unwrap();
    for expected in ["width=640", "height=360", "fps=30", "bitrate=20000"] {
        assert!(summary.contains(expected), "{expected} missing: {summary}");
    }
    assert!(
        !summary.contains("frames_after_display_change=0"),
        "{summary}"
    );
    let host_log = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        host_log
            .matches("negotiated stream for client display")
            .count(),
        2,
        "{host_log}"
    );
    // An explicit cap above the client's refresh rate: the display wins.
    let stdout = client(&["--fps", "240", "--smoke-display", "1280x720@143856"]);
    assert!(stdout.contains("fps=144"), "{stdout}");
    // The same client against a host from before negotiation: 120 at most,
    // with a notice, through ConfigureVideo.
    let stdout = client(&["--fps", "180", "--smoke-legacy-host"]);
    assert!(stdout.contains("fps=120"), "{stdout}");
    assert!(stdout.contains("streams at most 120 fps"), "{stdout}");
}

#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn test_host_advertises_and_accepts_gamepad_events() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let log = temp.path().join("host.log");
    let (_host_log, log_file) = HostLog::create(log.clone());
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--listen",
                &address,
                "--width",
                "640",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(&pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none(), "test host exited");
        assert!(Instant::now() < deadline, "test host did not become ready");
        std::thread::sleep(Duration::from_millis(30));
    }
    // --smoke-input sends connect, button, axis and disconnect to a test host
    // that advertises gamepads; an unknown or invalid event would end the
    // session and fail the client.
    let output = teleport()
        .args(["client", &address, "--pairing-file"])
        .arg(&pairing)
        .args([
            "--headless-frames",
            "30",
            "--software-decoder",
            "--smoke-input",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("SMOKE PASS"),
        "gamepad smoke client failed: {stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The client declared rumble; the test host answers the press with one
    // over the updates track (real pads: gamepad::tests::*rumble*).
    assert!(
        stdout.contains("host rumble pad=0"),
        "no rumble update: {stdout}"
    );
    // The DualSense pad: the test host answers its connect with the
    // kernel's player-1 lights and its press with a trigger effect, sent
    // because the client declared `gamepad_lights` (real pads:
    // gamepad::tests::uhid_*).
    assert!(
        stdout.contains("host gamepad lights pad=1"),
        "no lights update: {stdout}"
    );
    assert!(
        stdout.contains("host gamepad triggers pad=1"),
        "no trigger update: {stdout}"
    );
    assert!(host.0.try_wait().unwrap().is_none(), "host exited");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = std::fs::read_to_string(&log).unwrap();
        if text.contains("gamepad connected")
            && text.contains("gamepad disconnected")
            && text.contains("kind=DualSense")
        {
            assert!(
                text.contains("virtual_device=false"),
                "test host must not create a uinput device: {text}"
            );
            assert!(
                !text.contains("could not be injected"),
                "pad event rejected: {text}"
            );
            // Scrolling (src/scroll.rs): a wheel notch stays discrete; the
            // trackpad gesture arrives as smooth pixels (5 px per half unit)
            // and ends with `finish`.
            assert!(
                text.contains("test host scroll x=0 y=1"),
                "no wheel notch: {text}"
            );
            assert_eq!(
                text.matches("test host smooth scroll dx=0.0 dy=-5.0 finish=false")
                    .count(),
                12,
                "smooth deltas: {text}"
            );
            assert!(
                text.contains("test host smooth scroll dx=0.0 dy=0.0 finish=true"),
                "no gesture end: {text}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "host never handled the pad: {text}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `--codec auto` (the default) against a host advertising hardware H.264
/// and H.265: H.265 only with a hardware decoder here, H.264 otherwise, and
/// clients that do not select a codec (as before this feature) still get the
/// codec they asked for in the connection request.
#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn automatic_codec_choice_and_clients_without_selection() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let log = temp.path().join("host.log");
    let (_host_log, log_file) = HostLog::create(log.clone());
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--smoke-hardware-codecs",
                "h264,h265",
                "--listen",
                &address,
                "--width",
                "640",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(&pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none(), "test host exited");
        assert!(Instant::now() < deadline, "test host did not become ready");
        std::thread::sleep(Duration::from_millis(30));
    }
    let client = |extra: &[&str]| {
        let output = teleport()
            .args(["client", &address, "--pairing-file"])
            .arg(&pairing)
            .args(["--headless-frames", "15"])
            .args(extra)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && stdout.contains("SMOKE PASS"),
            "{extra:?}: {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };
    // No hardware decoder (forced software): H.264, and the reason says why.
    let software = client(&["--software-decoder"]);
    assert!(
        software.contains("codec=\"H.264\"") && software.contains("no hardware H.265 decoder here"),
        "{software}"
    );
    // A client without codec selection: the host waits for its first event,
    // sees something else and streams the requested H.264.
    let legacy = client(&["--software-decoder", "--smoke-legacy-host"]);
    assert!(
        legacy.contains("codec=\"H.264\"") && legacy.contains("older host keeps H.264"),
        "{legacy}"
    );
    // This machine's own decoders decide; both outcomes must say why.
    let auto = client(&[]);
    let hevc = auto.contains("codec=\"H.265\"");
    assert!(
        if hevc {
            auto.contains("hardware on both ends")
        } else {
            auto.contains("codec=\"H.264\"") && auto.contains("no hardware H.265 decoder here")
        },
        "{auto}"
    );
    eprintln!("automatic choice here: H.265 = {hevc}");
    // An explicit codec still wins over the host's hardware.
    let explicit = client(&["--software-decoder", "--codec", "h265"]);
    assert!(
        explicit.contains("codec=\"H.265\"") && explicit.contains("chosen with --codec"),
        "{explicit}"
    );
    // AV1 (SVT-AV1 on this software host, dav1d here) only through
    // SelectCodec; hosts without it are refused before video starts.
    let av1 = client(&["--software-decoder", "--codec", "av1"]);
    assert!(
        av1.contains("codec=\"AV1\"") && av1.contains("chosen with --codec"),
        "{av1}"
    );
    let refused = teleport()
        .args(["client", &address, "--pairing-file"])
        .arg(&pairing)
        .args([
            "--headless-frames",
            "15",
            "--codec",
            "av1",
            "--smoke-legacy-host",
        ])
        .output()
        .unwrap();
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("host cannot stream AV1"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    // 4:4:4 on request; never with older hosts.
    let full_chroma = client(&[
        "--software-decoder",
        "--codec",
        "h265",
        "--chroma-444",
        "on",
    ]);
    assert!(
        full_chroma.contains("chroma_444=true") && full_chroma.contains("4:4:4 (on)"),
        "{full_chroma}"
    );
    let legacy_chroma = client(&[
        "--software-decoder",
        "--smoke-legacy-host",
        "--chroma-444",
        "on",
    ]);
    assert!(
        legacy_chroma.contains("chroma_444=false"),
        "{legacy_chroma}"
    );
    // 10-bit SDR on request: an automatic H.264 choice moves to H.265.
    let ten_bit = client(&["--software-decoder", "--ten-bit", "on"]);
    assert!(
        ten_bit.contains("codec=\"H.265\"")
            && ten_bit.contains("ten_bit=true")
            && ten_bit.contains("10-bit (on)"),
        "{ten_bit}"
    );
    drop(host);
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        log.contains("chosen_by_client=false") && log.contains("chosen_by_client=true"),
        "{log}"
    );
    assert!(
        log.contains("codec=\"AV1\"")
            && log.contains("chroma_444=true")
            && log.contains("ten_bit=true"),
        "{log}"
    );
}

#[test]
#[ignore = "requires local TCP/UDP sockets and GStreamer plugins"]
fn one_time_code_saves_trust_and_connects_without_file_transfer() {
    use std::io::{BufRead, Write};
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("identity");
    let events = temp.path().join("events.jsonl");
    let config = temp.path().join("client-config");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--pair",
                "--listen",
                &address,
                "--identity-dir",
            ])
            .arg(&identity)
            .arg("--events-file")
            .arg(&events)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = host.0.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if let Some(rest) = line.strip_prefix("Pairing code: ") {
                let code = rest.split_whitespace().next().unwrap().to_owned();
                let _ = sender.send(code);
            }
        }
    });
    let code = receiver
        .recv_timeout(Duration::from_secs(15))
        .expect("host did not display a code");
    let enroll = |code: &str| {
        let mut child = teleport()
            .args(["pair", &address])
            .env("XDG_CONFIG_HOME", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{code}").unwrap();
        child.wait_with_output().unwrap()
    };
    let wrong = if code == "000-000" {
        "111111"
    } else {
        "000000"
    };
    assert!(!enroll(wrong).status.success(), "wrong code accepted");
    assert!(!config.join("teleport/profiles.json").exists());
    let output = enroll(&code);
    assert!(
        output.status.success(),
        "pairing failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(&code),
        "client echoed secret code"
    );
    let profiles: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config.join("teleport/profiles.json")).unwrap())
            .unwrap();
    let credential = profiles[0]["pairing_file"].as_str().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            !String::from_utf8_lossy(stream).contains(credential),
            "pair printed the saved credential path"
        );
    }
    assert!(
        !identity.join("pairing.json").exists(),
        "persistent hosts must not export legacy credentials by default"
    );
    let saved = std::fs::read(credential).unwrap();
    let ready: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(events)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ready["event"], "ready");
    let device_credential: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(device_credential["fingerprint"], ready["fingerprint"]);
    assert!(!enroll(&code).status.success(), "used code accepted again");
    assert_eq!(
        std::fs::read(credential).unwrap(),
        saved,
        "failed pairing modified saved trust"
    );
    for _ in 0..2 {
        let output = teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "15",
                "--pairing-file",
                credential,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "saved-pairing desktop connection failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Strip development-shell discovery paths when exercising a packaged binary.
fn teleport() -> Command {
    if let Some(binary) = std::env::var_os("TELEPORT_TEST_BINARY") {
        let mut command = Command::new(binary);
        for key in [
            "GST_PLUGIN_PATH",
            "GST_PLUGIN_PATH_1_0",
            "GST_PLUGIN_SYSTEM_PATH",
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "GST_PLUGIN_SCANNER",
            "GST_PLUGIN_SCANNER_1_0",
        ] {
            command.env_remove(key);
        }
        command
    } else {
        Command::new(env!("CARGO_BIN_EXE_teleport"))
    }
}

/// Real TLS/QUIC/MoQ, H.264 encode/decode, and control heartbeat, with no display.
/// Run outside the Nix build sandbox: cargo test --test smoke -- --ignored --nocapture
#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn native_moq_video() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let (_host_log, log_file) = HostLog::create(temp.path().join("host.log"));
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--listen",
                &address,
                "--width",
                "640",
                "--fps",
                "30",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !pairing.exists() {
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "host exited before pairing"
        );
        assert!(Instant::now() < deadline, "host startup timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A complete JSON file indicates the host finished publishing credentials.
    loop {
        if serde_json::from_slice::<serde_json::Value>(&std::fs::read(&pairing).unwrap()).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = teleport()
        .args([
            "client",
            &address,
            "--headless-frames",
            "45",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "client failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SMOKE PASS"));
    // The default is `--codec auto` against this machine's real encoder
    // probe: whichever codec it picks, it says why.
    assert!(stdout.contains("codec_reason=auto: "), "{stdout}");
    // Same authenticated host, explicitly selected HEVC and automatic hardware
    // decoding. Codec choice must not change or rotate trust.
    let output = teleport()
        .args([
            "client",
            &address,
            "--codec",
            "h265",
            "--headless-frames",
            "30",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "HEVC hardware-auto stream failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("SMOKE PASS"));
    // Explicit HDR on the synthetic source: authenticated transport must retain
    // Main 10/PQ metadata and the decoder's high-precision planes. This is not
    // a desktop-capture or physical HDR-display acceptance test.
    let output = teleport()
        .args([
            "client",
            &address,
            "--codec",
            "h265",
            "--dynamic-range",
            "hdr10",
            "--headless-frames",
            "15",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "HDR transport failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let hdr_output = String::from_utf8_lossy(&output.stdout);
    assert!(
        hdr_output.contains("SMOKE PASS") && hdr_output.contains("HDR10"),
        "{hdr_output}"
    );
    // Reconnect to SDR on the same host: tear down the old pipeline and controls.
    let output = teleport()
        .args([
            "client",
            &address,
            "--headless-frames",
            "15",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "reconnect failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&pairing).unwrap()).unwrap();
    for field in ["token", "fingerprint"] {
        let mut bad = original.clone();
        bad[field] = "0".repeat(64).into();
        let path = temp.path().join(format!("bad-{field}.json"));
        std::fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
        let output = teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "1",
                "--pairing-file",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(!output.status.success(), "invalid {field} was accepted");
    }
}

/// Saved client credentials must survive a real server restart, and monitor
/// switching must renegotiate dimensions instead of stretching stale frames.
#[test]
#[ignore = "requires local UDP sockets and GStreamer runtime plugins"]
fn persistent_identity_and_monitor_switch() {
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("identity");
    let pairing = identity.join("pairing.json");
    let saved_pairing = temp.path().join("client-pairing.json");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);

    for attempt in 0..2 {
        let (_host_log, log_file) =
            HostLog::create(temp.path().join(format!("host-{attempt}.log")));
        let mut host = Process(
            teleport()
                .args([
                    "host",
                    "--source",
                    "test",
                    "--listen",
                    &address,
                    "--width",
                    "640",
                    "--fps",
                    "30",
                    "--audio-source",
                    "test",
                    "--export-legacy-pairing",
                    "--identity-dir",
                ])
                .arg(&identity)
                .stdout(log_file)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                host.0.try_wait().unwrap().is_none(),
                "host exited during startup"
            );
            if std::fs::read(&pairing)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "host startup timed out");
            std::thread::sleep(Duration::from_millis(50));
        }
        if attempt == 0 {
            std::fs::copy(&pairing, &saved_pairing).unwrap();
        }
        // On restart the pairing already exists before bind; allow startup to
        // finish without modifying the client copy or trusting a new fingerprint.
        std::thread::sleep(Duration::from_millis(500));
        let output = teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "45",
                "--smoke-switch-monitor",
                "--smoke-audio",
                "--pairing-file",
            ])
            .arg(&saved_pairing)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "persistent/switch client attempt {attempt} failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("SMOKE PASS"));
        assert_eq!(
            std::fs::read(&pairing).unwrap(),
            std::fs::read(&saved_pairing).unwrap(),
            "host identity changed across restart"
        );
        // Drop kills and reaps this host before the same port/identity is reused.
        drop(host);
    }
}

/// A private 800x600 Xvfb display and its name (e.g. ":99").
fn xvfb() -> (Process, String) {
    use std::io::BufRead;
    let mut display = Process(
        Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "800x600x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("Xvfb must be installed"),
    );
    let mut number = String::new();
    std::io::BufReader::new(display.0.stdout.take().unwrap())
        .read_line(&mut number)
        .unwrap();
    let name = format!(":{}", number.trim());
    (display, name)
}

/// Starts an X11 host on `display_name` and waits for its pairing file.
fn x11_host(display_name: &str, address: &str, pairing: &std::path::Path) -> Process {
    let mut host = Process(
        teleport()
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("DISPLAY", display_name)
            .args([
                "host",
                "--source",
                "x11",
                "--listen",
                address,
                "--width",
                "640",
                "--fps",
                "30",
                "--pairing-file",
            ])
            .arg(pairing)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    host
}

/// X11 hosts leave the pointer out of the video for clients that draw it
/// locally, and send every shape change (including a hidden cursor).
#[test]
#[ignore = "requires Xvfb, local UDP sockets and GStreamer runtime plugins"]
fn x11_local_cursor_shapes() {
    use std::io::BufRead;
    use x11rb::{
        connection::Connection,
        protocol::xproto::{
            ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, WindowClass,
        },
    };
    let (_display, display_name) = xvfb();
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id().unwrap();
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            800,
            600,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
    connection.map_window(window).unwrap().check().unwrap();
    connection
        .warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 400, 300)
        .unwrap()
        .check()
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let _host = x11_host(&display_name, &address, &pairing);

    // An opted-out client keeps the pointer in the video and gets no shapes.
    let output = teleport()
        .args([
            "client",
            &address,
            "--headless-frames",
            "20",
            "--embedded-cursor",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "embedded-cursor client failed: {stdout}"
    );
    assert!(!stdout.contains("remote cursor"), "{stdout}");

    let mut client = Process(
        teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "100000",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (lines, received) = std::sync::mpsc::channel();
    let stdout = client.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let wait_for = |wanted: &dyn Fn(&str) -> bool, what: &str| -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match received.recv_timeout(left) {
                Ok(line) if wanted(&line) => return line,
                Ok(_) => (),
                Err(_) => panic!("client never logged {what}"),
            }
        }
    };
    // The initial shape (Xvfb's root "X" cursor) arrives on opt-in.
    let initial = wait_for(
        &|line| line.contains("remote cursor "),
        "the initial cursor",
    );
    assert!(
        initial.split_whitespace().any(|word| {
            word.split_once('x')
                .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
                .is_some_and(|(w, h)| (1..=256).contains(&w) && (1..=256).contains(&h))
        }),
        "no cursor size in {initial:?}"
    );

    // A window cursor under the pointer replaces the displayed cursor.
    let font = connection.generate_id().unwrap();
    connection
        .open_font(font, b"cursor")
        .unwrap()
        .check()
        .unwrap();
    let arrow = connection.generate_id().unwrap();
    connection
        .create_glyph_cursor(arrow, font, font, 68, 69, 0, 0, 0, 0xffff, 0xffff, 0xffff)
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_window_attributes(window, &ChangeWindowAttributesAux::new().cursor(arrow))
        .unwrap()
        .check()
        .unwrap();
    wait_for(
        &|line| line.contains("remote cursor ") && !line.contains("hidden"),
        "the changed cursor",
    );

    // A fully transparent cursor (as games set) hides the local pointer.
    let pixmap = connection.generate_id().unwrap();
    connection
        .create_pixmap(1, pixmap, root, 1, 1)
        .unwrap()
        .check()
        .unwrap();
    let gc = connection.generate_id().unwrap();
    connection
        .create_gc(
            gc,
            pixmap,
            &x11rb::protocol::xproto::CreateGCAux::new().foreground(0),
        )
        .unwrap()
        .check()
        .unwrap();
    connection
        .poly_fill_rectangle(
            pixmap,
            gc,
            &[x11rb::protocol::xproto::Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
    let blank = connection.generate_id().unwrap();
    connection
        .create_cursor(blank, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_window_attributes(window, &ChangeWindowAttributesAux::new().cursor(blank))
        .unwrap()
        .check()
        .unwrap();
    wait_for(
        &|line| line.contains("remote cursor hidden"),
        "a hidden cursor",
    );
    assert!(
        client.0.try_wait().unwrap().is_none(),
        "client exited early"
    );
}

#[test]
#[ignore = "requires Xvfb, local UDP sockets and GStreamer runtime plugins"]
fn x11_capture_input_and_native_window() {
    use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};
    let (_display, display_name) = xvfb();
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    // Focus an isolated test window so we can observe XTest key transitions.
    let window = connection.generate_id().unwrap();
    use x11rb::protocol::xproto::{CreateWindowAux, EventMask, InputFocus, WindowClass};
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            800,
            600,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE,
            ),
        )
        .unwrap()
        .check()
        .unwrap();
    connection.map_window(window).unwrap().check().unwrap();
    connection
        .set_input_focus(InputFocus::PARENT, window, 0u32)
        .unwrap()
        .check()
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing.json");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let (_host_log, log_file) = HostLog::create(temp.path().join("host.log"));
    let mut host = Process(
        teleport()
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("DISPLAY", &display_name)
            .args([
                "host",
                "--clipboard",
                "--source",
                "x11",
                "--listen",
                &address,
                "--width",
                "640",
                "--fps",
                "30",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(log_file)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read(&pairing)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_none()
    {
        assert!(host.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = teleport()
        .args([
            "client",
            &address,
            "--headless-frames",
            "30",
            "--smoke-input",
            "--clipboard",
            "--smoke-clipboard",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "input client failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // X11 hosts draw the pointer on the client by default.
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("remote cursor "),
        "no local cursor shape received"
    );
    let mut transitions = Vec::new();
    let mut buttons = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        while let Some(event) = connection.poll_for_event().unwrap() {
            match event {
                x11rb::protocol::Event::KeyPress(e) => transitions.push((e.detail, true)),
                x11rb::protocol::Event::KeyRelease(e) => transitions.push((e.detail, false)),
                x11rb::protocol::Event::ButtonPress(e) => buttons.push((e.detail, true)),
                x11rb::protocol::Event::ButtonRelease(e) => buttons.push((e.detail, false)),
                _ => (),
            }
        }
        if transitions.contains(&(37, false)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "disconnect did not release Ctrl; events: {transitions:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        transitions.contains(&(38, true)) && transitions.contains(&(38, false)),
        "A press/release missing: {transitions:?}"
    );
    // Scrolling (src/scroll.rs): X11 hosts take whole notches only. The
    // wheel notch up is button 4; the trackpad gesture (12 x 5 px down)
    // becomes one 50 px notch down, button 5.
    // Back and forward (SDL X1/X2) arrive as X11 buttons 8 and 9.
    assert_eq!(
        buttons,
        [
            (4, true),
            (4, false),
            (5, true),
            (5, false),
            (8, true),
            (8, false),
            (9, true),
            (9, false)
        ],
        "wheel and side buttons"
    );
    assert!(
        connection
            .query_keymap()
            .unwrap()
            .reply()
            .unwrap()
            .keys
            .iter()
            .all(|byte| *byte == 0)
    );
    let pointer = connection.query_pointer(root).unwrap().reply().unwrap();
    // Absolute move to the centre, then a pointer-lock delta of (+25, -15).
    assert!(
        (pointer.root_x - 424).abs() <= 1 && (pointer.root_y - 284).abs() <= 1,
        "pointer at ({}, {})",
        pointer.root_x,
        pointer.root_y
    );

    // Suspend only our isolated test client, simulating sleep/network loss while
    // Ctrl is held. The host must release it without a clean client disconnect.
    let mut sleeping_client = Process(
        teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "10000",
                "--smoke-input",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let keys = connection.query_keymap().unwrap().reply().unwrap().keys;
        if keys[37 / 8] & (1 << (37 % 8)) != 0 {
            break;
        }
        assert!(
            sleeping_client.0.try_wait().unwrap().is_none(),
            "sleep test client exited before holding Ctrl"
        );
        assert!(Instant::now() < deadline, "sleep test never held Ctrl");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        Command::new("kill")
            .args(["-STOP", &sleeping_client.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let keys = connection.query_keymap().unwrap().reply().unwrap().keys;
        if keys.iter().all(|byte| *byte == 0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "heartbeat timeout did not release held Ctrl"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(sleeping_client);

    let output = teleport()
        .env_remove("WAYLAND_DISPLAY")
        .env("SDL_VIDEODRIVER", "x11")
        .env("DISPLAY", &display_name)
        .args([
            "client",
            &address,
            "--software-renderer",
            "--exit-after-frames",
            "30",
            "--pairing-file",
        ])
        .arg(&pairing)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "native window failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // A systemd service stop sends SIGTERM, not Ctrl+C. Terminate only our own
    // host while its client holds Ctrl and verify graceful input cleanup.
    let mut stopping_client = Process(
        teleport()
            .args([
                "client",
                &address,
                "--headless-frames",
                "10000",
                "--smoke-input",
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let keys = connection.query_keymap().unwrap().reply().unwrap().keys;
        if keys[37 / 8] & (1 << (37 % 8)) != 0 {
            break;
        }
        assert!(
            stopping_client.0.try_wait().unwrap().is_none(),
            "service-stop test client exited before holding Ctrl"
        );
        assert!(
            Instant::now() < deadline,
            "service-stop test never held Ctrl"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        Command::new("kill")
            .args(["-TERM", &host.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = host.0.try_wait().unwrap() {
            assert!(status.success(), "SIGTERM host shutdown failed: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "SIGTERM host shutdown timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        connection
            .query_keymap()
            .unwrap()
            .reply()
            .unwrap()
            .keys
            .iter()
            .all(|byte| *byte == 0),
        "SIGTERM did not release held Ctrl"
    );
}
