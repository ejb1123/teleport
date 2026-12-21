#!/usr/bin/env python3
"""Run Windows tests inside a disposable Wine desktop with synthetic audio."""

import argparse
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess as sp
from tempfile import TemporaryDirectory
import time
import zipfile

# Never run every ignored test. Some require hardware or a real network.
CHECKS = [
    "media::ffmpeg_media::unavailable_cached_decoder_falls_back_to_compatible_upload",
    "pairing::tests::code_pairing_rejects_wrong_reuse_expiry_and_exhaustion",
    "redeem::tests::fetch_posts_only_the_public_key_and_checks_the_grant",
    "windows_host::controls::tests::windows_control_and_clipboard_session",
    "windows_host::tests::capture_encode_decode_and_stop",
    "direct_host::audio::backend::wasapi_captures_playback",
]


def smoke(root, archive, tests):
    with zipfile.ZipFile(archive) as bundle:
        bundle.extractall(root)
    (exe,) = root.glob("*/teleport.exe")
    shutil.copyfile(tests, exe.parent / "tests.exe")

    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    socket = runtime / "native"
    env = dict(
        os.environ, HOME=str(root), WINEPREFIX=str(root / "wine"),
        WINEDLLOVERRIDES="mscoree,mshtml=", WINEDEBUG="-all",
        XDG_RUNTIME_DIR=str(runtime), DBUS_SESSION_BUS_ADDRESS="unix:path=/dev/null",
        PULSE_SERVER=f"unix:{socket}", PULSE_RUNTIME_PATH=str(runtime),
        PULSE_STATE_PATH=str(root / "state"), PULSE_COOKIE=str(root / "cookie"),
        PULSE_SINK="teleport_test", PULSE_SOURCE="teleport_test.monitor",
    )
    for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY", "XAUTHORITY"):
        env.pop(key, None)

    processes = []

    def start(*command, **kwargs):
        process = sp.Popen(command, env=env, **kwargs)
        processes.append(process)
        return process

    def run(*command):
        return sp.check_output(command, env=env, cwd=exe.parent, text=True, timeout=120)

    try:
        x = start("Xvfb", "-displayfd", "1", "-screen", "0", "960x540x24",
                  "-nolisten", "tcp", stdout=sp.PIPE)
        env["DISPLAY"] = f":{int(x.stdout.readline())}"
        start("pulseaudio", "-n", "--daemonize=no", "--exit-idle-time=-1",
              "--use-pid-file=no", "-L", "module-null-sink sink_name=teleport_test rate=48000 channels=2",
              "-L", f"module-native-protocol-unix socket={socket}")
        for _ in range(100):
            if socket.is_socket():
                break
            time.sleep(0.05)
        for kind, device in [("sinks", "teleport_test"), ("sources", "teleport_test.monitor")]:
            devices = run("pactl", "list", "short", kind).splitlines()
            if [line.split()[1] for line in devices] != [device]:
                raise RuntimeError(f"Unexpected PulseAudio {kind}: {devices}")

        print(run("wine", "./teleport.exe", "--version"))
        print(run("wine", "./tests.exe", "--test-threads=3"))
        samples = (int(2500 * math.sin(i * math.tau * 440 / 48000)) for i in range(48000))
        tone = root / "tone.raw"
        tone.write_bytes(b"".join(struct.pack("<hh", v, v) for v in samples) * 30)
        with tone.open("rb") as audio:
            start("pacat", "--playback", "--format=s16le", "--channels=2",
                  "--rate=48000", "--device=teleport_test", stdin=audio)
            result = run("wine", "./tests.exe", "--ignored", "--exact", *CHECKS,
                         "--test-threads=1")
            print(result)
            if f"test result: ok. {len(CHECKS)} passed;" not in result:
                raise RuntimeError("Missing Windows smoke test")
    except sp.CalledProcessError as error:
        print(error.output)
        raise
    finally:
        if (root / "wine").is_dir():
            sp.run(["wineserver", "-k"], env=env)
        for process in reversed(processes):
            process.terminate()
            try:
                process.wait(timeout=10)
            except sp.TimeoutExpired:
                process.kill()
                process.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("tests", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    with TemporaryDirectory(prefix="teleport-win-") as directory:
        smoke(Path(directory), args.archive, args.tests)
