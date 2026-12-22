// SPDX-License-Identifier: GPL-3.0-or-later
// Native Windows 10/11 companion daemon for Insane Spotify Radio.
// Uses:
// - Windows SMTC (GlobalSystemMediaTransportControls) for live track title,
//   artist, playback state, album cover thumbnail, and Play/Pause/Next/Prev.
// - Windows Imaging Component (WIC) to decode spotify.png & album covers into
//   256x256 premultiplied RGBA8 in shared memory (`shm_protocol.h`).
// - Windows Core Audio (WASAPI IAudioSessionManager2 + ISimpleAudioVolume +
//   IChannelAudioVolume) for 3D stereo panning, distance attenuation, dialogue
//   ducking, GTA VI radio volume scaling, and instant mute/restore.

#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <windows.h>
#include <objbase.h>
#include <mmdeviceapi.h>
#include <audiopolicy.h>
#include <wincodec.h>
#include <roapi.h>
#include <winstring.h>
#include <robuffer.h>
#include <windows.media.control.h>
#include <windows.storage.streams.h>

#include "shm_protocol.h"
#include "SpatialMix.h"

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwctype>
#include <iostream>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

namespace {

using ABI::Windows::Foundation::AsyncStatus;
using ABI::Windows::Foundation::IAsyncOperation;
using ABI::Windows::Foundation::IAsyncOperationCompletedHandler;
using ABI::Windows::Foundation::IAsyncOperationWithProgress;
using ABI::Windows::Foundation::IAsyncOperationWithProgressCompletedHandler;
using ABI::Windows::Foundation::Collections::IVectorView;
using ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSession;
using ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties;
using ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;
using ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus_Paused;
using ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus_Playing;
using ABI::Windows::Media::Control::IGlobalSystemMediaTransportControlsSession;
using ABI::Windows::Media::Control::IGlobalSystemMediaTransportControlsSessionManager;
using ABI::Windows::Media::Control::IGlobalSystemMediaTransportControlsSessionManagerStatics;
using ABI::Windows::Media::Control::IGlobalSystemMediaTransportControlsSessionMediaProperties;
using ABI::Windows::Media::Control::IGlobalSystemMediaTransportControlsSessionPlaybackInfo;
using ABI::Windows::Storage::Streams::Buffer;
using ABI::Windows::Storage::Streams::IBuffer;
using ABI::Windows::Storage::Streams::IBufferFactory;
using ABI::Windows::Storage::Streams::IInputStream;
using ABI::Windows::Storage::Streams::InputStreamOptions_None;
using ABI::Windows::Storage::Streams::IRandomAccessStreamReference;
using ABI::Windows::Storage::Streams::IRandomAccessStreamWithContentType;

std::atomic<bool> g_stop{false};

BOOL WINAPI console_ctrl_handler(DWORD) {
    g_stop.store(true, std::memory_order_relaxed);
    return TRUE;
}

template <typename T>
class ComPtr {
public:
    ComPtr() = default;
    ~ComPtr() { reset(); }
    ComPtr(const ComPtr &o) : p_(o.p_) { if (p_) p_->AddRef(); }
    ComPtr(ComPtr &&o) noexcept : p_(o.p_) { o.p_ = nullptr; }
    ComPtr &operator=(const ComPtr &o) {
        if (this != &o) {
            reset();
            p_ = o.p_;
            if (p_) p_->AddRef();
        }
        return *this;
    }
    ComPtr &operator=(ComPtr &&o) noexcept {
        if (this != &o) {
            reset();
            p_ = o.p_;
            o.p_ = nullptr;
        }
        return *this;
    }
    void reset(T *p = nullptr) {
        if (p_) p_->Release();
        p_ = p;
    }
    T *get() const { return p_; }
    T *operator->() const { return p_; }
    T **put() { reset(); return &p_; }
    void **put_void() { reset(); return reinterpret_cast<void **>(&p_); }
    explicit operator bool() const { return p_ != nullptr; }

private:
    T *p_{nullptr};
};

uint64_t monotonic_ns() noexcept {
    static const auto start = std::chrono::steady_clock::now();
    return static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::steady_clock::now() - start)
            .count());
}

std::string wide_to_utf8(const wchar_t *ws, int wlen = -1) {
    if (!ws || wlen == 0) return {};
    int needed = WideCharToMultiByte(CP_UTF8, 0, ws, wlen, nullptr, 0, nullptr, nullptr);
    if (needed <= 0) return {};
    std::string out(static_cast<size_t>(needed), '\0');
    WideCharToMultiByte(CP_UTF8, 0, ws, wlen, out.data(), needed, nullptr, nullptr);
    if (wlen < 0 && !out.empty() && out.back() == '\0') out.pop_back();
    return out;
}

std::string hstring_to_utf8(HSTRING hs) {
    if (!hs) return {};
    UINT32 len = 0;
    const wchar_t *raw = WindowsGetStringRawBuffer(hs, &len);
    if (!raw || len == 0) return {};
    return wide_to_utf8(raw, static_cast<int>(len));
}

void copy_utf8_cstr(char *dst, size_t dst_size, const std::string &src) {
    if (!dst || dst_size == 0) return;
    size_t n = std::min(dst_size - 1, src.size());
    if (n < src.size()) {
        while (n > 0 && (static_cast<unsigned char>(src[n]) & 0xC0) == 0x80) --n;
    }
    if (n > 0) std::memcpy(dst, src.data(), n);
    dst[n] = '\0';
}

