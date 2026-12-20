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

Connect to the saved desktop in the launcher. The viewer has access to
the entire primary display until the host stops. Press Ctrl+C on the host
to revoke access. A new host process creates a fresh certificate and
credential. Pair again after removing the expired saved desktop.
The host serves one viewer at a time, with no input injection, clipboard,
audio, relay or guest management.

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

Decoded hardware frames are downloaded for SDL texture upload. This path
uses NV12 when available and RGB for full-chroma streams. Windows HDR
presentation and zero-copy display are unavailable. The Windows decoder
uses a worker thread and the shared frame recovery logic without GStreamer.
Audio uses SDL and libopus with stereo, 5.1 or 7.1 output. Microphone
forwarding does not provide echo cancellation, so use headphones.

## Development and verification

```sh
nix develop .#windows --command cargo clippy --locked --bin teleport -- -D warnings
nix develop .#windows --command cargo test --locked --bin teleport --no-run
```

Copy the resulting test executable next to the extracted DLLs. Run the
`windows_worker_delivers_video_after_reset`, `embedded_probe_streams` and
`audio::tests` filters on the executable. For an optional Wine smoke test
on Linux, extract the ZIP, change to its directory and run
`wine ./teleport.exe --version` and `wine ./teleport.exe doctor`.
For the full suite, use Wine Staging 11.19 or a native Windows machine.
On this Linux test system Wine 11.0 reported an Everyone ACL on files
restricted to the current user. Teleport rejected those files as intended.
On an isolated test display, run the test executable with
`--ignored capture_encode_decode_and_stop` to exercise GDI, encoding and
decoding. Wine Staging 11.19 lacks the Windows UDP ECN receive options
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
