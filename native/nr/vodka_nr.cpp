// The C ABI of vodka_nr.h over DLSSNR-AMD's D3D12 backend (nr_d3d12_passthrough_backend.hpp): what its .asi does
// around an evaluate, without OptiScaler, NGX, hooks or a menu.
#include <windows.h>
#include <d3d12.h>

#include "picture_copy.h"
#include "vodka_nr.h"

#include "nr_d3d12_passthrough.hpp"
#include "nr_d3d12_passthrough_backend.hpp"
#include "nr_d3d12_passthrough_net.hpp"
#include "nr_dlssnr_model.hpp"
#include "nr_gpu_completion.hpp"
#include "nr_pe_bridge.hpp"
#include "nr_pe_config.hpp"
#include "nr_pe_interop.hpp"
#include "nr_pe_log.hpp"
#include "nr_pe_session.hpp"
#include "nr_renodx.hpp"
#include "nr_vram_ledger.hpp"

#include <algorithm>
#include <atomic>
#include <cstring>
#include <exception>
#include <mutex>
#include <string>
#include <unordered_map>

namespace direct = nr::pe::d3d12_passthrough;

namespace nr::pe::d3d12_passthrough {
bool vodka_release();   // backend_release.cpp
}

namespace {

std::recursive_mutex g_lock;   // the caller records on several threads
ID3D12Device* g_device = nullptr;
bool g_vkd3d = false;
std::unique_ptr<nr::pe::Session> g_session;
nr::pe::RenoDXFile g_renodx_file;
nr::pe::RenoDXConfig g_renodx_cfg;
uint64_t g_feature = 0;
nr::gpu::Ticket g_current;     // the record in progress
std::unordered_map<uint64_t, nr::gpu::Ticket> g_tickets;
uint64_t g_next_token = 1;
std::string g_why;
bool g_look_override = false;
VnrLook g_look{};
std::atomic<int> g_selected_net{-1};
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
    g_selected_net.store(target, std::memory_order_relaxed);
    if (target == g_applied_net) return;
    const std::string ini = std::string(nr::pe::module_folder()) + "\\dlssnr-amd.ini";
    WritePrivateProfileStringA("Network", "Model", "CC_SMALL_FP8_OPTIMIZED", ini.c_str());
    WritePrivateProfileStringA("CC_SMALL_FP8_OPTIMIZED", "Layers", preset_to_layers_word(preset), ini.c_str());
    if (g_vkd3d && g_session) g_session->set_network(target);
    g_applied_net = target;
}

int vodka_frame_network() {
    const int selected = g_selected_net.load(std::memory_order_relaxed);
    if (selected >= 0) return selected;
    const std::string ini = std::string(nr::pe::module_folder()) + "\\dlssnr-amd.ini";
    const int model = nr::ini_network(ini);
    if (model == 2) {
        char buf[64] = {};
        GetPrivateProfileStringA("CC_SMALL_FP8_OPTIMIZED", "Layers", "performance", buf, sizeof(buf), ini.c_str());
        std::string layers(buf);
        for (char& c : layers) c = char(std::tolower(static_cast<unsigned char>(c)));
        if (layers.find("ultra") != std::string::npos) return nr::kSmallFp8OptimizedUltra;
        if (layers.find("quality") != std::string::npos) return nr::kSmallFp8Optimized;
        return nr::kSmallFp8OptimizedPerformance;
    }
    if (model == 0) return nr::kSilverAardwold;
    if (model == 3) return nr::kSilverAardwoldOptimized;
    if (model == 1) return nr::kSmallFp8;
    return nr::kSmallFp8OptimizedPerformance;
}

void apply_look_to_settings(nr::renodx::Settings& s) {
    if (!g_look_override) return;
    s.look_mode = true;
    s.look_detail = std::clamp(g_look.detail, 0.0f, 2.0f);
    const float stab = std::clamp(g_look.stabilize_ms, 0.0f, 250.0f);
    s.look_stabilize = stab >= 1.0f ? 2u : 0u;
    s.look_stabilize_ms = stab >= 1.0f ? std::clamp(stab, 10.0f, 250.0f) : 60.0f;
    s.look_stabilize_detail = stab >= 1.0f;
    s.look_halo = std::clamp(g_look.halo, 0.0f, 1.0f);
    s.look_halo_bright = std::clamp(g_look.halo_bright, 0.0f, 1.0f);
    s.noise_every_frame = (g_look.flags & VNR_LOOK_NOISE_DYNAMIC) != 0;
}