bool contains_icase(const std::wstring &haystack, const wchar_t *needle) {
    std::wstring h = haystack;
    std::wstring n = needle;
    for (auto &c : h) c = static_cast<wchar_t>(std::towlower(c));
    for (auto &c : n) c = static_cast<wchar_t>(std::towlower(c));
    return h.find(n) != std::wstring::npos;
}

bool ends_with_icase(const std::wstring &s, const wchar_t *suffix) {
    std::wstring suf(suffix);
    if (s.size() < suf.size()) return false;
    const size_t off = s.size() - suf.size();
    for (size_t i = 0; i < suf.size(); ++i) {
        if (std::towlower(s[off + i]) != std::towlower(suf[i])) return false;
    }
    return true;
}

// ---------------------------------------------------------------------------
// WinRT Async Wait Helpers (bounded timeout so SMTC never hangs shutdown)
// ---------------------------------------------------------------------------

template <typename TResult>
class OpWaiter final : public IAsyncOperationCompletedHandler<TResult> {
public:
    OpWaiter() : event_(CreateEventW(nullptr, TRUE, FALSE, nullptr)) {}
    ~OpWaiter() { if (event_) CloseHandle(event_); }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IAsyncOperationCompletedHandler<TResult>)) {
            *ppv = static_cast<IAsyncOperationCompletedHandler<TResult> *>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ++refs_; }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG r = --refs_;
        if (r == 0) delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE Invoke(IAsyncOperation<TResult> *, AsyncStatus s) override {
        status_.store(s, std::memory_order_release);
        if (event_) SetEvent(event_);
        return S_OK;
    }

    bool wait(DWORD ms) const {
        return event_ && WaitForSingleObject(event_, ms) == WAIT_OBJECT_0 &&
               status_.load(std::memory_order_acquire) == AsyncStatus::Completed;
    }

private:
    std::atomic<ULONG> refs_{1};
    HANDLE event_{nullptr};
    std::atomic<AsyncStatus> status_{AsyncStatus::Started};
};

template <typename TResult, typename TProgress>
class OpProgWaiter final : public IAsyncOperationWithProgressCompletedHandler<TResult, TProgress> {
public:
    OpProgWaiter() : event_(CreateEventW(nullptr, TRUE, FALSE, nullptr)) {}
    ~OpProgWaiter() { if (event_) CloseHandle(event_); }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) ||
            riid == __uuidof(IAsyncOperationWithProgressCompletedHandler<TResult, TProgress>)) {
            *ppv = static_cast<IAsyncOperationWithProgressCompletedHandler<TResult, TProgress> *>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ++refs_; }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG r = --refs_;
        if (r == 0) delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE Invoke(IAsyncOperationWithProgress<TResult, TProgress> *, AsyncStatus s) override {
        status_.store(s, std::memory_order_release);
        if (event_) SetEvent(event_);
        return S_OK;
    }

    bool wait(DWORD ms) const {
        return event_ && WaitForSingleObject(event_, ms) == WAIT_OBJECT_0 &&
               status_.load(std::memory_order_acquire) == AsyncStatus::Completed;
    }

private:
    std::atomic<ULONG> refs_{1};
    HANDLE event_{nullptr};
    std::atomic<AsyncStatus> status_{AsyncStatus::Started};
};

template <typename TResult, typename TOut>
bool await_op(IAsyncOperation<TResult> *op, TOut *out, DWORD timeout_ms = 600) {
    if (!op) return false;
    auto *waiter = new OpWaiter<TResult>();
    HRESULT hr = op->put_Completed(waiter);
    bool ok = SUCCEEDED(hr) && waiter->wait(timeout_ms) && SUCCEEDED(op->GetResults(out));
    waiter->Release();
    return ok;
}

template <typename TResult, typename TProgress, typename TOut>
bool await_op_prog(IAsyncOperationWithProgress<TResult, TProgress> *op, TOut *out, DWORD timeout_ms = 800) {
    if (!op) return false;
    auto *waiter = new OpProgWaiter<TResult, TProgress>();
    HRESULT hr = op->put_Completed(waiter);
    bool ok = SUCCEEDED(hr) && waiter->wait(timeout_ms) && SUCCEEDED(op->GetResults(out));
    waiter->Release();
    return ok;
}

// ---------------------------------------------------------------------------
// WIC Image Decoder -> 256x256 Premultiplied RGBA8
// ---------------------------------------------------------------------------

class WicDecoder {
public:
    WicDecoder() {
        if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
                                    IID_PPV_ARGS(factory_.put())))) {
            CoCreateInstance(CLSID_WICImagingFactory1, nullptr, CLSCTX_INPROC_SERVER,
                             IID_PPV_ARGS(factory_.put()));
        }
    }

    bool decode_file(const std::wstring &path, uint8_t *dst_rgba) {
        if (!factory_ || path.empty()) return false;
        ComPtr<IWICBitmapDecoder> decoder;
        if (FAILED(factory_->CreateDecoderFromFilename(
                path.c_str(), nullptr, GENERIC_READ, WICDecodeMetadataCacheOnDemand, decoder.put()))) {
            return false;
        }
        return decode_frame(decoder.get(), dst_rgba);
    }

    bool decode_memory(const uint8_t *bytes, size_t len, uint8_t *dst_rgba) {
        if (!factory_ || !bytes || len == 0 || len > 8 * 1024 * 1024) return false;
        ComPtr<IWICStream> stream;
        if (FAILED(factory_->CreateStream(stream.put()))) return false;
        if (FAILED(stream->InitializeFromMemory(const_cast<BYTE *>(bytes), static_cast<DWORD>(len)))) {
            return false;
        }
        ComPtr<IWICBitmapDecoder> decoder;
        if (FAILED(factory_->CreateDecoderFromStream(
                stream.get(), nullptr, WICDecodeMetadataCacheOnDemand, decoder.put()))) {
            return false;
        }
        return decode_frame(decoder.get(), dst_rgba);
    }

