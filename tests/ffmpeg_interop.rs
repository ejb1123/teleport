#![cfg(target_os = "linux")]

mod support;

use std::process::{Child, Command, Stdio};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires loopback sockets and legacy GStreamer codecs"]
fn direct_and_legacy_codecs_interoperate_in_both_directions() {
    for codec in ["h264", "h265"] {
        for (host_backend, client_backend) in [("ffmpeg", "gstreamer"), ("gstreamer", "ffmpeg")] {
            let temporary = tempfile::tempdir().unwrap();
            let pairing = temporary.path().join("pairing.json");
            let mut host = Process(
                Command::new(env!("CARGO_BIN_EXE_teleport"))
                    .env("TELEPORT_VIDEO_BACKEND", host_backend)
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
                        "--listen",
                        support::ANY_PORT,
                        "--pairing-file",
                    ])
                    .arg(&pairing)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let (address, _host_output) = support::host_ready(&mut host.0);
            let client = Command::new(env!("CARGO_BIN_EXE_teleport"))
                .env("TELEPORT_VIDEO_BACKEND", client_backend)
                .args([
                    "client",
                    &address,
                    "--codec",
                    codec,
                    "--software-decoder",
                    "--width",
                    "640",
                    "--headless-frames",
                    "15",
                    "--pairing-file",
                ])
                .arg(&pairing)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            // The client exits after its frames (or on failure).
            let result = client.wait_with_output().unwrap();
            let log = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && log.contains("SMOKE PASS"),
                "{host_backend} -> {client_backend} {codec}: {log} {}",
                String::from_utf8_lossy(&result.stderr)
            );
            if client_backend == "ffmpeg" {
                assert!(log.contains("ffmpeg:"), "wrong decoder backend: {log}");
            }
        }
    }
}
