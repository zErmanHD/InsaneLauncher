#!/usr/bin/env bash
set -euo pipefail
dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
out=${1:-"$dir/insane-spotify-radio"}

pkgs=(dbus-1 libpipewire-0.3 libcurl libcrypto libpng libjpeg)
cflags=()
libs=()
for pkg in "${pkgs[@]}"; do
    mapfile -t c < <(pkg-config --cflags "$pkg" | tr ' ' '\n' | sed '/^$/d')
    mapfile -t l < <(pkg-config --libs "$pkg" | tr ' ' '\n' | sed '/^$/d')
    cflags+=("${c[@]}")
    libs+=("${l[@]}")
done

g++ -O2 -std=c++20 -pthread -Wall -Wextra \
    -I"$dir/backend" -I"$dir/include" -I"$dir/shared" -I"$dir" \
    "${cflags[@]}" \
    "$dir/daemon.cpp" \
    "$dir/backend/mpris.cpp" \
    "$dir/backend/pipewire_audio.cpp" \
    "$dir/backend/runtime.cpp" \
    "$dir/backend/artwork.cpp" \
    "$dir/backend/artwork_cache.cpp" \
    "${libs[@]}" \
    -o "$out"

chmod +x "$out"
echo "Built $out"