private:
    bool decode_frame(IWICBitmapDecoder *decoder, uint8_t *dst_rgba) {
        ComPtr<IWICBitmapFrameDecode> frame;
        if (FAILED(decoder->GetFrame(0, frame.put()))) return false;

        ComPtr<IWICBitmapScaler> scaler;
        if (FAILED(factory_->CreateBitmapScaler(scaler.put()))) return false;
        if (FAILED(scaler->Initialize(frame.get(), INSANE_SR_ART_DIM, INSANE_SR_ART_DIM,
                                      WICBitmapInterpolationModeFant))) {
            return false;
        }

        ComPtr<IWICFormatConverter> converter;
        if (FAILED(factory_->CreateFormatConverter(converter.put()))) return false;
        if (FAILED(converter->Initialize(scaler.get(), GUID_WICPixelFormat32bppBGRA,
                                         WICBitmapDitherTypeNone, nullptr, 0.0,
                                         WICBitmapPaletteTypeCustom))) {
            return false;
        }

        std::vector<uint8_t> bgra(INSANE_SR_ART_BYTES);
        if (FAILED(converter->CopyPixels(nullptr, INSANE_SR_ART_DIM * 4,
                                         static_cast<UINT>(bgra.size()), bgra.data()))) {
            return false;
        }
        // Convert straight BGRA8 -> premultiplied sRGB RGBA8 (matches larp-gpu overlay).
        constexpr size_t pixels = static_cast<size_t>(INSANE_SR_ART_DIM) * INSANE_SR_ART_DIM;
        for (size_t i = 0; i < pixels; ++i) {
            const uint8_t b = bgra[i * 4 + 0];
            const uint8_t g = bgra[i * 4 + 1];
            const uint8_t r = bgra[i * 4 + 2];
            const uint8_t a = bgra[i * 4 + 3];
            dst_rgba[i * 4 + 0] = static_cast<uint8_t>((static_cast<unsigned>(r) * a + 127u) / 255u);
            dst_rgba[i * 4 + 1] = static_cast<uint8_t>((static_cast<unsigned>(g) * a + 127u) / 255u);
            dst_rgba[i * 4 + 2] = static_cast<uint8_t>((static_cast<unsigned>(b) * a + 127u) / 255u);
            dst_rgba[i * 4 + 3] = a;
        }
        return true;
    }

    ComPtr<IWICImagingFactory> factory_;
};

// ---------------------------------------------------------------------------
// Windows SMTC Spotify Media Controller
// ---------------------------------------------------------------------------

struct TrackInfo {
    std::string title;
    std::string artist;
    std::string key;
    bool playing{false};
    bool found{false};
    std::vector<uint8_t> thumbnail_bytes;
};

class SmtcClient {
public:
    bool ensure_manager() {
        if (manager_) return true;
        HSTRING_HEADER hdr{};
        HSTRING class_id = nullptr;
        const wchar_t *name = RuntimeClass_Windows_Media_Control_GlobalSystemMediaTransportControlsSessionManager;
        if (FAILED(WindowsCreateStringReference(name, static_cast<UINT32>(wcslen(name)), &hdr, &class_id))) {
            return false;
        }
        ComPtr<IGlobalSystemMediaTransportControlsSessionManagerStatics> statics;
        if (FAILED(RoGetActivationFactory(class_id, IID_PPV_ARGS(statics.put())))) {
            return false;
        }
        ComPtr<IAsyncOperation<ABI::Windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager *>> op;
        if (FAILED(statics->RequestAsync(op.put()))) return false;
        return await_op(op.get(), manager_.put(), 1000);
    }

    ComPtr<IGlobalSystemMediaTransportControlsSession> find_spotify() {
        if (!ensure_manager()) return {};
        ComPtr<IVectorView<GlobalSystemMediaTransportControlsSession *>> sessions;
        if (FAILED(manager_->GetSessions(sessions.put())) || !sessions) return {};
        UINT32 count = 0;
        if (FAILED(sessions->get_Size(&count))) return {};
        for (UINT32 i = 0; i < count; ++i) {
            ComPtr<IGlobalSystemMediaTransportControlsSession> s;
            if (FAILED(sessions->GetAt(i, s.put())) || !s) continue;
            HSTRING app_id = nullptr;
            if (SUCCEEDED(s->get_SourceAppUserModelId(&app_id)) && app_id) {
                UINT32 len = 0;
                const wchar_t *raw = WindowsGetStringRawBuffer(app_id, &len);
                std::wstring id(raw ? raw : L"", len);
                WindowsDeleteString(app_id);
                if (contains_icase(id, L"spotify")) {
                    return s;
                }
            }
        }
        return {};
    }

