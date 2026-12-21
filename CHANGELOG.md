# Teleport release notes

## 0.8.0

### Video and controls

- Automatic bitrate gives fast-moving, high-resolution desktops more detail. Explicit bandwidth caps still apply. High-refresh streams recover more quickly after a brief startup delay.
- The floating desktop toolbar includes a **1:1** mode for sharp text on high-DPI displays. Larger images shrink to fit. Press **F8** to check the actual image size, decoder and rendering path.
- Compatible Mac viewers now try VideoToolbox and Metal automatically for 8-bit H.264 and H.265 SDR. Set `TELEPORT_MAC_GPU_VIDEO=0` to compare the SDL upload path.

### Sharing a desktop

- Teleport accounts are managed separately on each host. Linux Quick Support offers a one-time code with local approval.
- Mac and Windows direct hosts can share the primary screen with one viewer. Sessions start view-only. Add `--input`, `--clipboard` or `--audio` on the host to allow each feature independently.
- On macOS, grant Screen Recording permission for video and Accessibility permission for control. System sound requires macOS 13 or later.

### Preview limitations

Direct Mac and Windows hosting is limited to H.264 SDR at up to 60 FPS. Native-device testing of these hosts and their GPU presentation paths is incomplete. Windows remains a separate unsigned preview outside the Linux and macOS downloads below.
