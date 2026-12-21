# Manual acceptance checks

## Code-pairing validation (v0.2.1)

Local Linux verification passed: 18 unit tests, three ignored media/pairing tests,
four network/input integrations, and two native UI integrations. The Nix release
package built; all six network/UI tests also passed against its wrapped binary
with development GStreamer discovery paths removed. The GUI pairing test waits
for rendered controls before injecting text, and passed repeated parallel runs.
Physical macOS code-pairing acceptance remains pending.

## Prepare a current test host

Use a LAN or VPN with TCP and UDP 4443 reachable. Start the Linux host from
its graphical session with a persistent identity and create a Teleport
account in **Host settings**. Follow the [setup guide](../README.md).
Keep host and client on the same revision.

## macOS client

Without a Mac, `tools/check-macos.sh` lints the macOS build from Linux with
the command CI runs on macos-15 (`cargo clippy -Zbuild-std --target
aarch64-apple-darwin --all-targets -- -D warnings`, so the unit tests `nix
build` runs are included; C code stubbed). It catches Rust code that only
breaks on macOS, such as Linux-only items used from cross-platform code, and
host-only code that is dead on macOS (gate it with
`#[cfg(target_os = "linux")]`, or `#[cfg(any(test, target_os = "linux"))]`
when cross-platform tests use it); it does not link or compile the C shim,
so a real Mac build is still the final check. Run it before pushing changes
that touch cfg-gated code.

## Ignored tests in CI