    TrackInfo poll(const std::string &last_thumb_key) {
        TrackInfo out;
        auto session = find_spotify();
        if (!session) return out;
        out.found = true;

        ComPtr<IGlobalSystemMediaTransportControlsSessionPlaybackInfo> pinfo;
        if (SUCCEEDED(session->GetPlaybackInfo(pinfo.put())) && pinfo) {
            GlobalSystemMediaTransportControlsSessionPlaybackStatus st{};
            if (SUCCEEDED(pinfo->get_PlaybackStatus(&st))) {
                out.playing = (st == GlobalSystemMediaTransportControlsSessionPlaybackStatus_Playing);
            }
        }

        ComPtr<IAsyncOperation<GlobalSystemMediaTransportControlsSessionMediaProperties *>> props_op;
        if (SUCCEEDED(session->TryGetMediaPropertiesAsync(props_op.put())) && props_op) {
            ComPtr<IGlobalSystemMediaTransportControlsSessionMediaProperties> props;
            if (await_op(props_op.get(), props.put(), 500) && props) {
                HSTRING htitle = nullptr, hartist = nullptr;
                if (SUCCEEDED(props->get_Title(&htitle)) && htitle) {
                    out.title = hstring_to_utf8(htitle);
                    WindowsDeleteString(htitle);
                }
                if (SUCCEEDED(props->get_Artist(&hartist)) && hartist) {
                    out.artist = hstring_to_utf8(hartist);
                    WindowsDeleteString(hartist);
                }
                out.key = out.title + "\n" + out.artist;
                if (out.key != last_thumb_key && (!out.title.empty() || !out.artist.empty())) {
                    ComPtr<IRandomAccessStreamReference> thumb_ref;
                    if (SUCCEEDED(props->get_Thumbnail(thumb_ref.put())) && thumb_ref) {
                        read_thumbnail(thumb_ref.get(), out.thumbnail_bytes);
                    }
                }
            }
        }
        return out;
    }

    bool send_command(const char *method) {
        auto session = find_spotify();
        if (!session) return false;
        ComPtr<IAsyncOperation<bool>> op;
        HRESULT hr = E_FAIL;
        if (std::strcmp(method, "Next") == 0) hr = session->TrySkipNextAsync(op.put());
        else if (std::strcmp(method, "Previous") == 0) hr = session->TrySkipPreviousAsync(op.put());
        else if (std::strcmp(method, "Play") == 0) hr = session->TryPlayAsync(op.put());
        else if (std::strcmp(method, "Pause") == 0) hr = session->TryPauseAsync(op.put());
        if (FAILED(hr) || !op) return false;
        boolean res = 0;
        return await_op(op.get(), &res, 500) && res != 0;
    }

private:
    static void read_thumbnail(IRandomAccessStreamReference *ref, std::vector<uint8_t> &out) {
        ComPtr<IAsyncOperation<ABI::Windows::Storage::Streams::IRandomAccessStreamWithContentType *>> open_op;
        if (FAILED(ref->OpenReadAsync(open_op.put())) || !open_op) return;
        ComPtr<IRandomAccessStreamWithContentType> stream;
        if (!await_op(open_op.get(), stream.put(), 600) || !stream) return;

        ComPtr<ABI::Windows::Storage::Streams::IRandomAccessStream> ras;
        if (FAILED(stream->QueryInterface(IID_PPV_ARGS(ras.put()))) || !ras) return;
        UINT64 size = 0;
        if (FAILED(ras->get_Size(&size)) || size == 0 || size > 4 * 1024 * 1024) return;

        ComPtr<IInputStream> input;
        if (FAILED(stream->QueryInterface(IID_PPV_ARGS(input.put()))) || !input) return;

        HSTRING_HEADER hdr{};
        HSTRING buf_class = nullptr;
        const wchar_t *bname = RuntimeClass_Windows_Storage_Streams_Buffer;
        if (FAILED(WindowsCreateStringReference(bname, static_cast<UINT32>(wcslen(bname)), &hdr, &buf_class))) {
            return;
        }
        ComPtr<IBufferFactory> factory;
        if (FAILED(RoGetActivationFactory(buf_class, IID_PPV_ARGS(factory.put()))) || !factory) return;
        ComPtr<IBuffer> buf;
        if (FAILED(factory->Create(static_cast<UINT32>(size), buf.put())) || !buf) return;

        ComPtr<IAsyncOperationWithProgress<IBuffer *, UINT32>> read_op;
        if (FAILED(input->ReadAsync(buf.get(), static_cast<UINT32>(size), InputStreamOptions_None, read_op.put()))) {
            return;
        }
        ComPtr<IBuffer> filled;
        if (!await_op_prog(read_op.get(), filled.put(), 800) || !filled) return;

        UINT32 got = 0;
        if (FAILED(filled->get_Length(&got)) || got == 0) return;
        ComPtr<Windows::Storage::Streams::IBufferByteAccess> access;
        if (FAILED(filled->QueryInterface(IID_PPV_ARGS(access.put()))) || !access) return;
        byte *raw = nullptr;
        if (FAILED(access->Buffer(&raw)) || !raw) return;
        out.assign(raw, raw + got);
    }

    ComPtr<IGlobalSystemMediaTransportControlsSessionManager> manager_;
};

// ---------------------------------------------------------------------------
// Playback Policy (mirrors PengVIn `controller.h`)
// ---------------------------------------------------------------------------

class WinPlaybackPolicy {
public:
    void reset() {
        owned_ = false;
        auto_tried_ = false;
        track_.clear();
        pending_.clear();
        deadline_ = 0;
    }
    void user_action() {
        owned_ = false;
        pending_.clear();
    }
    bool pending() const { return !pending_.empty(); }

    void sent(const std::string &method, uint64_t now, const TrackInfo &t) {
        pending_ = method;
        pending_track_ = t.key;
        deadline_ = now + 1000000000ULL;
    }

