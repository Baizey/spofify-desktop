#!/usr/bin/env bash
# Use the same smoke test locally and in the unprivileged release builder.
set -euo pipefail
version=$1
binary=$2
dist=$3
[[ $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
package="spofify-desktop-$version"
mkdir -p "$dist" "$scratch/stage/$package" "$scratch/unpacked" "$scratch/home"
install -m755 "$binary" "$dist/spofify-desktop-linux-x86_64"
install -m755 "$dist/spofify-desktop-linux-x86_64" "$scratch/stage/$package/spofify-desktop"
install -m755 packaging/install-release.sh "$scratch/stage/$package/install.sh"
install -m644 packaging/spofify-desktop.desktop assets/JetBrainsMono-OFL.txt "$scratch/stage/$package/"
install -m644 assets/spofify-logo.svg "$scratch/stage/$package/spofify-desktop.svg"
archive="$dist/$package-linux-x86_64.tar.gz"
tar -czf "$archive" -C "$scratch/stage" "$package"
tar -xzf "$archive" -C "$scratch/unpacked"
env -u XDG_DATA_HOME HOME="$scratch/home" "$scratch/unpacked/$package/install.sh"
desktop-file-validate "$scratch/home/.local/share/applications/spofify-desktop.desktop"
installed="$scratch/home/.local/lib/spofify-desktop/spofify-desktop"
cmp "$dist/spofify-desktop-linux-x86_64" "$installed"
test "$("$installed" --version)" = "Spofify Desktop $version"
