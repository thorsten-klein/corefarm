#!/bin/sh
# Puts the archives of all systems into one, with the setup scripts and the
# documentation:
#
#   packaging/bundle.sh VERSION DIR
#
# DIR has the archives corefarm-VERSION-TARGET.tar.gz / .zip and
# corefarm-VERSION-docs-html.tar.gz, and gets corefarm-VERSION.tar.gz.
set -eu

version=$1
cd "$2"
name=corefarm-$version
packages=$name/packages
mkdir -p "$packages"
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    tar xzf "$name-$target.tar.gz"
    mv "$name-$target" "corefarm-$target"
    cp "corefarm-$target/setup.sh" "corefarm-$target/README.md" "$name/"
    tar czf "$packages/corefarm-$target.tar.gz" --owner=0 --group=0 "corefarm-$target"
    rm -r "corefarm-$target"
done
target=x86_64-pc-windows-msvc
unzip -q "$name-$target.zip"
mv "$name-$target" "corefarm-$target"
cp "corefarm-$target/setup.cmd" "corefarm-$target/setup.ps1" "$name/"
zip -qr "$packages/corefarm-$target.zip" "corefarm-$target"
rm -r "corefarm-$target"
tar xzf "$name-docs-html.tar.gz"
mv "$name-docs-html" "$name/docs"
chmod 0755 "$name/setup.sh"
tar czf "$name.tar.gz" --owner=0 --group=0 "$name"
rm -r "$name"
