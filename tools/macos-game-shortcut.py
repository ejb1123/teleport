#!/usr/bin/env python3
"""Create a Finder shortcut for a paired Teleport host on a fast local network."""

import argparse
import os
from pathlib import Path
import plistlib
import shlex
import shutil
import subprocess
import tempfile
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("address", help="Host address including port")
    parser.add_argument("pairing_file", type=Path, help="Existing Teleport pairing file")
    parser.add_argument("output", type=Path, help="New shortcut path ending in .app")
    parser.add_argument("--app", type=Path, default=Path("/Applications/Teleport.app"))
    parser.add_argument("--fps", type=int, default=120)
    parser.add_argument(
        "--software-decoder", action="store_true",
        help="Use CPU decoding on Macs where it measures faster than VideoToolbox",
    )
    parser.add_argument("--record-metrics", action="store_true")
    args = parser.parse_args()
    app = args.app.resolve()
    output = args.output.absolute()
    if output.suffix != ".app" or output.exists() or output.is_symlink():
        parser.error("Choose an unused .app path")
    if not (app / "Contents/MacOS/teleport").is_file():
        parser.error("Specify an installed Teleport.app with --app")
    if not args.pairing_file.is_file():
        parser.error("Pair in Teleport first and supply the existing pairing file")
    if not 1 <= args.fps <= 240:
        parser.error("FPS must be between 1 and 240")

    # Launch the installed app through Launch Services, preserving its identity,
    # hardware access and updates. Only the path to the credential is stored.
    command = [
        "/usr/bin/open", "-n", str(app), "--args", "client", args.address,
        "--pairing-file", str(args.pairing_file.absolute()),
        "--codec", "h264", "--pacing", "latency", "--encoder-preset", "latency",
        "--width", "match", "--fps", str(args.fps), "--bitrate", "auto",
        "--relative-mouse", "always", "--gamepad-type", "xbox", "--reconnect",
    ]
    if args.software_decoder:
        command.append("--software-decoder")
    if args.record_metrics:
        command.append("--record-metrics")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        bundle = Path(tmp) / output.name
        contents = bundle / "Contents"
        executable = contents / "MacOS/launch"
        executable.parent.mkdir(parents=True)
        executable.write_text("#!/bin/sh\nexec " + shlex.join(command) + "\n")
        executable.chmod(0o700)
        resources = contents / "Resources"
        resources.mkdir()
        shutil.copyfile(app / "Contents/Resources/Teleport.icns", resources / "Teleport.icns")
        metadata = {
            "CFBundleName": output.stem,
            "CFBundleIdentifier": f"local.teleport.game.{uuid.uuid4().hex}",
            "CFBundlePackageType": "APPL",
            "CFBundleExecutable": "launch",
            "CFBundleIconFile": "Teleport.icns",
            "LSUIElement": True,
        }
        (contents / "Info.plist").write_bytes(plistlib.dumps(metadata))
        subprocess.run(["/usr/bin/codesign", "--sign", "-", str(bundle)], check=True)
        bundle.rename(output)


if __name__ == "__main__":
    os.umask(0o077)
    main()
