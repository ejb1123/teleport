# NixOS VM test of `services.teleport-desktop.mode = "system"`
# (docs/design/system-daemon.md, phase 1): the daemon runs from boot, polkit
# decides who may change what, and the session agent runs the host under it.
#
#   nix build .#checks.x86_64-linux.daemon
{ pkgs, package }:
pkgs.testers.runNixOSTest {
  name = "teleport-daemon";
  nodes.machine =
    { ... }:
    {
      imports = [ ./module.nix ];
      services.teleport-desktop = {
        enable = true;
        inherit package;
        mode = "system";
        users = [ "alice" ];
        sessions.max = 4;
        # A synthetic screen: no desktop in this VM.
        extraArgs = [
          "--source"
          "test"
          "--encoder"
          "software"
          "--width"
          "320"
          "--fps"
          "30"
        ];
      };
      users.users = {
        alice.isNormalUser = true;
        bob.isNormalUser = true;
        carol.isNormalUser = true;
      };
      # No authentication agent can answer in this VM, so "ask for the
      # administrator's password" means refused. Carol stands in for a user
      # who answered it, for one action only.
      security.polkit.extraConfig = ''
        polkit.addRule(function (action, subject) {
          if (action.id == "dev.teleport.service" && subject.user == "carol") {
            return polkit.Result.YES;
          }
        });
      '';
      virtualisation.memorySize = 2048;
    };
  testScript = ''
    import json

    def admin(user, arguments):
        return machine.execute(f"su - {user} -c 'teleport host-admin {arguments}' 2>&1")

    def state(user="bob"):
        code, output = admin(user, "service status")
        assert code == 0, output
        return json.loads(output)

    machine.wait_for_unit("teleportd.service")
    machine.wait_for_file("/run/teleport/admin.sock")

    with subtest("always on: it answers before anybody logs in"):
        assert state()["accepting"] is True
        assert state()["user"] is None
        code, output = admin("bob", "status")
        assert code != 0 and "nobody is logged in" in output, output

    with subtest("it runs as its own unprivileged user"):
        machine.succeed("test $(stat -c %U /run/teleport/admin.sock) = teleport")
        machine.succeed("systemctl show -p User --value teleportd.service | grep -x teleport")

    with subtest("changes need authorization; reading does not"):
        code, output = admin("bob", "service stop")
        assert code != 0 and "Not authorized" in output, output
        assert state()["accepting"] is True
        code, output = admin("bob", "config max_sessions 2")
        assert code != 0 and "Not authorized" in output, output

    with subtest("an authorized user stops it, and it stays stopped"):
        code, output = admin("carol", "service stop")
        assert code == 0, output
        assert state()["accepting"] is False
        machine.succeed("systemctl restart teleportd.service")
        machine.wait_for_file("/run/teleport/admin.sock")
        assert state()["accepting"] is False
        # Each action is authorized on its own.
        code, output = admin("carol", "config max_sessions 2")
        assert code != 0 and "Not authorized" in output, output
        machine.succeed("teleport host-admin service start")
        assert state()["accepting"] is True

    with subtest("only an allowed user's session runs the host"):
        machine.succeed("su - bob -c 'timeout 5 teleport agent' 2>&1 || true")
        machine.succeed("journalctl -u teleportd.service | grep 'user bob may not run'")
        assert state()["user"] is None
        machine.succeed(
            "systemd-run --unit=alice-agent --uid=alice --setenv=HOME=/home/alice "
            "--setenv=PATH=/run/current-system/sw/bin teleport agent"
        )
        machine.wait_until_succeeds("su - bob -c 'teleport host-admin status'", timeout=60)
        assert state()["user"] == "alice"
        assert state()["host_running"] is True

    with subtest("the host gets the system's settings, then local changes"):
        machine.succeed("pgrep -af 'bin/[.]?teleport[^ ]* host' | grep -- '--max-sessions 4'")
        # Root is always authorized.
        machine.succeed("teleport host-admin config max_sessions 2")
        machine.wait_until_succeeds(
            "pgrep -af 'bin/[.]?teleport[^ ]* host' | grep -- '--max-sessions 2'", timeout=60
        )
        machine.succeed("grep max_sessions /var/lib/teleport/settings.json")

    with subtest("guests and accounts of the desktop need authorization too"):
        code, output = admin("bob", "open-support")
        assert code != 0 and "Not authorized" in output, output
        code, output = admin("bob", "disable-password")
        assert code != 0 and "Not authorized" in output, output
        machine.wait_until_succeeds("teleport host-admin open-support --view-only", timeout=60)

    with subtest("stopping ends the host; the daemon stays and starts it again"):
        machine.succeed("teleport host-admin service stop")
        machine.wait_until_fails("pgrep -f 'bin/[.]?teleport[^ ]* host --'", timeout=30)
        assert state()["host_running"] is False
        machine.succeed("teleport host-admin service start")
        machine.wait_until_succeeds("su - bob -c 'teleport host-admin status'", timeout=60)
  '';
}
