# Local host audit dashboard

Use `tools/host-audit.py` with Python 3.10 or later to review host access and
issuer decisions. Supply any combination of a host event file, a host status
snapshot on standard input and an issuer decision file.
It makes no network requests and changes no host settings.

## Review access

Run the following as the host service account. Use the same identity directory
as the running host. Pipe only the `status` response into the report to avoid
storing raw admin data.

```sh
teleport host-admin --identity-dir /run/teleport/host status |
  python3 tools/host-audit.py --status
```

Check whether a code is open, Linux system login is available and the
Teleport account requires U2F. Review **Host settings → Quick Support**
for the permissions selected when issuing a support code. A support guest
needs live approval even when another guest device is trusted. A missing flag displays as **Unknown**. Review the
number of pending approvals, active sessions and trusted guest devices.
The control holder is shown by role. The grants table counts how many live
guests, enrolled guest devices and open invites allow each capability.
These populations can overlap. A grant alone says nothing about actual use.

## Include session history

Enable [host supervision events](supervision.md) with the host option
`--events-file /var/log/teleport/events.jsonl`. Substitute the actual path
below. The event file alone works even after the host stops.

```sh
python3 tools/host-audit.py --events /var/log/teleport/events.jsonl --recent 50
```

For a combined offline report, choose a new file in a private directory.

```sh
teleport host-admin --identity-dir /run/teleport/host status |
  python3 tools/host-audit.py --status --events /var/log/teleport/events.jsonl \
    --html host-audit.html
```

Open the file locally. It has no scripts or external resources. The tool
requests mode `0600` on creation and refuses to overwrite existing paths.
Regenerate with a new filename to refresh. The generation time is when the
tool ran. A supplied snapshot can be older and the log can change during a read.

Totals cover the supplied file in full. Recent activity shows the last 25
recognized records in reverse file order, with UTC timestamps. Use
`--recent` to show 1–500 entries. Unknown events and malformed records,
including lines over 64 KiB, have separate counts. Status input is limited
to 8 MiB. An invalid snapshot stops report generation.

## Include issuer decisions

Pass the private JSONL file configured as `Audit` in the [OIDC issuer](issuer.md).
Run where you have read access to the file. The dashboard never contacts the
issuer or needs its signing key, client secret or configuration file.

```sh
python3 tools/host-audit.py --issuer-events /var/lib/teleport-issuer/decisions.jsonl
```

Add `--html issuer-audit.html` for an offline report. To review host and
issuer activity together, add `--issuer-events PATH` to the combined command
above. Issuer totals always include **all hosts in the supplied file**.
They are independent of host session totals and the `--recent` setting.

The report counts authentication and policy denials, tickets issued, web
codes created, attempts to use expired codes, capacity denials and signing
failures. A successful web request can produce both a code and a ticket.
The host still controls admission. The totals cannot establish how many
people connected or how many codes expired unused.

The policy table groups records by the issuer's configured rule ID. Labels
such as **Rule 1** follow first appearance in the file to keep raw IDs out
of the report. Their order can change across files or after log rotation.
The first 256 rules have individual rows and further rules share **Other rules**.
Authentication and policy denials occur before a rule is selected and appear
only in the totals. Invalid rule IDs on decisions that require a rule count
as malformed. Unknown outcomes have a separate count.

## Privacy and coverage

The output includes only counts, flags, timestamps and predefined labels.
Names, addresses, identifiers, free-form reasons and credentials stay out of
the report. Keep the original files private. Even aggregate activity times
and access settings can be sensitive. Host events are best effort. Rotation,
partial writes and restarts can affect totals. This history cannot establish
who made a policy change or provide a tamper-evident audit trail.

## SSO boundary

The optional [issuer service](issuer.md) can authenticate a user through its identity provider,
check host access and issue a [session ticket](tickets.md). The host needs an
identity directory and a trusted `--ticket-issuer-key`. Tickets are single-use,
bound to the host and client key, and grant guest access. Start with view-only
permissions and keep the default `--ticket-approval local`. Select `issuer`
only when the issuer obtains the machine owner's consent.

The issuer must handle identity verification, group mapping, deprovisioning
and identity audit records. The dashboard cannot verify an SSO identity from
a session name or determine which issuer keys the host trusts. It adds no
OIDC, SAML or SCIM endpoints. Review remembered devices, Quick Support, legacy CLI codes and Linux
system login separately. Enabling tickets leaves those paths available.

Run the offline fixture tests with `python3 tools/test_host_audit.py`.
