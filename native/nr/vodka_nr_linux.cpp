// Linux / Proton (vkd3d-proton + Mesa RADV) build of vodka_nr.dll over DLSSNR-AMD's linux/src tree.
// Unlocks native Mesa RADV ACO compilation for CC_SMALL_FP8_OPTIMIZED (Quality, Performance, Ultra INT4)
// without Windows-only ACO Mode or IAmdExtD3DDevice5 checks.
#include <windows.h>
#include <d3d12.h>

#include "vodka_nr.h"

#include "nr_dlssnr_model.hpp"
#include "nr_pe_config.hpp"
#include "nr_pe_interop.hpp"
#include "nr_pe_log.hpp"
#include "nr_pe_session.hpp"
#include "nr_renodx.hpp"
#include "nr_vram_ledger.hpp"

#include <algorithm>
#include <cstring>
#include <exception>
#include <memory>
#include <mutex>
#include <string>

namespace {

std::recursive_mutex g_lock;
ID3D12Device* g_device = nullptr;
std::unique_ptr<nr::pe::Session> g_session;
nr::pe::RenoDXFile g_renodx_file;
nr::pe::RenoDXConfig g_renodx_cfg;
uint64_t g_feature = 0;
uint64_t g_next_token = 1;
std::string g_why;
bool g_look_override = false;
VnrLook g_look{};
int g_applied_net = -1;

int preset_to_network(uint32_t preset) {
    if (preset == VNR_PRESET_QUALITY) return nr::kSmallFp8Optimized;
    if (preset == VNR_PRESET_ULTRA) return nr::kSmallFp8OptimizedUltra;
    return nr::kSmallFp8OptimizedPerformance;
}

const char* preset_to_layers_word(uint32_t preset) {
    if (preset == VNR_PRESET_QUALITY) return "quality";
    if (preset == VNR_PRESET_ULTRA) return "ultra performance";
    return "performance";
}

void apply_preset_locked(uint32_t preset) {
    const int target = preset_to_network(preset);
    if (target == g_applied_net && g_session) return;
    const std::string ini = std::string(nr::pe::module_folder()) + "\\dlssnr-amd.ini";
    WritePrivateProfileStringA("Network", "Model", "CC_SMALL_FP8_OPTIMIZED", ini.c_str());
    WritePrivateProfileStringA("CC_SMALL_FP8_OPTIMIZED", "Layers", preset_to_layers_word(preset), ini.c_str());
    if (g_session) {
        g_session->set_network(target);
        g_applied_net = target;
    }
}

void copy_text(char* out, size_t size, const std::string& text) {
    const size_t n = std::min(size - 1, text.size());
    std::memcpy(out, text.data(), n);
    out[n] = 0;
}

uint32_t record_vkd3d(const VnrFrame& in) {
    if (!g_session) {
        g_session = std::make_unique<nr::pe::Session>(nr::pe::module_folder());
        g_session->set_keep_caller_state(true);
        g_feature = g_session->create_feature();
    }
    if (!g_feature) g_feature = g_session->create_feature();

    nr::pe::Session::EngineResources res{};
    res.feature = g_feature;
    res.motion = in.motion;
    res.motion_state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    res.depth = in.depth;
    res.depth_state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    res.depth_inverted = (in.flags & VNR_DEPTH_INVERTED) != 0;
    res.motion_subrect = {0, 0, in.motion_w, in.motion_h};
    res.depth_subrect = {0, 0, in.depth_w, in.depth_h};
    res.motion_scale_x = in.motion_scale_x;
    res.motion_scale_y = in.motion_scale_y;
    res.reset = (in.flags & VNR_RESET) != 0;

    static const std::string kIni = std::string(nr::pe::module_folder()) + "\\dlssnr-amd.ini";
    g_renodx_file.poll(kIni, g_renodx_cfg);

    if (g_look_override) apply_preset_locked(g_look.preset);

    nr::pe::Session::RenoDXFrame rf{};
    rf.fast_motion_available = in.motion != nullptr;
    rf.hdr_flag = (in.flags & VNR_HDR) != 0;
    rf.after_upscale = true;
    rf.settings = g_renodx_cfg.values;
    if (g_look_override) {
        rf.settings.look_mode = true;
        rf.settings.look_detail = std::clamp(g_look.detail, 0.0f, 2.0f);
        const float stab = std::clamp(g_look.stabilize_ms, 0.0f, 250.0f);
        rf.settings.look_stabilize = stab >= 1.0f ? 2u : 0u;
        rf.settings.look_stabilize_ms = stab >= 1.0f ? std::clamp(stab, 10.0f, 250.0f) : 60.0f;
        rf.settings.look_stabilize_detail = stab >= 1.0f;
        rf.settings.look_halo = std::clamp(g_look.halo, 0.0f, 1.0f);
        rf.settings.look_halo_bright = std::clamp(g_look.halo_bright, 0.0f, 1.0f);
        rf.settings.noise_every_frame = (g_look.flags & VNR_LOOK_NOISE_DYNAMIC) != 0;
    }
    rf.settings.nr_enabled = true;
    rf.settings.hook_point = 0;
    rf.settings.resolution_scale = std::clamp(in.scale, 0.5f, 1.0f);
    rf.settings.frame_reuse = in.reuse_frames > 0;
    rf.settings.frame_reuse_mode = 2;   // unidirectional, unsplit
    rf.settings.frame_reuse_frames = std::clamp(in.reuse_frames, 1u, 3u);
    rf.exposure = in.exposure;
    rf.exposure_state = D3D12_RESOURCE_STATE_COMMON;
    rf.pre_exposure = in.pre_exposure;
    rf.exposure_scale = 1.0f;
    rf.auto_exposure = (in.flags & VNR_AUTO_EXPOSURE) != 0;
    rf.create_flags_known = true;

    nr::Controls controls{};
    controls.enabled = true;
    controls.apply_model = true;
    controls.intensity = 1.0f;

    const bool ran = g_session->run_renodx(g_device, in.list, in.output, D3D12_RESOURCE_STATE_COMMON, res, controls,
                                           in.output, D3D12_RESOURCE_STATE_COMMON, rf);
    if (ran) {
        g_why.clear();
        return VNR_RAN;
    }
    if (g_session->building()) {
        g_why.clear();
        return VNR_WAITING;
    }
    g_why = g_session->status();
    if (g_why.empty()) {
        const auto st = g_session->state();
        if (!st.reuse_note.empty()) g_why = st.reuse_note;
        else if (!st.status.empty()) g_why = st.status;
    }
    return VNR_FAILED;
}

}  // namespace