    void observe(const TrackInfo &t, uint64_t now) {
        if (pending_.empty()) return;
        if (now > deadline_ || t.key != pending_track_) {
            pending_.clear();
            owned_ = false;
            return;
        }
        if ((pending_ == "Pause" && !t.playing) || (pending_ == "Play" && t.playing)) {
            if (pending_ == "Pause") {
                owned_ = true;
                track_ = t.key;
            } else {
                owned_ = false;
            }
            pending_.clear();
        }
    }

    std::string update(const sr_state &state, uint64_t now, const TrackInfo &t, bool fresh_state) {
        if (owned_ && (t.playing || t.key != track_)) owned_ = false;
        if (!fresh_state || !pending_.empty()) return {};
        const uint32_t f = state.flags;
        if (!(f & SR_SELECTED)) {
            auto_tried_ = false;
            if (t.playing) return "Pause";
            return {};
        }
        const bool blocked = (f & SR_PAUSED) || !(f & SR_POWERED);
        if (blocked && !(f & (SR_PAUSED | SR_INTERIOR))) auto_tried_ = false;
        if (blocked && t.playing) return "Pause";
        if (!blocked) {
            const bool start = !auto_tried_;
            auto_tried_ = true;
            if (!t.playing && (owned_ || start)) return "Play";
        }
        return {};
    }

private:
    bool owned_{false};
    bool auto_tried_{false};
    std::string track_, pending_, pending_track_;
    uint64_t deadline_{0};
};

// ---------------------------------------------------------------------------
// WASAPI Per-Session 3D Spatial Volume & Mute Controller for Spotify.exe
// ---------------------------------------------------------------------------

bool is_spotify_pid(DWORD pid) {
    if (pid == 0) return false;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!h) return false;
    wchar_t path[MAX_PATH * 2]{};
    DWORD len = static_cast<DWORD>(std::size(path));
    bool match = false;
    if (QueryFullProcessImageNameW(h, 0, path, &len) && len > 0) {
        match = ends_with_icase(std::wstring(path, len), L"\\spotify.exe");
    }
    CloseHandle(h);
    return match;
}

class WasapiSpotifyAudio {
public:
    WasapiSpotifyAudio() {
        CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL,
                         IID_PPV_ARGS(enumerator_.put()));
    }

    ~WasapiSpotifyAudio() {
        restore_all();
    }

    uint32_t apply(bool hard_mute, float target_left, float target_right, uint64_t now_ns) {
        if (now_ns >= next_scan_ns_) {
            next_scan_ns_ = now_ns + 1000000000ULL;
            refresh_sessions();
        }
        if (sessions_.empty()) return 0;

        // Smooth exponential ramp (~25 ms time constant at 100 Hz) to avoid clicks.
        if (hard_mute) {
            cur_left_ = 0.0f;
            cur_right_ = 0.0f;
        } else {
            constexpr float alpha = 0.35f;
            cur_left_ += (target_left - cur_left_) * alpha;
            cur_right_ += (target_right - cur_right_) * alpha;
        }

        const float l = std::clamp(cur_left_, 0.0f, 1.0f);
        const float r = std::clamp(cur_right_, 0.0f, 1.0f);
        const BOOL mute = (hard_mute || (l <= 0.0005f && r <= 0.0005f)) ? TRUE : FALSE;

        uint32_t active = 0;
        for (auto it = sessions_.begin(); it != sessions_.end();) {
            auto &s = it->second;
            HRESULT hr = s.simple->SetMute(mute, nullptr);
            if (FAILED(hr)) {
                it = sessions_.erase(it);
                continue;
            }
            if (!mute) {
                s.simple->SetMasterVolume(1.0f, nullptr);
                if (s.channel) {
                    UINT32 ch = 0;
                    if (SUCCEEDED(s.channel->GetChannelCount(&ch)) && ch >= 2) {
                        s.channel->SetChannelVolume(0, l, nullptr);
                        s.channel->SetChannelVolume(1, r, nullptr);
                        const float mono = 0.5f * (l + r);
                        for (UINT32 c = 2; c < ch; ++c) {
                            s.channel->SetChannelVolume(c, mono, nullptr);
                        }
                    } else {
                        s.simple->SetMasterVolume(std::max(l, r), nullptr);
                    }
                } else {
                    s.simple->SetMasterVolume(std::max(l, r), nullptr);
                }
            }
            ++active;
            ++it;
        }
        return active;
    }

    void restore_all() {
        for (auto &[pid, s] : sessions_) {
            if (s.channel && !s.orig_channels.empty()) {
                UINT32 ch = 0;
                if (SUCCEEDED(s.channel->GetChannelCount(&ch))) {
                    const UINT32 n = std::min<UINT32>(ch, static_cast<UINT32>(s.orig_channels.size()));
                    for (UINT32 i = 0; i < n; ++i) {
                        s.channel->SetChannelVolume(i, s.orig_channels[i], nullptr);
                    }
                }
            }
            if (s.simple) {
                s.simple->SetMasterVolume(s.orig_master, nullptr);
                s.simple->SetMute(s.orig_mute, nullptr);
            }
        }
        sessions_.clear();
    }

