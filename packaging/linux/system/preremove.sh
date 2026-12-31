#!/bin/sh
# .deb/.rpm pre-remove: stop the daemon when the package goes away, not when
# it is upgraded (dpkg passes "remove" or "upgrade", rpm the number of
# installed versions left).
case "${1-}" in
remove | purge | 0)
    if [ -d /run/systemd/system ]; then
        systemctl disable --now teleportd.service 2>/dev/null || true
        systemctl --global disable teleport-agent.service 2>/dev/null || true
    fi
    ;;
esac
exit 0
