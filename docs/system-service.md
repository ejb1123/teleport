# The always-on host service (Linux, macOS)

Status: phase 1 of [the system daemon design](design/system-daemon.md).
The default on NixOS and in the .deb, .rpm and Arch packages. Covered by
`tests/daemon.rs`, `nix/module-eval.nix`, `tools/package-smoke.sh`
and the VM test `nix/daemon-test.nix`.

A small daemon runs **from boot** and owns three things:

- whether the host accepts connections (**Start** / **Stop** in Settings);
- the host's settings, which a local administrator can change;
- who may do that: it asks polkit, so your desktop shows its usual
  **administrator password** dialog.

The streaming host itself still runs in your desktop session, started by an
agent there. After a reboot the desktop is reachable once someone has
logged in (keep [unattended start](wake-and-unattended.md) for that, for
now). Connecting at the login screen is phase 2.

Without it (NixOS `mode = "user"`; `teleport-desktop.service` in the packages) the host
is only a service of your desktop session: it starts when you log in, and
its options are fixed in its service file.

## On NixOS

`services.teleport-desktop.mode` is `"system"` unless you set it:

```nix
services.teleport-desktop = {
  enable = true;
  package = inputs.teleport.packages.${pkgs.stdenv.hostPlatform.system}.default;
  users = [ "ej" ];
  listen = "0.0.0.0:4443";
  # Was `extraArgs = [ "--audio-source" "…" ]`:
  audioSource = "alsa_output.usb-Device-00.analog-stereo.monitor";
  # mode = "user"; # the session-only host of 0.10 and earlier
};
```

**Coming from 0.10 or earlier**, where the default was `"user"`: the next
switch installs the daemon and the session's service becomes the agent.
Restart that service once afterwards (`systemctl --user restart
teleport-desktop`) or log in again. Your host
identity, Teleport account and trusted devices stay where they are; clients
keep connecting.

`extraArgs` must not repeat an option that is now a setting (`--listen`,
`--audio-source`, `--clipboard`, `--microphone`, `--max-sessions`,
`--virtual-display`, `--privacy-mode`, `--guest-idle-minutes`,
`--bandwidth-cap`, `--guest-approval-timeout`); the module refuses it and
names the option to use instead.

## What asks for a password

| You do | Asked for |
|---|---|
| Look at the host's state, sessions and devices | nothing |
| Approve, deny or disconnect guests of **your own** desktop; Quick Support; invites | nothing (you must be at the desktop) |
| The same for another user's desktop | administrator password |
| Start or stop the host | administrator password |
| Change a setting under **Configuration** | administrator password |
| Teleport account, trusted devices, security key | administrator password |

The answer is remembered for a few minutes, as with other system settings.
Root is always allowed. Over SSH there is nobody to ask, so use
`sudo teleport host-admin …`.

Administrators can change these rules with ordinary polkit rules for the
actions `dev.teleport.sessions`, `dev.teleport.sessions-other`,
`dev.teleport.service`, `dev.teleport.configure` and `dev.teleport.accounts`.

## Settings

The values from the NixOS module (written to `/etc/teleport/host.json`) are
the defaults. A change made in **Settings → Configuration** is kept in
`/var/lib/teleport/settings.json`, shown as "Changed on this computer", and
wins until you **Reset** it. Changing a setting restarts the host, which
ends its sessions.

`services.teleport-desktop.localOverrides = false` makes the module the only
source; Settings then shows the values without letting you change them.

From a terminal:

```sh
teleport host-admin service status        # accepting? who runs the host?
teleport host-admin service stop          # stop accepting connections
teleport host-admin service start
teleport host-admin config                # all settings and their source
teleport host-admin config max_sessions 2
teleport host-admin config max_sessions --reset
```

**Stop** means "do not accept connections": the host process ends and its
port is released, but the daemon keeps running, so **Start** works from the
same window.

## What phase 1 does not protect

The host still runs as the desktop's user and keeps its identity in that
user's home (`~/.local/state/teleport/host`). That user can therefore still
reach their own host directly, for example with
`teleport host-admin --identity-dir ~/.local/state/teleport/host …`, without
the administrator's password. The password protects the host from **other**
local users and from changes made by accident. Phase 3 of the design moves
the identity and the network connection into the daemon, which closes this.

## With the .deb, .rpm and Arch packages

Installing the package enables the daemon (`teleportd.service`) and, for
every user, the session agent (`teleport-agent.service`). The agent starts
only for members of the `teleport` group, the users whose desktop session
may run this computer's host. Nobody is in that group until an
administrator says so:

```sh
sudo usermod -aG teleport "$USER"     # then log out and in
teleport host-admin service status   # "user": you, "host_running": true
```

The host listens on `127.0.0.1:4443` until you change the listen address:
**Settings → This computer → Configuration**, or