private:
    struct SavedSession {
        ComPtr<ISimpleAudioVolume> simple;
        ComPtr<IChannelAudioVolume> channel;
        float orig_master{1.0f};
        BOOL orig_mute{FALSE};
        std::vector<float> orig_channels;
    };

    void refresh_sessions() {
        if (!enumerator_) return;
        ComPtr<IMMDevice> dev;
        if (FAILED(enumerator_->GetDefaultAudioEndpoint(eRender, eMultimedia, dev.put())) || !dev) {
            return;
        }
        // Detect default output device switch and restore previous device's sessions.
        LPWSTR dev_id_raw = nullptr;
        std::wstring dev_id;
        if (SUCCEEDED(dev->GetId(&dev_id_raw)) && dev_id_raw) {
            dev_id = dev_id_raw;
            CoTaskMemFree(dev_id_raw);
        }
        if (!dev_id.empty() && dev_id != active_device_id_) {
            restore_all();
            active_device_id_ = dev_id;
        }

        ComPtr<IAudioSessionManager2> mgr;
        if (FAILED(dev->Activate(__uuidof(IAudioSessionManager2), CLSCTX_ALL, nullptr, mgr.put_void())) || !mgr) {
            return;
        }
        ComPtr<IAudioSessionEnumerator> en;
        if (FAILED(mgr->GetSessionEnumerator(en.put())) || !en) return;
        int count = 0;
        if (FAILED(en->GetCount(&count))) return;

        for (int i = 0; i < count; ++i) {
            ComPtr<IAudioSessionControl> ctrl;
            if (FAILED(en->GetSession(i, ctrl.put())) || !ctrl) continue;
            ComPtr<IAudioSessionControl2> ctrl2;
            if (FAILED(ctrl->QueryInterface(IID_PPV_ARGS(ctrl2.put()))) || !ctrl2) continue;
            DWORD pid = 0;
            if (FAILED(ctrl2->GetProcessId(&pid)) || !is_spotify_pid(pid)) continue;
            if (sessions_.find(pid) != sessions_.end()) continue;

            SavedSession s;
            if (FAILED(ctrl->QueryInterface(IID_PPV_ARGS(s.simple.put()))) || !s.simple) continue;
            ctrl->QueryInterface(IID_PPV_ARGS(s.channel.put()));
            s.simple->GetMasterVolume(&s.orig_master);
            s.simple->GetMute(&s.orig_mute);
            if (s.channel) {
                UINT32 ch = 0;
                if (SUCCEEDED(s.channel->GetChannelCount(&ch)) && ch > 0 && ch <= 16) {
                    s.orig_channels.resize(ch, 1.0f);
                    for (UINT32 c = 0; c < ch; ++c) {
                        s.channel->GetChannelVolume(c, &s.orig_channels[c]);
                    }
                }
            }
            sessions_.emplace(pid, std::move(s));
        }
    }

    ComPtr<IMMDeviceEnumerator> enumerator_;
    std::wstring active_device_id_;
    std::unordered_map<DWORD, SavedSession> sessions_;
    uint64_t next_scan_ns_{0};
    float cur_left_{0.0f};
    float cur_right_{0.0f};
};

// ---------------------------------------------------------------------------
// SHM Seqlock Helpers (exact ABI parity with Linux daemon & vodka.exe)
// ---------------------------------------------------------------------------

uint32_t load_u32(const uint32_t *p) noexcept {
    uint32_t v = *reinterpret_cast<const volatile uint32_t *>(p);
    MemoryBarrier();
    return v;
}

void store_u32(uint32_t *p, uint32_t v) noexcept {
    MemoryBarrier();
    *reinterpret_cast<volatile uint32_t *>(p) = v;
    MemoryBarrier();
}

uint64_t load_u64(const uint64_t *p) noexcept {
    uint64_t v = *reinterpret_cast<const volatile uint64_t *>(p);
    MemoryBarrier();
    return v;
}

bool read_state_seqlock(const insane_sr_shm *shm, sr_state &out, uint32_t &last_seq) noexcept {
    for (int tries = 0; tries < 4; ++tries) {
        const uint32_t s1 = load_u32(&shm->state_seq);
        if ((s1 & 1u) != 0 || s1 == last_seq) return false;
        sr_state copy{};
        std::memcpy(&copy, &shm->state, sizeof(copy));
        MemoryBarrier();
        const uint32_t s2 = load_u32(&shm->state_seq);
        if (s1 == s2) {
            out = copy;
            last_seq = s1;
            return true;
        }
    }
    return false;
}

void write_info_seqlock(insane_sr_shm *shm, const sr_info &info) noexcept {
    const uint32_t seq = shm->info_seq;
    store_u32(&shm->info_seq, seq + 1);
    std::memcpy(&shm->info, &info, sizeof(info));
    store_u32(&shm->info_seq, seq + 2);
}

void write_art_seqlock(insane_sr_shm *shm, uint64_t revision, bool valid, const uint8_t *rgba) noexcept {
    const uint32_t seq = shm->art_seq;
    store_u32(&shm->art_seq, seq + 1);
    shm->art_revision = revision;
    shm->art_valid = valid ? 1u : 0u;
    shm->art_width = valid ? INSANE_SR_ART_DIM : 0u;
    shm->art_height = valid ? INSANE_SR_ART_DIM : 0u;
    if (valid && rgba) {
        std::memcpy(shm->art_rgba, rgba, INSANE_SR_ART_BYTES);
    }
    store_u32(&shm->art_seq, seq + 2);
}

