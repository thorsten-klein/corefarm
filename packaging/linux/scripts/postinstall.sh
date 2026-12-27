#!/bin/sh
# Runs after the corefarm package is installed or upgraded (deb and rpm).
# Creates the service user; never enables or starts services, so nothing
# listens on the network until the administrator has configured it.
set -e

if ! getent passwd corefarm >/dev/null 2>&1; then
    nologin=/usr/sbin/nologin
    [ -x "$nologin" ] || nologin=/sbin/nologin
    useradd --system --user-group --home-dir /var/lib/corefarm --shell "$nologin" \
        --comment "corefarm services" corefarm
fi
install -d -o corefarm -g corefarm -m 0750 /var/lib/corefarm

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
