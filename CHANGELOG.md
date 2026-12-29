# Teleport release notes

## Unreleased

- One **Settings** window: stream settings and, on Linux hosts, this computer's host settings (account, trusted devices, Quick Support, sessions and sign-in security) share a sidebar. **Host settings** and `teleport host-manager` open it at the host sections.
- Settings text fields, selected items and dropdowns use readable colours in light and dark themes.

## 0.9.0

### Sign in and share a desktop

- Each host manages its own Teleport account. Leave **Remember this device** checked for automatic reconnects or clear it for a single session. Update both ends before using single-session account sign-in.
- Linux hosts can issue a six-digit **Quick Support** code. It expires in five minutes and requires approval for one session of up to an hour. Choose view-only or keyboard and mouse control. Clipboard and desktop audio start off.
- **Access & Security** brings together account settings, trusted devices, Quick Support and advanced options. **System login** is the new name for Linux PAM sign-in.
- New hosts no longer export pairing files by default. Saved connections continue to work. After signing in, run `teleport client HOST:4443` with the saved address.

### Also included since 0.7.0

This release includes the video quality improvements, floating toolbar and Mac GPU playback changes from the 0.8.0 tag. Mac and Windows direct hosting remains a preview limited to H.264 SDR at up to 60 FPS. Windows is distributed separately.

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
