# When the connection drops

A Teleport session has one window from start to finish. While it is not
showing the desktop (connecting, reconnecting, or after the session
stopped) the window shows a card over the last frame, dimmed. The window
closes only when you close it, choose **Disconnect** or **Close**, or press
**Esc** (which asks first while Teleport could still reconnect).

Keyboard: **Enter** presses the blue button, **Tab** / **Shift+Tab** move
between buttons (Space or Enter presses the focused one), **Esc** backs out.
**Details** shows the technical reason, and **Copy details** (or Cmd/Ctrl+C)
copies it for a bug report.

## What the card says

| Card | When | Buttons |
| --- | --- | --- |
| Connecting to *desktop*… | The first connection. The bar shows *Finding the host*, *Signing in*, *Starting video* as each step happens. | Cancel |
| Reconnecting to *desktop*… | The connection dropped (network, host restart, relay), you chose **Reconnect** in the toolbar, or new stream settings need a new connection. | Disconnect (plus Reconnect now and Wake while waiting) |
| Can't reach *desktop* | An attempt got no answer. Lists what to check. Teleport keeps trying (with `--reconnect`, which the launcher always passes). | Try again, Wake *desktop* (when the saved desktop knows how to wake it), Disconnect |
| Lost the connection to *desktop* | The connection dropped and the client was started without `--reconnect`. | Reconnect now, Disconnect |
| *Desktop* ended the session | The host disconnected the session on purpose: someone at the host, the idle limit, the owner left (guests), the host stopped sharing (shut down, or its sharing service stopped or restarted), or this client cannot join a shared stream. The host's own words are shown. Teleport does not reconnect against the host's will. | Reconnect, Close |
| *Desktop* ended the session (sign in) | The host's Teleport account changed, or this device's access was removed, while connected. | Sign in…, Close |
| Sign in to *desktop* again | The host said it does not accept the saved sign-in: unknown, removed, replaced, expired or already used. Only a host that says so leads here (see "Hosts" below). | Sign in…, Try again, Close |
| *Desktop*'s identity changed | The desktop's address answered, but with another certificate than the one this device approved: the host was reinstalled or reset, or another computer answers there. Teleport does not connect to it and does not retry on its own; pairing again approves the new identity knowingly (see below). | Pair again…, Try again, Close |
| *Desktop* can't be shared yet | The host's operating system does not let Teleport share its screen (macOS Screen Recording not allowed). Someone at the Mac allows it in Teleport → Settings → This Mac. Not retried on its own. | Try again, Close |
| *Desktop* didn't let this device in | The host said no for now: someone at the host declined a guest or did not answer in time, or it has no room for another session. | Try again, Close |
| This one-time session has ended | A session-only sign-in or ticket is used up; it cannot connect twice. | Sign in again…, Close |
| SSH agent sharing paused | A session that shared your SSH agent stopped. Teleport never shares the agent with a new connection without asking. | Reconnect and share agent (this is the consent), Reconnect without it, Disconnect |
| Update Teleport to connect to *desktop* | The host runs another Teleport protocol version. | Try again, Close |
| *Desktop* can't stream with these settings | The host cannot serve the codec, HDR or SSH agent sharing asked for, this device cannot decode a shared stream, or the host did not apply the requested display and video settings within 15 seconds of connecting. Details names the setting. | Try again, Close |
| The session stopped | Something on this device stopped the session (decoder, display). | Reconnect, Close |

**Sign in…** (and **Pair again…**) in a session the launcher started brings
the launcher to the front on this desktop's sign-in (the client exits with
status 3, which the launcher reads). If that launcher has quit in the
meantime (its end of the session's output is closed), or the session was not
started by one, a new launcher opens on the desktop's sign-in instead
(`TELEPORT_SIGN_IN`).

**Pair again…** opens the launcher on the desktop's sign-in with the warning
"This desktop's identity changed. If you reinstalled Teleport on it, pair
again; otherwise someone may be impersonating it." (exit status 4, or
`TELEPORT_PAIR_AGAIN` with `TELEPORT_SIGN_IN`). The saved identity is kept
until a fresh sign-in (Teleport account password, pairing code, or system
login) succeeds against the new host and the user approves its new
fingerprint on that same warning; only then are the pin and the sign-in
replaced together (the old Wake-on-LAN card is dropped, the name, relay and
stream settings stay). A system login reads the new certificate first and
sends the password only after that approval. Cancel keeps the old identity.
An ordinary sign-in that meets another identity shows the same warning; a
sign-in never replaces the pin by itself, and editing a desktop's address
keeps it.

**Esc** while Teleport tries asks first: *Stop connecting?* on the first
connection, *Disconnect?* once a session could resume.

