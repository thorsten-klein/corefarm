#!/bin/sh
# Builds the corefarm .deb and .rpm for one musl target from binaries that
# `cargo build --release --target TARGET` produced. Used by the Build
# workflow; run it locally the same way:
#
#   packaging/linux/build-packages.sh x86_64-unknown-linux-musl [OUT_DIR]
#
# The version comes from $COREFARM_VERSION, else from a v* tag in
# $GITHUB_REF_NAME, else from Cargo.toml plus the git commit (0.1.0~dev.abc1234).
# nfpm is downloaded at a pinned version and checked against a pinned SHA-256,
# unless $NFPM points to an nfpm binary.
set -eu

NFPM_RELEASE=2.49.0
NFPM_SHA256_x86_64=2afaa5ffb5e3493402e31e7c67a5a1fb42133e3f66fc315ca0051934125561c7
NFPM_SHA256_arm64=d4eee71839e92c68cbd3b101640bad32d2856fc551acae0635be9118e48c9d9c

die() {
    echo "build-packages.sh: $*" >&2
    exit 1
}

[ $# -ge 1 ] || die "usage: build-packages.sh TARGET [OUT_DIR]"
target=$1
root=$(cd "$(dirname "$0")/../.." && pwd)
out=${2:-$root/dist}
case $out in /*) ;; *) out=$(pwd)/$out ;; esac

case $target in
    x86_64-unknown-linux-musl) arch=amd64 ;;
    aarch64-unknown-linux-musl) arch=arm64 ;;
    *) die "no packages for $target (only the musl targets)" ;;
esac

version() {
    if [ -n "${COREFARM_VERSION:-}" ]; then
        echo "$COREFARM_VERSION"
        return
    fi
    case ${GITHUB_REF_NAME:-} in
        v[0-9]*)
            echo "${GITHUB_REF_NAME#v}"
            return
            ;;
        *) ;; # branches: a development version from Cargo.toml and the commit
    esac
    cargo_version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
    commit=$(git -C "$root" rev-parse --short=7 HEAD 2>/dev/null || echo unknown)
    echo "$cargo_version~dev.$commit"
}

sha256() {
    sha_file=$1
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$sha_file" | cut -d' ' -f1
    else
        shasum -a 256 "$sha_file" | cut -d' ' -f1
    fi
}

# Prints the path of a verified nfpm binary.
fetch_nfpm() {
    case $(uname -m) in
        x86_64 | amd64) host=x86_64 expected=$NFPM_SHA256_x86_64 ;;
        aarch64 | arm64) host=arm64 expected=$NFPM_SHA256_arm64 ;;
        *) die "no pinned nfpm for $(uname -m); set NFPM=/path/to/nfpm" ;;
    esac
    dir=$root/target/nfpm-$NFPM_RELEASE-$host
    if [ ! -x "$dir/nfpm" ]; then
        mkdir -p "$dir"
        archive=$dir/nfpm.tar.gz
        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$archive" \
            "https://github.com/goreleaser/nfpm/releases/download/v$NFPM_RELEASE/nfpm_${NFPM_RELEASE}_Linux_$host.tar.gz"
        actual=$(sha256 "$archive")
        [ "$actual" = "$expected" ] || die "nfpm checksum mismatch: got $actual, expected $expected"
        tar xzf "$archive" -C "$dir" nfpm
        rm "$archive"
    fi
    echo "$dir/nfpm"
}

nfpm=${NFPM:-$(fetch_nfpm)}
bin=$root/target/$target/release
stage=$root/target/package/bin
rm -rf "$stage"
mkdir -p "$stage" "$out"
for b in corefarm corefarmd corefarm-helper corefarm-coordinator; do
    [ -x "$bin/$b" ] || die "$bin/$b missing; run cargo build --release --target $target first"
    cp "$bin/$b" "$stage/"
done

NFPM_VERSION=$(version)
NFPM_ARCH=$arch
export NFPM_VERSION NFPM_ARCH
cd "$root"
for format in deb rpm; do
    "$nfpm" package --config packaging/linux/nfpm.yaml --packager "$format" --target "$out/"
done
ls -l "$out"
