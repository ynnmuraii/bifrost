#!/bin/sh
# Builds an AppDir from an already built `target/release/bifrost`.
#
# An AppImage is a file the user owns, so unlike a package it is not marked package-managed:
# the in-app updater may replace it. It is not published in the release asset set (that stays
# exactly five files plus SHA256SUMS.txt and its signature); this script only proves the
# layout builds and runs.
#
# `appimagetool` is an external build-time tool and is not vendored here; this script builds
# the AppDir and stops, so the AppImage itself is never produced in this repository.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$here/../.." && pwd)
binary="${1:-$root/target/release/bifrost}"
out="${2:-$root/target/appdir}"

if [ ! -f "$binary" ]; then
    echo "usage: $0 [path/to/bifrost] [output AppDir]" >&2
    echo "missing $binary: run cargo build --locked --release -p bifrost first" >&2
    exit 1
fi

rm -rf "$out"
mkdir -p "$out/usr/bin" "$out/usr/share/applications" "$out/usr/share/icons/hicolor/scalable/apps"

install -m 0755 "$binary" "$out/usr/bin/bifrost"
# An AppImage mounts read-only and the mount is gone when the process exits, so the in-app
# updater can never replace the executable a user is actually running: replacing it would
# write into an ephemeral mount and lose the update. The marker makes that an honest refusal
# instead of a silent no-op. Update an AppImage by downloading a new one.
printf 'appimage\n' > "$out/usr/bin/bifrost.package-managed"
chmod 0644 "$out/usr/bin/bifrost.package-managed"
install -m 0755 "$here/AppRun" "$out/AppRun"
install -m 0644 "$here/bifrost.desktop" "$out/bifrost.desktop"
install -m 0644 "$here/bifrost.desktop" "$out/usr/share/applications/bifrost.desktop"
install -m 0644 "$root/packaging/bifrost.svg" "$out/bifrost.svg"
install -m 0644 "$root/packaging/bifrost.svg" "$out/usr/share/icons/hicolor/scalable/apps/bifrost.svg"
for size in 16 20 24 32 40 48 64 256; do
    mkdir -p "$out/usr/share/icons/hicolor/${size}x${size}/apps"
    install -m 0644 "$root/apps/bifrost/assets/icon-${size}.png" \
        "$out/usr/share/icons/hicolor/${size}x${size}/apps/bifrost.png"
done

echo "AppDir ready at $out"
echo "Run appimagetool on it to produce an AppImage; nothing was published."
