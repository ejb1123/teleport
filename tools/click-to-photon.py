#!/usr/bin/env python3
"""Measure click-to-photon latency from a single camera timeline. See docs/click-to-photon.md."""
import argparse
import csv
from fractions import Fraction
import json
import math
from pathlib import Path
import random
import subprocess


def markers(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        reader = csv.reader(stream, strict=True)
        if next(reader, []) != ["click_frame", "photon_frame"]:
            raise ValueError("expected CSV header click_frame,photon_frame")
        for row in reader:
            if len(row) != 2 or not all(field.isdecimal() for field in row):
                raise ValueError(f"line {reader.line_num}: expected two nonnegative frame numbers")
            yield tuple(map(int, row))


def region(text):
    try:
        x, y, w, h = map(int, text.split(","))
    except ValueError:
        raise argparse.ArgumentTypeError("use x,y,width,height") from None
    if min(x, y) < 0 or min(w, h) < 1:
        raise argparse.ArgumentTypeError("invalid region")
    return x, y, w, h


def samples(args):
    source = str(args.video.resolve(strict=True))
    options = ["-v", "error", "-protocol_whitelist", "file"]
    data = json.loads(subprocess.check_output([
        "ffprobe", *options, "-select_streams", "v:0", "-show_entries",
        "stream=width,height,time_base:frame=best_effort_timestamp", "-of", "json", source,
    ]))
    if not data.get("streams") or len(data.get("frames", [])) < 2:
        raise ValueError("need at least two timestamped video frames")
    stream = data["streams"][0]
    ticks = [int(f["best_effort_timestamp"]) for f in data["frames"]]
    # Container timestamps can be rounded to integer ticks (e.g. Matroska milliseconds).
    period = 1 / (Fraction(stream["time_base"]) * (args.playback_fps or args.fps))
    if period < 2:
        raise ValueError("timestamp resolution too coarse for this frame rate")
    for i, tick in enumerate(ticks[1:], 1):
        if tick <= ticks[i-1] or abs(tick - ticks[0] - i * period) > 1:
            raise ValueError(f"frame {i}: timing gap, variable rate or incorrect playback FPS")
    click, screen = args.click_region, args.screen_region
    x, y, w, h = click
    a, b, c, d = screen
    if x < a+c and a < x+w and y < b+d and b < y+h:
        raise ValueError("click and screen regions overlap")
    graph = "[0:v:0]format=gray,split[left][right];"
    for name, (x, y, w, h) in (("left", click), ("right", screen)):
        if x+w > stream["width"] or y+h > stream["height"]:
            raise ValueError(f"{name} region outside video")
        graph += f"[{name}]crop={w}:{h}:{x}:{y},scale=1:1:flags=area[{name}avg];"
    graph += "[leftavg][rightavg]hstack[out]"
    raw = subprocess.check_output([
        "ffmpeg", *options, "-nostdin", "-xerror", "-noautorotate", "-i", source,
        "-filter_complex", graph, "-map", "[out]", "-fps_mode", "passthrough",
        "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1",
    ])
    if len(raw) != 2 * len(ticks):
        raise ValueError("decoded video frame count disagrees with timestamps")
    return zip(raw[::2], raw[1::2])


def detect(args):
    # The click indicator pulses on each press. The host alternates black/white.
    pending = None
    for i, (indicator, display) in enumerate(samples(args)):
        lit = indicator >= args.click_threshold
        white = display >= args.screen_threshold
        if not i:
            if lit:
                raise ValueError("click indicator must start dark")
        else:
            if lit and not previous_lit:
                if pending is not None:
                    raise ValueError(f"frame {i}: second click before screen response")
                pending = i
            if white != previous_white:
                if pending is None:
                    raise ValueError(f"frame {i}: screen changed without a click")
                yield pending, i
                pending = None
        previous_lit, previous_white = lit, white
    if pending is not None:
        raise ValueError(f"missing screen response to click at frame {pending}")


def quantile(ordered, p):
    index = (len(ordered) - 1) * p
    lo = math.floor(index)
    return ordered[lo] + (ordered[math.ceil(index)] - ordered[lo]) * (index - lo)


def analyse(pairs, fps):
    frame_ms = 1000 / fps
    trials = []
    previous = -1
    for click, photon in pairs:
        if click <= previous or photon < click:
            raise ValueError(f"overlapping, reversed or unordered markers at click {click}")
        previous = photon
        latency = float((photon - click) * frame_ms)
        trials.append(dict(click_frame=click, photon_frame=photon, latency_ms=latency))
    if not trials:
        raise ValueError("no completed trials")
    values = sorted(t["latency_ms"] for t in trials)
    result = dict(capture_fps=str(fps), count=len(values), trials=trials,
                  quantization_bound_ms=float(frame_ms), warnings=[])
    if len(values) < 30:
        result["warnings"].append("Fewer than 30 trials. Collect more before comparing runs.")
    # Keep sampling variation separate from the camera's one-frame timing bound.
    rng = random.Random(42)
    estimates = {50: [], 95: []}
    if len(values) >= 30:
        for _ in range(2000):
            sample = sorted(rng.choices(values, k=len(values)))
            for p, draws in estimates.items():
                draws.append(quantile(sample, p / 100))
    for p, draws in estimates.items():
        result[f"p{p}_ms"] = quantile(values, p / 100)
        draws.sort()
        result[f"p{p}_bootstrap_95_ms"] = [quantile(draws, q) for q in (.025, .975)] if draws else None
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--markers", type=Path)
    source.add_argument("--video", type=Path)
    parser.add_argument("--fps", required=True, help="physical camera FPS, e.g. 240 or 240000/1001")
    parser.add_argument("--playback-fps", help="encoded FPS of a uniformly slowed recording")
    for signal in ("click", "screen"):
        parser.add_argument(f"--{signal}-region", type=region, metavar="X,Y,W,H")
        parser.add_argument(f"--{signal}-threshold", type=int, metavar="1..255")
    args = parser.parse_args()
    try:
        if args.markers and any((args.click_region, args.screen_region, args.playback_fps,
                                 args.click_threshold is not None, args.screen_threshold is not None)):
            parser.error("regions, thresholds and playback FPS are video-only options")
        if args.video and not (args.click_region and args.screen_region):
            parser.error("video needs both --click-region and --screen-region")
        args.fps = Fraction(args.fps)
        if args.playback_fps is not None:
            args.playback_fps = Fraction(args.playback_fps)
        if args.fps <= 0 or (args.playback_fps is not None and args.playback_fps <= 0):
            parser.error("frame rates must be positive")
        for name in ("click_threshold", "screen_threshold"):
            value = getattr(args, name)
            if value is None:
                setattr(args, name, 128)
            elif not 1 <= value <= 255:
                parser.error("threshold must be in 1..255")
        pairs = markers(args.markers) if args.markers else detect(args)
        result = analyse(pairs, args.fps)
        result["source"] = "markers" if args.markers else "video"
        if args.video:
            result["playback_fps"] = str(args.playback_fps or args.fps)
        print(json.dumps(result, indent=2, allow_nan=False))
    except (ValueError, OSError, ArithmeticError, csv.Error, subprocess.CalledProcessError,
            KeyError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
