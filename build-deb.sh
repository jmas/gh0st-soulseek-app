#!/bin/sh
# Builds cpz-soulseek_<version>_<arch>.deb from the release binaries.
# Needs dpkg-deb (Debian, Ubuntu, WSL, or `brew install dpkg` on a Mac).
#
#   cargo build --release --target aarch64-unknown-linux-musl && ./build-deb.sh
set -eu
cd "$(dirname "$0")"
pkg=$(sed -n 's/^Package: //p' DEBIAN/control)
ver=$(sed -n 's/^Version: //p' DEBIAN/control)
arch=$(sed -n 's/^Architecture: //p' DEBIAN/control)
target=${CARGO_TARGET_DIR:-target}/aarch64-unknown-linux-musl/release
bin=$target/$pkg
helper=$target/cpz-soulseekd
[ -x "$bin" ] || { echo "build $pkg first: cargo build --release --target aarch64-unknown-linux-musl" >&2; exit 1; }
[ -x "$helper" ] || { echo "build cpz-soulseekd first: cargo build --release --target aarch64-unknown-linux-musl" >&2; exit 1; }
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 0755 "$root"  # mktemp makes it 0700, and the deb's ./ would carry that

install -d "$root/DEBIAN" \
  "$root/usr/share/APPLaunch/applications" \
  "$root/usr/share/APPLaunch/bin" \
  "$root/usr/share/APPLaunch/share/images" \
  "$root/usr/share/doc/$pkg"
install -m 0644 DEBIAN/control "$root/DEBIAN/control"
install -m 0644 "$pkg.desktop" "$root/usr/share/APPLaunch/applications/$pkg.desktop"
install -m 0755 "$bin" "$root/usr/share/APPLaunch/bin/$pkg"
install -m 0755 "$helper" "$root/usr/share/APPLaunch/bin/cpz-soulseekd"
install -m 0644 icon.png "$root/usr/share/APPLaunch/share/images/$pkg.png"
# The SDK's fonts, icons and code come with their licences.
install -m 0644 gh0st-app-NOTICES.txt "$root/usr/share/doc/$pkg/gh0st-app-NOTICES.txt"
install -m 0644 soulseek-rs-LICENSE.txt "$root/usr/share/doc/$pkg/soulseek-rs-LICENSE.txt"
install -m 0644 LICENSE "$root/usr/share/doc/$pkg/LICENSE"

dpkg-deb --root-owner-group --build "$root" "${pkg}_${ver}_${arch}.deb"
