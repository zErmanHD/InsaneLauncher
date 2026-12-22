#!/usr/bin/env bash
set -euo pipefail
dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
out=${1:-"$dir/insane-spotify-radio.exe"}
xwin=${XWIN_CACHE_DIR:-"$HOME/.cache/cargo-xwin/xwin"}

clang-cl \
    --target=x86_64-pc-windows-msvc \
    -fuse-ld=lld-link \
    /nologo /O2 /MT /std:c++20 /EHsc /W3 \
    /imsvc "$xwin/crt/include" \
    /imsvc "$xwin/sdk/include/ucrt" \
    /imsvc "$xwin/sdk/include/um" \
    /imsvc "$xwin/sdk/include/shared" \
    /imsvc "$xwin/sdk/include/winrt" \
    /I "$dir" \
    /I "$dir/include" \
    /I "$dir/shared" \
    "$dir/daemon_win.cpp" \
    /Fe:"$out" \
    /link \
    /LIBPATH:"$xwin/crt/lib/x86_64" \
    /LIBPATH:"$xwin/sdk/lib/ucrt/x86_64" \
    /LIBPATH:"$xwin/sdk/lib/um/x86_64" \
    /SUBSYSTEM:CONSOLE \
    ole32.lib runtimeobject.lib windowscodecs.lib uuid.lib kernel32.lib user32.lib advapi32.lib

echo "Built $out"