```sh
sudo teleport host-admin config listen 0.0.0.0:4443
```

`/etc/teleport/host.json` holds the system's values and is kept on upgrade:

```json
{
  "groups": ["teleport"],
  "settings": { "listen": "127.0.0.1:4443" },
  "extra_args": ["--system-auth-helper", "/usr/lib/teleport/teleport-pam"]
}
```

`groups` and `users` name who may run the host; `settings` takes the keys
`teleport host-admin config` lists; `extra_args` are host options without a
setting (here [system login](system-login.md); `teleport host --help`).
Restart the daemon after editing it (`sudo systemctl restart teleportd`).
`"local_overrides": false` makes the file the only source.

**Coming from 0.10 or earlier:** a host you enabled with `systemctl --user
enable teleport-desktop` (settings in `~/.config/teleport/host.env`) keeps
running as before, and Settings keeps managing it. The daemon is enabled
beside it and stays idle. To move to it, copy your `host.env` values into
`/etc/teleport/host.json` (`TELEPORT_LISTEN` is `listen`), then:

```sh
sudo usermod -aG teleport "$USER"
systemctl --user disable --now teleport-desktop     # then log out and in
```

To do without the daemon: `sudo systemctl disable --now teleportd`; an
upgrade does not enable it again.

## On macOS

Status: new; tested without installing (see the end of this section). The Mac
host is still the preview host: the main screen, H.264, one guest at a
time, signed in with this Mac's Teleport account.

### Set up sharing in the app

Open Teleport and click **Share this Mac** at the bottom of the window (or
**Settings → This Mac**). When the service is installed but the Mac has no
Teleport account yet, the home screen says **Finish setting up sharing for
this Mac**; **Set up** goes to the same place.