int run_selftest(const std::wstring &logo_path) {
    static_assert(sizeof(sr_state) == 80, "sr_state ABI size mismatch");
    static_assert(sizeof(sr_info) == 1336, "sr_info ABI size mismatch");
    static_assert(sizeof(insane_sr_shm) == 525920, "insane_sr_shm ABI size mismatch");
    static_assert(offsetof(insane_sr_shm, state) == 40, "off_state mismatch");
    static_assert(offsetof(insane_sr_shm, cmd_write) == 120, "off_cmd_write mismatch");
    static_assert(offsetof(insane_sr_shm, info) == 264, "off_info mismatch");
    static_assert(offsetof(insane_sr_shm, logo_rgba) == 1608, "off_logo mismatch");
    static_assert(offsetof(insane_sr_shm, art_rgba) == 263776, "off_art mismatch");

    WicDecoder wic;
    std::vector<uint8_t> rgba(INSANE_SR_ART_BYTES);
    if (!wic.decode_file(logo_path, rgba.data())) {
        std::cerr << "selftest: WIC failed to decode logo\n";
        return 1;
    }
    size_t opaque = 0;
    for (size_t i = 0; i < INSANE_SR_ART_DIM * INSANE_SR_ART_DIM; ++i) {
        if (rgba[i * 4 + 3] > 200) ++opaque;
    }
    if (opaque < 1000) {
        std::cerr << "selftest: decoded logo looks blank (" << opaque << " opaque px)\n";
        return 1;
    }
    std::cout << "win selftest ok: shm=" << sizeof(insane_sr_shm)
              << " sr_state=" << sizeof(sr_state)
              << " sr_info=" << sizeof(sr_info)
              << " logo_opaque_px=" << opaque << "\n";
    return 0;
}

} // namespace