extern "C" {

uint32_t vnr_abi(void) { return VNR_ABI; }

uint32_t vnr_create(ID3D12Device* device) {
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    if (!device) return 1;
    if (g_device) return g_device == device ? 0 : 2;
    try {
        HMODULE self = nullptr;
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           reinterpret_cast<LPCWSTR>(&vnr_create), &self);
        nr::pe::set_module(self);
        nr::pe::log("[vodka] vodka_nr.dll (Linux/RADV native), ABI %u", VNR_ABI);
        if (!nr::pe::device_handles(device).valid()) {
            g_why = "vkd3d-proton Vulkan interop not present on this D3D12 device";
            return 3;
        }
        device->AddRef();
        g_device = device;
        g_session = std::make_unique<nr::pe::Session>(nr::pe::module_folder());
        g_session->set_keep_caller_state(true);
        g_feature = g_session->create_feature();
        return 0;
    } catch (const std::exception& e) {
        g_why = e.what();
        return 4;
    }
}

uint32_t vnr_record(const VnrFrame* frame, uint64_t* token) {
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    if (token) *token = 0;
    if (!g_device || !token || !frame || frame->size != sizeof(VnrFrame) || !frame->list || !frame->output ||
        !frame->depth || !frame->motion) {
        g_why = "a frame that is not whole";
        return VNR_FAILED;
    }
    uint32_t result = VNR_FAILED;
    try {
        result = record_vkd3d(*frame);
    } catch (const std::exception& e) {
        g_why = e.what();
    }
    *token = g_next_token++;
    return result;
}

void vnr_frame_done(uint64_t) {}

uint32_t vnr_release(void) {
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    g_why.clear();
    g_applied_net = -1;
    try {
        if (g_session) {
            if (!g_session->wait_idle()) return 1;
            if (g_feature) {
                g_session->release_feature(g_feature);
                g_feature = 0;
            }
            g_session.reset();
        }
        return 0;
    } catch (const std::exception& e) {
        g_why = e.what();
        return 1;
    }
}

void vnr_status(VnrStatus* out) {
    if (!out || out->size != sizeof(VnrStatus)) return;
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    *out = VnrStatus{};
    out->size = sizeof(VnrStatus);
    if (g_session) {
        const auto st = g_session->state();
        out->building = (g_session->building() || st.building) ? 1u : 0u;
        out->gpu_ms = g_session->gpu_ms();
        uint64_t held[nr::vram::kOwners][nr::vram::kKinds] = {};
        nr::vram::totals(held);
        for (const auto& owner : held) for (const uint64_t bytes : owner) out->vram_bytes += bytes;
        if (st.running && st.running_net >= 0) {
            copy_text(out->network, sizeof out->network, nr::network_label(st.running_net));
        }
        copy_text(out->why, sizeof out->why, g_why.empty() ? g_session->status() : g_why);
        return;
    }
    copy_text(out->why, sizeof out->why, g_why);
}

void vnr_set_look(const VnrLook* look) {
    if (!look || look->size != sizeof(VnrLook)) return;
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    g_look = *look;
    g_look.detail = std::clamp(g_look.detail, 0.0f, 2.0f);
    g_look.stabilize_ms = std::clamp(g_look.stabilize_ms, 0.0f, 250.0f);
    g_look.halo = std::clamp(g_look.halo, 0.0f, 1.0f);
    g_look.halo_bright = std::clamp(g_look.halo_bright, 0.0f, 1.0f);
    g_look_override = true;
    if (g_device) apply_preset_locked(g_look.preset);
}

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID process_ends) {
    if (reason == DLL_PROCESS_DETACH && process_ends) {
        nr::dlssnr::abandon_at_exit();
        if (g_session) g_session.release();
    }
    return TRUE;
}

}  // extern "C"
