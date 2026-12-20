Teleport for Windows (unsigned preview)
=======================================

Extract the entire ZIP and run teleport.exe to open the launcher on
Windows 10 or 11, x86-64. Keep the accompanying DLLs and font. Run
teleport.exe doctor in a terminal to check media support.

To share your primary display with one viewer, replace the example
address with this computer's LAN IP and run

  teleport.exe host --listen 192.168.1.10:4443 --pair

Give the six-digit code privately to the viewer. On the viewing computer
run the following, then open the launcher and connect to the saved desktop.

  teleport.exe pair 192.168.1.10:4443

The code works once and expires after five minutes. The paired viewer
can see your entire primary display until you stop the host with Ctrl+C.
This command starts a view-only session. Add --input on the host to allow
keyboard and mouse control, --clipboard for explicit text transfers or
--audio for system playback. Enable the clipboard on the client too.
The command above needs fresh pairing after restart. See docs/windows.md
for persistent identity, Teleport account login and permission details.

The client saves desktops and credentials under %APPDATA%\Teleport.
It decodes H.264, HEVC and AV1 with FFmpeg, trying D3D11VA, NVDEC and
DXVA2 before software. SDL handles playback through WASAPI.

See licenses/ for Teleport and native library notices. FFmpeg is built
under GPL version 2 or later with libx264. This preview ZIP contains
binaries and notices. Review docs/windows.md before redistribution.
