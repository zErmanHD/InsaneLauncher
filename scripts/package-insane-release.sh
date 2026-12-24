#!/usr/bin/env bash
# Package an Insane Windows update archive + SHA256SUMS.txt ready to upload
# to https://github.com/zErmanHD/InsaneLauncher/releases
#
# Usage: bash scripts/package-insane-release.sh v0.8.2
set -euo pipefail

tag=${1:-}
if [[ -z "$tag" || ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: bash scripts/package-insane-release.sh vX.Y.Z" >&2
    exit 2
fi

src=${INSANE_WIN_DIR:-/home/erman/insane-windows}
out_dir=${INSANE_RELEASE_DIR:-/home/erman/insane-releases}/$tag
zip_name=insane-win64.zip

for req in Insane.exe Insane-Launcher.exe insane-spotify-radio.exe spotify.png nr/vodka_nr.dll shader-replace; do
    [[ -e "$src/$req" ]] || { echo "Missing $src/$req" >&2; exit 1; }
done

mkdir -p "$out_dir"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

cp -a "$src/Insane.exe" "$stage/"
cp -a "$src/Insane-Launcher.exe" "$stage/"
# Legacy aliases so v0.8.x installations can self-update cleanly to v0.9.0+
cp -a "$src/Insane.exe" "$stage/vodka.exe"
cp -a "$src/Insane-Launcher.exe" "$stage/vodka-launcher.exe"
cp -a "$src/insane-spotify-radio.exe" "$stage/"
cp -a "$src/spotify.png" "$stage/"
[[ -f "$src/LEGGIMI-WINDOWS.txt" ]] && cp -a "$src/LEGGIMI-WINDOWS.txt" "$stage/"
[[ -f "$src/LICENSE" ]] && cp -a "$src/LICENSE" "$stage/"
[[ -f "$src/README.md" ]] && cp -a "$src/README.md" "$stage/"
[[ -f "$src/CHANGELOG.md" ]] && cp -a "$src/CHANGELOG.md" "$stage/"
[[ -d "$src/licenses" ]] && cp -a "$src/licenses" "$stage/"

mkdir -p "$stage/nr"
cp -a "$src/nr/vodka_nr.dll" "$stage/nr/"
cp -a "$src/shader-replace" "$stage/"

rm -f "$out_dir/$zip_name" "$out_dir/SHA256SUMS.txt"
(cd "$stage" && python3 - <<'PY' "$out_dir/$zip_name"
import os, sys, zipfile
out_zip = sys.argv[1]
with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
    for root, dirs, files in os.walk("."):
        dirs.sort()
        for f in sorted(files):
            full = os.path.join(root, f)
            rel = os.path.relpath(full, ".").replace("\\", "/")
            zf.write(full, rel)
PY
)

(cd "$out_dir" && sha256sum "$zip_name" > SHA256SUMS.txt)
# The launcher compares its own line, to find a release replaced under the same number.
(cd "$src" && sha256sum Insane-Launcher.exe >> "$out_dir/SHA256SUMS.txt")
if [ -n "${INSANE_LINUX_DIR:-}" ]; then
    (cd "$INSANE_LINUX_DIR" && sha256sum insane-launcher >> "$out_dir/SHA256SUMS.txt")
fi

echo "=== Release package ready for $tag ==="
ls -lh "$out_dir/$zip_name" "$out_dir/SHA256SUMS.txt"
cat "$out_dir/SHA256SUMS.txt"
echo "Upload both files to: https://github.com/zErmanHD/InsaneLauncher/releases/new?tag=$tag"