void copy_text(char* out, size_t size, const std::string& text) {
    const size_t n = std::min(size - 1, text.size());
    std::memcpy(out, text.data(), n);
    out[n] = 0;
}

// Every token up to this one is done with.
uint64_t done_up_to() {
    uint64_t done = g_next_token - 1;
    for (const auto& [token, ticket] : g_tickets) done = std::min(done, token - 1);
    return done;
}

struct Recording {
    Recording() { g_current = std::make_shared<nr::gpu::Recording>(); }
    ~Recording() { g_current.reset(); }
};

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
    apply_look_to_settings(rf.settings);
    rf.settings.nr_enabled = true;
    rf.settings.hook_point = 0;   // on the upscaler's output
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

uint32_t record(const VnrFrame& in) {
    if (g_vkd3d) return record_vkd3d(in);
    static const std::string kIni = std::string(nr::pe::module_folder()) + "\\dlssnr-amd.ini";
    g_renodx_file.poll(kIni, g_renodx_cfg);
    if (g_look_override) apply_preset_locked(g_look.preset);

    nr::renodx::Settings settings = g_renodx_cfg.values;
    apply_look_to_settings(settings);
    settings.nr_enabled = true;
    settings.hook_point = 0;   // on the upscaler's output
    settings.resolution_scale = std::clamp(in.scale, 0.5f, 1.0f);
    settings.frame_reuse = in.reuse_frames > 0;
    settings.frame_reuse_mode = 2;   // unidirectional, unsplit: all of it in this list, and no frame shown late
    settings.frame_reuse_frames = std::clamp(in.reuse_frames, 1u, 3u);

    ID3D12Resource* picture = in.output;
    if (settings.frame_reuse && nr::vodka::needs_copy(in.output))
        picture = nr::vodka::copy_in(g_device, in.list, in.output, g_next_token, done_up_to());

    int waiting = 0;
    nr::dlssnr::D3d12BackendFrame f{};
    f.device = g_device;
    f.cmd = in.list;
    f.color = f.output = picture;
    f.color_state = f.output_state = int(D3D12_RESOURCE_STATE_COMMON);
    f.width = in.width;
    f.height = in.height;
    f.intensity = f.local_tone = f.local_structure = 1.0f;
    f.skin_structure = -1.0f;
    f.noise_every_frame = settings.noise_every_frame ? 1 : 0;
    f.seed_fixed = settings.noise_every_frame ? 0 : 1;
    f.history_f16 = 1;
    f.style_grade = f.style_grade_accel = 1;
    f.motion = in.motion;
    f.motion_w = in.motion_w;
    f.motion_h = in.motion_h;
    f.motion_scale_x = in.motion_scale_x;
    f.motion_scale_y = in.motion_scale_y;
    f.depth = in.depth;
    f.depth_w = in.depth_w;
    f.depth_h = in.depth_h;
    f.depth_inverted = (in.flags & VNR_DEPTH_INVERTED) != 0;
    f.reset = (in.flags & VNR_RESET) != 0;
    f.feature = 1;
    f.history_strength = -1.0f;
    f.renodx_route = 1;
    f.renodx_settings = &settings;
    f.renodx_hdr_flag = (in.flags & VNR_HDR) != 0;
    f.renodx_after_upscale = 1;
    f.renodx_fast_motion = in.motion != nullptr;
    f.exposure = in.exposure;
    f.exposure_state = int(D3D12_RESOURCE_STATE_COMMON);
    f.pre_exposure = in.pre_exposure;
    f.exposure_scale = 1.0f;
    f.auto_exposure = (in.flags & VNR_AUTO_EXPOSURE) != 0;
    f.create_flags_known = 1;
    f.waiting = &waiting;
    // (taken, but the picture is as it was: a part could not be made, or frame reuse cannot run)
    if (direct::evaluate_backend(f)) {
        if (!direct::backend_produced()) return VNR_FAILED;
        if (picture != in.output) nr::vodka::copy_out(in.list, in.output);
        return VNR_RAN;
    }
    return waiting ? VNR_WAITING : VNR_FAILED;
}

}  // namespace

