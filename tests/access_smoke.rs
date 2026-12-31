#![cfg(target_os = "linux")]

mod support;

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn teleport() -> Command {
    let mut command = Command::new(
        std::env::var_os("TELEPORT_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into()),
    );
    if std::env::var_os("TELEPORT_TEST_BINARY").is_some() {
        for name in [
            "GST_PLUGIN_PATH",
            "GST_PLUGIN_PATH_1_0",
            "GST_PLUGIN_SYSTEM_PATH",
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "GST_PLUGIN_SCANNER",
            "GST_PLUGIN_SCANNER_1_0",
        ] {
            command.env_remove(name);
        }
    }
    command
}
/// Wait for `process` to exit, reading its stdout and stderr to the end
/// (both at once, so that neither pipe can fill and stall it).
fn finish(process: &mut Process) -> (ExitStatus, String, String) {
    let stderr = process.0.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            pipe.read_to_string(&mut text).unwrap();
            text
        })
    });
    let mut stdout = String::new();
    if let Some(mut pipe) = process.0.stdout.take() {
        pipe.read_to_string(&mut stdout).unwrap();
    }
    let stderr = stderr.map_or_else(String::new, |thread| thread.join().unwrap());
    (process.0.wait().unwrap(), stdout, stderr)
}
fn admin(directory: &Path, request: Value) -> Value {
    let mut socket = std::os::unix::net::UnixStream::connect(directory.join("admin.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let bytes = serde_json::to_vec(&request).unwrap();
    socket
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .unwrap();
    socket.write_all(&bytes).unwrap();
    let mut length = [0; 4];
    socket.read_exact(&mut length).unwrap();
    let length = u32::from_be_bytes(length) as usize;
    assert!(length <= 65536);
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).unwrap();
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        response["error"].is_null(),
        "isolated admin operation failed"
    );
    response
}
fn enroll(directory: &Path, address: &str, config: &Path) -> PathBuf {
    let response = admin(directory, json!("OpenPairing"));
    let code = response["code"].as_str().unwrap();
    let mut child = Process(
        teleport()
            .args(["pair", address])
            .env("XDG_CONFIG_HOME", config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(child.0.stdin.take().unwrap(), "{code}").unwrap();
    let (status, stdout, stderr) = finish(&mut child);
    assert!(status.success(), "test code enrollment failed: {stderr}");
    assert!(!stdout.contains(code), "client echoed enrollment code");
    let profiles: Value =
        serde_json::from_slice(&std::fs::read(config.join("teleport/profiles.json")).unwrap())
            .unwrap();
    PathBuf::from(profiles[0]["pairing_file"].as_str().unwrap())
}
fn client(address: &str, credential: &Path, frames: &str) -> Process {
    Process(
        teleport()
            .args(["client", address, "--pairing-file"])
            .arg(credential)
            .args(["--headless-frames", frames, "--software-decoder"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}
fn assert_connects(address: &str, credential: &Path) {
    let mut process = client(address, credential, "12");
    let (status, stdout, stderr) = finish(&mut process);
    assert!(
        status.success() && stdout.contains("SMOKE PASS"),
        "trusted test client failed: {stdout} {stderr}"
    );
}

fn login_and_connect_by_address(address: &str, config: &Path, password: &str) {
    // login reads /dev/tty. Give it a private terminal with echo disabled.
    let mut login = Process(
        Command::new("script")
            .args(["-qe", "-E", "never", "-c"])
            .arg(r#"exec "$TELEPORT_BIN" login "$ADDRESS" --username access_test"#)
            .arg("/dev/null")
            .env("TELEPORT_BIN", teleport().get_program())
            .env("ADDRESS", address)
            .env("XDG_CONFIG_HOME", config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(login.0.stdin.take().unwrap(), "{password}").unwrap();
    let (status, stdout, stderr) = finish(&mut login);
    assert!(status.success(), "CLI login failed: {stdout} {stderr}");
    let profiles: Value =
        serde_json::from_slice(&std::fs::read(config.join("teleport/profiles.json")).unwrap())
            .unwrap();
    let credential = profiles[0]["pairing_file"].as_str().unwrap();
    for output in [stdout, stderr] {
        assert!(
            !output.contains(credential),
            "login printed a credential path"
        );
        assert!(!output.contains(password), "login echoed the password");
    }

    let mut client = Process(
        teleport()
            .args(["client", address, "--headless-frames", "12"])
            .env("XDG_CONFIG_HOME", config)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (status, stdout, stderr) = finish(&mut client);
    assert!(
        status.success() && stdout.contains("SMOKE PASS"),
        "connection by saved address failed: {stdout} {stderr}"
    );
}

/// Exercises revocation through the actual persistent host and pinned QUIC
/// desktop transport, not only an access-record authorization predicate.
#[test]
#[ignore = "requires local TCP/UDP sockets and GStreamer runtime plugins"]
fn managed_active_session_revokes_while_legacy_trust_survives() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let directory = temporary.path().join("host");
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "320",
                "--fps",
                "30",
                "--listen",
                support::ANY_PORT,
                "--export-legacy-pairing",
                "--identity-dir",
            ])
            .arg(&directory)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    // Its admin socket is open by then.
    let (address, mut host_output) = support::host_ready(&mut host.0);
    let legacy = directory.join("pairing.json");
    let legacy_before = std::fs::read(&legacy).unwrap();
    let first = enroll(&directory, &address, &temporary.path().join("first-client"));
    let first_record: Value = serde_json::from_slice(&std::fs::read(&first).unwrap()).unwrap();
    let legacy_record: Value = serde_json::from_slice(&legacy_before).unwrap();
    assert_eq!(first_record["fingerprint"], legacy_record["fingerprint"]);
    assert_ne!(first_record["token"], legacy_record["token"]);
    let first_id = admin(&directory, json!("Status"))["devices"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = enroll(
        &directory,
        &address,
        &temporary.path().join("second-client"),
    );
    assert_eq!(
        admin(&directory, json!("Status"))["devices"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let mut active = client(&address, &first, "100000");
    let mut active_output = support::Output::follow(&mut active.0, "managed client");
    host_output.expect("the managed desktop session", |line| {
        line.contains("native client connected")
    });
    // The client's side of the session is up too.
    active_output.expect("the managed desktop session", |line| {
        line.contains("desktop connected")
    });
    assert!(
        active.0.try_wait().unwrap().is_none(),
        "managed session failed before administrative revocation"
    );
    let revoked_at = Instant::now();
    admin(&directory, json!({"RevokeDevice": {"id": first_id}}));
    let (status, _, stderr) = finish(&mut active);
    let stdout = active_output.finish();
    assert!(
        !status.success(),
        "revoked active session continued successfully"
    );
    assert!(revoked_at.elapsed() < Duration::from_secs(4));
    assert!(
        !stdout.contains("SMOKE PASS") && !stderr.contains("timed out decoding"),
        "client exited from unrelated frame timeout"
    );
    host_output.expect("device access revoked", |line| {
        line.contains("device access revoked")
    });
    assert_connects(&address, &second);
    assert_connects(&address, &legacy);

    // Account configuration must not rotate already trusted code-enrolled
    // devices or legacy credentials.
    let password = "public integration test password 123";
    admin(
        &directory,
        json!({"SetPassword": {"username": "access_test", "password": password}}),
    );
    login_and_connect_by_address(&address, &temporary.path().join("login-client"), password);
    assert_connects(&address, &second);
    admin(
        &directory,
        json!({"SetPassword": {"username": "access_test", "password": "different public integration password 456"}}),
    );
    admin(&directory, json!("DisablePassword"));
    assert_connects(&address, &second);
    admin(&directory, json!("RevokeAllDevices"));
    assert!(
        admin(&directory, json!("Status"))["devices"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for credential in [&first, &second] {
        // Set aside what the host logged so far (an earlier attempt's
        // rejections), as before.
        host_output.text();
        let mut revoked = client(&address, credential, "12");
        assert!(
            !finish(&mut revoked).0.success(),
            "revoked credential reconnected"
        );
        // The host's typed refusal (`refuse_request` in src/host.rs).
        host_output.expect("the typed refusal", |line| {
            line.contains("did not accept the sign-in")
        });
    }
    assert_connects(&address, &legacy);
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        legacy_before,
        "administration rotated legacy host identity"
    );
    assert!(
        host.0.try_wait().unwrap().is_none(),
        "revocation stopped the host"
    );
    // Synthetic capture has no real input device. This test intentionally makes
    // no assertion about physical held-key release or compositor behavior.
}