Stream settings, the chosen monitor, keyboard capture and the display layout
carry over to the reconnected session. Nothing is sent to the host while
disconnected; held keys and controller buttons are released when the
connection drops.

## When Teleport tries again

Reconnect attempts start on events, not on a clock:

- the drop itself (at once);
- a network change: on macOS a routing socket (`PF_ROUTE`) reports new or
  removed addresses, interfaces going up or down and gateway routes; on Linux
  an rtnetlink socket reports link and address changes and default or
  gateway routes in the main table. Interfaces that churn without deciding
  whether a host can be reached are left out: macOS's peer-to-peer Wi-Fi
  (`awdl`, `llw`) and Linux's container and VM plumbing (`veth`, `docker`,
  `br-`, `virbr`, `cni`, `flannel`, `cali`, `lxc`). VPN tunnels count;
- the computer waking from sleep (macOS `NSWorkspaceDidWakeNotification`,
  Linux logind `PrepareForSleep`);
- with a relay, the host's signed presence turning online
  (src/presence.rs);
- **Wake** finishing with the host awake;
- the window coming back to the front, and the buttons.

An event during an attempt is remembered, not acted on at once, so a burst
of route changes cannot keep restarting an attempt; if that attempt fails,
the next starts immediately. Network changes skip the back-off below once:
after an attempt a network change started has failed, further network
changes wait for the back-off's retry (other events still start one at
once). Routes that keep changing (a VPN reconnecting, containers starting)
while attempts fail at once therefore cost at most two attempts per back-off
step, not one per change.

One timer remains: after a failed attempt, Teleport tries again after 1, 2,
4, 8 and then every 15 seconds if no event came first. A host that restarts
or powers on behind an unchanged network sends nothing a client can see
without a relay, so this bounded retry is the only way to notice it. Each
attempt is itself bounded by the connection timeout.

The card's window waits for SDL events; the attempt, the signals and the
theme reader wake it with an SDL user event. It does not redraw on a timer.

## Hosts

### Why a session ended

Hosts tell clients that declare `ClientFeatures::session_end` why they
removed them (`Update::SessionEnded`): by the host, idle, owner left,
unsupported, host stopping, account changed, access revoked. Clients send
`ClientFeatures` to Linux hosts (which take keyframe requests) and to hosts
that advertise `Desktop::session_end` (macOS and Windows hosts do).

- Linux hosts send it for a disconnect from the host's UI, the idle limit,
  the owner leaving, a revoked device, a stream the client cannot join, and
  when the host shuts down.
- macOS and Windows hosts serve one viewer and have no disconnect button or
  idle limit; they send it when they stop: SIGTERM or Ctrl+C (the sharing
  service stopping or restarting the host) is *host stopping*, SIGUSR1 is
  *account changed*. The app's **Account** section stops sharing with
  `daemon::Call::StopForAccount`, so the agent stops the host with SIGUSR1;
  a sharing service from before it is sent the plain stop and its sessions
  read *host stopping*.

After sending it, a host waits for the client to close the connection (the
client does as soon as it reads it), at most 2 seconds on macOS and Windows
and 300 ms on Linux, so a hung client cannot hold up the host.

**Limitation:** hosts from before `SessionEnded`, and clients that do not
declare it, see only a close. The client cannot tell that from a dropped
connection, so it shows *Reconnecting* (or *Lost the connection* without
`--reconnect`) and tries again; such a host may turn it away again.

### Why a connection was turned away

A host that refuses a connection says why before it closes it
(`protocol::Refused`): the sign-in is not accepted, has expired, or was a
single-use one already used; a guest was not approved; it is full; or it
cannot serve the request. The reason goes where the desktop's metadata
would be (the `desktop` track of the `desktop` broadcast), so it works the
same directly, peer-to-peer and through a relay, and needs no negotiation:
clients from before it fail to read it as a desktop and fail as they did on
a bare close. The host keeps a refused connection until the client closes
it, at most 10 seconds in all (the connection's handshake counts), and at
most 16 at once (more are closed bare).

Through a relay, a hello the host turns away before any session exists (a
sign-in it does not know, one that needs this device paired again, a
ticket already used or expired) is answered on `<session>/refused` in place
of the reply: a `protocol::Refused` signed with the host's pinned key over
the client's handshake key, so neither the relay nor anyone else on its
namespace can make a client ask for a sign-in (src/relay.rs). A refusal
that does not verify is ignored and the attempt goes on.

Only such a refusal leads to **Sign in**. A connection that closes before
the desktop starts without one (a host from before refusals, a host that
restarts or loses its network meanwhile) is a drop: the card shows *Can't
reach* and Teleport keeps trying.
