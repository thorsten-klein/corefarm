#!/bin/sh
# Installs corefarm on Linux from a GitHub release.
#
#   curl -fsSL https://github.com/thorsten-klein/corefarm/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | sudo sh -s -- --helper
#
# Downloads the static (musl) archive for this machine, verifies it against
# the release's SHA256SUMS, and installs the four binaries. Optionally sets
# up the systemd units; it never enables or starts them.
set -eu

repo=${COREFARM_REPO:-thorsten-klein/corefarm}
version=latest
prefix=
helper=no
coordinator=no
daemon=no

usage() {
    cat <<EOF
usage: install.sh [OPTIONS]

  --version TAG   release to install, e.g. v0.2.0 (default: the latest release)
  --prefix DIR    where to put the binaries (default: /usr/local/bin as root,
                  else ~/.local/bin)
  --helper        also install the corefarm-helper systemd service (root)
  --coordinator   also install the corefarm-coordinator systemd service (root)
  --daemon        also install the corefarmd systemd user service for this user
  -h, --help      show this help

Environment:
  COREFARM_REPO=owner/repo    install from a fork
  COREFARM_BASE_URL=URL       download from a mirror: URL/TAG/<archive> and URL/TAG/SHA256SUMS
                              (default: https://github.com/OWNER/REPO/releases/download)
EOF
}

die() {
    echo "install.sh: $*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
        --version)
            [ $# -ge 2 ] || die "--version needs a value"
            version=$2
            shift
            ;;
        --prefix)
            [ $# -ge 2 ] || die "--prefix needs a value"
            prefix=$2
            shift
            ;;
        --helper) helper=yes ;;
        --coordinator) coordinator=yes ;;
        --daemon) daemon=yes ;;
        -h | --help)
            usage
            exit 0
            ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
done

is_root() {
    [ "$(id -u)" -eq 0 ]
}

# fetch URL FILE
fetch() {
    fetch_url=$1
    fetch_out=$2
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$fetch_out" "$fetch_url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$fetch_out" "$fetch_url"
    else
        die "needs curl or wget"
    fi
}

sha256() {
    sha_file=$1
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$sha_file" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$sha_file" | cut -d' ' -f1
    else
        die "needs sha256sum or shasum to verify the download"
    fi
}

target() {
    [ "$(uname -s)" = Linux ] || die "this script installs the Linux builds; see the documentation for other platforms"
    case $(uname -m) in
        x86_64 | amd64) echo x86_64-unknown-linux-musl ;;
        aarch64 | arm64) echo aarch64-unknown-linux-musl ;;
        *) die "no prebuilt binaries for $(uname -m); build from source" ;;
    esac
}

# The tag of the latest release, from the GitHub API.
latest_tag() {
    fetch "https://api.github.com/repos/$repo/releases/latest" "$tmp/latest.json"
    tag=$(sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' "$tmp/latest.json" | head -n 1)
    [ -n "$tag" ] || die "cannot find the latest release of $repo"
    echo "$tag"
}

create_user() {
    if ! getent passwd corefarm >/dev/null 2>&1; then
        nologin=/usr/sbin/nologin
        [ -x "$nologin" ] || nologin=/sbin/nologin
        useradd --system --user-group --home-dir /var/lib/corefarm --shell "$nologin" \
            --comment "corefarm services" corefarm
    fi
    install -d -o corefarm -g corefarm -m 0750 /var/lib/corefarm
}

# install_unit NAME DEST_DIR: copies a unit from the archive, pointing it at
# the binaries in $prefix.
install_unit() {
    unit_name=$1
    unit_dest=$2
    sed "s#/usr/bin/#$prefix/#g" "$dir/systemd/$unit_name" >"$unit_dest/$unit_name"
    chmod 0644 "$unit_dest/$unit_name"
    echo "installed $unit_dest/$unit_name"
}

install_system_services() {
    create_user
    install -d -m 0755 /etc/corefarm
    if [ ! -e /etc/corefarm/config.toml ]; then
        install -m 0644 "$dir/config.toml.example" /etc/corefarm/config.toml
        echo "installed /etc/corefarm/config.toml"
    fi
    units=
    [ "$helper" = yes ] && units="$units corefarm-helper.service"
    [ "$coordinator" = yes ] && units="$units corefarm-coordinator.service"
    for unit in $units; do
        install_unit "$unit" /etc/systemd/system
    done
    systemctl daemon-reload
    echo
    echo "Edit /etc/corefarm/config.toml, then start the services with:"
    for unit in $units; do
        echo "  sudo systemctl enable --now $unit"
    done
}

install_user_service() {
    units_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
    mkdir -p "$units_dir"
    install_unit corefarmd.service "$units_dir"
    echo "Start it with: systemctl --user daemon-reload && systemctl --user enable --now corefarmd"
}

if [ "$helper" = yes ] || [ "$coordinator" = yes ]; then
    # Fail before touching anything.
    is_root || die "--helper and --coordinator need root (sudo sh install.sh ...)"
    command -v systemctl >/dev/null 2>&1 || die "--helper and --coordinator need systemd"
fi
target=$(target)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

if [ "$version" = latest ]; then
    [ -z "${COREFARM_BASE_URL:-}" ] || die "--version is required with COREFARM_BASE_URL"
    version=$(latest_tag)
fi
name=corefarm-$version-$target
base=${COREFARM_BASE_URL:-https://github.com/$repo/releases/download}/$version
echo "downloading $name.tar.gz"
fetch "$base/$name.tar.gz" "$tmp/$name.tar.gz"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"

expected=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f || $2 == "./" f { print $1 }' "$tmp/SHA256SUMS")
[ -n "$expected" ] || die "$name.tar.gz is not listed in SHA256SUMS"
actual=$(sha256 "$tmp/$name.tar.gz")
[ "$actual" = "$expected" ] || die "checksum mismatch for $name.tar.gz: got $actual, expected $expected"
echo "checksum ok"

tar xzf "$tmp/$name.tar.gz" -C "$tmp"
dir=$tmp/$name

if [ -z "$prefix" ]; then
    if is_root; then prefix=/usr/local/bin; else prefix=$HOME/.local/bin; fi
fi
mkdir -p "$prefix"
for b in corefarm corefarmd corefarm-helper corefarm-coordinator; do
    cp "$dir/$b" "$prefix/$b.new"
    chmod 0755 "$prefix/$b.new"
    # Rename over the old binary so a running daemon keeps its file.
    mv -f "$prefix/$b.new" "$prefix/$b"
done
echo "installed corefarm $version to $prefix"
case ":$PATH:" in
    *":$prefix:"*) ;;
    *) echo "note: $prefix is not on your PATH" ;;
esac

if [ "$helper" = yes ] || [ "$coordinator" = yes ]; then
    install_system_services
fi
if [ "$daemon" = yes ]; then
    install_user_service
fi
