#!/usr/bin/env python3
"""Read-only, offline host access dashboard. See docs/host-audit.md."""
import argparse
from collections import Counter, deque
from datetime import datetime, timezone
from html import escape
import json
import os
from pathlib import Path
import re
import sys

EVENTS = {
    "ready": "Host ready", "relay_connected": "Relay connected",
    "approval_requested": "Approval requested", "session_joined": "Joined",
    "session_refused": "Refused", "session_left": "Left", "exiting": "Host exiting",
}
PERMISSIONS = {
    "keyboard_mouse": "Keyboard and mouse", "clipboard": "Clipboard",
    "microphone": "Microphone", "gamepad": "Gamepad",
}
ROLES = ("owner", "guest")
PATHS = ("direct", "relay", "p2p")
MAX_LINE = 65536
MAX_STATUS = 8 * 1024 * 1024
MAX_RULES = 256
POLICY_ID = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}")
RULE_OUTCOMES = {
    "issued": "Tickets", "code_created": "Web codes", "code_expired": "Expired",
    "capacity_denied": "At capacity", "signing_failed": "Sign errors",
}
DECISIONS = {
    "authentication_denied": "Authentication denied", "policy_denied": "Policy denied",
    "issued": "Tickets issued", "code_created": "Web codes created",
    "code_expired": "Expired code attempts", "capacity_denied": "Code capacity reached",
    "signing_failed": "Signing failures",
}


