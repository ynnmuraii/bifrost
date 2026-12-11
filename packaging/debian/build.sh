#!/bin/sh
# Builds `bifrost_<version>_amd64.deb` from an already built `target/release/bifrost`.
#
# `dpkg-deb --build` needs no root and no network: it only assembles the tree below. The
# package is verified in CI (install -> --version -> uninstall in an isolated HOME) and is
# deliberately NOT added to the release asset set, which stays exactly five files plus
# SHA256SUMS.txt and its signature.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$here/../.." && pwd)
binary="${1:-$root/target/release/bifrost}"
out="${2:-$root/target/dist}"
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$root/Cargo.toml" | tr -d '\r')
stage="$out/bifrost_${version}_amd64"

if [ ! -f "$binary" ]; then
    echo "missing $binary: run cargo build --locked --release -p bifrost first" >&2
    exit 1
fi

rm -rf "$stage"
mkdir -p "$stage/DEBIAN" "$stage/usr/bin" "$stage/usr/share/applications" \
    "$stage/usr/share/icons/hicolor/scalable/apps" "$stage/usr/share/doc/bifrost"

sed "s/^Version: .*/Version: $version/" "$here/control" > "$stage/DEBIAN/control"
install -m 0755 "$here/postinst" "$stage/DEBIAN/postinst"
install -m 0755 "$here/postrm" "$stage/DEBIAN/postrm"

install -m 0755 "$binary" "$stage/usr/bin/bifrost"
# The marker is what tells Bifrost's in-app updater that this executable belongs to the
# package. It is a payload file, not a postinst side effect: it exists as soon as the archive
# is unpacked, dpkg removes it on uninstall, and it is named after the binary so a shared
# directory such as /usr/bin cannot make another package's file look package-managed.
printf 'deb\n' > "$stage/usr/bin/bifrost.package-managed"
chmod 0644 "$stage/usr/bin/bifrost.package-managed"
install -m 0644 "$root/packaging/bifrost.desktop" "$stage/usr/share/applications/bifrost.desktop"
install -m 0644 "$root/packaging/bifrost.svg" "$stage/usr/share/icons/hicolor/scalable/apps/bifrost.svg"
for size in 16 20 24 32 40 48 64 256; do
    mkdir -p "$stage/usr/share/icons/hicolor/${size}x${size}/apps"
    install -m 0644 "$root/apps/bifrost/assets/icon-${size}.png" \
        "$stage/usr/share/icons/hicolor/${size}x${size}/apps/bifrost.png"
done
install -m 0644 "$root/packaging/README_RU.txt" "$stage/usr/share/doc/bifrost/README_RU.txt"
install -m 0644 "$root/licenses/THIRD_PARTY_NOTICES.md" "$stage/usr/share/doc/bifrost/THIRD_PARTY_NOTICES.md"
install -m 0644 "$root/crates/config/examples-data/config.example.toml" \
    "$stage/usr/share/doc/bifrost/config.example.toml"

# The marker was already built into the tree above, exactly where the package owns the binary.
mkdir -p "$out"
dpkg-deb --root-owner-group --build "$stage" "$out/bifrost_${version}_amd64.deb"
echo "built $out/bifrost_${version}_amd64.deb (not published)"
