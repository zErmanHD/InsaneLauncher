#!/usr/bin/env bash
# Local build of vodka_nr.dll with vkd3d-proton Vulkan interop + Windows D3D12 passthrough
# against a local checkout of DLSSNR-AMD and system Vulkan headers (/usr/include/vulkan).
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd)
src=${DLSSNR_AMD_SRC:-/home/erman/Progetti/DLSSNR-AMD}
out=${1:-/tmp/vodka-nr-build}
dest=${2:-/home/erman/vodka-amd/nr/vodka_nr.dll}

mkdir -p -- "$out/minhook"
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

# Build minimal Vulkan-Headers layout expected by generate_device_chain.py
vk_root="$out/vk-headers"
mkdir -p -- "$vk_root/include" "$vk_root/registry"
ln -sfn /usr/include/vulkan "$vk_root/include/vulkan"
ln -sfn /usr/include/vk_video "$vk_root/include/vk_video"
ln -sfn /usr/share/vulkan/registry/vk.xml "$vk_root/registry/vk.xml"

cd -- "$src"
stamp=$(bash windows/build/version.sh)
python3 windows/build/generate_device_chain.py "$vk_root" "$out/nr_device_chain_sizes.hpp"

source windows/build/arch/rdna4.sh
source windows/build/parallel.sh

cxx=x86_64-w64-mingw32-g++
common=(
    -std=c++17 -O2 -DNDEBUG -DVNR_BUILD -DNR_INT4=1
    -DNR_BUILD_STAMP="\"$stamp\""
    -I"$vk_root/include" -Iwindows/src -Iwindows/src/core -Iwindows/src/pe -I"$out"
)

# Core & PE objects from DLSSNR-AMD
par "$cxx" "${common[@]}" "${NR_PRODUCT_DEFINES[@]}" -c windows/src/core/nr_runtime.cpp -o "$out/nr_runtime.o"
par "$cxx" "${common[@]}" -c windows/src/core/nr_native_plan.cpp -o "$out/nr_native_plan.o"
par "$cxx" "${common[@]}" -c windows/src/core/nr_renodx.cpp -o "$out/nr_renodx.o"
par "$cxx" "${common[@]}" -c windows/src/core/nr_frame_reuse.cpp -o "$out/nr_frame_reuse.o"
par "$cxx" "${common[@]}" -c windows/src/core/nr_wilsjo2.cpp -o "$out/nr_wilsjo2.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_log.cpp -o "$out/log.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_interop.cpp -o "$out/interop.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_vram_ledger.cpp -o "$out/vram_ledger.o"
par "$cxx" "${common[@]}" -I"$out/minhook" -c windows/src/pe/nr_pe_vkdevice.cpp -o "$out/vkdevice.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_session.cpp -o "$out/session.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_bridge.cpp -o "$out/bridge.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_d3d12split.cpp -o "$out/d3d12split.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_config.cpp -o "$out/config.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_dlssnr_model.cpp -o "$out/model.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_pe_renodx_route.cpp -o "$out/renodx_route.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_screenshot.cpp -o "$out/screenshot.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_d3d12_passthrough.cpp -o "$out/d3d12_passthrough.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_d3d12_passthrough_net.cpp -o "$out/d3d12_passthrough_net.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_renodx_d3d12.cpp -o "$out/renodx_d3d12.o"
par "$cxx" "${common[@]}" -c windows/src/pe/nr_frame_reuse_d3d12.cpp -o "$out/frame_reuse_d3d12.o"

# VODKA NR wrapper units
for unit in vodka_nr picture_copy direct_state stubs backend_release; do
    par "$cxx" "${common[@]}" -I"$here" -c "$here/$unit.cpp" -o "$out/$unit.o"
done
par_wait

objs=(
    "$out/vodka_nr.o" "$out/picture_copy.o" "$out/direct_state.o" "$out/stubs.o" "$out/backend_release.o"
    "$out/d3d12_passthrough.o" "$out/d3d12_passthrough_net.o" "$out/renodx_d3d12.o" "$out/frame_reuse_d3d12.o"
    "$out/nr_wilsjo2.o" "$out/model.o" "$out/session.o" "$out/bridge.o" "$out/d3d12split.o" "$out/config.o"
    "$out/interop.o" "$out/vram_ledger.o" "$out/log.o" "$out/vkdevice.o" "$out/nr_runtime.o"
    "$out/nr_native_plan.o" "$out/nr_renodx.o" "$out/nr_frame_reuse.o" "$out/renodx_route.o" "$out/screenshot.o"
)
ldflags=(-ld3d12 -ld3d11 -ldxgi -lole32 -lversion -static -static-libgcc -static-libstdc++)
bash windows/build/vulkan_lazy.sh "$out" "$cxx" -shared "${objs[@]}" "${ldflags[@]}" > /dev/null
"$cxx" -shared -o "$dest" "${objs[@]}" "$out/vulkan_lazy_s.o" "$out/vulkan_lazy_c.o" "${ldflags[@]}"
x86_64-w64-mingw32-objdump -p "$dest" | grep 'vnr_'
ls -lh "$dest"
