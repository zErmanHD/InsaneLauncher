#!/usr/bin/env bash
# Build vodka_nr.dll against DLSSNR-AMD's linux/src tree (native Mesa RADV + vkd3d-proton + INT4).
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd)
src=${DLSSNR_AMD_SRC:-/home/erman/Progetti/DLSSNR-AMD}
out=${1:-/tmp/vodka-nr-linux-build}
dest=${2:-/home/erman/vodka-amd/nr/vodka_nr.dll}

rm -rf -- "$out"
mkdir -p -- "$out/minhook" "$out/vk-headers/include" "$out/vk-headers/registry"
cat > "$out/minhook/MinHook.h" <<'EOF'
#pragma once
typedef enum MH_STATUS { MH_OK = 0 } MH_STATUS;
#ifdef __cplusplus
extern "C" {
#endif
MH_STATUS MH_CreateHook(void* pTarget, void* pDetour, void** ppOriginal);
MH_STATUS MH_EnableHook(void* pTarget);
MH_STATUS MH_DisableHook(void* pTarget);
MH_STATUS MH_RemoveHook(void* pTarget);
#ifdef __cplusplus
}
#endif
EOF

ln -sfn /usr/include/vulkan "$out/vk-headers/include/vulkan"
ln -sfn /usr/include/vk_video "$out/vk-headers/include/vk_video"
ln -sfn /usr/share/vulkan/registry/vk.xml "$out/vk-headers/registry/vk.xml"

cd -- "$src"
stamp=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
python3 linux/build/generate_device_chain.py "$out/vk-headers" "$out/nr_device_chain_sizes.hpp"

source linux/build/arch/rdna4.sh
source linux/build/parallel.sh

cxx=x86_64-w64-mingw32-g++
common=(
    -std=c++17 -O2 -DNDEBUG -DVNR_BUILD -DNR_INT4=1
    -DNR_BUILD_STAMP="\"$stamp\""
    -I"$out/vk-headers/include" -Ilinux/src -Ilinux/src/core -Ilinux/src/layer -Ilinux/src/pe -I"$out"
)

par "$cxx" "${common[@]}" "${NR_PRODUCT_DEFINES[@]}" -c linux/src/core/nr_runtime.cpp -o "$out/nr_runtime.o"
par "$cxx" "${common[@]}" -c linux/src/core/nr_native_plan.cpp -o "$out/nr_native_plan.o"
par "$cxx" "${common[@]}" -c linux/src/core/nr_renodx.cpp -o "$out/nr_renodx.o"
par "$cxx" "${common[@]}" -c linux/src/core/nr_frame_reuse.cpp -o "$out/nr_frame_reuse.o"
par "$cxx" "${common[@]}" -c linux/src/core/nr_wilsjo2.cpp -o "$out/nr_wilsjo2.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_pe_log.cpp -o "$out/log.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_pe_interop.cpp -o "$out/interop.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_vram_ledger.cpp -o "$out/vram_ledger.o"
par "$cxx" "${common[@]}" -I"$out/minhook" -c linux/src/pe/nr_pe_vkdevice.cpp -o "$out/vkdevice.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_pe_session.cpp -o "$out/session.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_pe_config.cpp -o "$out/config.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_dlssnr_model.cpp -o "$out/model.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_pe_renodx_route.cpp -o "$out/renodx_route.o"
par "$cxx" "${common[@]}" -c linux/src/pe/nr_screenshot.cpp -o "$out/screenshot.o"
par "$cxx" "${common[@]}" -I"$here" -c "$here/vodka_nr_linux.cpp" -o "$out/vodka_nr.o"
par "$cxx" "${common[@]}" -I"$here" -c "$here/stubs.cpp" -o "$out/stubs.o"
par_wait

objs=(
    "$out/vodka_nr.o" "$out/stubs.o"
    "$out/nr_wilsjo2.o" "$out/model.o" "$out/session.o" "$out/config.o"
    "$out/interop.o" "$out/vram_ledger.o" "$out/log.o" "$out/vkdevice.o" "$out/nr_runtime.o"
    "$out/nr_native_plan.o" "$out/nr_renodx.o" "$out/nr_frame_reuse.o" "$out/renodx_route.o" "$out/screenshot.o"
)
ldflags=(-ld3d12 -ldxgi -lole32 -lversion -static -static-libgcc -static-libstdc++)
bash windows/build/vulkan_lazy.sh "$out" "$cxx" -shared "${objs[@]}" "${ldflags[@]}" > /dev/null
"$cxx" -shared -o "$dest" "${objs[@]}" "$out/vulkan_lazy_s.o" "$out/vulkan_lazy_c.o" "${ldflags[@]}"
x86_64-w64-mingw32-strip --strip-unneeded "$dest"
x86_64-w64-mingw32-objdump -p "$dest" | grep 'vnr_'
ls -lh "$dest"
rm -rf -- "$out"
