#![cfg(target_os = "linux")]

mod support;

use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    process::{Child, Command, Stdio},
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
    }
    command
}

fn exchange(stream: &mut UnixStream, request: &[u8]) -> Vec<u8> {
    stream
        .write_all(&(request.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(request).unwrap();
    let mut length = [0; 4];
    stream.read_exact(&mut length).unwrap();
    let length = u32::from_be_bytes(length) as usize;
    assert!((1..=65536).contains(&length));
    let mut response = vec![0; length];
    stream.read_exact(&mut response).unwrap();
    response
}

#[test]
#[ignore = "requires local UDP/Unix sockets and GStreamer plugins"]
fn agent_forwarding_uses_authenticated_desktop_and_cleans_up() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let pairing = temp.path().join("pairing.json");
    let local_agent = temp.path().join("local-agent.sock");
    let fake = UnixListener::bind(&local_agent).unwrap();
    let (observed, requests) = std::sync::mpsc::channel();
    // The local agent the client calls: one request, then it goes away.
    let fake_worker = std::thread::spawn(move || {
        let (mut stream, _) = fake.accept().expect("fake agent failed");
        let mut packet = [0; 5];
        stream.read_exact(&mut packet).unwrap();
        assert_eq!(packet, [0, 0, 0, 1, 11]);
        stream.write_all(&[0, 0, 0, 5, 12, 0, 0, 0, 0]).unwrap();
        observed.send(()).unwrap();
    });
    let mut host = Process(
        teleport()
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--allow-ssh-agent",
                "--exit-after-session",
                "--listen",
                support::ANY_PORT,
                "--pairing-file",
            ])
            .arg(&pairing)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (address, mut host_output) = support::host_ready(&mut host.0);
    let mut client = Process(
        teleport()
            .args([
                "client",
                &address,
                "--forward-ssh-agent",
                "--headless-frames",
                "100000",
                "--software-decoder",
                "--pairing-file",
            ])
            .arg(&pairing)
            .env("SSH_AUTH_SOCK", &local_agent)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let line = host_output.expect("the host agent socket", |line| {
        line.contains("SSH agent forwarding enabled") && line.contains("socket=")
    });
    let (_, rest) = line.split_once("socket=").unwrap();
    let forwarded = std::path::PathBuf::from(rest.split_whitespace().next().unwrap());
    let mut stream = UnixStream::connect(&forwarded).unwrap();
    assert_eq!(exchange(&mut stream, &[11]), [12, 0, 0, 0, 0]);
    requests.recv().unwrap();
    fake_worker.join().unwrap();
    // Denied locally on the host, even after the local fake agent has gone away.
    assert_eq!(exchange(&mut stream, &[17]), [5]);
    assert_eq!(exchange(&mut stream, &[27]), [5]);
    client.0.kill().unwrap();
    client.0.wait().unwrap();
    // The host ends the session once it notices the client gone and, with
    // --exit-after-session, says so after the session's state (the
    // forwarded socket with it) is dropped and before it exits.
    host_output.expect("the end of the session", |line| {
        line.contains("the session ended; exiting")
    });
    assert!(!forwarded.exists(), "forwarded socket survived disconnect");
    assert!(!forwarded.parent().unwrap().exists());
}
