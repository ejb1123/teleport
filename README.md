# Teleport

A native, low-latency remote desktop and game-streaming app for **Linux hosts**
and **macOS / Linux clients**, with a [Windows x64 client preview](docs/windows.md), written in Rust. A [direct host preview](#direct-host-preview) also runs on macOS and Windows. On supported Linux hosts, video goes straight from the
GPU (DMA-BUF capture into NVENC or VA-API) over [Media over QUIC](https://moq.dev/),
end-to-end encrypted, with no cloud account, browser or hosted service in the
middle. A self-hosted or public MoQ relay (including Cloudflare's) is optional,
for hosts you can't reach directly.

> **Status: experimental.** It is used daily on one KDE Plasma 6 / NVIDIA
> host. Much more is covered by automated tests than by real hardware; the
> table below says which is which. Expect rough edges.

## Highlights

- **Fast path:** zero-copy capture → NVENC / VA-API encode, zero-copy CUDA /
  VA-API presentation on Linux clients; up to 240 FPS negotiated from the
  client's display; VRR-friendly presentation; per-stage latency in the F8
  overlay.
- **Codecs:** H.264, H.265 and AV1 chosen automatically from what both ends
  decode in hardware; optional 4:4:4 (sharp text) and 10-bit; experimental
  HDR10 on patched KWin hosts.
- **Networks:** delay-based rate control with resolution / FPS step-down on
  narrow links, intra refresh instead of keyframe bursts, direct QUIC,
  peer-to-peer hole punching across NATs, or an end-to-end encrypted relay
  (self-hosted `teleport relay`, or Cloudflare's MoQ relay).
- **Input:** local cursor, automatic pointer lock for games, smooth
  trackpad scrolling with macOS momentum, keyboard capture, kept-local
  hotkeys, gamepads with rumble, and DualShock 4 / DualSense emulation
  (touchpad, motion, lightbar).
- **Desktop:** multiple monitors, virtual displays and privacy mode (KDE;
  on macOS hosts a black screen while connected),
  clipboard, desktop audio (Opus or PCM), microphone passthrough,
  Wake-on-LAN and opt-in unattended start.
- **Access** includes a local Teleport account per host, optional remembered
  devices, one-session Quick Support and optional Linux system login. Guest
  invitations support per-guest permissions and live approval.

## What has been verified where

| Area | Real hardware | Automated tests only | Not yet |
|---|---|---|---|
| Linux host (KDE Wayland, NVIDIA RTX 3080, Intel UHD 630) | ✅ daily use | | AMD, GNOME, wlroots |
| Linux client | ✅ | | |
| macOS and Windows direct hosting | | Synthetic video over QUIC, Windows capture under Wine | Physical capture, permissions and hardware encoding |
| Windows x64 client preview | | Wine tests | Physical Windows, GPU drivers and display latency |
| macOS client | ✅ connects and streams | scrolling feel, Metal paths | Apple AV1, 4:4:4 |
| Zero-copy capture / NVENC / Intel VA-API | ✅ | | AMD |
| Intel Quick Sync H.264 and HEVC encode/decode | ✅ | | GPU-resident capture |
| Relay (self-hosted) and peer-to-peer | | ✅ namespaces, NAT emulation | real-world NATs at scale |
| Cloudflare MoQ relay | ✅ live public relay | | provisioned relays |
| Guests, approval, invites | | ✅ multi-client tests | real multi-user sessions |
| Virtual display / privacy mode | | ✅ nested KWin | real monitors |
| DualShock / DualSense emulation | | ✅ VM with hid-playstation | physical controllers |
| AV1 | ✅ hardware decode | software encode | hardware encode |
| Installers (AppImage, .deb, .rpm, Flatpak) | | ✅ distro containers | macOS `.app` signing |

The full feature list, how each item was tested and what is still open is
in [docs/status.md](docs/status.md) and the review tracker
[docs/review-2026-10.md](docs/review-2026-10.md). A feature-by-feature
comparison with Parsec is in [docs/parsec-comparison.md](docs/parsec-comparison.md).

## Quick start

With [Nix](https://nixos.org/download/) (flakes enabled), on both machines:

```sh
git clone https://github.com/ejb1123/teleport && cd teleport
nix build
./result/bin/teleport            # opens the launcher
```

On the Linux host, start sharing from the graphical session and approve
any desktop permission prompt.

```sh
nix run . -- host --listen 0.0.0.0:4443 \
  --identity-dir "$HOME/.local/state/teleport/host"
```

In a second host terminal, run `nix run . -- host-admin set-password work`
and enter a unique passphrase of at least 12 characters twice. This sets up
the host's single local Teleport account with username `work`. Skip this step
if already configured.

In the client's launcher, **Add desktop** with the host's `address:4443`,
then choose **Connect**. **Teleport account** is the default. Enter the host's
Teleport username and passphrase. **Remember this device** is checked by
default. Clear it on a shared computer to sign in for one session. Verify the
first-contact fingerprint against **Host settings**. For one-time help, see [Quick Support](docs/access.md#quick-support).

Open **•••** on the desktop row for relay settings, sign-in, available power controls, **Edit** (name and address) and **Delete**. Delete asks first, then removes the desktop's saved sign-in and relay key from this computer; remove the device on the host as well. A new address keeps the desktop's approved host identity, so a different computer at that address is refused. **Stream settings** at the bottom edits the selected desktop's own settings, used for its next connection; a desktop without its own uses the defaults, and **Use defaults** returns to them. The native egui launcher uses software rendering on macOS and Linux. It reads the system appearance on startup and focus, with an optional `TELEPORT_THEME=light` or `dark` override.

NixOS users can use the module instead
(`services.teleport-desktop`, see [docs/distribution.md](docs/distribution.md)),
and there are AppImage, .deb, .rpm and Flatpak builds for other distributions.
Detailed walkthroughs follow below.

## Documentation

| Topic | Docs |
|---|---|
| Install and packages | [distribution](docs/distribution.md) |
| Sign-in and support | [accounts and Quick Support](docs/access.md), [system login](docs/system-login.md), [legacy CLI codes](docs/pairing.md) |
| Guests and shared sessions | [guests](docs/guests.md) |
| Session tickets and optional OIDC sign-in | [tickets](docs/tickets.md), [group policies](docs/issuer.md), [audit dashboard](docs/host-audit.md) |
| Android and browser access | [Installable web app and touch controls](web/client/README.md) |
| Running a host from a supervisor | [supervision](docs/supervision.md) |
| Relay, peer-to-peer, Cloudflare | [relay](docs/relay.md) |
| Codecs, zero-copy, AV1/4:4:4/10-bit | [ffmpeg](docs/ffmpeg.md), [hdr](docs/hdr.md) |
| Performance, latency and recording metrics | [performance](docs/performance.md), [Prometheus metrics](docs/metrics.md) |
| Input: cursor, scrolling, keyboard, gamepads | [cursor](docs/cursor.md), [scrolling](docs/scrolling.md), [keyboard capture](docs/keyboard-capture.md), [gamepad](docs/gamepad.md) |
| Audio and microphone | [audio](docs/audio.md) |
| Displays: multi-monitor, virtual, privacy | [multi-monitor](docs/multi-monitor.md), [virtual display](docs/virtual-display.md) |
| Kiosks without a portal or X server: KMS capture | [KMS capture](docs/kms-capture.md) |
| Wake-on-LAN and unattended start | [wake and unattended](docs/wake-and-unattended.md) |
| Testing | [testing](docs/testing.md) |
| Open work and known bugs | [to do later](docs/todo.md) |

## License

MIT. See [LICENSE](LICENSE).

Builds that link FFmpeg's libx264 or libx265 are GPL as distributed,
because those encoders are GPL. Build without them (hardware encoders
only: NVENC, VA-API, QSV) to ship an MIT-only binary.

## Installing without Nix

Each tagged release on [GitHub Releases](https://github.com/ejb1123/teleport/releases)
has packages that run without Nix, tested on stock images of the
distributions below. Replace `VERSION` with the release's version; details,
host setup and what each package installs are in
[installation and distribution](docs/distribution.md).

```sh
# Debian 12/13, Ubuntu 22.04/24.04
sudo apt install ./teleport_VERSION-1_amd64.deb
# Fedora
sudo dnf install ./teleport-VERSION-1.x86_64.rpm
# openSUSE Tumbleweed / Leap (the packages are not signed yet)
sudo zypper install --allow-unsigned-rpm ./teleport-VERSION-1.x86_64.rpm
# Arch, CachyOS, Manjaro, EndeavourOS (or the AUR package teleport-desktop-bin)
sudo pacman -U ./teleport-desktop-bin-VERSION-1-x86_64.pkg.tar.zst
# Any glibc Linux: AppImage, or the tarball (run teleport-VERSION-x86_64-linux/AppRun)
chmod +x Teleport-VERSION-x86_64.AppImage && ./Teleport-VERSION-x86_64.AppImage
# Linux client only, sandboxed
flatpak install --user ./Teleport-VERSION-x86_64.flatpak
# macOS 14+ (client): open Teleport-VERSION-arm64.dmg (Intel: -x86_64.dmg), or
brew install --cask ejb1123/teleport/teleport-desktop
```

GPU drivers come from the installed system. Releases until notarisation is
set up are ad-hoc signed on macOS: right-click → Open the first time. The
quick start below uses Nix directly; `nix build .#appimage` (`.#deb`,
`.#rpm`, `.#tarball`) builds the same packages from source.

## Quick start: Linux → Mac

Clone this repository on both machines and install Nix with flakes enabled.
The locked flake covers x86_64/aarch64 Linux and Intel/Apple Silicon macOS.
The initial build downloads and compiles dependencies and can take several minutes.

On the **Linux machine**, from a terminal inside your graphical session:

```sh
nix run . -- doctor
nix run . -- host --listen 0.0.0.0:4443 \
  --identity-dir "$HOME/.local/state/teleport/host" \
  --restore-token "$HOME/.local/state/teleport/host/portal-restore.json"
```

On Wayland, choose the **monitors you want to share** in the local permission dialog and grant
keyboard/mouse control. The host uses the RemoteDesktop/ScreenCast portals and
PipeWire directly; it does not capture through XWayland. `--source auto` selects
the portal for Wayland and X11 capture/XTest for an X11 session. `--source kms` reads the
framebuffer a display shows, for kiosk compositors with neither (view-only,
needs `CAP_SYS_ADMIN`; [KMS capture](docs/kms-capture.md)).

Allow **UDP 4443** for streaming and **TCP 4443** for password or code enrollment
from your Mac through the host firewall. Teleport does not
change firewall rules. On NixOS, for example, add this to your own configuration
and rebuild (restrict access to your trusted interface/network as appropriate):

```nix
networking.firewall.allowedUDPPorts = [ 4443 ];
networking.firewall.allowedTCPPorts = [ 4443 ]; # password / code enrollment
```

On the **Linux host**, open **Host settings**, enter a Teleport username and
a unique passphrase of at least 12 characters twice, then choose **Save account**.
For a new host, the equivalent command in a second terminal is
`nix run . -- host-admin set-password work`. Keep the host running. If an
account already exists, use it. Changing the password revokes devices enrolled
with the previous password.

On the **Mac**, run the native client.

```sh
nix run .
```

Choose **Add desktop**, enter a name and `LINUX_IP:4443`, then save it.
Choose **Connect**, enter the host's **Teleport account** credentials, then
**Continue**. Compare the full SHA-256 fingerprint with **Host settings** on
Linux before accepting. Leave **Remember this device** checked to save
revocable access and use **Connect** next time. Clear it to sign in for one
session. The launcher can retain the verified fingerprint in either case.
It never saves the passphrase. Investigate any certificate change before
removing existing trust.

The other sign-in choices are under **Connect** or **••• → Sign in again**.

- **Quick Support** gives a helper one approved guest session of up to an hour.
  Open **Host settings → Quick Support**, choose permissions and select
  **Create support code**. For screen viewing without remote control, run
  `teleport host-admin open-support --view-only` on the host instead.
  Share the six digits privately and approve the expected request.
  See [permissions and limits](docs/access.md#quick-support).
- **Advanced → System login** uses the running desktop user's Linux credentials
  for one session on a [PAM-enabled host](docs/system-login.md).

Click inside the native window to control the remote desktop. Keyboard events
use physical key positions; the host keyboard layout determines the characters.
Mac Command maps to Linux Super, Option maps to Alt. Some OS shortcuts remain
local. **Ctrl+Alt+Q** quits the client locally. Losing window focus releases all
remote keys/buttons; disconnects and expired heartbeats do the same on the host.

The **floating toolbar** sits over the top center of the desktop and follows
the selector’s light or dark appearance. Hiding it leaves the video and pointer
mapping unchanged. Move the pointer to the top center to show the toolbar again.
Use its buttons to change monitor, mute audio, view statistics, open stream
settings, bind the keyboard, map local displays, send or receive clipboard
text, enter fullscreen, reconnect, or disconnect. Hover over a button for its
action. Toolbar clicks stay local. A failed connection offers **Retry** and
**Cancel**.

**Stream settings** (the sliders button, or **Ctrl+Alt+O**; Control+Option+O
on macOS) changes the running session: every setting the launcher passes to
`teleport client`, from codec and bitrate to scrolling and kept keys. Arrow
keys choose and change a row (or click it; right-click goes back), Esc
closes. Local settings apply at once. Rows marked ⇄ (width, frame rate,
bitrate, encoder preset, host display) go to the host, and the row says
whether it applied them; an older host that cannot change the encoder preset
mid-session says *not applied* and keeps streaming. Rows marked ↻ (codec,
4:4:4, 10-bit, HDR, decoder, vsync, audio quality, speakers, microphone) are
fixed when a session starts: choose them, then **Apply and reconnect**; the
client reconnects with them in a few seconds. Changes last until the client
closes; the launcher's saved settings are not changed. See
[keyboard capture](docs/keyboard-capture.md#stream-settings-panel).

Select **1:1** in the toolbar or start the native client with `--pixel-perfect`
to center the decoded image at its original pixel size on each display. This
avoids enlarging text on high-DPI screens. If the stream is larger than the
window, the viewer shrinks it to keep the entire desktop accessible. Select
**1:1** again to return to the default fit mode. The F8 session page shows
the actual video size in display pixels. This setting changes only local
presentation and cannot restore detail already lost during encoding.

Stop the host with Ctrl+C. Keep the same private `--identity-dir` across
restarts to preserve the certificate and remembered access. Teleport does
not automatically export a shared login file. Existing credentials still work.
Use **Host settings** to revoke individual devices. Existing copies of the
legacy shared host credential require rotating the entire host identity to
invalidate them. See [revocation details](docs/access.md#pairing-and-revocation).

`--restore-token` requests remembered Wayland permission, **not** a bypass:
your compositor may prompt again. Only already-authorized monitors can be
switched. Monitor hotplug needs a host restart. The host attaches to a
logged-in graphical session; for access after a reboot, NixOS `unattended`
logs in automatically and locks at once, and the launcher can wake a sleeping
host (Wake-on-LAN) and put it to sleep. See
[wake and unattended start](docs/wake-and-unattended.md).

## Audio, clipboard and quality

The launcher defaults to **Match client** size, **Match display** frame rate and
**Auto bitrate**: the client tells the host its window size (physical pixels)
and its display's refresh rate, and the host streams at the lowest of that
rate, its own monitor's refresh rate (X11, or what the KWin screencast states)
and the user's cap, up to 240 FPS, at the largest size of the host monitor's
aspect ratio that fits the window (never upscaled). Moving the window to another
display, a mode change, fullscreen or a resize renegotiates once it has settled
for a second, and only if the stream would change (a resize by 10% or more).
Explicit choices remain: native, 1080p-, 1440p-, 720p- or 4K-width; 60, 120,
144, 165, 180 or 240 FPS (a cap); 8/20/40/80 Mbps; H.264/H.265/AV1. Auto bitrate is
based on a 20 Mbps minimum and scales with pixel count and refresh rate.
Examples include 20 Mbps at 1080p60, 44.8 Mbps at 4K60 and 59.7 Mbps at
1440p180, with a 100 Mbps maximum. Explicit bitrate caps still take priority.
Hosts from
before 240 FPS support stream at most 120 FPS; the client says so and clamps.
Scaling preserves the selected monitor's aspect ratio; it does not change the
Linux monitor's mode (the desktop portal cannot). On scaled Wayland desktops,
Native and Match use the physical monitor's PipeWire frame size once the
stream reports it. Until then they use the portal's logical size, which also
stays in use for pointer input. Settings are session-local and switching
displays retains the selected quality policy.

Frames are presented as they arrive: adaptive vsync where the GL driver offers
it (GLX), otherwise no vsync wait, so a variable-refresh (FreeSync/G-Sync)
display follows the stream when the compositor enables VRR for the fullscreen
window. `--vsync` (launcher: **VSync on**) waits for every refresh instead, for
fixed-refresh displays that tear.
For explicit CLI settings, sign in once on this computer, then use the same
address to connect. Skip the login command if the desktop is already remembered.

```sh
nix run . -- login LINUX_IP:4443 --username work
nix run . -- client LINUX_IP:4443 \
  --width 0 --fps 60 --bitrate 20000 --codec h265 --stats
```

`--codec auto` (the default; launcher **Auto codec**) streams AV1, else H.265,
when the host encodes it in hardware and the client decodes it in hardware, and
H.264 otherwise or with hosts from before automatic choice. An explicit
`--codec h264|h265|av1` always wins (AV1 needs a host that offers it; a software
host encodes it with SVT-AV1, which is slow). Two quality options, off by
default: `--chroma-444 auto|on` (launcher **4:4:4 colour**) keeps full-resolution
colour for sharp coloured text (H.265 4:4:4 on NVIDIA in hardware), and
`--ten-bit auto|on` (launcher **10-bit**) encodes Main 10 against banding in
dithered gradients. Stats (F8) shows the codec, 4:2:0/4:4:4, 10-bit and why
([AV1, 4:4:4 and 10-bit](docs/ffmpeg.md#av1)).
`--encoder-preset latency|balanced|quality` (host default, or per session from
the client; launcher **Encoder:**) trades host encode time for quality without
adding frame delay; `latency` is the default. See
[encoder presets](docs/ffmpeg.md#encoder-presets) for what each maps to and
measurements. On low-bitrate links the host sharpens a still screen with a
short burst of repeated frames 200 ms after it stops changing
([static-scene refinement](docs/ffmpeg.md#static-scene-refinement)).
`--width match --fps match --bitrate auto` negotiate as above. `--width 0` means native; a positive width requests scaling, with a supported
ceiling of 7680 pixels wide, 8192 high and 33,554,432 total pixels. Actual encoder
hardware may have lower limits. Host CLI defaults remain 1280 wide for older
clients; a new client's quality request overrides this for its own session.

Fullscreen can now map independent remote monitors to multiple local displays
within one authenticated session (requires an updated host). The toolbar overlays
the desktop and collapses to the top edge; **Use one/all displays** controls the
layout, and each window's display selector chooses its remote monitor. See
[fullscreen mapping, limits and testing](docs/multi-monitor.md).

On KDE Plasma 6 hosts the portal provides virtual displays. By default
(`--virtual-display fallback`) a host with no monitor to share streams a
virtual one sized to the client, and `teleport client --virtual-monitor`
(launcher **Host: + virtual monitor**) adds one beside the real monitors for
the session; `--virtual-display always` always streams one (exact resolution
matching). Privacy mode turns the host's monitors off while you are connected:
start the host with `--privacy-mode request` and connect with `--privacy`
(launcher **Host screen: private**). The monitors come back on disconnect, and
a guard process, `ExecStopPost` and `teleport privacy-restore` cover a host
that dies. See [virtual displays and privacy mode](docs/virtual-display.md).

Stats distinguish requested/accepted per-stream bitrate caps, the encoder's
current target, control round-trip time, actual main-stream encoded-video payload bitrate,
received/decoded/displayed FPS, skipped groups, superseded decoded frames,
decoder input queue, receive-to-decoded time, decoded-frame wait, and host encoder
time where timestamps survive. RTT includes scheduling; it is **not** one-way
network latency. With updated hosts F8 also shows **capture to present**
p50/p95, split into capture→encode, encode→send, network, receive→decode
and decode→present: hosts stamp each frame and the client maps their clock
onto its own from the control round trips (NTP-style). Display scanout is
not in it; `teleport host --source test --flash-on-input` and a photodiode
or high-speed camera time input to photon. F8 opens with a rolling graph of
frame time, latency and bitrate, and short warnings appear over the video
when the network, decoder or host degrades (`--no-warnings` or the
launcher's **Warnings off** hides them). `--record-metrics` (launcher
**Advanced → Record session metrics**) saves those numbers once a second to a
local file for `teleport metrics` to review later or for you to attach to a
bug report; nothing is sent anywhere (see
[recording metrics](docs/performance.md#recording-metrics)). `--pacing smooth` (launcher
**Pacing: smooth**) trades a little latency (a buffer of at most 3 frames
or 50 ms) for frames shown at the even cadence they were captured; the
default shows each frame as soon as it is decoded. See
[performance diagnostics](docs/performance.md).

Clipboard transfers are explicit text-only actions, limited to 64 KiB. Enable
`--clipboard` on the host and the client (or the launcher's clipboard toggle).
**Send text** copies the local clipboard to Linux; **Get text** copies Linux's
clipboard locally. No continuous clipboard scraping or automatic synchronization.
Linux clipboard helpers run in the graphical session and are included by Nix.

Audio is off by default. List output monitors with `pactl list short sources`,
then add `--audio-source YOUR_OUTPUT.monitor` to the host command. Never choose
a microphone: only explicit `.monitor` names are accepted. Audio uses low-delay
Opus and the client's audio output; use **Audio** or `--mute` to mute playback.
There is no tight A/V sync guarantee. `--audio-source test` generates a
diagnostic tone. `--audio-bitrate` (64–510 kbit/s Opus, default 128) and
`--audio-format pcm` (uncompressed, ~1.5 Mbit/s, for fast clean links) set
the quality, on the host as a default and on the client (or the launcher's
**Audio:** button) per session.

Microphone passthrough is opt-in on both ends: start the host with
`--microphone` (PipeWire) and the client with `--mic` (or the launcher's
**Microphone on**). While the session lasts, applications on the host can
record the client's microphone from the "Teleport Microphone" input; it is
removed when the session ends. The client cancels the host audio's echo from
its speakers; **Ctrl+Alt+V** mutes. See [audio](docs/audio.md).

Keyboard shortcuts: **Bind keys** or **Ctrl+Alt+K** requests keyboard capture
for Alt+Tab/Super and other shortcuts supported by the local OS. The same chord
releases it; **Ctrl+Alt+Q** always disconnects locally. While bound, F8 goes
remote; use the Stats button instead. `--keep-local F13` keeps a hotkey (a
push-to-talk key) on the client, and `--swap-ctrl-cmd` swaps Ctrl and
Command for the host. See [keyboard capture and platform limits](docs/keyboard-capture.md)
and the [remote-desktop feature audit](docs/remote-desktop-audit.md).

The host defaults to `--encoder auto`. With compatible DMA-BUF capture it
tries GPU import through NVIDIA NVENC and then VA-API. For CPU capture it
tries NVENC, Intel Quick Sync (QSV), VA-API and finally software. Select
`--encoder qsv` (alias `quick-sync`), `--encoder vaapi`, `--encoder nvidia`
or `--encoder software` for diagnosis. Quick Sync uploads frames from CPU
memory. Hardware support varies by codec, profile and resolution.
The installed plugins and GPU drivers must support the selected backend.
Linux Nix builds bundle matching Mesa/Intel VA drivers, and x86-64 builds include
Intel's oneVPL GPU runtime for QSV. The host still needs a working kernel GPU
driver and permission to access `/dev/dri/renderD*` (usually the `render` group).
Older Intel GPUs may work through VA-API but not the modern QSV runtime.
Explicit `LIBVA_DRIVERS_PATH`, `LIBVA_DRIVER_NAME`, and `ONEVPL_PRIORITY_PATH`
overrides are respected. Driver-specific GStreamer caches avoid reusing stale
"no hardware found" results from previous package versions. Run `teleport doctor`
to exercise the available FFmpeg encoders on Linux and decoders on Linux
and macOS. It reports which backends actually produced output for each codec.
The small test frames cannot establish sustained performance at your resolution.

Clients probe NVIDIA, VA-API and Quick Sync on Linux, or VideoToolbox on
macOS. Embedded sample streams allow hardware decoding even when the
corresponding software encoder is absent. F8 shows the active decoder and
pixel path. On Linux, compatible CUDA/OpenGL and VA-API/EGL renderers can
keep SDR video on the GPU. Other paths may download frames and upload
NV12 or RGB textures to SDL. `--software-decoder` forces CPU decoding.

On macOS, direct FFmpeg tries Metal automatically when VideoToolbox can
decode 8-bit 4:2:0 H.264 or H.265 SDR. Compatible IOSurface-backed frames
stay on the GPU. Set `TELEPORT_MAC_GPU_VIDEO=0` to compare SDL upload.
HDR still uses P010 upload. See [Metal testing and limitations](docs/hdr-presentation.md#experimental-gpu-resident-sdr-video).

On Windows, the main viewer tries [D3D11VA to D3D11](docs/windows.md#client-media)
for compatible 8-bit NV12 video. GPU copies replace the CPU download and
upload when the devices can share textures. Set `TELEPORT_ZERO_COPY=0` to
disable this path. Both platforms fall back to SDL upload on unsupported
frames. Check F8 for the active path. Physical device tests are pending.

Check the rendering device in F8. SDL can report acceleration with a CPU
renderer such as llvmpipe. On NixOS the package and development shell use
the flake's Mesa libraries and retain the system NVIDIA EGL vendor. Explicit
DRI and EGL overrides take precedence. On Linux, run
`tools/check-gpu.sh nvenc vaapi qsv` with the backends available on your
machine to check hardware output, DMA-BUF capture and GPU presentation.

Version 0.5.3 gives Linux VA/QSV decoders a bounded startup allowance (750 ms,
with recovery thresholds of 60 compressed frames or 8 MiB). After repeated stalls, the session switches
to the matching software decoder at a fresh keyframe without reconnecting or
re-authenticating. F8 reports the decoder actually in use. You can also choose
**Decoder: software** in the launcher's **Stream settings**. Software decoding
uses more CPU and is not a guarantee of sufficient throughput at every resolution.
The underlying Arch VA stall has not been reproduced locally; this is a recovery
and fallback fix, not a claim that the driver problem is solved. Repeated decoding errors without progress can also trigger software recovery
on CUDA and VideoToolbox.

Version 0.5.2 bounds steady-state decoder input backlog by age (150 ms), count (12 frames),
and compressed size (8 MiB). Overload clears the decoder pipeline and abandons
the current GOP, resuming at a fresh keyframe group rather than dropping arbitrary
dependent frames. Output already older than 250 ms is discarded before presentation.
These are recovery thresholds, not an end-to-end latency guarantee: a slow driver
can still cause pauses or repeated recovery. The stats overlay separates compressed
queue time, parse/decode/download, and conversion/copy, and counts recoveries and
stale output. These client-local stages are not pure GPU execution measurements.

macOS Nix builds include an app-local GStreamer HEVC fix: its VideoToolbox output
queue follows the SPS reordering requirement instead of unconditionally retaining
up to 15 frames. Zero-reorder streams can be delivered immediately; streams with
B-frame reordering retain their required queue, and unsupported/malformed SPS keeps
the conservative fallback. The exact parsing/queue logic is regression-tested on
Linux; the patched decoder still requires physical Mac build/runtime acceptance.
No system GStreamer or running host service is replaced by building the app.

`--bitrate 8000` is the starting bitrate and adaptive ceiling, in kbit/s.
Receiver queue pressure and skipped video groups reduce the bitrate, with slow
recovery when the connection clears. This conservative heuristic is not a
full bandwidth estimator. `--fixed-bitrate` disables it; encoders that cannot
change bitrate during playback also stay fixed, with a warning.

## Nix package

You can also build/run the wrapped package, which locates its media plugins
without entering a shell:

```sh
nix build
nix run . -- doctor
nix run .
```

Nixpkgs 26.05 is pinned to retain Intel Mac support.

## Direct host preview

On a Mac or Windows PC, [set up a Teleport account](#keep-a-mac-or-windows-host-identity)
for a desktop you use regularly. Run the host in a terminal and specify its
LAN or VPN address. The default address is loopback. Allow TCP for sign-in
and UDP for streaming on the selected port.

The default session shares the entire main screen and cursor with one
viewer. Add only the permissions you want to grant when starting the host.
For example, to allow remote control and sound while keeping the clipboard
private, run

```sh
teleport host --listen 192.168.1.10:4443 --identity-dir "$HOST_DIR" --password-login --input --audio
```

- `--input` enables keyboard, pointer, buttons and scrolling. This gives
  the viewer control of the logged-in desktop. Windows also accepts
  relative pointer movements. On macOS, grant Accessibility permission.
- `--clipboard` allows the viewer to request or replace clipboard text.
- `--audio` shares system playback in stereo, including notifications.
  Microphone audio is excluded. On macOS this requires macOS 13 or later
  and Screen & System Audio Recording permission.
- `--privacy-mode request` (macOS) blacks out the Mac's displays while a
  viewer that asks (`teleport client --privacy`, launcher **Host screen:
  private**) is connected; `always` does it for every session. The stream
  still shows the desktop, and the displays come back when the session
  ends or the host stops, crashes or hangs. See
  [privacy mode on macOS](docs/virtual-display.md#macos-privacy-mode-as-a-black-screen).

These hosts use direct H.264 SDR. Set `--fps` (1–60) and `--bitrate`
(1000–100000 kbit/s) on the host. Defaults are 60 fps and 30000 kbit/s.
Additional monitors, adaptive stream settings and relay hosting require
the Linux host.

On macOS, approve Screen Recording in **Privacy & Security** when prompted.
If macOS requires a restart, relaunch Teleport and reconnect. Capture uses
AVFoundation and attempts hardware VideoToolbox encoding before falling back
to x264. See [Windows capture and encoding](docs/windows.md#share-your-main-display)
for details of the Windows path.

### Keep a Mac or Windows host identity

Choose one access method each time you start sharing. Use a dedicated private
directory on a local disk. On macOS, set the path in your terminal.

```sh
HOST_DIR="$HOME/Library/Application Support/Teleport/direct-host"
```

On Windows, set it in PowerShell.

```powershell
$HOST_DIR = Join-Path $env:LOCALAPPDATA "Teleport\direct-host"
```

To create a Teleport account on this host, replace the example address with
your LAN or VPN address and run the following command. It starts sharing
after you confirm a new passphrase of at least 12 characters at hidden prompts.

```sh
teleport host --listen 192.168.1.10:4443 --identity-dir "$HOST_DIR" --set-password studio
```

On the client, add the desktop and choose **Connect → Teleport account**.
Enter `studio` and the Teleport passphrase. Verify the fingerprint against
the host terminal. Leave **Remember this device** checked for repeat access. This host-local
account is independent of your macOS or Windows login.

On later starts, use the same directory and enable the existing account.

```sh
teleport host --listen 192.168.1.10:4443 --identity-dir "$HOST_DIR" --password-login
```

This enables TCP password enrollment and accepts saved password devices over
UDP. It grants no extra input, clipboard or audio permissions. Stop sharing
with Ctrl+C. To replace the account or revoke all password devices, stop the
host and repeat `--set-password`. This preview has no individual device
management UI. Keep the identity directory private and use one host process
per directory.

### Legacy CLI code for a direct host

For an integration that still uses a code, start the Mac or Windows host with
`--pair` instead of `--password-login`. This mode excludes password devices.
On the viewer, run `teleport pair 192.168.1.10:4443`, enter the code privately
at the prompt, then run `teleport client 192.168.1.10:4443`. This code is
separate from Linux Quick Support. It expires after five minutes, five attempts
or one successful exchange. The viewer can reconnect until the host exits.
With `--identity-dir`, the certificate stays the same. Without it, each start
uses a new certificate. Confirm any change with the host owner before removing
the obsolete desktop and enrolling again.

## Synthetic test

Use an isolated host identity and a spare port for an animated test screen
without desktop access or input injection. Allow TCP and UDP on that port
from the test client.

```sh
nix run . -- host --source test --listen 0.0.0.0:4444 \
  --identity-dir "$HOME/.local/state/teleport/test-host"
```

In another terminal on the Linux host, create a test account if needed and
check the host fingerprint.

```sh
teleport host-admin --identity-dir "$HOME/.local/state/teleport/test-host" set-password test
teleport host-admin --identity-dir "$HOME/.local/state/teleport/test-host" status
```

On the Mac, add `LINUX_IP:4444`, choose **Connect → Teleport account** and
sign in as `test`. Verify the fingerprint against the status output before
accepting. This separates networking and decoding problems from desktop
capture and portal permissions.

## Current scope and limitations

- Native SDL window, resizable with letterboxing and correctly mapped pointer
  coordinates; video, keyboard, mouse buttons, and scrolling: wheels in
  notches, trackpads as smooth pixels with macOS momentum on portal hosts
  (`--scroll-speed`, `--scroll-direction`). If scrolling feels too slow or
  jumps on a high-resolution device, choose **Stream settings → Input →
  Scroll device** or use `--scroll-device wheel` or `--scroll-device trackpad`.
  See [scrolling](docs/scrolling.md).
- Host CLI defaults to 1280-pixel stream width, 60 fps (up to 240 with `--fps`),
  8 Mbps H.264 (scaled with size and frame rate unless `--bitrate` is given); the launcher
  matches the client window and display. Tune with `--width`, `--fps`, and
  `--bitrate` (kilobits/second). Aspect ratio is retained.
- Auto hardware encoding with CPU x264/x265 fallback, low-delay settings and short
  keyframe groups. F8 reports when capture and rendering stay on the GPU. FPS in the stats overlay is decoded/displayed frame
  rate, **not** end-to-end latency (that is the Capture to present line).
- macOS probes VideoToolbox; Linux probes NVIDIA/VA/QSV decoding, with software
  fallback for H.264 and H.265. Actual NVIDIA output has been tested locally.
- KDE/GNOME require working RemoteDesktop and ScreenCast portal backends.
  Other Wayland compositors may lack remote input support. This prototype uses
  portal input notification methods, not libei yet.
- Initial local approval is required for Wayland. Saved permission is opt-in
  and compositor-dependent. No greeter (login screen) capture: unattended
  start is automatic login plus an immediate lock (docs/wake-and-unattended.md).
- Wake-on-LAN (launcher **Wake**, `teleport wake`) needs it armed on the
  host's wired card and firmware; from outside the LAN, another always-on
  Teleport host acts as wake relay (`--wake-relay`). Ctrl+Alt+End locks the
  host session or shows its unlock prompt.
- HDR requires the experimental patched-KWin/Mac path; see [its limitations](docs/hdr.md).
- The client draws the remote pointer locally (no round trip) with X11 hosts
  and Wayland hosts whose portal sends cursor metadata (KDE Plasma 6);
  `--embedded-cursor` on either end keeps it in the video. See
  [local cursor](docs/cursor.md).
- Games: the client locks the mouse (relative mode) while the host hides
  its pointer; `--relative-mouse always|never` (launcher **Mouse** button)
  changes that. Toggle the lock with the mouse icon in the session toolbar
  or press **Control+Option+M** on macOS and **Ctrl+Alt+M** on Linux or Windows.
- Gamepads (with rumble) need a Linux host with `/dev/uinput` access.
  Click the session toolbar’s gamepad icon to toggle forwarding.
  Right-click it to switch to Xbox 360 mode or back.
  PlayStation controllers become a DualShock 4 or DualSense (touchpad,
  gyro, lightbar, adaptive triggers) when the host can also use
  `/dev/uhid`; `--gamepad-type` (launcher **Gamepad:**) overrides the
  choice. See [gamepads](docs/gamepad.md).
- Virtual displays and privacy mode need KDE Plasma 6 (GNOME untested);
  see [virtual displays](docs/virtual-display.md).
- Co-op: up to eight sessions share one stream. Invite guests with a link
  (`teleport host-admin create-invite`), approve each connection (host
  settings, `host-admin approve`, or Ctrl+Alt+Y in your own client), and
  grant gamepad, keyboard and mouse or clipboard per guest; one session
  drives the keyboard and mouse at a time. See [guests](docs/guests.md).
- No file transfer, IME, monitor hotplug or
  keychain-backed credentials yet. NAT traversal needs a relay for
  signalling; behind a symmetric NAT the session uses the relay itself
  (there is no other TURN-like fallback).
- Without a relay: direct LAN/VPN connections only. A bitrate above available bandwidth
  causes skipped video groups. Severe control loss/reordering disconnects the
  session instead of silently dropping keyboard/button events.
- The [Windows client preview](docs/windows.md) is unsigned and needs physical Windows testing. Windows and macOS hosting is limited to the [direct host preview](#direct-host-preview).
- Installers without Nix (AppImage, .deb/.rpm, client Flatpak, signed and
  notarised Mac `.app`) are built from the flake but not published yet, and
  the Mac app has not been built on a Mac; see
  [installation and distribution](docs/distribution.md).

## Transport

Pinned `moq-net 0.2.20` and `moq-native 0.19.17`, Quinn backend, raw QUIC with
**moq-lite-05** negotiated explicitly. This is the MoQ project's simplified
wire protocol, not a claim of compliance with the latest IETF draft.

The host publishes a `desktop` broadcast with metadata and a selected `h264` or
`h265` track. Codec selection is an authenticated connection parameter, and the
client requires matching metadata before subscribing. Hosts advertising
`codec_selection` send the metadata (with their hardware codecs) before video and
let the client's first input event, `select_codec`, override that parameter. Each video group starts
with a keyframe and inline parameter sets (including VPS for HEVC). The receiver
cancels an older group when a newer group arrives. Frames are Annex B access
units; this application's media framing is not Hang/CMAF interoperable.
Application protocol version 2 adds monitors, audio, feedback and explicit
clipboard controls. Update **both** host and client from the original prototype.
An ordered `updates` track carries monitor acknowledgements and clipboard
responses; an optional `opus` track carries independent audio packets.

The client publishes a separate high-priority `controls/input` track with
ordered JSON events, sequence numbers, and heartbeats. Control groups rotate
to bound retained data. A bounded reorder buffer restores control-group order.
Missing events or gaps beyond the timeout/window end the connection and
release input, rather than applying an incomplete key sequence. Pointer
motion is coalesced at the window loop. Only one authenticated controller is
served at a time. Private credentials are generated per host process.

**Relay mode** (development): when the host's UDP port is not reachable, host and
client can both connect out to a MoQ relay; every relayed session is end-to-end
encrypted and authenticated against the pinned host identity. In the launcher,
open **••• → Relay settings** on the desktop row to save a relay URL, its fingerprint, key and a
route (**Direct, then relay** by default). Desktops with a relay show signed
online/offline presence. Besides the self-hosted `teleport relay`, Cloudflare's
MoQ relay works, still end-to-end encrypted: the public
`https://draft-14.cloudflare.mediaoverquic.com/` needs no account, and a
provisioned relay takes its token in the URL path. See
[relay mode](docs/relay.md) and its
[provider relays](docs/relay.md#provider-relays-cloudflare) section.

**Peer-to-peer through NATs** (development): with a relay and the default
route, the client also tries a direct path between two NATed networks. Both
ends learn their public address from the relay's built-in STUN responder
(UDP 3478), exchange addresses end-to-end encrypted through the relay, and
punch holes from their QUIC sockets; the session then runs directly, pinned to
the host certificate as on a LAN. Stats (F8) shows `Path p2p, ...`; behind a
symmetric NAT or with UDP blocked the relay is used as before. `--no-p2p`
turns it off on either end; `--upnp` opts in to a NAT-PMP port mapping. See
[peer-to-peer](docs/relay.md#peer-to-peer-through-nats).

## Release history

Notes from earlier versions, kept for reference.

An experimental **native** remote desktop: Linux host, macOS/Linux client,
Rust + SDL + direct FFmpeg video codecs, with Media over QUIC for video and input. No browser,
Electron, WebRTC, external relay, or account is required (an optional relay can
reach hosts behind NAT; see [relay mode](docs/relay.md)).

This is an experimental implementation, not a production Parsec replacement yet.
It shares an existing graphical session with your own devices and, if you
invite them, guests ([guests and shared sessions](docs/guests.md)). Start on a
LAN or a VPN with direct UDP connectivity.
See [implementation status](docs/status.md) for verified features and unfinished work.

Video encoding and decoding now default to directly linked FFmpeg libraries
(no FFmpeg subprocess). GStreamer remains for capture, audio and scheduling.
See [codec backend and testing](docs/ffmpeg.md), including hardware selection,
the legacy-backend comparison switch, and current GPU-copy limitations.

The current development build adds native Linux **Host settings**, persistent
Teleport username/passphrase login and individually revocable device credentials.
See [host setup and login](docs/access.md). These are Teleport accounts, not Linux
login accounts. Security-key login and peripheral forwarding have separate
implementation and hardware-verification requirements; see
[security-key design](docs/security-key-design.md).

Version 0.5.0 adds opt-in **existing Linux account login** through PAM, with pinned
TLS and one-session credentials. See [system login setup](docs/system-login.md).
It attaches to a running desktop; boot/login-screen session creation is not included.

Version 0.5.2 makes the launcher saved-desktop-first: **Add desktop** saves a name
and `host:port` without contacting the host or asking for credentials. Select it
and **Connect** to sign in. First contact presents the full SHA-256 host fingerprint
for explicit approval; compare it with the host through trusted SSH or locally.
Approved fingerprints are remembered, and changed identities are blocked rather
than silently replaced. Linux passwords are never saved; paired-device credentials
remain reusable and revocable. Connection quality settings are collapsed by default.

Version 0.4.1 added an explicit **password + U2F touch** enrollment path for the
YubiKey NEO and isolates the Linux package from conflicting system SDL/font
configuration (including Arch). See [NEO setup and limitations](docs/yubikey-neo.md).
Saved devices still connect using their credentials; this is not a touch-per-session
policy, and physical NEO acceptance remains pending.

Version 0.3 adds a redesigned native launcher, selectable stream resolution/FPS/
bitrate, and a **Stats for nerds** overlay (toolbar or **F8**). Launcher connections
default to native monitor resolution, 60 FPS and 20 Mbps; preferences apply on
connection. Both endpoints need the new build for quality negotiation and host
telemetry. The F8 overlay reports actual streamed pixels, not the client window size;
the native title stays plain and stable.
**SDR H.264 and H.265/HEVC are the tested baseline.** An experimental patched-KWin
HDR path and Mac Metal/EDR renderer are available; see [HDR status](docs/hdr.md).
`nix run . -- doctor --hdr` tests synthetic codecs. A passing codec probe is not HDR
desktop support.


## Development and checks

```sh
nix develop
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo test --locked --test smoke -- --ignored --nocapture
cargo test --locked --test ui -- --ignored --nocapture
# Owners and guests on one test host (approval, permissions, invites)
cargo test --locked --test guests -- --ignored --test-threads=1
cargo test --locked --bin teleport -- --ignored --nocapture
# KDE hosts: a private headless KWin with its own portal (never your session)
cargo test --locked --test virtual_display -- --ignored --test-threads=1
# Wake-on-LAN and power requests in a private network namespace
cargo test --locked --test wake -- --ignored --test-threads=1
# NixOS module options (SDDM autologin, lock, WoL), evaluated only
tools/check-module.sh
nix build
TELEPORT_TEST_BINARY=./result/bin/teleport cargo test --locked --test smoke -- --ignored --nocapture
nix flake check --all-systems
```

Ignored tests need local UDP sockets, media plugins, and Xvfb. They exercise
video/audio, credential pinning, persistent identity across host restarts,
monitor switching, real X11 input/clipboard, stuck-key release after a suspended
client, and real native toolbar/launcher clicks on isolated displays.
The packaged-binary variant strips GStreamer discovery environment variables
to check that the wrapper works outside the development shell. Ordinary
unit tests can run in the Nix build sandbox. Desktop permission dialogs and
real Mac graphics/input still need manual tests on those systems.

If connection fails, check the address, TCP access for sign-in, UDP access for
streaming and the saved host identity. If video fails, run `teleport doctor` and try `--source test`. For capture
errors, run the host in the graphical user's session, not via sudo. Portal
cancellation and unavailable permissions are errors, not automatic fallbacks
to privileged capture. Use `RUST_LOG=teleport=debug` for application diagnostics.
On the client, `--software-decoder` bypasses hardware decoding and
`--software-renderer` bypasses the GPU renderer for troubleshooting.

Linux local windows prefer X11/XWayland when `DISPLAY` is available; launcher,
host settings and connection progress use software presentation without requiring
the host GPU libraries. Streaming still tries an accelerated renderer first and
retries software presentation if renderer creation returns an error. Hardware
decoding and native Wayland host capture are independent of this window policy.
Explicit `SDL_VIDEODRIVER`/`SDL_VIDEO_DRIVER` selections are respected; use
`SDL_VIDEODRIVER=wayland` to opt into native Wayland windows (which still need a
working graphics presentation stack). macOS window selection is unchanged.