def utc(ms):
    if type(ms) is not int or not 0 <= ms < 253402300800000:
        raise ValueError
    return datetime.fromtimestamp(ms // 1000, timezone.utc).strftime("%Y-%m-%d %H:%M:%S")


def records(stream, counts):
    """Limit memory even when an oversized record spans several reads."""
    while line := stream.readline(MAX_LINE + 1):
        if len(line) > MAX_LINE:
            while line and not line.endswith(b"\n"):
                line = stream.readline(MAX_LINE + 1)
            counts["invalid"] += 1
            continue
        try:
            event = json.loads(line)
            if not isinstance(event, dict):
                raise ValueError
        except (ValueError, RecursionError):
            counts["invalid"] += 1
            continue
        yield event


def issuer_tables(stream):
    counts = Counter()
    rules = {}
    for event in records(stream, counts):
        outcome = event.get("Outcome")
        policy = event.get("Policy")
        if not isinstance(outcome, str):
            counts["invalid"] += 1
            continue
        if outcome not in DECISIONS:
            counts["unknown"] += 1
            continue
        if outcome in RULE_OUTCOMES:
            if not isinstance(policy, str) or not POLICY_ID.fullmatch(policy):
                counts["invalid"] += 1
                continue
            # Never render a supplied policy ID. Limit distinct untrusted keys.
            if policy not in rules and len(rules) >= MAX_RULES:
                policy = None
            if policy not in rules:
                rules[policy] = Counter()
            rules[policy][outcome] += 1
        counts[outcome] += 1
    yield ("Issuer decisions", "Log total"), [
        *((label, counts[key]) for key, label in DECISIONS.items()),
        ("Malformed or oversized records", counts["invalid"]),
        ("Unknown decisions", counts["unknown"]),
    ]
    yield ("Issuer policy", *RULE_OUTCOMES.values()), [
        (f"Rule {index}" if policy else "Other rules", *(values[k] for k in RULE_OUTCOMES))
        for index, (policy, values) in enumerate(rules.items(), 1)
    ]


def activity(stream, limit):
    """Read in append order, even when the host clock changes or session IDs reset."""
    history = deque(maxlen=limit)
    counts = Counter()
    for event in records(stream, counts):
        try:
            if not isinstance(event.get("event"), str):
                raise ValueError
            at = utc(event.get("at"))
        except (ValueError, RecursionError):
            counts["invalid"] += 1
            continue
        kind = event["event"]
        if kind not in EVENTS:
            counts["unknown"] += 1
            continue
        counts[kind] += 1
        role = path = "—"
        if kind == "session_joined":
            role = event.get("role")
            role = role if role in ROLES else "unknown"
            path = event.get("transport")
            path = path if path in PATHS else "unknown"
            counts[role + "_joins"] += 1
        history.append((at, EVENTS[kind], role, path))
    return counts, list(reversed(history))


def snapshot(stream):
    data = stream.read(MAX_STATUS + 1)
    if len(data) > MAX_STATUS:
        raise ValueError
    obj = json.loads(data)
    if not isinstance(obj, dict) or obj.get("error") is not None:
        raise ValueError
    for key in ("sessions", "approvals", "invites", "devices"):
        if not isinstance(obj.get(key), list) or not all(isinstance(x, dict) for x in obj[key]):
            raise ValueError
    sessions = obj["sessions"]
    guests = [s for s in sessions if s.get("role") == "guest"]
    devices = [d["guest"] for d in obj["devices"] if d.get("guest") is not None]
    invites = obj["invites"]
    if any(s.get("role") not in ROLES or type(s.get("control")) is not bool for s in sessions):
        raise ValueError
    if any(not isinstance(d, dict) or type(d.get("trusted")) is not bool for d in devices):
        raise ValueError
    for grant in guests + devices + invites:
        perms = grant.get("permissions")
        if not isinstance(perms, dict) or any(type(perms.get(p)) is not bool for p in PERMISSIONS):
            raise ValueError

    def flag(key):
        value = obj.get(key)
        return ("Yes" if value else "No") if type(value) is bool else "Unknown"

    access = [
        ("Pairing open", flag("pairing_open")),
        ("Linux login available", flag("system_login")),
        ("U2F required for Teleport password", flag("u2f_required")),
        ("Enrolled devices", len(obj["devices"])),
        ("Guest devices", len(devices)),
        ("Trusted guest devices", sum(d["trusted"] for d in devices)),
        ("Open invites", len(invites)),
    ]
    live = [
        ("Connected owners", len(sessions) - len(guests)),
        ("Connected guests", len(guests)),
        ("Awaiting approval", len(obj["approvals"])),
        ("Remote control holder", next((s["role"] for s in sessions if s["control"]), "None")),
        *((("P2P" if path == "p2p" else path.capitalize()), sum(s.get("transport") == path for s in sessions)) for path in PATHS),
    ]
    grants = [
        (label, *(sum(g["permissions"][key] for g in group) for group in (guests, devices, invites)))
        for key, label in PERMISSIONS.items()
    ]
    return [
        (("Host access", "Snapshot"), access),
        (("Sessions", "Snapshot"), live),
        (("Guest grants", "Live guests", "Guest devices", "Invites"), grants),
    ]


def tables(events, status, limit):
    if status:
        yield from snapshot(status)
    if events:
        counts, history = activity(events, limit)
        yield ("Session events", "Log total"), [
            ("Owner joins", counts["owner_joins"]), ("Guest joins", counts["guest_joins"]),
            ("Unclassified joins", counts["unknown_joins"]),
            ("Approval requests", counts["approval_requested"]),
            ("Refusals", counts["session_refused"]), ("Departures", counts["session_left"]),
            ("Host starts", counts["ready"]), ("Relay connections", counts["relay_connected"]),
            ("Malformed or oversized records", counts["invalid"]),
            ("Unknown events", counts["unknown"]),
        ]
        yield ("Recent activity · UTC", "Event", "Role", "Transport"), history


STYLE = """
*{box-sizing:border-box}body{margin:0 auto;max-width:1060px;padding:4vw 24px;
background:#f7f7f2;color:#102d31;font:16px/1.5 system-ui,sans-serif}
header{border-top:5px solid #006c63;padding-top:14px}h1{font:normal clamp(2rem,5vw,3rem) Georgia,serif;
margin:0}p{color:#435e5e;margin:6px 0 1.6em;max-width:74ch}
main{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,390px),1fr));gap:32px}
section{overflow:auto}section.wide{grid-column:1/-1}table{width:100%;border-collapse:collapse;
font-variant-numeric:tabular-nums}td,th{text-align:right;padding:8px;border-bottom:1px solid #cedbd7}
th{color:#00625a;border-bottom:2px solid #006c63}th:first-child,td:first-child{text-align:left}
tbody tr:hover{background:#e6f2ee}footer{margin-top:2em}section:focus-visible{outline:3px solid #006c63}
@media(max-width:640px){body{padding:16px 10px;font-size:14px}td,th{padding:6px}}
"""


def render(sections, html):
    title = "Teleport host audit"
    stamp = datetime.now(timezone.utc).strftime("Generated %Y-%m-%d %H:%M:%S UTC")
    headings = {header[0] for header, _ in sections}
    notes = []
    if "Host access" in headings:
        notes.append("Snapshots reflect the supplied status. Guest grants show the available permissions.")
    if "Session events" in headings:
        notes.append("Host event totals cover the supplied records and may be incomplete.")
    if "Issuer decisions" in headings:
        notes.append("Issuer totals span all hosts in the file. Rules are numbered by first appearance. "
                     "One request can generate multiple decisions. Issuing a ticket does not confirm a session started.")
    note = " ".join(notes)
    if not html:
        print(title, stamp, sep="  ")
        for header, rows in sections:
            print()
            for row in [header, *rows]:
                print(f"{row[0]:38}", *(str(x).rjust(12) for x in row[1:]))
            if not rows:
                print("No recorded activity.")
        print("\n" + note)
        return
    with os.fdopen(os.open(html, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w", encoding="utf-8") as out:
        print('<!doctype html><html lang="en"><meta charset="utf-8">'
              '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\'">'
              '<meta name="viewport" content="width=device-width,initial-scale=1">',
              f'<title>{title}</title><style>{STYLE}</style><body><header><h1>{title}</h1>'
              f'<p>{stamp}</p></header><main>', file=out)
        for header, rows in sections:
            wide = "wide" if header[0] in ("Guest grants", "Issuer decisions", "Issuer policy") else ""
            print(f'<section class="{wide}" tabindex="0" aria-label="{escape(header[0])}"><table><thead><tr>',
                  *(f'<th scope="col">{escape(v)}</th>' for v in header), '</tr></thead><tbody>', file=out)
            for row in rows:
                print("<tr>", *(f"<td>{escape(str(x))}</td>" for x in row), "</tr>", file=out)
            if not rows:
                print(f'<tr><td colspan="{len(header)}">No recorded activity.</td></tr>', file=out)
            print("</tbody></table></section>", file=out)
        print(f"</main><footer><p>{note}</p></footer></body></html>", file=out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--events", type=Path, help="host --events-file JSONL")
    parser.add_argument("--issuer-events", type=Path, help="OIDC issuer decision audit JSONL")
    parser.add_argument("--status", action="store_true", help="read host-admin status JSON on stdin")
    parser.add_argument("--recent", type=int, default=25, help="recent events to display (1–500)")
    parser.add_argument("--html", type=Path, help="create a new private HTML file instead of printing")
    args = parser.parse_args()
    if not (args.events or args.status or args.issuer_events) or not 1 <= args.recent <= 500:
        parser.error("select --events, --issuer-events or --status, with --recent between 1 and 500")
    try:
        status = sys.stdin.buffer if args.status else None
        if args.events:
            with args.events.open("rb") as stream:
                sections = list(tables(stream, status, args.recent))
        else:
            sections = list(tables(None, status, args.recent))
        if args.issuer_events:
            with args.issuer_events.open("rb") as stream:
                sections.extend(issuer_tables(stream))
        render(sections, args.html)
    except (ValueError, RecursionError):
        parser.error("invalid or incomplete host-admin status snapshot")
    except FileExistsError:
        parser.error("output already exists, choose a new file")
    except OSError as error:
        parser.error(f"file operation failed ({error.strerror})")


if __name__ == "__main__":
    main()
