#![cfg(target_os = "linux")]
//! A supervisor's view of a host (docs/supervision.md): the events file
//! and a host that exits when its session ends.

mod support;

use std::process::{Command, Stdio};

fn teleport() -> Command {
    Command::new(
        std::env::var_os("TELEPORT_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into()),
    )
}

fn events(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("an events line is one JSON object"))
        .collect()
}

#[test]
#[ignore = "requires local UDP sockets and GStreamer plugins"]
fn events_follow_the_session_and_the_host_exits_after_it() {
    let temp = tempfile::tempdir().unwrap();
    let events_file = temp.path().join("events.jsonl");
    let mut host = teleport()
        .args(["host", "--source", "test", "--encoder", "software"])
        .args(["--listen", support::ANY_PORT, "--width", "640"])
        .args(["--export-legacy-pairing", "--identity-dir"])
        .arg(temp.path().join("identity"))
        .arg("--events-file")
        .arg(&events_file)
        .arg("--exit-after-session")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The host writes its `ready` event just after this line; the events
    // are checked once it has exited.
    let (address, mut host_output) = support::host_ready(&mut host);
    // The host is still running before any session.
    assert!(host.try_wait().unwrap().is_none());

    let client = support::run(
        teleport()
            .args(["client", &address, "--pairing-file"])
            .arg(temp.path().join("identity/pairing.json"))
            .args(["--headless-frames", "30", "--software-decoder"]),
        "client",
    );
    assert!(
        String::from_utf8_lossy(&client.stdout).contains("SMOKE PASS"),
        "client failed: {}",
        String::from_utf8_lossy(&client.stdout)
    );

    // The host exits after its session (its stdout closes as it does).
    host_output.finish();
    let status = support::wait_exit(&mut host, "host after its session");
    assert!(status.success(), "host exit status {status}");
    let pairing: serde_json::Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("identity/pairing.json")).unwrap())
            .unwrap();
    let ready = &events(&events_file)[0];
    assert_eq!(ready["event"], "ready");
    assert_eq!(ready["fingerprint"], pairing["fingerprint"]);
    assert_eq!(ready["address"], address.as_str());
    let names: Vec<String> = events(&events_file)
        .iter()
        .map(|e| {
            assert!(e["at"].as_u64().is_some_and(|at| at > 1_700_000_000_000));
            e["event"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        names,
        ["ready", "session_joined", "session_left", "exiting"],
        "events: {names:?}"
    );
    let joined = &events(&events_file)[1];
    assert_eq!(joined["role"], "owner");
    assert_eq!(joined["transport"], "direct");
}
