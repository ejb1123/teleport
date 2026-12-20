"""Exercise the local audit dashboard as a user would, using only fixtures."""
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

TOOL = Path(__file__).with_name("host-audit.py")
PRIVATE = '<script>alert("never-display")</script>\x1b[31m'
GRANT = {"gamepad": False, "keyboard_mouse": True, "clipboard": True, "microphone": False}
SNAPSHOT = {
    "username": PRIVATE, "fingerprint": PRIVATE, "code": PRIVATE, "pairing_open": True,
    "u2f_required": True, "system_login": False,
    "sessions": [{"name": PRIVATE, "role": "guest", "control": True,
                  "permissions": GRANT, "transport": "direct"}],
    "devices": [{"name": PRIVATE, "guest": {"permissions": GRANT, "trusted": True}}],
    "approvals": [{"name": PRIVATE}], "invites": [{"label": PRIVATE, "permissions": GRANT}],
}


class HostAudit(unittest.TestCase):
    def invoke(self, *args, status=SNAPSHOT):
        return subprocess.run([sys.executable, TOOL, "--status", *args], text=True,
                              capture_output=True, input=json.dumps(status))

    def test_snapshot_redacts_freeform_fields(self):
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("never-display", result.stdout)
        self.assertRegex(result.stdout, r"Remote control holder +guest")
        self.assertRegex(result.stdout, r"Trusted guest devices +1")
        self.assertRegex(result.stdout, r"Keyboard and mouse +1 +1 +1")
        self.assertRegex(result.stdout, r"Microphone +0 +0 +0")

    def test_history_handles_bad_input_and_limits_display_only(self):
        with TemporaryDirectory() as directory:
            events = Path(directory) / "events"
            events.write_bytes(b"broken\n" + b"x" * 70000 + b"\n" + b"\n".join(
                json.dumps(dict(at=123000, event=e, role=PRIVATE, transport=PRIVATE,
                                reason=PRIVATE)).encode()
                for e in ("session_joined", PRIVATE, "session_refused", "exiting")))
            result = self.invoke("--events", events, "--recent", "1")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("never-display", result.stdout)
            self.assertRegex(result.stdout, r"Malformed or oversized records +2")
            self.assertRegex(result.stdout, r"Unknown events +1")
            self.assertRegex(result.stdout, r"Unclassified joins +1")
            self.assertRegex(result.stdout, r"Refusals +1")
            self.assertIn("Host exiting", result.stdout)
            self.assertEqual(result.stdout.count("1970-01-01"), 1)

    def test_file_is_private_offline_and_exclusive(self):
        with TemporaryDirectory() as directory:
            report = Path(directory) / "report.html"
            result = self.invoke("--html", report)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(report.stat().st_mode & 0o077, 0)
            text = report.read_text()
            self.assertIn("default-src 'none'", text)
            self.assertNotIn("<script", text)
            self.assertNotIn("never-display", text)
            self.assertNotEqual(self.invoke("--html", report).returncode, 0)
            self.assertEqual(report.read_text(), text)

    def test_errors_never_echo_raw_status(self):
        for status in ({"error": PRIVATE}, {}, dict(SNAPSHOT, devices=[{"guest": PRIVATE}])):
            result = self.invoke(status=status)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("never-display", result.stderr)
            self.assertFalse(result.stdout)


if __name__ == "__main__":
    unittest.main()
