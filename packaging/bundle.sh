#!/bin/sh
# Puts the archives of all systems into one, with the setup scripts and the
# documentation:
#
#   packaging/bundle.sh VERSION DIR
#
# DIR has the archives corefarm-VERSION-TARGET.tar.gz / .zip and
# corefarm-VERSION-docs-html.tar.gz, and gets corefarm-VERSION-all-systems.tar.gz.
set -eu

version=$1
cd "$2"
from=corefarm-$version
name=$from-all-systems
mkdir -p "$name/packages"
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    cp "$from-$target.tar.gz" "$name/packages/"
done
cp "$from-x86_64-pc-windows-msvc.zip" "$name/packages/"

package=$from-x86_64-unknown-linux-musl
tar xzf "$package.tar.gz"
cp "$package/setup.sh" "$package/README.md" "$package/LICENSE" "$package/NOTICE" "$package/VERSION" "$name/"
rm -r "$package"
package=$from-x86_64-pc-windows-msvc
unzip -q "$package.zip"
cp "$package/setup.cmd" "$package/setup.ps1" "$name/"
rm -r "$package"
tar xzf "$from-docs-html.tar.gz"
mv "$from-docs-html" "$name/docs"
chmod 0755 "$name/setup.sh"
tar czf "$name.tar.gz" --owner=0 --group=0 "$name"
rm -r "$name"
