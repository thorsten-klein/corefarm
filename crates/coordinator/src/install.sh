#!/bin/sh
# Adds this machine to the corefarm farm of @BASE@.
#
#   curl -fsS @BASE@/install.sh | sh -s CODE [OPTION...]
#
# The machine becomes a helper, which runs build jobs, and an initiator, which
# sends its builds to the farm. Switch them on and off in the web UI. To install
# only one of them: sh -s helper CODE, or sh -s initiator CODE.
# OPTIONs go to setup.sh, or to `corefarm init` for only an initiator.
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

install_programs() {
    from=$1
    for f in corefarm corefarmd; do
        cmp -s "$from/$f" "$prefix/$f" && continue
        as_root install -d -m 0755 "$prefix"
        as_root install -m 0755 "$from/$f" "$prefix/$f.new"
        as_root mv -f "$prefix/$f.new" "$prefix/$f"
    done
}

# All in a function, so an incomplete download runs nothing.
main() {
    role=both
    case ${1:-} in
        helper | initiator)
            role=$1
            shift
            ;;
        *) ;;
    esac
    code=${1:-}
    [ -n "$code" ] || die "the join code is missing"
    [ "$code" != CODE ] || die "replace CODE with your join code"
    shift
    if [ "$role" != helper ] && [ -n "${SUDO_USER:-}" ]; then
        die "run this without sudo: the settings are for your own user"
    fi
    found=$(package "$(uname -m)")
    [ -n "$found" ] || die "the coordinator has no package for this machine ($(uname -m))"
    archive=${found% *}
    prefix=/opt/corefarm

    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    fetch "@BASE@/download/$archive" "$dir/$archive"
    echo "${found#* }  $dir/$archive" | sha256sum -c - >/dev/null || die "wrong checksum of $archive"
    tar xzf "$dir/$archive" -C "$dir"
    unpacked=$dir/${archive%.tar.gz}

    if [ "$role" != initiator ]; then
        as_root sh "$unpacked/setup.sh" --yes --no-coordinator --helper --no-initiator --join "$code" "$@"
        [ "$role" = both ] || return 0
        set --
        echo
    fi
    install_programs "$unpacked"
    keep=
    [ "$role" = initiator ] || keep=--keep
    case $code in
        */*) "$prefix/corefarm" init --yes ${keep:+"$keep"} --join "$code" "$@" ;;
        *) "$prefix/corefarm" init --yes ${keep:+"$keep"} --coordinator "$code" "$@" ;;
    esac
}
main "$@"
