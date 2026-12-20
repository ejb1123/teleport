# Measure click-to-photon latency offline

Use the [flash-on-input procedure](performance.md#glass-to-glass-and-input-to-photon)
to film the click and the client display in **one continuous camera shot**.
Keep the camera fixed and lock exposure. Use at least 30 clicks, preferably
100 or more for p95. Wait for each response before clicking again. Record
the display model, refresh rate, screen location, codec, client settings
and network route alongside each report. Run a local test on the same
display and mode for a baseline.

The analyzer runs locally with Python 3.10+ and no Python packages. Video
mode also needs FFmpeg and ffprobe on PATH. Both modes write JSON to stdout
and exit with an error if the trial sequence is inconsistent.

## Mark frames by hand

Step through the original recording. Mark the first frame showing button
actuation and the first showing the corresponding change at a fixed point
on the screen. A button bottoming out is a proxy for the electrical switch
edge. Use a switch-linked LED when possible. Use one timeline per CSV,
with zero-based frame numbers in chronological order. For example, these
two synthetic trials start at frames 2 and 12.

```csv
click_frame,photon_frame
2,5
12,18
```

```sh
python3 tools/click-to-photon.py --markers trials.csv --fps 240 > report.json
```

Same-frame events are valid. Reversed or overlapping trials fail. The tool
cannot check the frame cadence or bounds of a CSV against the original
recording. Verify those manually before using the markers.

## Detect flashes in a recording

Use a dark indicator that lights once on each physical press, stays visible
for at least one frame and goes dark between clicks. The host test pattern
alternates black and white on every press. Place the indicator and screen
patch at similar heights in the camera image to reduce rolling-shutter bias.
Start with the indicator off and include the final display response.

```sh
python3 tools/click-to-photon.py --video run.mov --fps 240 \
  --click-region 30,210,12,12 --screen-region 460,210,32,32 \
  --click-threshold 128 --screen-threshold 128 > report.json
```

Each region is `x,y,width,height` in stored pixels from the top left,
before any rotation metadata. Pick non-overlapping patches away from glare
and edges. The tool compares each patch's mean grayscale level to a threshold
from 1 to 255, default 128. A rising indicator edge starts a trial. Either
direction of screen change ends it. Unexpected transitions or unanswered
clicks fail the run. Inspect the reported frame numbers, especially for
display flicker, threshold noise or missed pulses.

**Use the physical capture rate for `--fps`**, including fractional values
such as `240000/1001`. For a 240 fps recording saved at a uniform 30 fps
with every frame preserved, add `--playback-fps 30`. The analyzer checks
presentation timestamps against the declared playback cadence within one
container tick, and checks that the decoded frame count matches. Use a
constant-rate original. Edited speed ramps, interpolated frames or repeated
images can invalidate the measurement even with regular timestamps.

## Interpret the report

Each delay is the frame difference multiplied by `1000 / capture_fps`.
The p50 and p95 values use linear interpolation at index `(n - 1) × p`
in sorted order. Two first-visible markers give a conservative timing
uncertainty of **± one frame period** under ideal sampling, about ±4.17 ms
at 240 fps. This is `quantization_bound_ms`. Exposure, rolling shutter,
indicator lag, threshold selection and display scanout can add systematic
error beyond that bound.

At 30 or more trials the tool also reports approximate 95% bootstrap
intervals for each percentile using 2,000 reproducible resamples of whole
trials. These describe sampling variation separately from camera timing.
They assume independent trials and can be unstable in the tail. Shorter
runs show a warning and null intervals. Retain the raw recording and
compare runs with identical measurement settings.

## Synthetic checks

Run `python3 tools/test_click_to_photon.py -v` with FFmpeg installed.
All four tests passed on generated data. The 40-trial CSV at 250 fps
gave p50 82 ms, p95 152.2 ms and a ±4 ms frame bound. The lossless
two-pulse video with simulated 240 fps capture and 30 fps playback
gave delays of 12.5 and 25 ms. These values verify arithmetic and edge
detection only. No physical latency was measured.
