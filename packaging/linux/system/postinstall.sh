#!/bin/sh
# .deb/.rpm post-install: the group, device and PAM setup nix/module.nix does,
# and the always-on host service. Nobody is added to a group.
set -e
if ! getent group uinput >/dev/null 2>&1; then
    groupadd --system uinput 2>/dev/null || addgroup --system uinput 2>/dev/null || true
fi
# The always-on host service (docs/system-service.md): its account and the
# `teleport` group, whose members' desktop sessions may run the host.
if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/teleport.conf 2>/dev/null || true
fi
if ! getent group teleport >/dev/null 2>&1; then
    groupadd --system teleport 2>/dev/null || addgroup --system teleport 2>/dev/null || true
fi
if ! getent passwd teleport >/dev/null 2>&1; then
    useradd --system --gid teleport --home-dir /var/lib/teleport --no-create-home \
        --shell /usr/sbin/nologin --comment "Teleport host daemon" teleport 2>/dev/null || true
fi
# Enabled once, by the first version that ships it, so that an administrator
# who disables it afterwards is not overruled by an upgrade. The daemon
# listens on local sockets only; the host itself starts in the desktop
# session of a member of the `teleport` group (teleport-agent.service).
if command -v systemctl >/dev/null 2>&1; then
    stamp=/var/lib/teleport/.service-enabled
    if [ ! -e "$stamp" ]; then
        systemctl enable teleportd.service >/dev/null 2>&1 || true
        systemctl --global enable teleport-agent.service >/dev/null 2>&1 || true
        mkdir -p /var/lib/teleport
        : >"$stamp"
        chown -R teleport:teleport /var/lib/teleport 2>/dev/null || true
        chmod 700 /var/lib/teleport
    fi
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload 2>/dev/null || true
        if systemctl is-enabled --quiet teleportd.service 2>/dev/null; then
            systemctl restart teleportd.service 2>/dev/null || true
        fi
    fi
fi
modprobe uinput 2>/dev/null || true
modprobe uhid 2>/dev/null || true
if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload 2>/dev/null || true
    udevadm trigger --subsystem-match=misc 2>/dev/null || true
fi
if command -v sysctl >/dev/null 2>&1; then
    sysctl -q -p /usr/lib/sysctl.d/90-teleport.conf 2>/dev/null || true
fi
# .rpm only (rpm passes a number, dpkg "configure"; the .deb ships the policy
# as a conffile): /etc/pam.d/teleport for the system-login helper
# (/usr/lib/teleport/teleport-pam), with the distribution's own stack, unless
# one exists. Fedora and RHEL have system-auth, openSUSE common-auth (in
# /usr/lib/pam.d or /usr/etc/pam.d on newer releases). It is unused until a
# host runs with --system-auth-helper; rpm owns it as a %ghost file.
case "${1-}" in
[0-9]*)
    if [ ! -e /etc/pam.d/teleport ] && [ ! -L /etc/pam.d/teleport ]; then
        policy=
        for directory in /etc/pam.d /usr/lib/pam.d /usr/etc/pam.d; do
            if [ -e "$directory/system-auth" ]; then
                policy=system-auth
                break
            fi
            if [ -e "$directory/common-auth" ] && [ -e "$directory/common-account" ]; then
                policy=common-auth
                break
            fi
        done
        if [ -n "$policy" ]; then
            install -o root -g root -m 0644 "/usr/share/teleport/pam/teleport.$policy" \
                /etc/pam.d/teleport 2>/dev/null || true
        fi
    fi
    ;;
esac
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications 2>/dev/null || true
fi
exit 0
