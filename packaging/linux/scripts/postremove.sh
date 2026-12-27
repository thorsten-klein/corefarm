#!/bin/sh
# Runs after the corefarm package is removed (deb and rpm). The corefarm user
# and /var/lib/corefarm (coordinator settings, helper cache) are kept, as
# other packages do with their data.
set -e

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
