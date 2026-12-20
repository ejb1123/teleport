# Optional OIDC ticket issuer

Run [the issuer](../tools/issuer) on a trusted Linux service machine to let
a team request guest sessions through its identity provider. It supports a
native ticket download and optional one-use codes for the
[web client](../web/client/README.md). No issuer runs inside the host or launcher.

Each request selects a desktop alias. The service signs a [session ticket](tickets.md)
only when exactly one rule matches both the host and a group from the verified
ID token. Keep local host approval enabled. A policy decision at the issuer
does not establish that the desktop owner approved or started the session.

## Prepare the service

1. Create a dedicated service account and private directories for its files.
   Install a trusted Teleport binary with `ticket sign` support. Use absolute
   paths and keep the executable, config and parent directories protected from
   changes by untrusted users. The issuer needs no root privileges.
2. As the service account, run
   `teleport ticket issuer-keygen /var/lib/teleport-issuer/issuer.key` once.
   Record the printed public key. Keep the private file on this machine.
3. Start each participating host with its existing `--identity-dir`, plus
   `--ticket-issuer-key PUBLIC_HEX --ticket-approval local`. Obtain the host's
   SHA-256 certificate fingerprint from trusted `teleport host-admin status`
   output. The issuer key is trusted by every host configured with its public
   half. Use separate keys for separate trust domains.
4. Register a confidential OIDC web client. Set its exact redirect URI to
   `https://sessions.example.org/callback`. Enable the authorization code flow,
   S256 PKCE and client secret authentication via HTTP Basic. Configure the
   provider to include a `groups` array of stable strings in the **ID token**.
   Set MFA and session lifetime at the provider. The issuer validates discovery,
   signature (RS256 or ES256), issuer, a single client audience, authorized party
   when present, expiry, issue time and nonce. It rejects missing group mappings.
5. Store the client secret alone in a private file. Use regular files accessible
   only to the service account for this secret, the issuer signing key and TLS
   private key. The service rejects group or world permissions and symbolic
   links for these files. Provide a valid TLS certificate chain for the service.

## Configure policy

Save this example as `/etc/teleport-issuer/config.json` after replacing the
example origin, issuer, client ID, paths, host pin and group identifiers.
Omit `WebRelay` to disable the web code flow. Include only extra scopes your
provider needs. The service always requests `openid`.

```json
{
  "Origin": "https://sessions.example.org",
  "Listen": "127.0.0.1:8443",
  "Certificate": "/etc/teleport-issuer/chain.pem",
  "TLSKey": "/etc/teleport-issuer/tls.key",
  "Issuer": "https://idp.example.org/realms/studio",
  "ClientID": "studio-teleport",
  "ClientSecretFile": "/etc/teleport-issuer/client-secret",
  "Scopes": ["groups"],
  "Teleport": "/usr/local/bin/teleport",
  "IssuerKey": "/var/lib/teleport-issuer/issuer.key",
  "Audit": "/var/lib/teleport-issuer/decisions.jsonl",
  "WebRelay": "https://relay.example.org:4444",
  "Hosts": {
    "studio": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  },
  "Rules": [
    {"ID": "review", "Host": "studio", "Group": "reviewers", "Permissions": [], "MaxSeconds": 900},
    {"ID": "support", "Host": "studio", "Group": "technicians", "Permissions": ["keyboard_mouse"], "MaxSeconds": 1800}
  ]
}
```

Only listed groups can qualify. Matches are exact and case sensitive. A member
of both example groups is denied on this host. An empty permission list
allows viewing. Other valid entries are `keyboard_mouse`, `clipboard`,
`microphone` and `gamepad`. Choose a session limit from 1 to 86400 seconds.
The desktop aliases on the request form are public to visitors. Use neutral
names. Ticket holder names use a pseudonymous subject identifier.

Build with Go 1.25 or later from the checkout. Run as the configured service
account with its private files available.

```sh
cd tools/issuer
CGO_ENABLED=0 go build -mod=readonly -o teleport-issuer .
./teleport-issuer /etc/teleport-issuer/config.json
```

Use a dedicated HTTPS origin with no untrusted content. The example listens
on loopback behind a reverse proxy. Forward `/issuer`, `/login`, `/callback`
and `/redeem` to the service over verified HTTPS. Preserve the original Host,
Origin, cookies and query parameters. Set the upstream TLS server name to
the certificate's name. Disable caching, request-body logging and query-string
logging for these routes. Use rate limits for login starts and callbacks.
The service refuses plaintext HTTP. For a standalone deployment use a reachable
listen address and a matching public origin, including any non-default port.

## Request a session

**Native client.** On the client machine run `teleport ticket client-keygen client.key`
in a private directory. Visit `/issuer`, choose the desktop and paste only
the printed public key. Sign in with the provider. Use the downloaded ticket
within 60 seconds with the original key file and separately verified host pin.

```sh
teleport login-ticket HOST:4443 --fingerprint VERIFIED_HOST_PIN \
  --ticket-file session.ticket --key-file client.key
```

**Web client.** Serve the web app at `/` on the same origin. Use a host
configured for the same WebTransport relay as `WebRelay`. It must have an
HTTPS URL without embedded credentials, query or fragment. This flow does
not distribute a relay secret. Choose **Get a code**, select a desktop under
**Web app**, sign in and enter the resulting code in the web app. Protect the
code like a password until it expires. It permits one redemption in 60 seconds.
It is unrelated to the host's six-digit Quick Support or owner pairing codes.

The app POSTs `{"code":"…","client_key":"…"}` to `/redeem` as same-origin
JSON. The service consumes the code before signing a fresh ticket bound to
the web client's public key. It returns `ticket`, `name`, `host_fingerprint`
and `relay.url`. A failed redemption can require a new sign-in. Never put
these codes in URLs, logs or analytics.

## Audit and limits

The private JSONL file records UTC time, outcome, session ID, host alias,
pseudonymous subject when verified and matched policy, permissions and
duration when available. `issued` means the service authorized a signed ticket
for delivery. Match `Session` to the ticket's `sid` in host logs. The subject is
the first 32 lowercase hex characters of SHA-256 over the issuer URL, a zero
byte and the OIDC subject. This allows correlation and remains sensitive.
Protect the logs and define retention. Keep separate provider and host logs.

The service syncs the audit entry before releasing a ticket or code. It
records failed authentication for matched login attempts, policy denials
and signing failures. Unknown states and random invalid code submissions
are rejected before a decision exists. Local files provide no tamper evidence.
Restart after configuration changes or log rotation. Pending five-minute logins
and unused web codes live in memory on one instance and disappear on restart.

Group removal affects subsequent sign-ins. Existing tickets, active sessions
and outstanding codes can survive a provider change until their own limits.
Use host controls for immediate disconnection. Other host access methods
remain available independently. This service provides no SCIM provisioning,
SAML endpoint, automatic host enrollment or organization-wide session revocation.

## Offline tests

After caching the pinned Go modules, run from `tools/issuer`. The second
command includes the actual Teleport signer if that binary has been built.

```sh
CGO_ENABLED=0 GOPROXY=off go test -count=1 ./...
TELEPORT_TEST_BIN=../../target/debug/teleport CGO_ENABLED=0 GOPROXY=off go test -count=1 ./...
```

Tests use a local TLS OIDC provider with disposable keys. They exercise
PKCE, signed tokens, mismatched claims, ambiguous policies, replay, concurrent
redemption, audit failure and the signed grant fields. Before deployment,
test your real provider, proxy, relay and host approval workflow.