CI (`.github/workflows/ci.yml`) runs the ignored suites a GitHub runner can:
`smoke`, `multi_monitor`, `ffmpeg_interop`, `ui`, `host_ui`, `access_smoke`,
`forwarding_smoke`, `package_env` and the binary's own (`cargo test --bin
teleport -- --ignored`, under Xvfb with the flake's Mesa for SDL's OpenGL
renderer). It sets `TELEPORT_TEST_SKIP_UNAVAILABLE=1`: tests that need
`/dev/uinput` or a display then print `SKIPPED <test>: needs ...` and pass;
without it they fail, so a machine that should have the device notices.
Hardware-encoder and portal tests run only with `TELEPORT_TEST_HARDWARE=1` /
`TELEPORT_TEST_PORTAL=1`. Not in CI: `network`, `p2p`, `wake` (user and
network namespaces), `audio_latency` (PipeWire), `virtual_display` (nested
KWin), `mac_surface` (a Mac), and `relay` and `guests`, which are not yet
reliable on a loaded machine.

## Sign-in checks

1. On a fresh desktop, choose **Connect → Teleport account**. Verify that
   **Remember this device** starts checked. Clear it, sign in and verify the
   host fingerprint. Disconnect and confirm another connection asks you to
   sign in. The saved desktop and verified fingerprint can remain.
2. Repeat with **Remember this device** checked. Reopen the launcher and
   confirm **Connect** works without entering the passphrase again. For the
   CLI, run `teleport login HOST:4443 --username work` followed by
   `teleport client HOST:4443`. Verify neither command requires a file path.
3. Open **••• → Sign in again**. On a PAM-enabled Linux host, verify
   **Advanced → System login** gives one session without replacing the
   remembered device. Wrong credentials and changed fingerprints must fail.
4. Create a Quick Support code with **Keyboard and mouse** disabled. Approve
   the helper and verify screen viewing works while input is blocked.
   Repeat with input enabled and test clipboard and host audio separately.
   Denied, expired and used codes must fail. Disconnect and verify that the
   helper cannot reconnect without another code and fresh approval.
5. Upgrade a client with an existing saved desktop. Confirm the previous
   credential still works and a new host setup does not automatically
   export `pairing.json`. Never disable certificate verification.

## Native client checks

1. Run `nix develop`, `cargo build --release --locked`, and `teleport doctor`
   (use `./target/release/teleport` when running a Cargo build).
2. Connect to a `--source test` host. Expect an animated ball in a native SDL
   window. Resize it; the image must retain its aspect ratio.
3. Connect to the real host. Open a blank editor on Linux. Check typing,
   Shift, Ctrl, Option/Alt, Command/Super, arrows, Backspace, and Enter.
4. Check pointer alignment at all four corners, especially with a scaled
   HiDPI host monitor and letterboxing in the client window.
5. Check left/middle/right click, back/forward (e.g. in a browser), dragging and
   two-finger scrolling. Move between two scrollable panes and scroll
   immediately: the host must receive pointer
   motion before the wheel event. Check each notch, both axes, natural direction
   and fast wheel bursts. Trackpads scroll smoothly with macOS momentum on
   portal hosts (whole notches on X11 hosts); see docs/scrolling.md for the
   Mac checklist. Wheels over the local toolbar or letterbox margins must not
   scroll the remote app.
6. Hold a modifier, switch focus away from the client, then return. The host
   must not have a stuck modifier. Repeat by closing the client while holding
   a key, and by interrupting connectivity. Heartbeat timeout is three seconds.
7. Reconnect without restarting the host. A remembered device should connect
   without another password prompt.
8. Check Ctrl+Alt+Q exits locally. Some system-reserved Mac shortcuts are not
   forwarded; keyboard layout and IME parity are not implemented.

## Linux sessions

- KDE Wayland: approve the desired monitors and input in the portal. Confirm video,
  pointer alignment, keys, focus loss and reconnect.
- GNOME Wayland: repeat independently; KDE success does not certify GNOME.
- X11: start from an actual X11 session with `--source x11`. Do not force X11
  capture against XWayland: it cannot capture the complete Wayland desktop.
- Cancel the portal dialog: host should exit with a readable error.
- Stop desktop sharing through the compositor: capture failure should end
  the connection; the client must not continue injecting input silently.

## Performance

Start at `--width 1280 --fps 60 --bitrate 8000`. Record CPU/GPU, host desktop
size/scaling, connection type and observed client FPS. FPS is not latency.
For input-to-display latency, film a local input action and the remote display
with a high-speed camera or use a purpose-built timestamp harness. Do not
compare unsynchronized wall clocks across hosts as one-way latency.

Compare `--encoder software` against `--encoder auto`/`nvidia`/`vaapi`.
Record the selected encoder from the host log rather than assuming a GPU was
used. The client still uploads decoded RGB to SDL. Compare `--fixed-bitrate`
against adaptive mode under controlled congestion; record quality, skipped
groups and input responsiveness, not just displayed FPS.

## Automated checks

`cargo test --test smoke -- --ignored --nocapture` runs:

- Synthetic H.264 over real authenticated MoQ/QUIC and native decoding.
- Reconnection and rejection of incorrect credentials/certificate pins.
- An isolated Xvfb host, real X11 capture, key press/release, pointer motion,
  and release of a deliberately held modifier after disconnect.
- Native SDL window rendering on the isolated display.

These tests do not replace testing on physical macOS graphics/input hardware.

## Local validation recorded 2026-09-22

The original prototype was successfully used Mac-to-Linux by the user, who
reported responsive streaming. That does not certify the new features on macOS.
New local automated checks cover persistent credentials across host restart,
portrait/landscape switching, network Opus PCM decoding, explicit Unicode
clipboard roundtrip, heartbeat release after a SIGSTOPped client, and toolbar
monitor/reconnect/disconnect clicks. NVIDIA and software encode/decode plus
live bitrate changes passed; VA-API is unavailable on this machine.

Final v0.2 local verification: formatting and Clippy (warnings denied), 13 unit
tests, two real media pipeline tests, three network/input integrations, and one
native UI integration all passed. Graceful host SIGTERM also releases held keys.
The optimized Linux Nix package built successfully; its `doctor` and all four
network/native UI integrations passed with development GStreamer discovery paths
removed. Flake evaluation succeeded for Linux/macOS on x86_64 and aarch64; that
is not a cross-platform build or runtime test. No live host/service/firewall was
changed by these tests.

### Still-required real-device acceptance

1. Build the same revision on both machines. Open the Mac launcher, add
   the desktop and sign in with **Teleport account**. Check every toolbar
   button, resizing and fullscreen on Retina.
2. Leave a static Wayland desktop connected for 30 minutes: damage-only capture
   must not be treated as a stalled connection. Type, drag, scroll and switch focus.
3. Sleep/wake the Mac, interrupt Wi-Fi, restore it, and confirm reconnect plus
   release of held keys/buttons. No synthetic input should occur while disconnected.
4. Select multiple real monitors in the Wayland dialog; switch both ways and
   check pointer alignment, including different resolutions/scales. Repeat X11
   with a physical multi-monitor layout. Hotplug requires host restart.
5. Enable an explicit output audio monitor; check playback, mute, and device
   changes. Keep audio at a comfortable level; no microphone should be captured.
6. Enable clipboard on both ends. Explicitly send/get Unicode multiline text,
   then disable sharing and confirm no clipboard transfer occurs.
7. Test `--identity-dir` plus `--restore-token`: approve locally once, stop and
   restart the host, confirm remembered access still works, and record whether
   the compositor restores permission or prompts. Repeat after logout/login;
   do not infer login-screen capture or reboot recovery from a successful restart.

### Original prototype evidence (before these changes)

- Rust formatting, Clippy with warnings denied, and four unit tests passed,
  including recovery of out-of-order control groups.
- Both integration tests passed, including 600 control heartbeats across
  multiple group rotations before the key/pointer checks.
- On the development machine's real KDE Wayland session, portal capture
  streamed 60 frames through MoQ and the native decoder successfully.
- A native accelerated SDL window on that KDE desktop displayed 120 frames
  from the synthetic host and exited normally.
- The Nix Linux package built and its wrapped `doctor` found all plugins.
- Both integration tests also passed against the wrapped release package with
  development-shell GStreamer plugin/scanner variables removed. This includes
  video, reconnect, authentication rejection, X11 input and native rendering.
- Flake package/shell evaluation passed for all four advertised systems.
- The original physical Mac test was subsequently reported successful by the
  user. New Mac code requires another acceptance pass; CI configuration alone
  is not a passing macOS build result.
- Wayland input is implemented through the portal but its real key/button
  behavior still needs manual acceptance testing. Automated input validation
  used an isolated X11 session to avoid typing into the user's real desktop.
