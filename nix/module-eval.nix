# Evaluates nix/module.nix in minimal NixOS configurations (SDDM, Plasma 6)
# and checks what it generates, without building or switching anything:
#
#   nix eval --json .#checks.x86_64-linux.module-eval.settings   # show
#   nix eval .#checks.x86_64-linux.module-eval.passed           # check
#
# `passed` is true, or evaluation fails naming the broken expectation.
{ nixpkgs, system }:
let
  inherit (nixpkgs) lib;
  pkgs = import nixpkgs { inherit system; };
  evaluate =
    settings:
    (lib.nixosSystem {
      inherit system;
      modules = [
        ./module.nix
        {
          system.stateVersion = "26.05";
          boot.loader.grub.enable = false;
          fileSystems."/" = {
            device = "none";
            fsType = "tmpfs";
          };
          users.users.gamer.isNormalUser = true;
          services.desktopManager.plasma6.enable = true;
          services.displayManager.sddm = {
            enable = true;
            wayland.enable = true;
          };
          services.teleport-desktop = {
            enable = true;
            # Only evaluated, never built.
            package = pkgs.hello;
            users = [ "gamer" ];
          }
          // settings;
        }
      ];
    }).config;
  failed = config: map (a: a.message) (lib.filter (a: !a.assertion) config.assertions);
  # The unattended options; the checks of the host's command line read it
  # from the session unit, which carries it in mode = "user".
  unattendedSettings = {
    preauthorizeRemoteDesktop = true;
    systemLogin = true;
    wakeOnLan.interface = "enp5s0";
    wakeRelay = true;
    allowSuspend = true;
    sessions = {
      max = 4;
      kickGuestsWithOwner = false;
      lockOnLastDisconnect = true;
      guestApprovalTimeout = 60;
    };
    unattended = {
      enable = true;
      lockEveryLogin = true;
      unlockOnSystemLogin = true;
    };
  };
  unattended = evaluate (unattendedSettings // { mode = "user"; });
  # The same options under the default mode: they reach the daemon.
  unattendedSystem = evaluate unattendedSettings;
  unattendedConfig = builtins.fromJSON (
    builtins.unsafeDiscardStringContext unattendedSystem.environment.etc."teleport/host.json".text
  );
  plain = evaluate { mode = "user"; };
  # Nothing set: mode = "system".
  defaults = evaluate { };
  # The default mode: the daemon, its configuration file and the agent.
  daemon = evaluate {
    listen = "0.0.0.0:4443";
    audioSource = "out.monitor";
    systemLogin = true;
    sessions.max = 4;
    extraArgs = [ "--clipboard-files" ];
  };
  daemonConfig = builtins.fromJSON (
    builtins.unsafeDiscardStringContext daemon.environment.etc."teleport/host.json".text
  );
  # Prometheus metrics in both modes.
  metricsUser = evaluate {
    mode = "user";
    prometheus = {
      enable = true;
      port = 14490;
    };
  };
  metricsSystem = evaluate { prometheus.enable = true; };
  metricsConfig = builtins.fromJSON (
    builtins.unsafeDiscardStringContext metricsSystem.environment.etc."teleport/host.json".text
  );
  hostCommand = config: config.systemd.user.services.teleport-desktop.serviceConfig.ExecStart;
  settings = {
    sddmConf = unattended.environment.etc."sddm.conf.d/00-nixos.conf".source.text;
    autoLogin = unattended.services.displayManager.autoLogin;
    defaultSession = unattended.services.displayManager.defaultSession;
    lockService = {
      inherit (unattended.systemd.user.services.teleport-lock-on-login)
        wantedBy
        after
        ;
      inherit (unattended.systemd.user.services.teleport-lock-on-login.serviceConfig) Type ExecStart;
      condition = unattended.systemd.user.services.teleport-lock-on-login.unitConfig.ConditionUser;
    };
    kscreenlocker = unattended.environment.etc."xdg/kscreenlockerrc".text;
    wakeOnLan = unattended.networking.interfaces.enp5s0.wakeOnLan;
    polkit = unattended.security.polkit.extraConfig;
    host = hostCommand unattended;
    hostPath = map (p: p.name) unattended.systemd.user.services.teleport-desktop.path;
    plainHost = hostCommand plain;
    plainAutoLogin = plain.services.displayManager.autoLogin.enable;
    plainLockService = plain.systemd.user.services ? teleport-lock-on-login;
    failures = {
      unattended = failed unattended;
      plain = failed plain;
      withoutPreauthorization = failed (evaluate {
        unattended.enable = true;
      });
      unlockWithoutSystemLogin = failed (evaluate {
        preauthorizeRemoteDesktop = true;
        unattended = {
          enable = true;
          unlockOnSystemLogin = true;
        };
      });
      foreignUser = failed (evaluate {
        preauthorizeRemoteDesktop = true;
        unattended = {
          enable = true;
          user = "root";
        };
      });
    };
  };
  expect =
    name: condition:
    if condition then true else throw "nix/module-eval.nix: expectation failed: ${name}";
  has = lib.hasInfix;
  checks = with settings; [
    (expect "SDDM logs gamer in automatically into Plasma" (
      has "[Autologin]" sddmConf && has "User=gamer" sddmConf && has "Session=plasma.desktop" sddmConf
    ))
    (expect "the automatic login is the gamer" (autoLogin.enable && autoLogin.user == "gamer"))
    (expect "the lock service runs in the gamer's graphical session" (
      lockService.wantedBy == [ "graphical-session.target" ]
      && lockService.condition == "gamer"
      && lockService.Type == "oneshot"
      && has "lock-session --only-automatic-login" lockService.ExecStart
    ))
    (expect "KDE locks on start, immutably" (has "LockOnStart[$i]=true" kscreenlocker))
    (expect "Wake-on-LAN is armed on the card" wakeOnLan.enable)
    (expect "polkit lets the gamer suspend" (
      has "org.freedesktop.login1.suspend" polkit && has ''["gamer"]'' polkit
    ))
    (expect "the host gets the power and unlock flags" (
      has "--wake-relay" host && has "--allow-suspend" host && has "--unlock-on-system-login" host
    ))
    (expect "the host gets the session policy flags (guests)" (
      has "--max-sessions 4" host
      && has "--keep-guests-without-owner" host
      && has "--lock-on-last-disconnect" host
      && has "--guest-approval-timeout 60" host
    ))
    (expect "the host can run ethtool and loginctl" (
      lib.any (has "ethtool") hostPath && lib.any (has "systemd") hostPath
    ))
    (expect "nothing is on by default" (
      !plainAutoLogin
      && !plainLockService
      && !(has "--wake-relay" plainHost)
      && !(has "--allow-suspend" plainHost)
      && !(has "--unlock-on-system-login" plainHost)
      && has "--max-sessions 8" plainHost
      && !(has "--keep-guests-without-owner" plainHost)
      && !(has "--lock-on-last-disconnect" plainHost)
    ))
    (expect "valid configurations pass their assertions" (
      failures.unattended == [ ] && failures.plain == [ ]
    ))
    (expect "unattended without pre-authorization is refused" (
      lib.any (has "preauthorizeRemoteDesktop") failures.withoutPreauthorization
    ))
    (expect "unlocking needs the PAM check" (
      lib.any (has "needs systemLogin") failures.unlockWithoutSystemLogin
    ))
    (expect "only an allowed user logs in automatically" (
      lib.any (has "unattended.user must be one of") failures.foreignUser
    ))
    (expect "system mode runs the daemon from boot as its own user" (
      daemon.systemd.services.teleportd.wantedBy == [ "multi-user.target" ]
      && daemon.systemd.services.teleportd.serviceConfig.User == "teleport"
      && daemon.systemd.services.teleportd.serviceConfig.Restart == "always"
      && has "teleport daemon" daemon.systemd.services.teleportd.serviceConfig.ExecStart
      && daemon.users.users.teleport.isSystemUser
      && daemon.security.polkit.enable
    ))
    (expect "system mode: the session runs the agent, not the host" (
      has "teleport agent" (hostCommand daemon) && !(has "--listen" (hostCommand daemon))
    ))
    (expect "system mode: settings and fixed options reach the daemon" (
      daemonConfig.users == [ "gamer" ]
      && daemonConfig.local_overrides
      && daemonConfig.settings.listen == "0.0.0.0:4443"
      && daemonConfig.settings.audio_source == "out.monitor"
      && daemonConfig.settings.max_sessions == 4
      && lib.elem "--system-auth-helper" daemonConfig.extra_args
      && lib.elem "--clipboard-files" daemonConfig.extra_args
    ))
    (expect "system mode refuses a managed option in extraArgs" (
      lib.any (has "must not repeat an option") (
        failed (evaluate {
          extraArgs = [
            "--audio-source"
            "x"
          ];
        })
      )
    ))
    (expect "the daemon is the default" (
      defaults.systemd.services ? teleportd
      && has "teleport agent" (hostCommand defaults)
      && failed defaults == [ ]
    ))
    (expect "the default mode takes the unattended options" (
      failed unattendedSystem == [ ]
      && unattendedConfig.settings.max_sessions == 4
      && unattendedConfig.settings.guest_approval_timeout == 60
      && lib.all (flag: lib.elem flag unattendedConfig.extra_args) [
        "--wake-relay"
        "--allow-suspend"
        "--unlock-on-system-login"
        "--keep-guests-without-owner"
        "--lock-on-last-disconnect"
      ]
    ))
    (expect "mode = \"user\" has no daemon" (!(plain.systemd.services ? teleportd)))
    (expect "Prometheus metrics are off by default" (
      !(has "--prometheus" plainHost) && !(daemonConfig.settings ? prometheus)
    ))
    (expect "Prometheus metrics refuse port 0 and a second --prometheus" (
      lib.any (has "prometheus.port must be a port") (
        failed (evaluate {
          prometheus = {
            enable = true;
            port = 0;
          };
        })
      )
      && lib.any (has "must not repeat --prometheus") (
        failed (evaluate {
          mode = "user";
          prometheus.enable = true;
          extraArgs = [ "--prometheus=127.0.0.1:9999" ];
        })
      )
      && lib.any (has "must not repeat an option") (
        failed (evaluate {
          extraArgs = [ "--prometheus=127.0.0.1:9999" ];
        })
      )
    ))
    (expect "Prometheus metrics reach the host on loopback" (
      has "--prometheus=127.0.0.1:14490" (hostCommand metricsUser)
      && metricsConfig.settings.prometheus == "127.0.0.1:14480"
      && failed metricsUser == [ ]
      && failed metricsSystem == [ ]
    ))
  ];
  passed = lib.all (check: check) checks;
in
# Building it runs the checks too.
pkgs.writeText "teleport-module-eval" (
  builtins.toJSON (
    assert passed;
    settings
  )
)
// {
  inherit settings passed;
}
