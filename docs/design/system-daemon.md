# Always-on host daemon with admin-authorized settings

**Status:** Accepted. EJ approved the proposed answers to every decision in
[§9](#9-decisions) on 2026-12-29. Phase 1 is built, with the differences
listed in [§8.1](#81-phase-1-as-built); see
[docs/system-service.md](../system-service.md) for how to use it.
**Date:** 2026-12-29.
**Asked for by:** EJ, 2026-12-29: "the service that starts should always run
and we can control it since it is always online, allowing for the user's
system admin password to be able to change it, like in NoMachine". Scope
chosen the same day: a system daemon plus a session agent, with the admin
password guarding service control, host configuration, and accounts and
devices.
**Written against:** `main` at `e4f24b3` (0.9.0), with the one Settings
window from PR #26.

---

## 1. Summary

Today the host is a **per-user systemd service** (`teleport-desktop`) bound to
`graphical-session.target`. It exists only while that user is logged in to a
desktop. After a reboot it is unreachable until someone logs in, so
unattended hosts rely on SDDM auto-login followed by an immediate lock
([wake-and-unattended](../wake-and-unattended.md)). Its settings are
command-line flags from the NixOS module. Its admin socket accepts only the
same Linux user, and **Stop service** in Settings stops the one thing that
could start it again.

NoMachine's model is different, and it is what was asked for:

- a **system daemon** runs from boot, whether or not anyone is logged in;
- it shows **whatever the screen shows**, the login screen included, so a
  remote user signs in through the greeter like a local one;
- its **server settings** are changed from the desktop UI, and the change is
  authorized with a **local administrator's password**.

This proposal splits Teleport's host in two:

- **`teleportd`**, a system service, owns everything that must outlive a
  desktop session: the network listener, the host identity, accounts and
  devices, configuration, relay presence, wake relay and the admin API.
- A **capture agent** that `teleportd` starts in whatever is on the active
  seat:
  - a **console agent** at the login screen: KMS capture plus uinput input,
    both of which exist in part today;
  - a **session agent** inside a logged-in desktop: today's portal capture
    and input, unchanged.

Admin actions go through **polkit**. The desktop's own polkit agent (KDE's
on Plasma) asks for the administrator password, and the answer is cached for
a few minutes, as with other system settings.

## 2. Goals and non-goals

Goals:

1. After boot, with nobody logged in, a client can connect and sees the
   login screen. Signing in there opens the desktop in the same connection.
2. `teleportd` is always running, and nothing in the UI can stop it:
   "Stop" means *stop accepting connections*, so the same UI can start it
   again.
3. In Settings → This computer, any local user can see the host's state.
   Changing service state, host configuration, or accounts and devices
   asks for the administrator password once, then remembers it for a few
   minutes.
4. The desktop owner still answers their own guests (approve, deny,
   disconnect, Quick Support) without an admin password.
5. Existing clients keep working: same fingerprint, same saved devices,
   same Teleport account, migrated automatically.
6. NixOS stays declarative. Values the module sets are the defaults, and the
   UI shows which ones a local admin has overridden.

Non-goals, for later:

- creating a new virtual desktop for a user who is not logged in
  (NoMachine "virtual desktops"; see [virtual-display](../virtual-display.md));
- several simultaneous desktops of different users;
- a Windows daemon. (A macOS daemon was a non-goal of this design and was
  added after phase 1 in a reduced form: the same daemon and agent around
  the Mac's direct host, authorized by Authorization Services and run by
  launchd; see [the host service](../system-service.md), "On macOS".)

## 3. Architecture

```
            UDP 4443 / relay
                  │
        ┌─────────▼──────────┐     /run/teleport/admin.sock
        │      teleportd     │◄──── Settings (launcher), host-admin CLI
        │  system service    │          │ polkit CheckAuthorization
        │  user: teleport    │──────────┘ (password prompt via the
        │                    │             desktop's polkit agent)
        │ identity, accounts │
        │ devices, config    │──── logind: which session is on the seat?
        │ QUIC/TLS, relay    │
        └───▲────────────▲───┘
            │ frames,    │ frames,
            │ input      │ input       (unix socket per agent,
     ┌──────┴─────┐ ┌────┴─────────┐    started as a transient
     │  console   │ │   session    │    systemd unit)
     │   agent    │ │    agent     │
     │ KMS + uinput│ │portal + EIS │
     │ (greeter)  │ │ (user ej)    │
     └────────────┘ └──────────────┘
```

### 3.1 `teleportd`

- `teleportd.service`: `WantedBy=multi-user.target`, `Restart=always`, runs
  as a dedicated **`teleport`** system user, not root. State lives in
  `/var/lib/teleport` (`StateDirectory=`), runtime files in `/run/teleport`.
- It terminates QUIC and TLS, authenticates every credential (account,
  device key, guest invite, Quick Support code, system login through the
  existing unprivileged PAM helper), and holds the host key. Agents never
  see the host key or a password.
- It reads **logind** (`org.freedesktop.login1`) for the seat's active
  session and its class (`greeter`, `user`, `lock-screen`), and starts and
  stops agents as that changes.
- It starts agents through **systemd** (`StartTransientUnit` over D-Bus):
  - console agent: `User=teleport-console`, `AmbientCapabilities=CAP_SYS_ADMIN`,
    `SupplementaryGroups=video render input`, `DeviceAllow` limited to
    `/dev/dri/*` and `/dev/uinput`;
  - session agent: `User=<session owner>`, with the session's
    `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` and D-Bus address, `PartOf` that
    session's scope.

  A polkit rule lets user `teleport` start and stop only units named
  `teleport-agent-*`, so the daemon needs no root.

### 3.2 Agents

An agent captures, encodes and injects input. It has no network access
(`PrivateNetwork=yes` / `IPAddressDeny=any`) and talks only over the unix
socket `teleportd` hands it:

- encoded video access units and audio packets out (with monitor layout,
  cursor shape and position);
- input events, clipboard and display requests in, already filtered by the
  session's permissions in `teleportd`.

This reuses today's capture, encoder and input code. Only the boundary
moves: the code that writes QUIC streams in `host.rs` writes to the agent
socket instead.

**Console agent (login screen).**
- Capture: `--source kms` ([kms-capture](../kms-capture.md)) reads the
  greeter's scanout. The greeter composites into the primary plane, but the
  hardware cursor plane is not captured, so the agent draws the cursor
  itself. It knows where the pointer is because it injects the pointer.
- Input: a uinput keyboard and absolute pointer (the gamepad module already
  creates uinput devices). The greeter's compositor picks them up like any
  local device.
- Today KMS capture is view-only and cursorless; this phase adds the input
  and the cursor.

**Session agent (logged-in desktop).** Today's portal capture and portal
remote-desktop input, the HDR path and multi-monitor support, unchanged. It
runs inside the session, so the desktop's own consent and lock screen
behave as they do now.

**Switching.**
1. When the greeter hands the seat to a user session, `teleportd` starts
   the session agent, waits for its first frame, then retires the console
   agent.
2. The client keeps its connection. It sees a new video configuration (a
   key frame with new size and monitors), as it does today when a monitor
   is added.
3. If the session agent cannot capture (portal consent missing, no
   portal), `teleportd` keeps the console agent on the user session as a
   fallback, view-and-control through KMS and uinput, and says so in the
   session banner.

## 4. Admin API and authorization

The socket moves to `/run/teleport/admin.sock`, mode 0666. Anyone local may
connect, and authorization is per request:

1. `teleportd` reads the caller's PID and UID (`SO_PEERCRED`).
2. It asks polkit `CheckAuthorization` for that process
   (`unix-process` subject, `AllowUserInteraction`).
3. If the action needs it, polkit runs the caller's authentication agent:
   KDE shows its usual dialog, "Authentication is required to change
   Teleport host settings", for an administrator (wheel) password.

| polkit action | Covers | Default for an active local user |
|---|---|---|
| `dev.teleport.status` | Read state, fingerprint, sessions, devices (no secrets) | `yes` |
| `dev.teleport.sessions` | Approve, deny or disconnect guests; Quick Support code; take or release control | `yes` for the user whose desktop is shown, `auth_admin_keep` for others |
| `dev.teleport.service` | Start or stop accepting connections; restart agents | `auth_admin_keep` |
| `dev.teleport.configure` | Port, audio source, virtual display, privacy mode, session limits, relay | `auth_admin_keep` |
| `dev.teleport.accounts` | Teleport account, trusted devices, security-key MFA, system login | `auth_admin_keep` |

`auth_admin_keep` caches the answer for the calling process (about 5
minutes), so one password covers a round of edits. A remote session over
SSH has no polkit agent: `teleport host-admin` then fails with "run with
sudo or from the desktop". It works as root, which polkit always allows.

In Settings:
- The Host sections show a lock icon beside **Make changes** in the header.
- Controls are read-only until the first admin action succeeds, then stay
  editable while the authorization is cached. Status stays live throughout.
- A denied or cancelled prompt changes nothing and says so.

## 5. Configuration

There are two layers, read in this order:

1. `/etc/teleport/host.toml`: written by the NixOS module (or the package's
   default), read-only for the daemon.
2. `/var/lib/teleport/settings.toml`: local overrides written by
   `teleportd` after a `dev.teleport.configure` authorization.

Settings shows each value with its source ("from NixOS" or "changed
here") and a **Reset to NixOS default** action. A module option
`services.teleport-desktop.localOverrides` (default `true`) can forbid
overrides on managed machines; the UI then shows the values as read-only.

The flags that today live in `extraArgs` (`--audio-source`, and so on) get
matching config keys, so the PreSonus monitor source on EJ-DESKTOP becomes
`audio.source = "…"` instead of an argument.

## 6. Accounts and users

- The host's Teleport account, devices, invites and MFA move from
  `~ej/.local/state/teleport/host` to `/var/lib/teleport`.
- Each Teleport account maps to one Linux user (`linux_user`). On a
  single-user machine that is the user who owned the old identity
  directory.
- **System login** (PAM) works for any local user listed in the module's
  `users`, not only the user who runs the host.
- Connecting as user X:
  - at the login screen, the client sees the greeter; X signs in there (or
    the daemon can submit X's system-login password to the greeter, as a
    later option);
  - if X's session is active, the client attaches to it;
  - if another user's session is active, the client is told who is using
    the computer and gets view-only access, or is refused (decision D6).

## 7. Migration and compatibility

- On first start, if `/var/lib/teleport` is empty, `teleportd` imports the
  identity directory of the first user in `users` (host key, accounts,
  devices, invites, MFA). It keeps the **same host key**, so every client's
  pinned fingerprint still matches, and renames the old directory to
  `host.migrated`.
- `teleport host` (the user-run host) keeps working for development, tests
  and non-systemd setups. The NixOS module switches to `teleportd` when
  `services.teleport-desktop.mode = "system"` (default `"user"` in 0.10,
  `"system"` after it).
- `unattended.enable` (auto-login and lock) becomes unnecessary in system
  mode, and the module warns if both are set.

## 8. Phases

1. **Daemon and admin** (no new capture):
   - `teleportd` as a system service with `/var/lib` identity, migration,
     layered config and the polkit-checked admin socket;
   - it supervises the existing per-user host as the session agent, handing
     it the host key by file descriptor;
   - Settings talks to `teleportd`, with **Make changes** and lock states.

   Delivers: always-on daemon, password-protected settings, start and stop
   that can be undone. After a reboot the desktop still needs a login.
2. **Login screen:**
   - console agent: KMS capture plus uinput keyboard and pointer plus a drawn
     cursor;
   - logind-driven switching between agents;
   - module `mode = "system"` drops auto-login.

   Delivers: connect from boot.
3. **Agent boundary:** QUIC terminates in `teleportd`; agents become
   network-free, and the session agent loses the host key.
4. **Later:** virtual desktops for logged-out users; multi-user sessions.

### 8.1 Phase 1 as built

Phase 1 was kept smaller than the list above. Where it differs:

- **The agent dials the daemon.** The session's `teleport-desktop` unit runs
  `teleport agent`, which connects to `/run/teleport/agent.sock`; the daemon
  does not start it. The daemon accepts one desktop at a time, from a user
  in `users`.
- **The identity stays in the user's home** (`~/.local/state/teleport/host`)
  and the host key is not handed over by file descriptor. So there is no
  migration, and the desktop's user can still reach their own host's admin
  socket directly, without the administrator's password. The password
  protects the host from other local users. Phase 3 closes this.
- **Configuration is JSON, not TOML:** `/etc/teleport/host.json` and
  `/var/lib/teleport/settings.json` (§5 otherwise holds).
- **Reading state never asks polkit.** Only changes are authorized.
- **No "Make changes" lock state in Settings.** Each change asks when it is
  made; polkit remembers the answer for a few minutes.
- **NixOS first**, and the module's default since the release after 0.10, when
  the .deb, .rpm and Arch packages began to set the daemon up too (who may
  run the host there: the `teleport` group).

Each phase is one or more PRs, with the existing Xvfb, namespace and
`host_ui` tests extended. Phase 2 needs a VM test with SDDM, because KMS
capture cannot be tested under Xvfb.

## 9. Decisions

| # | Question | Options | Decided (2026-12-29) |
|---|---|---|---|
| D1 | Who runs `teleportd` | (a) root (b) `teleport` user, with agents started through systemd and a polkit rule | **(b)** |
| D2 | Where QUIC terminates in phases 1 and 2 | (a) in `teleportd` from the start (b) in the session agent until phase 3 | **(b)**: ship the always-on daemon sooner |
| D3 | Login-screen capture | (a) KMS + uinput (b) start the greeter under a compositor Teleport controls | **(a)** |
| D4 | Which actions need the admin password | as in the table in §4 | **as in §4** |
| D5 | Config precedence with NixOS | (a) local overrides win unless `localOverrides = false` (b) NixOS always wins | **(a)** |
| D6 | Connecting as X while Y's desktop is active | (a) refuse (b) view-only with Y's approval (c) as a guest of Y | **(b)** |
| D7 | Default `mode` for the NixOS module | (a) `"system"` at once (b) `"user"` for one release | **(b)** |

## 10. Risks

- **KMS capture of the greeter** may hit tiled framebuffers that only a
  hardware encoder can read ([kms-capture](../kms-capture.md)). Both of
  EJ's machines encode on NVENC, which can import them. A software-only
  host would show nothing at the login screen.
- **uinput at the greeter** is seen as a local keyboard and mouse. Anyone
  admitted as owner can type at the login screen. That is the point, but
  it means guests must never be routed to the console agent with input.
- **A dedicated system user with `CAP_SYS_ADMIN`** (console agent only) can
  read any framebuffer on the machine. The unit is sandboxed and
  network-free, but the capability is broad.
- **polkit in a remote-only session:** when the only way in is Teleport, the
  admin prompt appears in the streamed desktop, which works. Over plain SSH
  it does not: document `sudo teleport host-admin` as the recovery path.
