#!/bin/sh
# Runs before the corefarm package is removed or upgraded (deb and rpm).
# Stops the services only on removal: deb passes "remove", rpm passes the
# number of versions left (0). Upgrades keep running services running.
set -e

case "$1" in
    remove | 0) ;;
    *) exit 0 ;;
esac
if [ -d /run/systemd/system ]; then
    for unit in corefarm-helper.service corefarm-coordinator.service; do
        systemctl disable --now "$unit" >/dev/null 2>&1 || true
    done
fi
