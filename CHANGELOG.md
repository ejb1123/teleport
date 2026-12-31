# Teleport release notes

## Unreleased

- **The session window stays open when the connection drops.** One window now lasts the whole session: the separate "Teleport - Connecting" window is gone. Connecting, reconnecting and every way a session can stop show a card over the last frame, in the launcher's look (light and dark, following the system or `TELEPORT_THEME`), with plain-language reasons and a button that fixes each one: **Reconnect now**, **Wake**, **Sign in…** (opens the launcher's sign-in for that desktop), **Reconnect and share agent**, **Disconnect**. The technical reason is behind **Details**, with **Copy details**. Enter, Esc (asks before giving up a session that could still resume) and Tab work. Settings, monitor choice and keyboard capture carry over. See docs/reconnecting.md.
- Reconnects start on events instead of a 250 ms–3 s retry timer: the drop itself, network changes (macOS routing socket, Linux rtnetlink), waking from sleep, the host coming online on the relay, Wake finishing, and the window coming to the front. A bounded back-off (1 s up to 15 s) remains only for a host that comes back with nothing to announce it.
- A host that ends a session on purpose (disconnected by the host, idle limit, the owner left) now says so to current clients (`Update::SessionEnded`), which then do not reconnect on their own. SSH-agent-forwarding sessions no longer end the client when they drop: the window asks before sharing the agent again. Single-use sign-ins say why they cannot be resumed and offer to sign in again.
- Clients without `--reconnect` keep the window open after a drop and offer **Reconnect now** instead of exiting.

- **macOS: set up sharing in the app.** **Settings → This Mac** (or **Share this Mac** on the home screen) has **Sharing**, **Account** and **Options**. Create or change this Mac's Teleport account there (the same rules and file as `teleport host --set-password`), choose **Only this Mac** or **Other computers on my network**, start or stop sharing, see the host fingerprint, and change the service's other settings. If the service is not installed, **Install sharing service** installs it after macOS's administrator dialog. No Terminal needed. See docs/system-service.md, "On macOS".
- macOS: when the service is installed but there is no account yet, the home screen shows **Finish setting up sharing for this Mac**, which opens the Account section. **✕** puts it away for good.
- macOS: without a Teleport account, the agent no longer starts the host only to have it exit ("no Teleport account configured") and restart it every 10 seconds, filling `~/Library/Logs/Teleport/agent.log`. It logs one line and starts the host as soon as the account is saved: it watches the identity directory, and the app tells it through the daemon. `teleport host-admin service status` shows `"needs_setup": true` and says how to set it up.
- **The agent restarts the host on signals, not timers (Linux and macOS).** The host tells the agent when it accepts connections. A host that exits after that is started again at once (it was 10 seconds). A host that fails to start is no longer retried every 10 seconds: it starts again when its settings or this computer's setup change, when another process lets go of its identity, or on `host-admin service start` / **Start** in Settings. `host-admin service status` shows `"host_failed": true` meanwhile, and Settings says the host failed to start.
- Linux: a host that fails to start at login because the display, PipeWire or the desktop portal is not there yet says which, and the agent starts it as soon as that part appears (its socket, or the portal's name on the session bus) instead of waiting for **Start**. Settings shows "Host waiting for …" meanwhile. The packaged and NixOS user units are now ordered after `pipewire.socket` and `xdg-desktop-portal.service` too, and pull in `pipewire.socket`.
- Linux: the host settings (Settings → This computer) follow the host and the service as they change instead of asking every second (the host's admin socket answers a waiting `WaitChange` request when something it shows changes; a host from before this is refreshed on clicks and service changes only). Codes, invite links and account changes need the status on screen to be current, not less than 2 seconds old; with a host from before this still running, Stop and Start it once. Confirmations wait for the second click, another button or leaving the section, not 10 seconds.
- The launcher's This Mac settings follow the service's state as it changes (the daemon answers a waiting request when it does) instead of asking every few seconds. Confirmations wait for the second click, another button or leaving the section, not 10 seconds.
- macOS: reinstalling the service (`daemon install`, the Homebrew cask) restarts an unchanged launchd job with `launchctl kickstart -k` instead of unloading it. A changed job is unloaded, and the installer waits for the old process to exit (kqueue) before loading the new one, instead of polling `launchctl` and retrying for 10 seconds.
- **macOS: update the sharing service from the app.** After an upgrade whose service step failed (`brew upgrade` without a terminal for the password, an unattended upgrade), the home screen says "Teleport was updated — update the sharing service" and **Update** reinstalls it after macOS's administrator dialog; **Settings → This Mac → Sharing** has the same. The app asks when the service's launchd jobs are there but the daemon is not running, when they run another copy of Teleport, or when the daemon is another version (the daemon's state now includes `version`; 0.12 daemons count as older). It checks at launch, when the service comes or goes, and when Teleport.app is replaced on disk while it runs.
- macOS: `teleport daemon install` and the Homebrew caveats point to the app for the account and listen address instead of the two commands.
- **macOS hosts: privacy mode (black screen while connected).** With `teleport host --privacy-mode request` (or the host service's **Privacy mode** setting, `teleport host-admin config privacy_mode request`), a viewer connecting with **Host screen: private** (`--privacy`) turns the Mac's displays black for the session while the stream keeps showing the desktop; `always` does it for every session. The displays come back when the session ends, and also when the host is stopped, crashes or hangs: a helper process holds the blanking and macOS undoes it when that helper exits. Clients now say in the session when a host does not allow privacy mode, instead of only logging it. See docs/virtual-display.md, "macOS".
- macOS app: the libav (H.264/H.265 software decoding), WebRTC and curl GStreamer plugins load again. The app bundled one `libiconv.2.dylib` where it needed two different libraries of that name, so plugins that use libidn2 failed with `Symbol not found: _libiconv`; each library now gets its own copy. The soup plugins no longer open libsoup from `/nix/store` (which, on Macs with Nix, loaded a second GLib: `Class GNotificationCenterDelegate is implemented in both`), and the app ignores `GST_PLUGIN_PATH` and `GIO_EXTRA_MODULES`. `tools/macos-app.sh` now fails if any bundled library refers to `/nix/store` or imports a symbol its bundled dependency does not export.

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
