#!/bin/sh
# Installs the Sidescreen GNOME Shell extension for your user and enables it.
# It only copies two files into ~/.local/share/gnome-shell/extensions and turns the
# extension on; nothing system-wide changes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dest="$HOME/.local/share/gnome-shell/extensions/sidescreen@local"

mkdir -p "$dest"
cp "$here/sidescreen@local/extension.js" "$here/sidescreen@local/metadata.json" "$dest/"
gnome-extensions enable sidescreen@local || true

echo "Installed to $dest"
echo "GNOME on Wayland only loads a new extension at login: log out and back in once."
echo "Afterwards: gnome-extensions info sidescreen@local   (should say State: ACTIVE)"
