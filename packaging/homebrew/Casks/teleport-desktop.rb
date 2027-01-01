# Template: tools/homebrew-tap.sh fills in the version and checksums for a
# release and writes the result for the tap ejb1123/homebrew-teleport
# (docs/distribution.md, "Homebrew"). Not "teleport": homebrew-core's
# `teleport` is Gravitational's, which also installs a `teleport` command.
cask "teleport-desktop" do
  arch arm: "arm64", intel: "x86_64"

  version "@VERSION@"
  sha256 arm:   "@SHA256_ARM64@",
         intel: "@SHA256_X86_64@"

  url "https://github.com/ejb1123/teleport/releases/download/v#{version}/Teleport-#{version}-#{arch}.dmg"
  name "Teleport"
  desc "Remote desktop client for Linux hosts over Media over QUIC"
  homepage "https://github.com/ejb1123/teleport"

  livecheck do
    url :url
    strategy :github_latest
  end

  # The floor is the app's LSMinimumSystemVersion, which tools/macos-app.sh
  # copies from the binary: 14.0 with the release runners' Homebrew libraries.
  # Check a release's Info.plist before lowering it.
  depends_on macos: :sonoma

  app "Teleport.app"
  binary "#{appdir}/Teleport.app/Contents/MacOS/teleport", target: "teleport-desktop"

  # The host service (docs/system-service.md, "On macOS"): installed, or on an
  # upgrade reloaded with the new app, after every install. It asks for an
  # administrator's password. A failure (no password, e.g. an unattended
  # upgrade) leaves the app installed; the app then offers Update, or
  # Reinstall when the uninstall step below removed the jobs. It waits for
  # an install the app runs at the same time (install.lock).
  # sudo sets SUDO_USER, which `daemon install` takes as the desktop's user.
  postflight_steps do
    run "Teleport.app/Contents/MacOS/teleport", args: ["daemon", "install"],
        base: :appdir, sudo: true, must_succeed: false
  end

  # Unload and remove both launchd jobs. Homebrew runs this on an upgrade too,
  # before the postflight above loads the new app's jobs.
  uninstall launchctl: [
    "dev.teleport.agent",
    "dev.teleport.daemon",
  ]

  zap trash: [
    "/Library/Application Support/Teleport",
    "/Library/Logs/Teleport",
    "~/Library/Application Support/Teleport",
    "~/Library/Caches/Teleport",
    "~/Library/Preferences/dev.teleport.Teleport.plist",
    "~/Library/Saved Application State/dev.teleport.Teleport.savedState",
  ]

  caveats <<~EOS
    Unless this release was notarised, Teleport.app is only ad-hoc signed and
    macOS refuses to open it. Right-click Teleport in Applications and choose
    Open, or run:
      xattr -dr com.apple.quarantine #{appdir}/Teleport.app

    The command-line client is linked as `teleport-desktop`.

    To share this Mac: open Teleport → Settings → This Mac (or click
    "Share this Mac"). Create its account there and choose who can connect.
    The host service is installed (and reloaded on every upgrade). If the
    service step failed above, open Teleport: it says "Sharing is off" or
    "update the sharing service"; click Reinstall or Update there (or
    Settings → This Mac → Sharing). In Terminal instead:
      sudo #{appdir}/Teleport.app/Contents/MacOS/teleport daemon install
  EOS
end
