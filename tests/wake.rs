#![cfg(target_os = "linux")]
//! Wake-on-LAN and owner power requests (G23) in a private, unprivileged
//! network namespace: a dummy "LAN" interface, `teleport wake-listen` as the
//! sleeping machine's network card, and (for the wake relay) a real relay
//! and host. Magic packets never leave the namespace, so nothing on the real
//! LAN is woken. Needs `unshare -rnm` and `ip` (iproute2, in the dev shell).

use std::process::{Command, Output};

const MAC: &str = "00:1b:21:3c:4d:5e";

fn teleport_binary() -> std::ffi::OsString {
    std::env::var_os("TELEPORT_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into())
}

/// Run `body` in a new user, network and mount namespace with `lan0`
/// (10.9.0.1/24, the default route) and a listener on UDP 9 that expects
/// `packets` magic packets (its output in `$DIR/listen.log`).
fn in_namespace(body: &str, packets: u32) -> (Output, String, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let script = format!(
        r#"set -eu
# This namespace's interfaces in /sys (the host reads its MAC there).
mount -t sysfs none /sys
ip link set lo up
ip link add lan0 type dummy
ip addr add 10.9.0.1/24 dev lan0
ip link set lan0 up
ip route add default dev lan0
pids=""
cleanup() {{ for pid in $pids; do kill $pid 2>/dev/null || true; done; wait 2>/dev/null || true; }}
trap cleanup EXIT
# A process's output, written to the fifo $1: copied to the log $2, and for
# each glob pattern in turn ($3...) the first whole line matching it (or
# EOF if the process ended first) is sent through the fifo $1.lines, which
# the script holds open read-write so that sending never blocks.
# `next FD WHAT LOG` reads the next such line into $LINE (blocking),
# failing with WHAT on EOF.
follow() {{
    out=$1; log=$2; shift 2
    {{
        for pattern in "$@"; do
            found=EOF
            while IFS= read -r line; do
                printf '%s\n' "$line" >>"$log"
                case $line in $pattern) found=$line; break;; esac
            done
            printf '%s\n' "$found" >"$out.lines"
        done
        cat >>"$log"
    }} <"$out" &
}}
next() {{
    IFS= read -r LINE <&"$1"
    [ "$LINE" != EOF ] || {{ echo "$2" >&2; cat "$3" >&2; exit 90; }}
}}
mkfifo "$DIR/listen.out" "$DIR/listen.out.lines"
exec 5<>"$DIR/listen.out.lines"
"$TELEPORT" wake-listen --port 9 --count {packets} --timeout 30 >"$DIR/listen.out" 2>&1 &
listener=$!
pids="$pids $listener"
follow "$DIR/listen.out" "$DIR/listen.log" "*LISTENING*"
next 5 "listener not ready" "$DIR/listen.log"
{body}
wait $listener
"#
    );
    let output = Command::new("unshare")
        .args(["-rnm", "sh", "-c", &script])
        .env("TELEPORT", teleport_binary())
        .env("DIR", temp.path())
        .env_remove("TELEPORT_RELAY_KEY")
        .output()
        .expect("unshare is required for wake tests");
    let listened = std::fs::read_to_string(temp.path().join("listen.log")).unwrap_or_default();
    (output, listened, temp)
}

fn describe(output: &Output, listened: &str, temp: &tempfile::TempDir) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}\nlistener:\n{listened}\nhost:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        std::fs::read_to_string(temp.path().join("host.log")).unwrap_or_default()
    )
}

