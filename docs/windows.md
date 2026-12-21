# Windows preview

On x86-64 Linux with Nix flakes enabled, build the portable Windows x64
bundle and inspect its contents with

```sh
nix build .#teleport-windows --out-link result-windows
cat result-windows/contents.txt
```

Extract the entire ZIP to one directory on Windows 10 or 11. Keep the DLLs
and font beside `teleport.exe`. The preview is unsigned. Run it without
arguments to open the launcher, or use PowerShell to connect to a Linux host.

```powershell
.\teleport.exe doctor
.\teleport.exe pair desktop.local:4443
.\teleport.exe
```

Profiles and saved credentials live under `%APPDATA%\Teleport`. Use a
filesystem with Windows access control lists. The client restricts its
directory to your Windows account and checks credentials before reading
them. The SSH agent bridge uses the Windows OpenSSH named pipe. The ZIP
does not include libfido2 for hardware security keys.

## Share your main display

In a terminal, use this PC's LAN address in place of the example.

```powershell
.\teleport.exe host --listen 192.168.1.10:4443 --pair
```

The default listen address is localhost. Make sure the viewer can reach
the chosen TCP port for pairing and UDP port for streaming. Share the
six-digit code privately. It works once and expires after five minutes.
On the viewing computer, run the following and enter the code when prompted.

```powershell
.\teleport.exe pair 192.168.1.10:4443
.\teleport.exe
```

Connect to the saved desktop in the launcher. One viewer can see the entire
primary display until you press Ctrl+C on the host. Without `--identity-dir`,
restarting creates a new host certificate. Confirm the restart with the owner,
remove the expired desktop and pair again. See the [direct host guide](../README.md#direct-host-preview)
for persistent identity and Teleport account login.

The default share is view-only. Grant additional access by adding the flags
you need when starting the host.

| Host option | Access granted |
| --- | --- |
| `--input` | Control the logged-in desktop with the keyboard, mouse and wheel. The Windows host accepts smooth scrolling, side buttons and relative mouse motion. |
| `--clipboard` | Send or request text explicitly from the client session toolbar. Enable clipboard access on the client too. Each transfer is limited to 64 KiB of UTF-8 text. |
| `--audio` | Hear the default output device's stereo playback through WASAPI loopback, including notifications. The host never selects a microphone as a fallback. |

Keyboard and pointer events use Windows SendInput. Elevated windows can
reject them, and the secure desktop and Ctrl+Alt+Del remain local. The
host releases session-held keys and buttons when the viewer disconnects.
Relay hosting and guest management require Linux.

Capture uses GDI and includes the cursor. The host converts pixels to
limited-range BT.709 NV12 on the CPU, then tries to encode the first H.264
keyframe with NVENC. If that fails, it uses libx264. Capture and encoding
run on one worker with no raw-frame queue. This path copies pixels through
system memory. Use `--fps` and `--bitrate` (kbit/s) to limit load. A primary
display size change ends the stream and requires reconnecting.

## Client media

The client probes real H.264, HEVC and AV1 streams with FFmpeg, trying
D3D11VA, NVIDIA NVDEC and DXVA2 before software decoding. Run `doctor`
with current GPU drivers installed to see which decoders produced frames.
The bundle includes software H.264 encoding for hosting. HEVC and AV1 are decode-only.
Use `--software-decoder` on the client command to compare playback.

On the primary window, D3D11VA can keep 8-bit SDR NV12 frames on the
GPU. The packaged SDL compatibility library must select the Direct3D 11
renderer and expose a native NV12 texture. Two GPU copies transfer the
decoder slice through a shared texture to the renderer on the same adapter.
Hardware decode alone does not guarantee GPU presentation. Check F8 for
`D3D11VA / D3D11 NV12`. Set `TELEPORT_ZERO_COPY=0` to compare CPU upload.

Incompatible adapters, unsupported formats and failed texture transfers
use SDL upload. Full chroma uses RGB. Windows HDR presentation remains
unavailable. On a native Windows GPU, run the test executable with
`--ignored d3d11va_presentation_matches_cpu_decode --test-threads=1` to
compare the rendered pixels with a CPU reference. Test resize, minimize,
reconnect and adapter changes separately.

Audio uses SDL and libopus with stereo, 5.1 or 7.1 output. Microphone
forwarding does not provide echo cancellation, so use headphones.

## Development and verification

```sh
nix develop .#windows --command cargo clippy --locked --bin teleport -- -D warnings
nix develop .#windows --command cargo test --locked --bin teleport --no-run
```

For a Linux smoke test, install Python 3, Wine Staging 11.19, Xvfb and
PulseAudio with `pactl` and `pacat`. Pass the test executable path printed
by Cargo and the ZIP built above.

```sh
python3 tools/windows-host-smoke.py result-windows/*.zip /path/to/teleport-tests.exe
```

The script runs the default suite and six integration tests in a temporary
Wine prefix with a separate X display and a synthetic stereo output. It
sets `umask 077` so Wine models private files correctly. With broader
permissions Wine can report an Everyone ACL and Teleport will reject the
files. The script leaves the normal desktop, clipboard and sound devices alone.

On Windows, copy the test executable next to the extracted DLLs and run it.
On a dedicated test desktop, run the test executable with
`--ignored capture_encode_decode_and_stop` to exercise GDI, encoding and
decoding. The `--ignored windows_control_and_clipboard_session` test
moves the pointer, presses and releases keys and buttons, and replaces
clipboard text. For `--ignored wasapi_captures_playback`, play a test tone
on a dedicated output device. Wine Staging 11.19 lacks the Windows UDP ECN receive options
required by Quinn, so network sessions need native Windows verification.

Validate real GPU offload, networking, audio devices, keyboard capture and
high-resolution scrolling on a Windows machine before distribution.

## Unsigned preview and notices

The ZIP contains the project's MIT license and native dependency notices
under `licenses/`. The pinned [build](../nix/windows.nix) enables GPL
support in FFmpeg for libx264. FFmpeg and libx264 use GPL version 2 or
later. The other native components include dav1d, libopus, SDL2 compatibility
libraries, SDL3 with HIDAPI, SDL_ttf with FreeType, the MinGW-w64 runtime
and winpthreads, MCF Gthread and DejaVu Sans.

The preview ZIP does not include corresponding source or a complete
inventory of statically linked Rust dependencies. Before publishing
binaries, review the exact Cargo.lock and Nix inputs, provide the required
source and notices, and verify the signed release on native Windows.
