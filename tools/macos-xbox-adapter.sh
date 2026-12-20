#!/usr/bin/env bash
# Optional, per-user xow-mac setup for Teleport. Does not install a kext or
# CoreHID device. Run explicitly on a Mac with libusb and cabextract installed.
set -euo pipefail
umask 077
label=local.teleport.xow-mac
dir="$HOME/.local/share/teleport-xow"
plist="$HOME/Library/LaunchAgents/$label.plist"
domain=gui/$(id -u)
if [[ $(uname -s) != Darwin || $(id -u) == 0 ]]; then
    echo "Run as the logged-in macOS user." >&2
    exit 1
fi
case ${1:-} in
    pair) exec launchctl kill SIGUSR1 "$domain/$label" ;;
    stop) exec launchctl bootout "$domain/$label" ;;
    start) exec launchctl bootstrap "$domain" "$plist" ;;
    install) ;;
    *) echo "Usage: $0 install|pair|stop|start" >&2; exit 2 ;;
esac
for tool in git curl make cabextract python3 brew; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
brew --prefix --installed libusb >/dev/null
if [[ -e $dir || -e $plist ]]; then
    echo "Existing xow-mac setup found. See docs/gamepad.md." >&2
    exit 1
fi
mkdir -p "$HOME/.local/share" "$HOME/Library/LaunchAgents"
mkdir -m 700 "$dir"
cd "$dir"
git clone --no-checkout https://github.com/aberguecio/xow-mac.git src
cd src
git checkout --detach aacc2f35235579c96aad74dc1099889eb17271cf
# Fetch the upstream driver's firmware directly from Microsoft. Never include
# the firmware or the third-party driver in Teleport's application bundle.
mkdir firmware
curl -fsSL --proto '=https' -o "$dir/driver.cab" \
    'https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2017/07/1cd6a87c-623f-4407-a52d-c31be49e925c_e19f60808bdcbfbd3c3df6be3e71ffc52e43261e.cab'
cabextract -q -F FW_ACC_00U.bin -d firmware "$dir/driver.cab"
echo '48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66  firmware/FW_ACC_00U.bin' | shasum -a 256 -c -
mv firmware/FW_ACC_00U.bin firmware/xow_dongle.bin
# Use a private socket, tolerate session exits, and never log button presses.
python3 - <<'PY'
import json
from pathlib import Path
socket = str(Path.cwd().parent / 'pad.sock')
if len(socket.encode()) >= 104:
    raise SystemExit("Home path too long for a macOS domain socket")
def replace(file, old, new):
    path = Path(file)
    text = path.read_text()
    if text.count(old) != 1:
        raise SystemExit(f"Unexpected xow-mac source in {path}")
    path.write_text(text.replace(old, new))
replace('compat/padlink.h', '"/tmp/xowmac-padhost.sock"', json.dumps(socket, ensure_ascii=False))
replace('main.cpp', 'Log::init();', 'Log::init(); signal(SIGPIPE, SIG_IGN);')
replace('controller/input.cpp', 'Log::info("[%s]%s", deviceName.c_str(), text.c_str());', '(void)text;')
replace('controller/input.cpp', 'Padhost unavailable, logging inputs instead', 'Waiting for Teleport')
PY
make BUILD=RELEASE xow-mac
python3 - "$dir" "$label" "$plist" <<'PY'
import plistlib, sys
from pathlib import Path
directory, label, plist = sys.argv[1:]
src = Path(directory) / 'src'
log = str(src.parent / 'driver.log')
with open(plist, 'xb') as out:
    plistlib.dump(dict(Label=label, ProgramArguments=[str(src / 'xow-mac')],
                       WorkingDirectory=str(src), RunAtLoad=True, KeepAlive=True,
                       ThrottleInterval=10, StandardOutPath=log, StandardErrorPath=log), out)
PY
launchctl bootstrap "$domain" "$plist"
