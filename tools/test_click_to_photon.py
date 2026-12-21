"""Synthetic fixtures only. No hardware measurements."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).with_name("click-to-photon.py")


class Photon(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "input"

    def invoke(self, *args, failure=None):
        run = subprocess.run([sys.executable, TOOL, *args], text=True, capture_output=True)
        if failure:
            self.assertEqual(run.returncode, 2, run.stderr)
            self.assertIn(failure, run.stderr)
            self.assertFalse(run.stdout)
        else:
            self.assertEqual(run.returncode, 0, run.stderr)
            return json.loads(run.stdout)

    def markers(self, rows, fps="250", failure=None):
        self.path.write_text("click_frame,photon_frame\n" + rows)
        return self.invoke("--markers", self.path, "--fps", fps, failure=failure)

    def test_percentiles_and_uncertainty(self):
        rows = "".join(f"{100*i},{100*i+i}\n" for i in range(1, 41))
        report = self.markers(rows)
        self.assertEqual(report["count"], 40)
        self.assertEqual(report["p50_ms"], 82)
        self.assertAlmostEqual(report["p95_ms"], 152.2)
        self.assertEqual(report["quantization_bound_ms"], 4)
        for p in (50, 95):
            lo, hi = report[f"p{p}_bootstrap_95_ms"]
            self.assertLess(lo, report[f"p{p}_ms"])
            self.assertGreater(hi, report[f"p{p}_ms"])

    def test_small_sample_and_fractional_rate(self):
        report = self.markers("1,1\n2,4\n", "240000/1001")
        self.assertAlmostEqual(report["p50_ms"], 1001 / 240)
        self.assertIsNone(report["p95_bootstrap_95_ms"])
        self.assertTrue(report["warnings"])

    def test_invalid_markers(self):
        for rows, message in [("", "no completed"), ("a,3", "expected two"),
                              ("1,0", "reversed"), ("2,9\n8,10", "overlapping")]:
            with self.subTest(rows=rows):
                self.markers(rows, failure=message)
        self.markers("1,2", "0", failure="positive")

    @unittest.skipUnless(shutil.which("ffmpeg") and shutil.which("ffprobe"), "requires FFmpeg")
    def test_video(self):
        self.path = self.path.with_suffix(".mkv")
        args = ["--video", self.path, "--fps", "240", "--click-region", "0,0,8,8",
                "--screen-region", "8,0,8,8"]
        def clip(stop):
            raw = bytearray()
            for i in range(stop):
                row = bytes([255 if i in (2, 12) else 0] * 8 + [255 if 5 <= i < 18 else 0] * 8)
                raw.extend(row * 8)
            subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "rawvideo", "-pix_fmt",
                            "gray", "-s", "16x8", "-r", "30", "-i", "pipe:0",
                            "-c:v", "ffv1", self.path], input=raw, check=True)

        clip(22)
        self.invoke(*args, failure="incorrect playback FPS")
        args += ["--playback-fps", "30"]
        report = self.invoke(*args)
        self.assertEqual([t["latency_ms"] for t in report["trials"]], [12.5, 25])
        self.assertEqual(report["p50_ms"], 18.75)
        self.assertEqual(report["p95_ms"], 24.375)
        self.invoke(*args, "--screen-region", "4,0,8,8", failure="overlap")
        gap = self.path.with_name("gap.mkv")
        subprocess.run(["ffmpeg", "-v", "error", "-i", self.path, "-vf",
                        "setpts='PTS+gte(N,8)*2/(30*TB)'", "-fps_mode", "passthrough",
                        "-c:v", "ffv1", gap], check=True)
        self.invoke("--video", gap, *args[2:], failure="timing gap")
        clip(17)
        self.invoke(*args, failure="missing screen response")


if __name__ == "__main__":
    unittest.main()
