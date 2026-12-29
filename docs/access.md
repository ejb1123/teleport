# Host settings and sign-in

Use **Teleport account** to sign in to a Linux host. Each host has its own
account. For macOS and Windows hosts, see the [direct host preview](../README.md#direct-host-preview).

| Client choice | Host setup | Access |
|---|---|---|
| **Teleport account** | Set a local Teleport password | Remembered owner device by default, or one session |
| **Quick Support** | Open a support code and approve the guest | One guest session, up to an hour |
| **Advanced → System login** | Enable [Linux PAM login](system-login.md) | One owner session |

These features require the updated host and client. They do not change the Linux
login password, unlock a logged-out graphical session, or replace portal consent.
Use a trusted LAN/VPN; the authentication integration has not had an independent
security audit.

## Configure the host

Start a persistent host (`--identity-dir`) or use the existing NixOS user service.
On Linux, choose **Host settings** in the native launcher (it opens
**Settings** at the host sections), or run:

```sh
teleport host-manager
```

Under **Account**, enter a username and passphrase, confirm the
passphrase and choose **Create account**.
The other host sections manage trusted devices, Quick Support, sessions and
guest requests, and security-key sign-in.
Service start/stop controls target
`teleport-desktop.service`; they do not install that service or edit NixOS config.
The default identity directory is `$HOME/.local/state/teleport/host`.

From an already trusted SSH login to the host, use:

```sh
teleport host-admin status
teleport host-admin set-password work
```

Enter a new Teleport passphrase twice at the hidden prompts. Do not pass secrets
in command arguments, chat, or environment variables. The username is case
sensitive; a passphrase must have at least 12 characters. Each host manages its Teleport
account separately from the operating system account.
For optional YubiKey NEO password-plus-touch enrollment, see [U2F setup](yubikey-neo.md).
For a custom identity directory, put `--identity-dir PATH` after `host-admin`
and before its subcommand. Administration uses a private same-user Unix socket,
not a network management endpoint. The updated host must be running.

## Connect from Linux or macOS

Run the client locally on the computer whose keyboard and display you are using:

```sh
nix build
./result/bin/teleport
```

Choose **Add desktop**, save a name and `HOST:4443`, then **Connect**.
Under **Teleport account**, enter the host's Teleport username and passphrase.
Leave **Remember this device** checked on your own computer to connect next
time without entering a password. Clear it for one session without saving a
new device credential. A one-session sign-in does not revoke access you
previously saved. It requires an updated host and fails if the host cannot
issue a one-session credential. To choose another method for a remembered desktop, open
**••• → Sign in again**.

Choose **Continue**. On first contact, compare the full SHA-256 fingerprint
with **Host settings** or a trusted `teleport host-admin status` response.
Approve a match to start the session. Teleport can retain the desktop and
verified fingerprint even for a single session. It never saves the passphrase.

From the command line, sign in once at the hidden password prompt, then
connect using the same address.

```sh
teleport login HOST:4443 --username work --device-name work-linux
teleport client HOST:4443
```

Later connections need only `teleport client HOST:4443`. The client uses the
saved profile. Existing device credentials continue to work.

Allow TCP on the host's listening port for enrollment and UDP for streaming,
restricted to the intended network. With a password configured, enrollment TCP
stays available. Other enabled sign-in methods can keep TCP open after password login is disabled.
A host using a relay also accepts password enrollment through it, with no
reachable port: `teleport login HOST:4443 --username work --relay-host ID --relay ...`
(see [enrollment through the relay](relay.md#enrollment-through-the-relay)).

When adding another address for the same host, verify the fingerprint again.
A familiar address or VPN membership alone cannot establish host identity.

## Quick Support

Use this for temporary help with or without remote control. Stay at the host to review
the request. The helper needs direct TCP access to the host's usual sign-in
port (default 4443) and UDP for direct streaming. Quick Support codes have
no relay pairing link.

1. On the running persistent host choose **Host settings → Quick Support**.
   Review **Keyboard and mouse**, **Clipboard** and **Host audio**, then
   choose **Create support code** on a private screen. From a terminal use
   `teleport host-admin open-support` with the options below.
   The native window requires no connected or waiting guests.
   A new code replaces any existing support or owner pairing code.
2. Share the host address and six digits privately with the intended helper.
   The code permits one successful exchange within five minutes and at most
   five attempts. **Close code** or `teleport host-admin close-support`
   cancels an unused code.
3. The helper chooses **Add desktop**, saves the address, then chooses
   **Connect → Quick Support**, enters the code and chooses **Continue**.
   Compare the first-contact fingerprint with the host. The temporary
   credential expires if unused for 60 seconds after the code exchange.
4. Check that the request is expected, then select it in **Host settings** and
   choose **Allow** or **Deny**. Quick Support always requires live approval.
   From a trusted host terminal use `teleport host-admin sessions` and
   `teleport host-admin approve ID` or `teleport host-admin deny ID`.

Choose the permissions for this session before sharing the code. Full
desktop sharing allows keyboard and mouse control by default. Window sharing
is always view-only. Clipboard and desktop audio are off by default.
For example, choose one of these commands on the host.

```sh
teleport host-admin open-support --view-only
teleport host-admin open-support --clipboard
teleport host-admin open-support --view-only --audio
```

- `--view-only` disables keyboard and mouse control. Clipboard and audio
  permissions are independent.
- `--clipboard` allows explicit two-way text transfers. The host must have
  started with `--clipboard`.
- `--audio` shares desktop playback, including notifications. The host needs
  an audio source configured with `--audio-source`.

The host rejects unavailable channels. Quick Support never grants microphone
or gamepad access. Close sensitive windows before approval. Use **Kick** to
end access early. A session lasts at most one hour. After disconnection the
helper needs a new code and fresh approval. The launcher may keep the desktop
address and fingerprint, but saves no reusable support credential.

## Pairing and revocation

Use **Teleport account** for your own computers. To end a remembered device's
access, open **Host settings → Trusted devices**, choose the device and
click **Revoke selected**. The following commands offer the same controls
from a trusted host terminal.

```sh
teleport host-admin status
teleport host-admin revoke-device DEVICE_ID
teleport host-admin revoke-all-devices
teleport host-admin disable-password
```

Revoking a managed device also disconnects its active session within a second.
[Legacy owner codes](pairing.md) remain available to command-line integrations.
Keep them private. A Linux owner code grants saved owner access, unlike a
Quick Support code. The host refuses to open owner pairing while a guest is
connected because a visible code could let the guest enroll an owner device.

## Owners and guests

Owner pairing and Teleport password enrollment grant **owner** access.
**Advanced → System login** grants one owner session. Legacy host credentials also grant
owner access. Quick Support and invites grant **guest** access. Invited devices
receive the permissions specified by the owner and wait for approval by
default. See [guests and shared sessions](guests.md) for details on these
administrative commands.

```sh
teleport host-admin create-invite --name Alice --uses 1 --minutes 60 --permissions view,gamepad
teleport host-admin sessions          # connected sessions, waiting guests, open invites
teleport host-admin approve ID        # or deny ID
teleport host-admin set-guest DEVICE_ID --permissions view,gamepad,keyboard-mouse --trusted false
teleport host-admin kick ID
teleport host-admin take-control      # release-control gives guests the chance again
teleport host-admin revoke-invite ID
```

`status` lists each device's source (`pairing`, `password`, `invite`) and,
for guests, their permissions. **Revoke all managed** also closes every open
invite.

Changing or disabling the password revokes **password-enrolled** devices, not
code-enrolled devices. **Revoke all managed** revokes all managed enrollments.
Neither operation revokes legacy copies of the host's shared credential.
New hosts do not automatically export `pairing.json`. Existing copies remain valid.
To invalidate that shared credential, stop the host and rotate its entire
identity, then re-enroll clients; this changes the TLS fingerprint too. Do not
delete or rotate identity files while relying on the only remote connection.

## Security boundaries

Password enrollment uses OPAQUE (`opaque-ke` 4.0.1), Ristretto255/TripleDH/SHA-512
and fixed Argon2id parameters (64 MiB, three passes, one lane). The authenticated
exchange binds the host certificate fingerprint and enrollment metadata; the
device credential is returned with authenticated encryption. Current clients
mark their hello with `device_key` (part of that binding) and send a fresh
relay device key right after the password proof; the host stores it in the
same record as the new credential and returns the credential bound to it, or
issues nothing (see [device keys](relay.md#device-keys)). The host persists
an OPAQUE registration record, not a plaintext password. Managed bearer tokens
are stored as hashes on the host. The compatibility shared token remains in its
existing private identity file.

Messages and handshakes are bounded. A persistent host-wide attempt budget and
per-address throttling limit online guessing, but a reachable attacker can still
cause denial of service. A strong unique passphrase and network restrictions
remain necessary. Identity files are private to the host user; client credential
files grant desktop access and must also stay private.

U2F enrollment and peripheral forwarding are separate features. A password
login does not implicitly grant access to a client's SSH agent, smartcard, USB
devices, or FIDO authenticator.