namespace nr::vodka {
nr::gpu::Ticket current_ticket() { return g_current; }
}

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
        nr::pe::set_module(self);   // dlssnr-amd\ is beside this DLL
        nr::pe::log("[vodka] vodka_nr.dll, ABI %u", VNR_ABI);
        nr::pe::configure_network(nr::pe::module_folder());
        g_vkd3d = nr::pe::device_handles(device).valid();
        if (g_vkd3d) {
            nr::pe::log("[vodka] vkd3d-proton Vulkan interop detected; using native Vulkan session");
            device->AddRef();
            g_device = device;
            g_session = std::make_unique<nr::pe::Session>(nr::pe::module_folder());
            g_session->set_keep_caller_state(true);
            g_feature = g_session->create_feature();
            return 0;
        }
        direct::start();
        if (!direct::enabled()) {
            g_why = "turned off in dlssnr-amd.ini ([D3D12Passthrough] Enabled = 0)";
            return 3;
        }
        direct::set_net_planner(
            [](uint32_t w, uint32_t h, int model, bool optimized, nr::D3d12NetPlan* out, std::string* why) {
                return nr::plan_d3d12_network(nr::pe::module_folder(), w, h, optimized, out, why, model, direct::arch());
            },
            &nr::d3d12_net_controls, &vodka_frame_network);
        device->AddRef();
        g_device = device;
        direct::on_device(device);   // its check of the card, on a thread of its own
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
    Recording recording;
    try {
        result = record(*frame);
        if (!g_vkd3d) {
            g_why.clear();
            if (result == VNR_FAILED) g_why = direct::backend_net_status().reuse_note;
            if (result != VNR_RAN && g_why.empty()) g_why = direct::status().backend;
        }
    } catch (const std::exception& e) {
        g_why = e.what();
    }
    // Whatever came of it: the backend books every frame it is given, one that waits too, and keeps what it retires
    // until all it booked are done.
    *token = g_next_token++;
    g_tickets.emplace(*token, g_current);
    return result;
}

void vnr_frame_done(uint64_t token) {
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    const auto it = g_tickets.find(token);
    if (it == g_tickets.end()) return;
    it->second->submitted([] { return true; });
    it->second->seal();
    g_tickets.erase(it);
    nr::vodka::sweep_copies(done_up_to());
}

uint32_t vnr_release(void) {
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    g_why.clear();
    if (g_vkd3d) {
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
    try {
        nr::vodka::drop_copy();
        const bool copies = nr::vodka::sweep_copies(done_up_to());
        return direct::vodka_release() && copies ? 0 : 1;
    } catch (const std::exception& e) {
        g_why = e.what();
        return 1;   // what it still holds is not known: asked again
    }
}

void vnr_status(VnrStatus* out) {
    if (!out || out->size != sizeof(VnrStatus)) return;
    std::lock_guard<std::recursive_mutex> guard(g_lock);
    *out = VnrStatus{};
    out->size = sizeof(VnrStatus);
    if (g_vkd3d && g_session) {
        const auto st = g_session->state();
        out->building = (g_session->building() || st.building) ? 1u : 0u;
        out->gpu_ms = g_session->gpu_ms();
        uint64_t held[nr::vram::kOwners][nr::vram::kKinds] = {};
        nr::vram::totals(held);
        for (const auto& owner : held) for (const uint64_t bytes : owner) out->vram_bytes += bytes;
        if (st.running && st.running_net >= 0) {
            copy_text(out->network, sizeof out->network, nr::network_codename(st.running_net));
        }
        copy_text(out->why, sizeof out->why, g_why.empty() ? g_session->status() : g_why);
        return;
    }
    const direct::PassthroughNetStatus net = direct::backend_net_status();
    const direct::Canary canary = direct::canary();
    out->building = (net.building || canary == direct::Canary::kRunning) ? 1u : 0u;
    out->gpu_ms = net.gpu_ms;
    uint64_t held[nr::vram::kOwners][nr::vram::kKinds] = {};
    nr::vram::totals(held);
    for (const auto& owner : held) for (const uint64_t bytes : owner) out->vram_bytes += bytes;
    out->vram_bytes += nr::vodka::copy_bytes();
    const direct::Status st = direct::status();
    copy_text(out->network, sizeof out->network, st.network);
    if (canary == direct::Canary::kFail && g_why.empty()) {
        copy_text(out->why, sizeof out->why, st.canary);
    } else {
        copy_text(out->why, sizeof out->why, g_why);
    }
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
    if (g_device) {
        apply_preset_locked(g_look.preset);
    } else {
        g_selected_net.store(preset_to_network(g_look.preset), std::memory_order_relaxed);
    }
}

// The process ends with the library in it: what it holds is left as it is. AMD's driver stops a process that destroys
// the network's pipelines then (0xC0000409), which the destructors run after this would do.
BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID process_ends) {
    if (reason == DLL_PROCESS_DETACH && process_ends) {
        nr::dlssnr::abandon_at_exit();
        nr::pe::bridge::Device::abandon_at_exit();
        direct::abandon_at_exit();
    }
    return TRUE;
}

}  // extern "C"