#[test]
#[ignore = "requires unprivileged user/network/mount namespaces and iproute2"]
fn magic_packets_reach_the_lan_from_the_client() {
    // The limited broadcast and lan0's subnet broadcast (10.9.0.255),
    // given again explicitly: still sent once.
    let (output, listened, temp) = in_namespace(
        &format!(r#""$TELEPORT" wake --mac {MAC} --broadcast 10.9.0.255"#),
        2,
    );
    let detail = describe(&output, &listened, &temp);
    assert!(output.status.success(), "{detail}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("to 2 address(es)"),
        "{detail}"
    );
    assert_eq!(
        listened
            .lines()
            .filter(|line| line.starts_with(&format!("WAKE {MAC} from")))
            .count(),
        2,
        "{detail}"
    );
    assert!(!listened.contains("IGNORED"), "{detail}");
}

/// A relay, and a host on lan0 acting as wake relay that suspends on
/// request, all inside the namespace (its own: fixed ports are safe). The
/// fake suspend command prints `SUSPEND-COMMAND-RAN` to the host's output;
/// set `$runs` to that pattern once for each suspend the body waits for
/// (`next 7 ...`).
const HOST: &str = r#"
mkfifo "$DIR/relay.out" "$DIR/relay.out.lines" "$DIR/host.out" "$DIR/host.out.lines"
exec 6<>"$DIR/relay.out.lines" 7<>"$DIR/host.out.lines"
"$TELEPORT" relay --listen 127.0.0.1:4444 --key relay-key >"$DIR/relay.out" 2>&1 &
pids="$pids $!"
follow "$DIR/relay.out" "$DIR/relay.log" "RELAY FINGERPRINT *"
next 6 "relay not ready" "$DIR/relay.log"
pin=${LINE#RELAY FINGERPRINT }
"$TELEPORT" host --source test --encoder software --listen 127.0.0.1:4443 --width 640 \
    --export-legacy-pairing --identity-dir "$DIR/id" --p2p-listen 127.0.0.1:0 \
    --relay moqt://127.0.0.1:4444 --relay-fingerprint "$pin" --relay-key relay-key \
    --wake-relay --allow-suspend --suspend-command "echo SUSPEND-COMMAND-RAN" \
    >"$DIR/host.out" 2>&1 &
pids="$pids $!"
# Whole lines: the host's own log line names the command too.
follow "$DIR/host.out" "$DIR/host.log" "*connected to relay*" $runs
next 7 "host not ready" "$DIR/host.log"
relay_args="--relay moqt://127.0.0.1:4444 --relay-fingerprint $pin --relay-key relay-key"
"#;

#[test]
#[ignore = "requires unprivileged user/network/mount namespaces, iproute2 and GStreamer plugins"]
fn wake_relay_and_suspend_through_the_end_to_end_relay() {
    let body = format!(
        r#"runs="SUSPEND-COMMAND-RAN SUSPEND-COMMAND-RAN"
{HOST}
# Through the relay only: the direct address is unreachable.
"$TELEPORT" wake --mac {MAC} --no-local --via 127.0.0.1:9 \
    --via-pairing-file "$DIR/id/pairing.json" $relay_args --route relay
echo WAKE-RELAYED
# Owner suspend, through the relay and directly.
"$TELEPORT" suspend 127.0.0.1:9 --pairing-file "$DIR/id/pairing.json" $relay_args --route relay
next 7 "the host did not suspend" "$DIR/host.log"
echo SUSPENDED-RELAYED
"$TELEPORT" suspend 127.0.0.1:4443 --pairing-file "$DIR/id/pairing.json"
next 7 "the host did not suspend" "$DIR/host.log"
echo SUSPENDED-DIRECT
# A credential the host does not know gets nothing.
sed 's/"token": *"[0-9a-f]*"/"token":"{token}"/' "$DIR/id/pairing.json" >"$DIR/stranger.json"
chmod 600 "$DIR/stranger.json"
if "$TELEPORT" suspend 127.0.0.1:4443 --pairing-file "$DIR/stranger.json"; then
    echo STRANGER-ACCEPTED
fi
"#,
        token = "0".repeat(64)
    );
    // The host sends the limited broadcast and lan0's subnet broadcast.
    let (output, listened, temp) = in_namespace(&body, 2);
    let detail = describe(&output, &listened, &temp);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{detail}");
    assert!(
        stdout.contains(&format!(
            "Wake relay 127.0.0.1:9: sent a magic packet for {MAC}"
        )),
        "{detail}"
    );
    assert!(stdout.contains("WAKE-RELAYED"), "{detail}");
    assert_eq!(
        listened
            .lines()
            .filter(|line| line.starts_with(&format!("WAKE {MAC} from 10.9.0.1:")))
            .count(),
        2,
        "{detail}"
    );
    assert!(stdout.contains("suspending in 2 s"), "{detail}");
    assert!(stdout.contains("SUSPENDED-RELAYED"), "{detail}");
    assert!(stdout.contains("SUSPENDED-DIRECT"), "{detail}");
    assert!(!stdout.contains("STRANGER-ACCEPTED"), "{detail}");
    let host = std::fs::read_to_string(temp.path().join("host.log")).unwrap_or_default();
    // The host reported its LAN card, and never captured for a command.
    assert!(
        host.contains("mac=") && host.contains("network=\"10.9.0.1/24\""),
        "{detail}"
    );
    assert!(host.contains("relayed host command"), "{detail}");
    assert!(!host.contains("client disconnected"), "{detail}");
}

#[test]
#[ignore = "requires unprivileged user/network/mount namespaces, iproute2 and GStreamer plugins"]
fn hosts_refuse_power_requests_they_were_not_given() {
    let body = format!(
        r#"
mkfifo "$DIR/host.out" "$DIR/host.out.lines"
exec 7<>"$DIR/host.out.lines"
"$TELEPORT" host --source test --encoder software --listen 127.0.0.1:4443 --width 640 \
    --export-legacy-pairing --identity-dir "$DIR/id" >"$DIR/host.out" 2>&1 &
pids="$pids $!"
# Printed once it accepts connections (its pairing file written).
follow "$DIR/host.out" "$DIR/host.log" "HOST ADDRESS *"
next 7 "host not ready" "$DIR/host.log"
"$TELEPORT" suspend 127.0.0.1:4443 --pairing-file "$DIR/id/pairing.json" && echo SUSPEND-ACCEPTED
"$TELEPORT" wake --mac {MAC} --no-local --via 127.0.0.1:4443 \
    --via-pairing-file "$DIR/id/pairing.json" && echo WAKE-ACCEPTED
# Let the listener finish: this machine's own packet.
"$TELEPORT" wake --mac {MAC} >/dev/null
"#
    );
    let (output, listened, temp) = in_namespace(&body, 2);
    let detail = describe(&output, &listened, &temp);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{detail}");
    assert!(stdout.contains("does not suspend on request"), "{detail}");
    assert!(stdout.contains("is not a wake relay"), "{detail}");
    assert!(
        !stdout.contains("SUSPEND-ACCEPTED") && !stdout.contains("WAKE-ACCEPTED"),
        "{detail}"
    );
    // The host sent nothing; only the client's own packets arrived.
    let host = std::fs::read_to_string(temp.path().join("host.log")).unwrap_or_default();
    assert!(!host.contains("as wake relay"), "{detail}");
    assert!(host.contains("host command"), "{detail}");
}

/// Wake relaying and suspend are the owner's (docs/guests.md): a guest
/// device enrolled through an invite, with every permission, is refused
/// both, directly and through the relay; the owner then still gets both.
#[test]
#[ignore = "requires unprivileged user/network/mount namespaces, iproute2 and GStreamer plugins"]
fn guests_are_refused_owner_power_requests() {
    let body = format!(
        r#"runs=SUSPEND-COMMAND-RAN
{HOST}
"$TELEPORT" host-admin --identity-dir "$DIR/id" create-invite --name Mallory --uses 1 \
    --minutes 10 --permissions view,gamepad,keyboard-mouse,clipboard,microphone >"$DIR/invite.json"
link=$(sed -n 's/.*"invite": *"\([^"]*\)".*/\1/p' "$DIR/invite.json")
[ -n "$link" ] || {{ cat "$DIR/invite.json" >&2; exit 93; }}
echo "$link" | XDG_CONFIG_HOME="$DIR/guest" "$TELEPORT" pair 127.0.0.1:4443 >"$DIR/pair.log" 2>&1 \
    || {{ cat "$DIR/pair.log" >&2; exit 94; }}
guest=$(grep -o '"pairing_file": *"[^"]*"' "$DIR/guest/teleport/profiles.json" | sed 's/.*: *"\(.*\)"/\1/')
[ -s "$guest" ] || {{ echo "no guest credential" >&2; exit 95; }}
"$TELEPORT" suspend 127.0.0.1:4443 --pairing-file "$guest" 2>&1 && echo GUEST-SUSPEND-ACCEPTED
"$TELEPORT" suspend 127.0.0.1:9 --pairing-file "$guest" $relay_args --route relay 2>&1 \
    && echo GUEST-SUSPEND-RELAYED-ACCEPTED
"$TELEPORT" wake --mac {MAC} --no-local --via 127.0.0.1:4443 --via-pairing-file "$guest" 2>&1 \
    && echo GUEST-WAKE-ACCEPTED
"$TELEPORT" wake --mac {MAC} --no-local --via 127.0.0.1:9 --via-pairing-file "$guest" \
    $relay_args --route relay 2>&1 && echo GUEST-WAKE-RELAYED-ACCEPTED
# The owner still may: through the relay (the listener's two packets).
"$TELEPORT" wake --mac {MAC} --no-local --via 127.0.0.1:9 \
    --via-pairing-file "$DIR/id/pairing.json" $relay_args --route relay && echo OWNER-WAKE
"$TELEPORT" suspend 127.0.0.1:4443 --pairing-file "$DIR/id/pairing.json"
next 7 "the host did not suspend" "$DIR/host.log"
echo SUSPENDED-FOR-OWNER
"#
    );
    let (output, listened, temp) = in_namespace(&body, 2);
    let detail = describe(&output, &listened, &temp);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{detail}");
    for refused in [
        "GUEST-SUSPEND-ACCEPTED",
        "GUEST-SUSPEND-RELAYED-ACCEPTED",
        "GUEST-WAKE-ACCEPTED",
        "GUEST-WAKE-RELAYED-ACCEPTED",
    ] {
        assert!(!stdout.contains(refused), "{refused}\n{detail}");
    }
    assert_eq!(
        stdout
            .matches("only the owner's devices may ask this")
            .count(),
        4,
        "{detail}"
    );
    assert!(stdout.contains("OWNER-WAKE"), "{detail}");
    assert!(stdout.contains("SUSPENDED-FOR-OWNER"), "{detail}");
    // Only the owner's wake reached the LAN.
    assert_eq!(
        listened
            .lines()
            .filter(|line| line.starts_with(&format!("WAKE {MAC} from 10.9.0.1:")))
            .count(),
        2,
        "{detail}"
    );
    let host = std::fs::read_to_string(temp.path().join("host.log")).unwrap_or_default();
    assert_eq!(host.matches("owner=false").count(), 4, "{detail}");
    // A suspend the guests' requests had scheduled would have run (2 s
    // after them) before the owner's, which the script waited for: the
    // command ran once, for the owner.
    assert_eq!(
        host.lines()
            .filter(|line| *line == "SUSPEND-COMMAND-RAN")
            .count(),
        1,
        "{detail}"
    );
    assert_eq!(
        host.matches("suspending at the owner's request").count(),
        1,
        "{detail}"
    );
    assert_eq!(host.matches("as wake relay").count(), 1, "{detail}");
}
