# Host settings and sign-in

**Teleport account** is the default sign-in method. Each host has one local
Teleport account. Use it on your own computers to save revocable device access.

| Client choice | Host setup | Access |
|---|---|---|
| **Teleport account** | Set a local Teleport password | Saved owner device |
| **Quick Support** | Open a support code and approve the guest | One guest session, up to an hour |
| **More options → Linux login** | Enable [PAM login](system-login.md) | One owner session |
| **More options → Pair device** | Open an [owner pairing code](pairing.md) | Saved owner device |

These features require the updated host and client. They do not change the Linux
login password, unlock a logged-out graphical session, or replace portal consent.
Use a trusted LAN/VPN; the authentication integration has not had an independent
security audit.

## Configure the host

Start a persistent host (`--identity-dir`) or use the existing NixOS user service.
On Linux, choose **Host settings** in the native launcher, or run:

```sh
teleport host-manager
```

Enter a username and passphrase, confirm the passphrase and choose **Save password**.
The settings window also manages Quick Support, guest requests and enrolled devices.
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
account separately from Linux login.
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
Enter the host's Teleport username and passphrase under **Teleport account**
and choose **Continue**. For a previously enrolled desktop use **••• → Sign in again**
to choose another method.
On first contact, compare the displayed SHA-256 fingerprint with **Host settings**
or a trusted `teleport host-admin status` response. Approve a match to start the session.
The client saves a device credential and the
host's certificate fingerprint, not your passphrase. Subsequent connections use
that saved identity without another password prompt.

CLI enrollment also hides the password prompt:

```sh
teleport login HOST:4443 --username work --device-name work-linux
```

Allow TCP on the host's listening port for enrollment and UDP for streaming,
restricted to the intended network. With a password configured, enrollment TCP
stays available. Other enabled sign-in methods can keep TCP open after password login is disabled.
A host using a relay also accepts password enrollment through it, with no
reachable port: `teleport login HOST:4443 --username work --relay-host ID --relay ...`
(see [enrollment through the relay](relay.md#enrollment-through-the-relay)).

When adding another address for the same host, verify the fingerprint again.
A familiar address or VPN membership alone cannot establish host identity.

## Quick Support

Use this when someone needs temporary control. Stay at the host to review
the request. The helper needs direct TCP access to the host's usual sign-in
port (default 4443) and UDP for direct streaming. Quick Support codes have
no relay pairing link.

1. On the running persistent host choose **Host settings → Quick Support** or
   run `teleport host-admin open-support`. Use a private screen.
   The native window requires no connected or waiting guests.
   A new code replaces any existing support or owner pairing code.
2. Share the host address and six digits privately with the intended helper.
   The code permits one successful exchange within five minutes and at most
   five attempts. **Close code** or `teleport host-admin close-pairing`
   cancels an unused code.
3. The helper chooses **Add desktop**, saves the address, then chooses
   **Connect → Quick Support**, enters the code and chooses **Continue**.
   Compare the first-contact fingerprint with the host. The temporary
   credential expires if unused for 60 seconds after the code exchange.
4. Check that the request is expected, then select it in **Host settings** and
   choose **Allow** or **Deny**. Quick Support always requires live approval.
   From a trusted host terminal use `teleport host-admin sessions` and
   `teleport host-admin approve ID` or `teleport host-admin deny ID`.

The guest can see the desktop and use the keyboard and mouse. Clipboard,
microphone and gamepad forwarding are disabled. Close sensitive windows
before approving. Use **Kick** to end access early. The session lasts at
most one hour. No reusable credential is saved. After disconnection the
helper needs a new code and fresh approval. The launcher can keep the desktop
address and fingerprint for future verification.

## Pairing and revocation

For your own devices, choose **More options → Pair device** on the client.
Generate an owner code with `--pair` at startup or use `open-pairing` while
the host runs. Keep owner codes private. Anyone who redeems one gets saved
owner access. The following commands perform separate administrative actions.

```sh
teleport host-admin open-pairing
teleport host-admin close-pairing
teleport host-admin revoke-device DEVICE_ID
teleport host-admin revoke-all-devices
teleport host-admin disable-password
```

Treat an opened pairing code as secret. Codes expire after five minutes, have a
limit of five attempts, and enroll one device. New code and password enrollments
on persistent hosts get individual credentials. Revoking a managed device also
disconnects its active session at once (within a second at most). Opening
pairing is refused while a guest is connected: a code shown on the shared
screen would let the guest enroll an owner device.

## Owners and guests

Owner pairing and Teleport password enrollment grant **owner** access.
Linux login grants one owner session. Legacy host credentials also grant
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
code-enrolled devices. **Revoke all devices** revokes all managed enrollments.
Neither operation revokes the old shared credential in `pairing.json` or its
copies. Legacy imported credentials remain accepted to preserve existing access.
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
