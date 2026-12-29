#!/bin/sh
# Adds this machine to the corefarm farm of @BASE@.
#
#   curl -fsS @BASE@/install.sh | sh -s CODE [OPTION...]
#
# The machine becomes a helper, which runs build jobs, and an initiator, which
# sends its builds to the farm. Switch them on and off in the web UI.
# OPTIONs go to setup.sh, for example --slots 8.
# CODE is a join code. In a farm without TLS it is the address of the coordinator.
set -eu

die() {
    echo "install.sh: $*" >&2
    exit 1
}

package() {
    case $1 in
@PACKAGES@
        *) ;;
    esac
}

fetch() {
    url=$1
    file=$2
    if command -v curl >/dev/null 2>&1; then
        curl -fsS -o "$file" "$url"
    else
        wget -q -O "$file" "$url"
    fi
}

as_root() {
    if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi
}

# All in a function, so an incomplete download runs nothing.
main() {
    code=${1:-}
    [ -n "$code" ] || die "the join code is missing"
    [ "$code" != CODE ] || die "replace CODE with your join code"
    shift
    found=$(package "$(uname -m)")
    [ -n "$found" ] || die "the coordinator has no package for this machine ($(uname -m))"
    archive=${found% *}

    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    fetch "@BASE@/download/$archive" "$dir/$archive"
    echo "${found#* }  $dir/$archive" | sha256sum -c - >/dev/null || die "wrong checksum of $archive"
    tar xzf "$dir/$archive" -C "$dir"
    # With a code, the coordinator gives the certificates.
    tls=
    case $code in */*) ;; *) tls=--no-tls ;; esac
    as_root sh "$dir/${archive%.tar.gz}/setup.sh" --yes --no-coordinator --helper --join "$code" ${tls:+"$tls"} \
        --initiator "${SUDO_USER:-$(id -un)}" "$@"
}
main "$@"
