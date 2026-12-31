# Teleport release notes

## Unreleased

- Linux hosts: a client whose session the host ends is told why. When the host's session failed (for example the capture or encoder would not start), its clients used to see only "host closed the session ... dropped (code 0)"; the connection now closes with the host's error, which the host also logs as "session ended by the host".
- Clients report the reason a host gives when it closes a direct connection. About one close in seven came out as "connection error: closed": the client's own teardown replaced the host's reason (web-transport-quinn's raw-QUIC close). Direct connections are now dialled so that a close after the host's leaves its reason in place.
- Connections no longer fail at random right after connecting with "not found" or "dropped" (or, on the host, "host session failed: not found"). The moq-net fork announced a peer's broadcast before it could serve its tracks, so a client or host that subscribed at once was refused (fix on the fork's `teleport/handler-before-announce` branch).
- `teleport host` and `teleport relay` print the address they bound once they are ready (`HOST ADDRESS 127.0.0.1:4433`, `RELAY ADDRESS ...`), so `--listen 127.0.0.1:0` (a free port the server picks itself) is usable from scripts. A host without an identity directory listening on port 0 keeps its privacy state per process.
- `tools/homebrew-tap.sh` runs on macOS: it uses BSD-compatible `sed` and falls back to `shasum -a 256` where `sha256sum` is missing. Its output is unchanged.

## 0.12.0

- **Stream settings while connected.** The session toolbar's new sliders button, or **Ctrl+Alt+O** (Control+Option+O on macOS), opens a panel with every stream setting. Audio, mouse, scrolling, keys, pacing and overlays change at once; size, frame rate, bitrate, encoder preset and host display go to the host, and the panel shows whether it applied them; codec, 4:4:4, 10-bit, HDR, decoder, vsync, audio quality and the microphone apply with a quick reconnect. See docs/keyboard-capture.md, "Stream settings panel".
- Hosts change the encoder preset mid-session (`ConfigureEncoder`, advertised as `live_encoder_preset`). Older hosts keep their preset until the client reconnects; the panel says so.
- **The launcher connects to several desktops at once.** Each saved desktop has its own session: connect another while one is open, and each row shows **Connecting** or **In use** with its own **Disconnect**. Connecting a desktop that already has a session starts nothing. Closing the launcher still ends only one-session sign-ins.
- **Edit and delete saved desktops.** The launcher's **•••** menu on a desktop row has **Edit** (rename, change the address) and **Delete**. Delete asks for confirmation and also removes the sign-in and relay key files that were saved for that desktop only. A changed address keeps the approved host identity: a different computer answering there is refused, not trusted.
- **Stream settings per desktop.** Each saved desktop keeps its own Stream settings (resolution, frame rate, bitrate, codec, input, audio and the rest), stored as `stream` in its `profiles.json` entry, and connecting uses the selected desktop's settings. Desktops without their own use the defaults; **Use defaults** in the panel returns to them. Existing `profiles.json` files load unchanged.
- **macOS: a host service (new; its installer and password dialog are untested).** `sudo teleport daemon install` sets up a launchd daemon and a session agent that run the Mac host for members of the `teleport` group; `teleport host-admin service` and `config` start, stop and configure it after macOS's administrator dialog. The Mac host itself is still the preview host. See docs/system-service.md, "On macOS".
- macOS: running `sudo teleport daemon install` a second time no longer leaves the daemon stopped. launchd refused to load the daemon again while it was still removing the old copy; the installer now waits for it.
- macOS, Homebrew: the cask installs the host service after installing the app, and reloads it with the new app on every `brew upgrade` (it asks for an administrator's password). `brew uninstall` removes the service's launchd jobs, and `--zap` its settings and logs too.

## 0.11.0

- **The .deb, .rpm and Arch packages run the always-on host service.** Installing enables `teleportd` and, for members of the new `teleport` group, the session agent that runs the host: `sudo usermod -aG teleport "$USER"`, log in again, and set the listen address in **Settings → This computer → Configuration** (it starts at `127.0.0.1:4443`). `/etc/teleport/host.json` holds the system's settings. A host enabled with `systemctl --user enable teleport-desktop` keeps running as before. See docs/system-service.md.
- `/etc/teleport/host.json` takes `"groups"` beside `"users"`: members of those groups may run the host.
- **NixOS: the always-on host service is the default.** `services.teleport-desktop.mode` is now `"system"` unless you set it: `teleportd` runs from boot and the session runs an agent that starts the host. Move options that are now settings out of `extraArgs` (for example `audioSource` for `--audio-source`); the module names them. After the switch, restart the session service once (`systemctl --user restart teleport-desktop`) or log in again. `mode = "user"` keeps the session-only host. See docs/system-service.md.

## 0.10.0

- One **Settings** window: stream settings and, on Linux hosts, this computer's host settings (account, trusted devices, Quick Support, sessions and sign-in security) share a sidebar. **Host settings** and `teleport host-manager` open it at the host sections.
- Settings text fields, selected items and dropdowns use readable colours in light and dark themes.
- **Always-on host service for Linux (opt-in, NixOS `mode = "system"`).** A system service, `teleport daemon`, runs from boot and owns the host's settings and admin access. Settings → This computer can stop and start the host and change its settings (**Configuration**), and asks for an administrator's password first. The desktop's user still answers their own guests without one. After a reboot the desktop is reachable once someone has logged in; connecting at the login screen is the next step (docs/design/system-daemon.md).
- `teleport host-admin service start|stop|status` and `teleport host-admin config [KEY [VALUE|--reset]]` control that service from a terminal.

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