1. **Sharing**: if the service is not installed, **Install sharing
   service** installs it (macOS asks for an administrator's password).
2. **Account**: choose a username and a passphrase of at least 12
   characters, then **Create account**. It is written to
   `~/Library/Application Support/Teleport/host`, as `--set-password`
   does, and sharing starts.
3. **Sharing → Who can connect**: **Only this Mac** (`127.0.0.1:4443`,
   where it starts) or **Other computers on my network** (`0.0.0.0:4443`).
   macOS asks for an administrator's password.

The Sharing section also shows whether sharing is on (with **Start** and
**Stop**) and the host fingerprint, which devices show the first time they
connect. **Options** has the service's other settings. Changing an
existing account signs out the devices that used the old one; while
sharing is on, the app stops it for the change and starts it again (macOS
asks for the password).

#### After an update

When Teleport is updated (`brew upgrade`, or a new Teleport.app), the
service has to be reloaded with the new app, which needs an administrator's
password. The Homebrew cask does it, but that step fails without a
terminal to ask in (an unattended upgrade). **If the service step failed,
open Teleport and click Update**: the home screen then says "Teleport was
updated — update the sharing service", and **Settings → This Mac →
Sharing** has **Update sharing service**. macOS asks for the password; the
app follows the service as it comes back and says when it runs the new
version, or shows the installer's error.

The app asks for this when (the banner's words say which):

- the daemon is another version than the app (0.12 daemons do not report
  one, so they count as older): "Teleport was updated — update the
  sharing service", **Update**;
- the jobs run another copy of Teleport than the app you opened (a
  Teleport.app elsewhere): **Update** switches them to this one;
- the service's launchd jobs exist but the daemon is not running (an
  upgrade unloaded it and nothing loaded it again), or one job is missing:
  "Sharing is off — …", **Reinstall**.

The banner stays while the install runs ("Installing the sharing
service…"), then shows how it went: done, "Cancelled. Nothing was
changed.", a password macOS did not accept, or the installer's own reason
(hover for the raw text), with **Try again**. ✕ puts the result away.

#### When an upgrade removed the service

The cask's `uninstall launchctl:` runs on every upgrade and deletes both
launchd jobs; when the postflight that installs them again fails (no
password in an unattended `brew upgrade`), the service is gone. If this Mac
already has a Teleport account (sharing was set up), the home screen then
says **Sharing is off — reinstall the sharing service** with
**Reinstall**, and Settings → This Mac says the same. The same banner
shows when the daemon runs but your session's agent job is gone or not
running (launchd is asked: `launchctl print gui/UID/dev.teleport.agent`).

#### Only from Applications

The app installs and updates the service only from a Teleport.app in
`/Applications` (where the cask puts it). A copy opened from the disk
image (`/Volumes/…`), one macOS runs from a temporary folder because it
was opened where it was downloaded (App Translocation,
`/private/var/folders/…/AppTranslocation/…`), or one in a home folder
would leave jobs naming a program that goes away: the app says **Move
Teleport to Applications first** with **Show in Finder**, and offers no
Update from such a copy. `sudo teleport daemon install` refuses the same
places (a Nix profile or other fixed path is fine from the command line).

Two installers at once (the cask's postflight and the app's Update) take
turns: each holds `/Library/Application Support/Teleport/install.lock`
for its whole run. One that had to wait, and finds the jobs it would
write already there and running, restarts nothing and reports success.

#### When sharing cannot start

The host tells the agent why it stopped, and the app says it in plain
words with the fix; the raw error is under **Details**. `host-admin
service status` shows it as `host_error`.

| Cause | The app offers |
| --- | --- |
| The listen port is used by another program | **Use port N+1** (the same address, the next port) |
| The account file (`access.json`) is damaged or unreadable | **Repair account**: the file is kept as `access.json.damaged`, then create the account again (devices sign in again) |
| Another host started in Terminal holds the account | Nothing to click: sharing starts when it quits |
| The host quit again and again right after starting (5 times in a row, each within 30 s of its start) | **Try again**; it is also started again by a settings change |
| Anything else | **Try again**, with the details |

**Try again** (and **Restart sharing**) start the host again with the same
settings; for your own desktop this needs no administrator's password
(`Call::Restart`; older daemons fall back to a plain start, which asks).

If the sharing service itself does not run, the app asks launchd why
(`launchctl print system/dev.teleport.daemon`, readable by any user):

| launchd says | The app says and offers |
| --- | --- |
| last exit code 78 (EX_CONFIG), or the job's log folder is gone | "The sharing service can't start: a folder it needs is missing." **Repair** |
| the job is not loaded | "…macOS has not loaded it." **Repair** |
| another exit code, not running | "…it stops as soon as it starts (exit code N)." **Repair** |

**Repair** is the install (one administrator dialog): it makes
`/Library/Logs/Teleport`, `run` and `state` again with their owners and
reloads both jobs. Since 0.13 the jobs name no log file and no user, so
a deleted folder can no longer stop launchd: the daemon starts as root,
makes its runtime, state and log folders (owned by `_teleport`, modes
755/700/755), opens `daemon.log` (not through a link), then becomes
`_teleport` for good before it serves. The agent makes
`~/Library/Logs/Teleport` itself. A log over 10 MiB at start is moved
to `NAME.1`.

#### Screen recording and control

The host reports what macOS lets it do (Screen Recording; Accessibility
for keyboard and mouse control) when it starts and when a viewer's
capture is refused; under the service it asks macOS once, so Teleport is
listed in System Settings. While recording is not allowed the status says
"Sharing is on, but macOS blocks screen recording" instead of "Sharing is
on", with **Allow screen recording** (opens Privacy & Security → Screen &
System Audio Recording) and **Restart sharing**; with `input` on and
control not allowed, **Allow control** (Accessibility). macOS applies a
new permission to a host only after it restarts. The host's own report is
used because the launchd agent's host and the app you click need not be
the same program to macOS; with agents that send none, the app's own
check stands in for it (looked at again whenever its window comes back
to the front).

#### Several users on one Mac

One desktop is shared at a time. When another user's is, the status says
**Sharing NAME's desktop**, and your own setup reminders and banners stay
away until theirs ends.

It checks at launch, when the service starts or stops, and when the app
on disk is replaced while the launcher runs (it watches the folder holding
Teleport.app and its `Contents/MacOS`, and asks the new program its
version). The command below does the same as **Update**.

### Or with commands

The Homebrew cask installs the service itself, and reloads it on every
upgrade (if that step failed, open Teleport and click **Update**, above).
Otherwise, install it once from the app's command-line program
(Homebrew links it as `teleport-desktop`; otherwise
`/Applications/Teleport.app/Contents/MacOS/teleport`):

```sh
sudo teleport daemon install            # --dry-run prints the steps instead
```

It creates the `teleport` group and adds you to it, creates the hidden
service account `_teleport`, writes
`/Library/Application Support/Teleport/host.json`, and loads two launchd
jobs: `dev.teleport.daemon` (from boot; it becomes `_teleport` at once) and
`dev.teleport.agent` (in the desktop session of every member of the
`teleport` group; another user's agent is refused once and stops). Then, as
yourself, if you do not use the app:

The easiest next step is the app: **Settings → This Mac** (account, who
may connect, keyboard and mouse). With commands (`teleport-desktop` from
Homebrew; `daemon install` prints them with the name you typed):

```sh
# Once: this Mac's Teleport account (it asks for a passphrase; Ctrl-C after).
teleport-desktop host --identity-dir "$HOME/Library/Application Support/Teleport/host" --set-password NAME
sudo teleport-desktop host-admin config listen 0.0.0.0:4443    # it starts at 127.0.0.1:4443
teleport-desktop host-admin service status
```

Until the account exists the agent does not start the host: it logs one
line ("not starting the host: this Mac has no Teleport account yet…") and
`host-admin service status` shows `"needs_setup": true`. It watches the
identity directory (kqueue), and the app tells it through the daemon, so
the host starts as soon as the account is saved. While the
`--set-password` command above still runs it holds the account database;
the agent starts the host when that command ends.

How the agent restarts the host (Linux too): the host tells the agent when
it accepts connections, over a pipe the agent passes it. A host that
exits after that is started again at once. A host that exits before it
(a failed start) is not retried on a timer: it waits until its settings
change, this computer's setup changes, the identity it needs is released,
or Try again (`Call::Restart`; `host-admin service start` after a stop).
Meanwhile `host-admin service status` shows `"host_failed": true` and
`host_error` (why). A host that exits right after each start (five times
in a row, each within 30 seconds: a crash-loop bound, not a schedule) is
treated as a failed start too. In 0.12 and earlier every exit was retried
after 10 seconds.

On Linux, at login, the host can start before the rest of the desktop
session. When it cannot open the screen it checks what was missing and
tells the agent over the same pipe; the agent starts it again as soon as
that part is there, without anyone clicking Start:

| Missing | The agent waits for |
| --- | --- |
| The Wayland or X11 display | its socket (`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`, `/tmp/.X11-unix/X<n>`) to appear (inotify) |
| PipeWire | `$XDG_RUNTIME_DIR/pipewire-0` to appear (inotify) |
| The desktop portal | `org.freedesktop.portal.Desktop` to get an owner on the session bus (`NameOwnerChanged`) |

`host-admin service status` then also shows `"host_missing"` (`"display"`,
`"pipewire"` or `"portal"`), and Settings says what the host waits for.
Any other failed start waits as above. The agent's user unit is ordered
after `graphical-session.target`, `pipewire.socket` and
`xdg-desktop-portal.service`, so the usual login does not get there. Each
start takes the session's environment from the systemd user manager
(its `Environment` property, over the session bus) on top of the
agent's own, so a session that imports `WAYLAND_DISPLAY` or `DISPLAY`
after the agent started (`systemctl --user import-environment`,
`dbus-update-activation-environment --systemd`) is seen. A failed start
is tried again when that environment changes: the agent follows the
manager's signals (jobs and units starting, as the session does after
importing) and compares the environment after each.

macOS asks once to let Teleport record the screen, and for keyboard and
mouse control (`input`) to let it control the computer (System Settings →
Privacy & Security). Until releases are notarised, an update's new
signature makes macOS ask again.

`teleport host-admin service start|stop|status` and `teleport host-admin
config [KEY [VALUE|--reset]]` work as on Linux. The settings are `listen`,
`input`, `clipboard`, `audio`, `fps`, `bitrate` and `privacy_mode`
(`off`, `request` or `always`: a black screen on the Mac while connected,
docs/virtual-display.md). A change shows macOS's
own administrator dialog (password or Touch ID); over SSH there is nobody
to ask, so use `sudo`. Refused, the command says so ("Not authorized:
this change needs an administrator…") and points to the app's button or
`sudo`. Logs: `/Library/Logs/Teleport/daemon.log` and
`~/Library/Logs/Teleport/agent.log`. `sudo teleport daemon uninstall`
removes the two jobs and keeps the settings. Running `sudo teleport daemon
install` again replaces both jobs: after moving the app, or to repair the
service.

What is different from Linux:

- Settings → **This Mac** has Sharing, Account and Options; Linux's
  trusted devices, Quick Support, sessions and sign-in security are not
  there yet.
- The Mac host has no admin socket: guests and trusted devices are not
  managed through the daemon. The app writes the account to your own
  identity directory itself (no administrator's password, as with
  `--set-password`).
- Tested on a Mac (macOS 26, Apple silicon), without installing: the
  daemon and agent in private mode start the Mac host with the daemon's
  settings, apply changes, stop and start it; the installer's `--dry-run`
  prints the expected steps. **Never run:** the installer itself (also from
  the app's **Install sharing service**), the launchd jobs, and the
  administrator dialog. The This Mac settings are tested by rendering
  them, not by clicking through them on a Mac. Try
  `sudo teleport daemon install --dry-run` first.
- macOS keeps system services out of `~/Documents`, `~/Downloads` and
  `~/Desktop`: run `teleport` from /Applications (or Homebrew), not from a
  copy in those folders, or changes are refused without a dialog.

## Elsewhere (tarball, AppImage)

Run `teleport daemon` as a system service under a dedicated user with a
runtime directory `/run/teleport` and a state directory
`/var/lib/teleport`, install `dev.teleport.policy` into
`/usr/share/polkit-1/actions`, write `/etc/teleport/host.json` as above, and
start `teleport agent` in the desktop session in place of `teleport host`.
The tarball carries the units and the policy in
`usr/share/teleport/system/`.