int wmain(int argc, wchar_t **argv) {
    std::wstring shm_path;
    std::wstring logo_path;
    DWORD parent_pid = 0;
    bool selftest = false;

    for (int i = 1; i < argc; ++i) {
        std::wstring arg = argv[i];
        if (arg == L"--shm" && i + 1 < argc) {
            shm_path = argv[++i];
        } else if (arg == L"--logo" && i + 1 < argc) {
            logo_path = argv[++i];
        } else if (arg == L"--parent-pid" && i + 1 < argc) {
            parent_pid = static_cast<DWORD>(std::wcstoul(argv[++i], nullptr, 10));
        } else if (arg == L"--selftest") {
            selftest = true;
        }
    }

    if (logo_path.empty()) {
        wchar_t exe[MAX_PATH * 2]{};
        DWORD len = GetModuleFileNameW(nullptr, exe, static_cast<DWORD>(std::size(exe)));
        if (len > 0) {
            std::wstring dir(exe, len);
            auto slash = dir.find_last_of(L"\\/");
            if (slash != std::wstring::npos) {
                logo_path = dir.substr(0, slash + 1) + L"spotify.png";
            }
        }
    }

    HRESULT ro_hr = RoInitialize(RO_INIT_MULTITHREADED);
    const bool com_init = SUCCEEDED(ro_hr);
    if (!com_init) {
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    }

    int exit_code = 0;
    if (selftest) {
        exit_code = run_selftest(logo_path);
    } else if (shm_path.empty()) {
        std::cerr << "Usage: insane-spotify-radio.exe --shm PATH [--logo PATH] [--parent-pid PID]\n";
        exit_code = 2;
    } else {
        SetConsoleCtrlHandler(console_ctrl_handler, TRUE);

        HANDLE parent_handle = parent_pid ? OpenProcess(SYNCHRONIZE, FALSE, parent_pid) : nullptr;
        HANDLE file = CreateFileW(shm_path.c_str(), GENERIC_READ | GENERIC_WRITE,
                                  FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                  nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (file == INVALID_HANDLE_VALUE) {
            if (parent_handle) CloseHandle(parent_handle);
            exit_code = 1;
        } else {
            HANDLE mapping = CreateFileMappingW(file, nullptr, PAGE_READWRITE, 0,
                                                static_cast<DWORD>(sizeof(insane_sr_shm)), nullptr);
            void *view = mapping ? MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(insane_sr_shm)) : nullptr;
            if (!view) {
                if (mapping) CloseHandle(mapping);
                CloseHandle(file);
                if (parent_handle) CloseHandle(parent_handle);
                exit_code = 1;
            } else {
                auto *shm = static_cast<insane_sr_shm *>(view);
                std::memset(shm, 0, sizeof(*shm));
                shm->magic = INSANE_SR_SHM_MAGIC;
                shm->version = INSANE_SR_SHM_VERSION;
                shm->struct_size = static_cast<uint32_t>(sizeof(insane_sr_shm));
                shm->paused = 1u;

                WicDecoder wic;
                if (wic.decode_file(logo_path, shm->logo_rgba)) {
                    shm->logo_width = INSANE_SR_ART_DIM;
                    shm->logo_height = INSANE_SR_ART_DIM;
                }

                store_u32(&shm->daemon_ready, 1u);

                SmtcClient smtc;
                WasapiSpotifyAudio audio;
                WinPlaybackPolicy policy;

                sr_state state{};
                uint32_t last_state_seq = 0;
                uint64_t last_hb = 0;
                uint64_t last_hb_change = monotonic_ns();
                uint64_t next_smtc_poll = 0;
                uint64_t art_revision = 0;
                std::string last_thumb_key;
                TrackInfo track;
                bool saw_game = false;
                std::vector<uint8_t> cover_rgba(INSANE_SR_ART_BYTES);

                while (!g_stop.load(std::memory_order_relaxed)) {
                    if (parent_handle && WaitForSingleObject(parent_handle, 0) == WAIT_OBJECT_0) {
                        break;
                    }
                    const uint64_t now = monotonic_ns();
                    const uint32_t alive = load_u32(&shm->game_alive);
                    if (alive) saw_game = true;
                    if (saw_game && !alive) break;

                    const uint64_t hb = load_u64(&shm->game_heartbeat);
                    if (hb != last_hb) {
                        last_hb = hb;
                        last_hb_change = now;
                    }

                    sr_state next{};
                    if (read_state_seqlock(shm, next, last_state_seq)) {
                        next.size = sizeof(sr_state);
                        next.abi = SR_ABI;
                        next.timestamp_ns = now;
                        state = next;
                    }

                    auto effective = state;
                    uint32_t paused = load_u32(&shm->paused);
                    if (saw_game && now > last_hb_change && (now - last_hb_change) > 1500000000ULL) {
                        paused = 1u;
                    }
                    if (paused) effective.flags |= SR_PAUSED;

                    const uint64_t ttl = (effective.flags & (SR_INTERIOR | SR_HEADPHONES))
                                             ? 2500000000ULL
                                             : 400000000ULL;
                    const bool is_fresh = (effective.flags & SR_VALID) &&
                                          effective.timestamp_ns <= now &&
                                          (now - effective.timestamp_ns) <= ttl;

                    // Drain SPSC command ring from vodka.exe.
                    uint32_t r = load_u32(&shm->cmd_read);
                    const uint32_t w = load_u32(&shm->cmd_write);
                    while (r != w) {
                        const uint32_t cmd = shm->cmd_ring[r % INSANE_SR_CMD_CAP];
                        ++r;
                        const uint32_t f = effective.flags;
                        if (is_fresh && (f & SR_FOCUSED) && (f & SR_SELECTED) && (f & SR_POWERED) && !(f & SR_PAUSED)) {
                            const char *method = nullptr;
                            if (cmd == SR_NEXT && (f & SR_WHEEL)) method = "Next";
                            else if (cmd == SR_PREVIOUS && (f & SR_WHEEL)) method = "Previous";
                            else if (cmd == SR_TOGGLE) method = track.playing ? "Pause" : "Play";
                            if (method) {
                                policy.user_action();
                                smtc.send_command(method);
                                next_smtc_poll = 0;
                            }
                        }
                    }
                    store_u32(&shm->cmd_read, r);

                    // Poll Windows SMTC every 250 ms (or immediately after transport commands).
                    if (now >= next_smtc_poll || policy.pending()) {
                        next_smtc_poll = now + 250000000ULL;
                        TrackInfo polled = smtc.poll(last_thumb_key);
                        if (!polled.found) {
                            track = {};
                            policy.reset();
                            last_thumb_key.clear();
                        } else {
                            if (polled.key != last_thumb_key) {
                                last_thumb_key = polled.key;
                                ++art_revision;
                                bool decoded = !polled.thumbnail_bytes.empty() &&
                                               wic.decode_memory(polled.thumbnail_bytes.data(),
                                                                 polled.thumbnail_bytes.size(),
                                                                 cover_rgba.data());
                                write_art_seqlock(shm, art_revision, decoded, decoded ? cover_rgba.data() : nullptr);
                            }
                            track = std::move(polled);
                            policy.observe(track, now);
                            std::string auto_cmd = policy.update(effective, now, track, is_fresh);
                            if (!auto_cmd.empty() && smtc.send_command(auto_cmd.c_str())) {
                                policy.sent(auto_cmd, now, track);
                                next_smtc_poll = now + 80000000ULL;
                            }
                        }
                    }

                    // Compute 3D stereo spatial gain + GTA VI radio volume + dialogue ducking.
                    const uint32_t f = effective.flags;
                    const bool hard_mute = !is_fresh || !(f & SR_SELECTED) || !(f & SR_POWERED) ||
                                           (f & SR_PAUSED) || effective.radio_volume <= 0.0f;
                    float left = 0.0f, right = 0.0f;
                    if (!hard_mute) {
                        const auto pos = [](sr_vec3 p) { return spotify_radio::Position{p.x, p.y, p.z}; };
                        const bool direct = (f & (SR_INTERIOR | SR_HEADPHONES)) != 0;
                        auto g = spotify_radio::spatialGain(pos(effective.source), pos(effective.listener),
                                                            pos(effective.camera), pos(effective.camera_right),
                                                            direct, true, 35.0f);
                        float scale = effective.radio_volume * effective.receiver_volume;
                        if (!direct) scale *= 0.72f;
                        if (f & (SR_DIALOGUE | SR_CINEMATIC)) scale *= 0.35f;
                        left = std::clamp(g.left * scale, 0.0f, 1.0f);
                        right = std::clamp(g.right * scale, 0.0f, 1.0f);
                    }
                    const uint32_t routed = audio.apply(hard_mute, left, right, now);

                    sr_info info{};
                    info.size = sizeof(sr_info);
                    info.abi = SR_ABI;
                    copy_utf8_cstr(info.title, sizeof(info.title), track.title);
                    copy_utf8_cstr(info.artist, sizeof(info.artist), track.artist);
                    copy_utf8_cstr(info.status, sizeof(info.status),
                                   track.found ? (routed ? "Spotify audio active (WASAPI)" : "Waiting for Spotify audio session")
                                               : "Waiting for Spotify desktop");
                    info.routed_streams = routed;
                    info.playing = track.playing ? 1u : 0u;
                    info.artwork_revision = art_revision;
                    write_info_seqlock(shm, info);

                    std::this_thread::sleep_for(std::chrono::milliseconds(10));
                }

                audio.restore_all();
                store_u32(&shm->daemon_ready, 0u);
                UnmapViewOfFile(view);
                CloseHandle(mapping);
                CloseHandle(file);
                DeleteFileW(shm_path.c_str());
                if (parent_handle) CloseHandle(parent_handle);
            }
        }
    }

    if (com_init) RoUninitialize();
    else CoUninitialize();
    return exit_code;
}
