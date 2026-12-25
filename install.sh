#!/bin/sh
# Builds the mod and copies it into PengVIn's mods folder. Enable it in the launcher's Mods tab.
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
dest="${XDG_DATA_HOME:-$HOME/.local/share}/PengVIn/mods/yumi-co-radio"
mkdir -p "$dest"
install -m 644 mod.toml README.md icon.png "$dest/"
install -m 755 target/release/libyumi_co_radio.so "$dest/.new.so"
mv "$dest/.new.so" "$dest/libyumi_co_radio.so"
echo "Installed in $dest"
