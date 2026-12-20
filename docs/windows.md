# Windows client preview

On x86-64 Linux with Nix flakes enabled, build the portable Windows x64
client and inspect its contents with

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
.\teleport.exe client desktop.local:4443
```

Profiles and saved credentials live under `%APPDATA%\Teleport`. Use a
filesystem with Windows access control lists. The client restricts its
directory to your Windows account and checks credentials before reading
them. The SSH agent bridge uses the Windows OpenSSH named pipe. The ZIP
does not include libfido2 for hardware security keys.

## Media

The client probes real H.264, HEVC and AV1 streams with FFmpeg, trying
D3D11VA, NVIDIA NVDEC and DXVA2 before software decoding. Run `doctor`
with current GPU drivers installed to see which decoders produced frames.
An unavailable software **encoder** is expected in this client-only bundle.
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
The Windows build omits software encoders. Their round-trip tests can be
run with `--ignored` when using a separate FFmpeg build that includes them.

Validate real GPU offload, networking, audio devices, keyboard capture and
high-resolution scrolling on a Windows machine before distribution.

The build in [nix/windows.nix](../nix/windows.nix) uses FFmpeg, dav1d,
SDL2 compatibility libraries, SDL3, SDL_ttf with FreeType, libopus,
MinGW-w64 runtime libraries and DejaVu Sans. Review their license and
source-distribution requirements before redistributing the preview.


### Wine networking limit

The Wine Staging 11.19 run passed the client tests, launcher startup and
software decoder checks. Wine rejected the UDP ECN socket options used by
QUIC with error 10042. The test did not establish a live Windows connection.
Verify pairing and playback on Windows with the intended graphics driver.
