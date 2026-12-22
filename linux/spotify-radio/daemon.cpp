// SPDX-License-Identifier: GPL-3.0-or-later
// Native Linux PipeWire + MPRIS companion daemon for Insane Spotify Radio.
// Bridges the PengVIn C++ Spotify Radio backend (`runtime.cpp`, `pipewire_audio.cpp`,
// `mpris.cpp`, `artwork.cpp`) to `vodka.exe` via a shared-memory file.

#include "shm_protocol.h"

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <png.h>
#include <jpeglib.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <mutex>
#include <setjmp.h>
#include <string>
#include <sys/mman.h>
#include <sys/stat.h>
#include <thread>
#include <unistd.h>
#include <vector>

extern "C" void spotify_radio_set_pause(sr_runtime *runtime, int32_t paused);

namespace {

std::atomic<bool> g_stop{false};

void handle_signal(int) noexcept {
    g_stop.store(true, std::memory_order_relaxed);
}

/* Lock-free SPSC stereo f32 ring buffer (48 kHz, ~0.34 s capacity = 32768 float samples). */
class AudioRing {
public:
    static constexpr size_t CAPACITY = 32768; // power of 2, float samples (L,R interleaved)
    static constexpr size_t MASK = CAPACITY - 1;

    size_t write(const float *samples, size_t count) noexcept {
        // Align to stereo frames.
        count &= ~size_t(1);
        const size_t w = write_.load(std::memory_order_relaxed);
        const size_t r = read_.load(std::memory_order_acquire);
        const size_t avail = CAPACITY - (w - r);
        const size_t n = std::min(count, avail) & ~size_t(1);
        if (n == 0) return 0;
        const size_t idx = w & MASK;
        const size_t first = std::min(n, CAPACITY - idx);
        std::memcpy(buf_.data() + idx, samples, first * sizeof(float));
        if (n > first) {
            std::memcpy(buf_.data(), samples + first, (n - first) * sizeof(float));
        }
        write_.store(w + n, std::memory_order_release);
        return n;
    }

    size_t read(float *out, size_t count) noexcept {
        count &= ~size_t(1);
        const size_t r = read_.load(std::memory_order_relaxed);
        const size_t w = write_.load(std::memory_order_acquire);
        const size_t avail = w - r;
        const size_t n = std::min(count, avail) & ~size_t(1);
        if (n == 0) return 0;
        const size_t idx = r & MASK;
        const size_t first = std::min(n, CAPACITY - idx);
        std::memcpy(out, buf_.data() + idx, first * sizeof(float));
        if (n > first) {
            std::memcpy(out + first, buf_.data(), (n - first) * sizeof(float));
        }
        read_.store(r + n, std::memory_order_release);
        return n;
    }

    void flush() noexcept {
        flush_req_.store(true, std::memory_order_release);
    }

    void service_flush() noexcept {
        if (flush_req_.exchange(false, std::memory_order_acq_rel)) {
            const size_t w = write_.load(std::memory_order_acquire);
            read_.store(w, std::memory_order_release);
        }
    }

private:
    std::array<float, CAPACITY> buf_{};
    alignas(64) std::atomic<size_t> write_{0};
    alignas(64) std::atomic<size_t> read_{0};
    alignas(64) std::atomic<bool> flush_req_{false};
};

/* Native PipeWire 48 kHz stereo f32 playback stream for spatialized radio audio. */
class PipeWireOutput {
public:
    PipeWireOutput() {
        static std::once_flag init_once;
        std::call_once(init_once, [] { pw_init(nullptr, nullptr); });
        loop_ = pw_thread_loop_new("insane-spotify-out", nullptr);
        if (!loop_) return;
        auto *props = pw_properties_new(
            PW_KEY_APP_NAME, "Insane Spotify Radio",
            PW_KEY_MEDIA_TYPE, "Audio",
            PW_KEY_MEDIA_CATEGORY, "Playback",
            PW_KEY_MEDIA_ROLE, "Game",
            PW_KEY_NODE_NAME, "insane-spotify-radio-playback",
            PW_KEY_NODE_DESCRIPTION, "Insane GTA VI Radio (Spotify)",
            PW_KEY_NODE_LATENCY, "512/48000",
            nullptr
        );
        static const pw_stream_events events = [] {
            pw_stream_events e{};
            e.version = PW_VERSION_STREAM_EVENTS;
            e.process = &PipeWireOutput::on_process;
            return e;
        }();
        pw_thread_loop_lock(loop_);
        stream_ = pw_stream_new_simple(
            pw_thread_loop_get_loop(loop_),
            "Insane Spotify Radio",
            props,
            &events,
            this
        );
        if (stream_) {
            uint8_t pod_buf[1024];
            spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
            spa_audio_info_raw info{};
            info.format = SPA_AUDIO_FORMAT_F32;
            info.rate = 48000;
            info.channels = 2;
            info.position[0] = SPA_AUDIO_CHANNEL_FL;
            info.position[1] = SPA_AUDIO_CHANNEL_FR;
            const spa_pod *params[1] = {
                spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info)
            };
            const int rc = pw_stream_connect(
                stream_,
                PW_DIRECTION_OUTPUT,
                PW_ID_ANY,
                static_cast<pw_stream_flags>(
                    PW_STREAM_FLAG_AUTOCONNECT |
                    PW_STREAM_FLAG_MAP_BUFFERS |
                    PW_STREAM_FLAG_RT_PROCESS
                ),
                params,
                1
            );
            ok_ = (rc >= 0);
        }
        pw_thread_loop_unlock(loop_);
        if (ok_) {
            if (pw_thread_loop_start(loop_) < 0) {
                ok_ = false;
            } else {
                started_ = true;
            }
        }
    }

    ~PipeWireOutput() {
        if (started_) {
            pw_thread_loop_stop(loop_);
        }
        if (stream_) {
            pw_stream_destroy(stream_);
        }
        if (loop_) {
            pw_thread_loop_destroy(loop_);
        }
    }

    bool ok() const noexcept { return ok_; }

    sr_output callbacks() noexcept {
        return sr_output{
            this,
            &PipeWireOutput::cb_write,
            &PipeWireOutput::cb_flush,
        };
    }

private:
    static size_t cb_write(void *ctx, const float *samples, size_t count) noexcept {
        return static_cast<PipeWireOutput *>(ctx)->ring_.write(samples, count);
    }

    static void cb_flush(void *ctx) noexcept {
        static_cast<PipeWireOutput *>(ctx)->ring_.flush();
    }

    static void on_process(void *ctx) noexcept {
        auto &self = *static_cast<PipeWireOutput *>(ctx);
        pw_buffer *b = pw_stream_dequeue_buffer(self.stream_);
        if (!b) return;
        spa_buffer *buf = b->buffer;
        if (buf->n_datas > 0 && buf->datas[0].data) {
            constexpr uint32_t stride = 2 * sizeof(float);
            uint32_t max_frames = buf->datas[0].maxsize / stride;
            uint32_t n_frames = b->requested ? std::min<uint32_t>(static_cast<uint32_t>(b->requested), max_frames)
                                             : std::min<uint32_t>(512u, max_frames);
            auto *dst = static_cast<float *>(buf->datas[0].data);
            self.ring_.service_flush();
            const size_t wanted_samples = static_cast<size_t>(n_frames) * 2;
            const size_t got = self.ring_.read(dst, wanted_samples);
            if (got < wanted_samples) {
                std::memset(dst + got, 0, (wanted_samples - got) * sizeof(float));
            }
            buf->datas[0].chunk->offset = 0;
            buf->datas[0].chunk->stride = stride;
            buf->datas[0].chunk->size = n_frames * stride;
        }
        pw_stream_queue_buffer(self.stream_, b);
    }

    pw_thread_loop *loop_{nullptr};
    pw_stream *stream_{nullptr};
    bool ok_{false};
    bool started_{false};
    AudioRing ring_{};
};

/* Image decoding (PNG / JPEG) -> 256x256 premultiplied sRGB RGBA8. */
struct DecodedImage {
    uint32_t width{0};
    uint32_t height{0};
    std::vector<uint8_t> rgba; // straight RGBA8
};

struct PngReader {
    const uint8_t *data;
    size_t size;
    size_t offset;
};

void png_read_mem(png_structp png, png_bytep out, png_size_t len) {
    auto *r = static_cast<PngReader *>(png_get_io_ptr(png));
    if (r->offset + len > r->size) {
        png_error(png, "truncated PNG");
        return;
    }
    std::memcpy(out, r->data + r->offset, len);
    r->offset += len;
}

bool decode_png(const uint8_t *data, size_t size, DecodedImage &out) {
    if (size < 8 || png_sig_cmp(data, 0, 8) != 0) return false;
    png_structp png = png_create_read_struct(PNG_LIBPNG_VER_STRING, nullptr, nullptr, nullptr);
    if (!png) return false;
    png_infop info = png_create_info_struct(png);
    if (!info) {
        png_destroy_read_struct(&png, nullptr, nullptr);
        return false;
    }
    if (setjmp(png_jmpbuf(png))) {
        png_destroy_read_struct(&png, &info, nullptr);
        return false;
    }
    PngReader reader{data, size, 0};
    png_set_read_fn(png, &reader, png_read_mem);
    png_read_info(png, info);

    const png_uint_32 w = png_get_image_width(png, info);
    const png_uint_32 h = png_get_image_height(png, info);
    const png_byte color_type = png_get_color_type(png, info);
    const png_byte bit_depth = png_get_bit_depth(png, info);
    if (w == 0 || h == 0 || w > 4096 || h > 4096) {
        png_destroy_read_struct(&png, &info, nullptr);
        return false;
    }

    if (bit_depth == 16) png_set_strip_16(png);
    if (color_type == PNG_COLOR_TYPE_PALETTE) png_set_palette_to_rgb(png);
    if (color_type == PNG_COLOR_TYPE_GRAY && bit_depth < 8) png_set_expand_gray_1_2_4_to_8(png);
    if (png_get_valid(png, info, PNG_INFO_tRNS)) png_set_tRNS_to_alpha(png);
    if (color_type == PNG_COLOR_TYPE_RGB || color_type == PNG_COLOR_TYPE_GRAY ||
        color_type == PNG_COLOR_TYPE_PALETTE) {
        png_set_filler(png, 0xFF, PNG_FILLER_AFTER);
    }
    if (color_type == PNG_COLOR_TYPE_GRAY || color_type == PNG_COLOR_TYPE_GRAY_ALPHA) {
        png_set_gray_to_rgb(png);
    }
    png_read_update_info(png, info);

    out.width = w;
    out.height = h;
    out.rgba.resize(static_cast<size_t>(w) * h * 4);
    std::vector<png_bytep> rows(h);
    for (png_uint_32 y = 0; y < h; ++y) {
        rows[y] = out.rgba.data() + static_cast<size_t>(y) * w * 4;
    }
    png_read_image(png, rows.data());
    png_destroy_read_struct(&png, &info, nullptr);
    return true;
}

struct JpegErrorMgr {
    jpeg_error_mgr pub;
    jmp_buf env;
};

void jpeg_error_exit(j_common_ptr cinfo) {
    auto *err = reinterpret_cast<JpegErrorMgr *>(cinfo->err);
    longjmp(err->env, 1);
}

bool decode_jpeg(const uint8_t *data, size_t size, DecodedImage &out) {
    if (size < 3 || data[0] != 0xFF || data[1] != 0xD8) return false;
    jpeg_decompress_struct cinfo{};
    JpegErrorMgr jerr{};
    cinfo.err = jpeg_std_error(&jerr.pub);
    jerr.pub.error_exit = jpeg_error_exit;
    if (setjmp(jerr.env)) {
        jpeg_destroy_decompress(&cinfo);
        return false;
    }
    jpeg_create_decompress(&cinfo);
    jpeg_mem_src(&cinfo, data, static_cast<unsigned long>(size));
    if (jpeg_read_header(&cinfo, TRUE) != JPEG_HEADER_OK) {
        jpeg_destroy_decompress(&cinfo);
        return false;
    }
    cinfo.out_color_space = JCS_RGB;
    jpeg_start_decompress(&cinfo);
    const uint32_t w = cinfo.output_width;
    const uint32_t h = cinfo.output_height;
    if (w == 0 || h == 0 || w > 4096 || h > 4096 || cinfo.output_components != 3) {
        jpeg_destroy_decompress(&cinfo);
        return false;
    }
    out.width = w;
    out.height = h;
    out.rgba.resize(static_cast<size_t>(w) * h * 4);
    std::vector<uint8_t> row(static_cast<size_t>(w) * 3);
    while (cinfo.output_scanline < h) {
        uint8_t *ptr = row.data();
        const uint32_t y = cinfo.output_scanline;
        jpeg_read_scanlines(&cinfo, &ptr, 1);
        uint8_t *dst = out.rgba.data() + static_cast<size_t>(y) * w * 4;
        for (uint32_t x = 0; x < w; ++x) {
            dst[x * 4 + 0] = row[x * 3 + 0];
            dst[x * 4 + 1] = row[x * 3 + 1];
            dst[x * 4 + 2] = row[x * 3 + 2];
            dst[x * 4 + 3] = 255;
        }
    }
    jpeg_finish_decompress(&cinfo);
    jpeg_destroy_decompress(&cinfo);
    return true;
}

/* Bilinear resize straight RGBA -> 256x256 premultiplied RGBA8. */
bool decode_to_premul_256(const uint8_t *bytes, size_t len, uint8_t *dst_rgba) {
    DecodedImage img;
    if (!decode_png(bytes, len, img) && !decode_jpeg(bytes, len, img)) {
        return false;
    }
    constexpr uint32_t DW = INSANE_SR_ART_DIM;
    constexpr uint32_t DH = INSANE_SR_ART_DIM;
    const float sx = static_cast<float>(img.width) / static_cast<float>(DW);
    const float sy = static_cast<float>(img.height) / static_cast<float>(DH);

    auto sample = [&](uint32_t x, uint32_t y, int c) -> float {
        x = std::min(x, img.width - 1);
        y = std::min(y, img.height - 1);
        const uint8_t *p = img.rgba.data() + (static_cast<size_t>(y) * img.width + x) * 4;
        if (c == 3) return static_cast<float>(p[3]);
        // Premultiply before filtering to avoid dark fringes on transparent edges.
        return static_cast<float>(p[c]) * (static_cast<float>(p[3]) / 255.0f);
    };

    for (uint32_t dy = 0; dy < DH; ++dy) {
        const float fy = (static_cast<float>(dy) + 0.5f) * sy - 0.5f;
        const int y0 = std::max(0, static_cast<int>(std::floor(fy)));
        const int y1 = std::min(static_cast<int>(img.height) - 1, y0 + 1);
        const float wy = std::clamp(fy - static_cast<float>(y0), 0.0f, 1.0f);
        for (uint32_t dx = 0; dx < DW; ++dx) {
            const float fx = (static_cast<float>(dx) + 0.5f) * sx - 0.5f;
            const int x0 = std::max(0, static_cast<int>(std::floor(fx)));
            const int x1 = std::min(static_cast<int>(img.width) - 1, x0 + 1);
            const float wx = std::clamp(fx - static_cast<float>(x0), 0.0f, 1.0f);
            uint8_t *out = dst_rgba + (static_cast<size_t>(dy) * DW + dx) * 4;
            for (int c = 0; c < 4; ++c) {
                const float top = sample(x0, y0, c) * (1.0f - wx) + sample(x1, y0, c) * wx;
                const float bot = sample(x0, y1, c) * (1.0f - wx) + sample(x1, y1, c) * wx;
                const float v = top * (1.0f - wy) + bot * wy;
                out[c] = static_cast<uint8_t>(std::clamp(std::lround(v), 0L, 255L));
            }
        }
    }
    return true;
}

bool load_file_bytes(const std::filesystem::path &path, std::vector<uint8_t> &out) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) return false;
    const auto sz = f.tellg();
    if (sz <= 0 || sz > 16 * 1024 * 1024) return false;
    out.resize(static_cast<size_t>(sz));
    f.seekg(0);
    return static_cast<bool>(f.read(reinterpret_cast<char *>(out.data()), sz));
}

bool parent_alive(pid_t pid) noexcept {
    if (pid <= 1) return true;
    return kill(pid, 0) == 0 || errno == EPERM;
}

uint32_t atomic_load_u32(const uint32_t *p) noexcept {
    return __atomic_load_n(p, __ATOMIC_ACQUIRE);
}

void atomic_store_u32(uint32_t *p, uint32_t v) noexcept {
    __atomic_store_n(p, v, __ATOMIC_RELEASE);
}

uint64_t atomic_load_u64(const uint64_t *p) noexcept {
    return __atomic_load_n(p, __ATOMIC_ACQUIRE);
}

bool read_state_seqlock(const insane_sr_shm *shm, sr_state &out, uint32_t &last_seq) noexcept {
    for (int tries = 0; tries < 4; ++tries) {
        const uint32_t s1 = atomic_load_u32(&shm->state_seq);
        if ((s1 & 1u) != 0 || s1 == last_seq) return false;
        sr_state copy;
        std::memcpy(&copy, &shm->state, sizeof(copy));
        std::atomic_thread_fence(std::memory_order_acquire);
        const uint32_t s2 = atomic_load_u32(&shm->state_seq);
        if (s1 == s2) {
            out = copy;
            last_seq = s1;
            return true;
        }
    }
    return false;
}

void write_info_seqlock(insane_sr_shm *shm, const sr_info &info) noexcept {
    const uint32_t seq = __atomic_load_n(&shm->info_seq, __ATOMIC_RELAXED);
    atomic_store_u32(&shm->info_seq, seq + 1);
    std::atomic_thread_fence(std::memory_order_release);
    std::memcpy(&shm->info, &info, sizeof(info));
    std::atomic_thread_fence(std::memory_order_release);
    atomic_store_u32(&shm->info_seq, seq + 2);
}

void write_art_seqlock(insane_sr_shm *shm, uint64_t revision, bool valid, const uint8_t *rgba) noexcept {
    const uint32_t seq = __atomic_load_n(&shm->art_seq, __ATOMIC_RELAXED);
    atomic_store_u32(&shm->art_seq, seq + 1);
    std::atomic_thread_fence(std::memory_order_release);
    shm->art_revision = revision;
    shm->art_valid = valid ? 1u : 0u;
    shm->art_width = valid ? INSANE_SR_ART_DIM : 0u;
    shm->art_height = valid ? INSANE_SR_ART_DIM : 0u;
    if (valid && rgba) {
        std::memcpy(shm->art_rgba, rgba, INSANE_SR_ART_BYTES);
    }
    std::atomic_thread_fence(std::memory_order_release);
    atomic_store_u32(&shm->art_seq, seq + 2);
}

int run_selftest(const std::filesystem::path &logo_path) {
    static_assert(sizeof(sr_state) == 80, "sr_state ABI size changed");
    static_assert(sizeof(sr_info) == 1336, "sr_info ABI size changed");
    std::vector<uint8_t> bytes;
    if (!load_file_bytes(logo_path, bytes)) {
        std::cerr << "selftest: failed to read " << logo_path << "\n";
        return 1;
    }
    std::vector<uint8_t> rgba(INSANE_SR_ART_BYTES);
    if (!decode_to_premul_256(bytes.data(), bytes.size(), rgba.data())) {
        std::cerr << "selftest: failed to decode spotify.png\n";
        return 1;
    }
    size_t opaque_pixels = 0;
    for (size_t i = 0; i < INSANE_SR_ART_DIM * INSANE_SR_ART_DIM; ++i) {
        if (rgba[i * 4 + 3] > 200) ++opaque_pixels;
    }
    if (opaque_pixels < 1000) {
        std::cerr << "selftest: decoded logo looks blank (" << opaque_pixels << " opaque px)\n";
        return 1;
    }
    std::cout << "selftest ok: shm=" << sizeof(insane_sr_shm)
              << " sr_state=" << sizeof(sr_state)
              << " sr_info=" << sizeof(sr_info)
              << " off_state=" << offsetof(insane_sr_shm, state)
              << " off_cmd_write=" << offsetof(insane_sr_shm, cmd_write)
              << " off_info=" << offsetof(insane_sr_shm, info)
              << " off_logo=" << offsetof(insane_sr_shm, logo_rgba)
              << " off_art=" << offsetof(insane_sr_shm, art_rgba)
              << " logo_opaque_px=" << opaque_pixels << "\n";
    return 0;
}

} // namespace

int main(int argc, char **argv) {
    std::filesystem::path shm_path;
    std::filesystem::path data_dir;
    std::filesystem::path logo_path;
    pid_t parent_pid = 0;
    bool selftest = false;

    for (int i = 1; i < argc; ++i) {
        std::string arg = argv[i];
        if (arg == "--shm" && i + 1 < argc) {
            shm_path = argv[++i];
        } else if (arg == "--data-dir" && i + 1 < argc) {
            data_dir = argv[++i];
        } else if (arg == "--logo" && i + 1 < argc) {
            logo_path = argv[++i];
        } else if (arg == "--parent-pid" && i + 1 < argc) {
            parent_pid = static_cast<pid_t>(std::strtol(argv[++i], nullptr, 10));
        } else if (arg == "--selftest") {
            selftest = true;
        }
    }

    if (logo_path.empty()) {
        std::error_code ec;
        auto self = std::filesystem::read_symlink("/proc/self/exe", ec);
        if (!ec) {
            logo_path = self.parent_path() / "spotify.png";
        }
    }

    if (selftest) {
        return run_selftest(logo_path);
    }

    if (shm_path.empty() || data_dir.empty()) {
        std::cerr << "Usage: insane-spotify-radio --shm PATH --data-dir DIR [--logo PATH] [--parent-pid PID]\n";
        return 2;
    }

    std::signal(SIGTERM, handle_signal);
    std::signal(SIGINT, handle_signal);
    std::signal(SIGHUP, handle_signal);

    std::error_code ec;
    std::filesystem::create_directories(data_dir, ec);

    const int fd = open(shm_path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) {
        std::perror("insane-spotify-radio: open shm");
        return 1;
    }
    if (ftruncate(fd, static_cast<off_t>(sizeof(insane_sr_shm))) != 0) {
        std::perror("insane-spotify-radio: ftruncate shm");
        close(fd);
        return 1;
    }
    void *mapped = mmap(nullptr, sizeof(insane_sr_shm), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (mapped == MAP_FAILED) {
        std::perror("insane-spotify-radio: mmap shm");
        return 1;
    }

    auto *shm = static_cast<insane_sr_shm *>(mapped);
    std::memset(shm, 0, sizeof(*shm));
    shm->magic = INSANE_SR_SHM_MAGIC;
    shm->version = INSANE_SR_SHM_VERSION;
    shm->struct_size = static_cast<uint32_t>(sizeof(insane_sr_shm));
    shm->paused = 1u;

    // Decode Spotify logo into SHM once at startup.
    {
        std::vector<uint8_t> logo_bytes;
        if (load_file_bytes(logo_path, logo_bytes) &&
            decode_to_premul_256(logo_bytes.data(), logo_bytes.size(), shm->logo_rgba)) {
            shm->logo_width = INSANE_SR_ART_DIM;
            shm->logo_height = INSANE_SR_ART_DIM;
        }
    }

    PipeWireOutput output;
    if (!output.ok()) {
        std::cerr << "insane-spotify-radio: PipeWire playback stream unavailable\n";
        munmap(mapped, sizeof(insane_sr_shm));
        return 1;
    }

    char error[256]{};
    const sr_output cb = output.callbacks();
    sr_runtime *runtime = spotify_radio_create(data_dir.c_str(), &cb, error, sizeof(error));
    if (!runtime) {
        std::cerr << "insane-spotify-radio: " << error << "\n";
        munmap(mapped, sizeof(insane_sr_shm));
        return 1;
    }

    atomic_store_u32(&shm->daemon_ready, 1u);

    uint32_t last_state_seq = 0;
    uint32_t last_paused = 1u;
    uint64_t last_art_rev = 0;
    uint64_t last_hb = 0;
    uint64_t last_hb_change_ns = spotify_radio_now();
    bool saw_game = false;
    std::vector<uint8_t> art_raw;
    std::vector<uint8_t> art_rgba(INSANE_SR_ART_BYTES);

    while (!g_stop.load(std::memory_order_relaxed)) {
        if (!parent_alive(parent_pid)) {
            break;
        }

        const uint64_t now_ns = spotify_radio_now();
        const uint32_t alive = atomic_load_u32(&shm->game_alive);
        if (alive) saw_game = true;
        if (saw_game && !alive) {
            break;
        }

        const uint64_t hb = atomic_load_u64(&shm->game_heartbeat);
        if (hb != last_hb) {
            last_hb = hb;
            last_hb_change_ns = now_ns;
        }

        // Pause state (updated by pause monitor thread at 50 Hz; stale heartbeat forces pause).
        uint32_t paused = atomic_load_u32(&shm->paused);
        if (saw_game && now_ns > last_hb_change_ns && (now_ns - last_hb_change_ns) > 1500000000ULL) {
            paused = 1u;
        }
        if (paused != last_paused) {
            last_paused = paused;
            spotify_radio_set_pause(runtime, paused ? 1 : 0);
        }

        // Latest game state snapshot -> stamp with Linux CLOCK_MONOTONIC.
        sr_state st{};
        if (read_state_seqlock(shm, st, last_state_seq)) {
            st.size = sizeof(sr_state);
            st.abi = SR_ABI;
            st.timestamp_ns = now_ns;
            spotify_radio_publish(runtime, &st);
        }

        // Drain SPSC command ring.
        uint32_t r = atomic_load_u32(&shm->cmd_read);
        const uint32_t w = atomic_load_u32(&shm->cmd_write);
        while (r != w) {
            const uint32_t cmd = shm->cmd_ring[r % INSANE_SR_CMD_CAP];
            ++r;
            if (cmd >= SR_NEXT && cmd <= SR_TOGGLE) {
                spotify_radio_command(runtime, cmd);
            }
        }
        atomic_store_u32(&shm->cmd_read, r);

        // Publish latest track metadata + decoded album artwork back to game.
        sr_info info{};
        info.size = sizeof(sr_info);
        info.abi = SR_ABI;
        if (spotify_radio_info(runtime, &info) == 0) {
            write_info_seqlock(shm, info);
            if (info.artwork_revision != last_art_rev) {
                last_art_rev = info.artwork_revision;
                bool decoded = false;
                if (info.title[0] != 0 || info.artist[0] != 0) {
                    const size_t n = spotify_radio_artwork(runtime, last_art_rev, nullptr, 0);
                    if (n > 0 && n <= 4 * 1024 * 1024) {
                        art_raw.resize(n);
                        if (spotify_radio_artwork(runtime, last_art_rev, art_raw.data(), n) == n) {
                            decoded = decode_to_premul_256(art_raw.data(), art_raw.size(), art_rgba.data());
                        }
                    }
                }
                write_art_seqlock(shm, last_art_rev, decoded, decoded ? art_rgba.data() : nullptr);
            }
        }

        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }

    atomic_store_u32(&shm->daemon_ready, 0u);
    spotify_radio_destroy(runtime);
    munmap(mapped, sizeof(insane_sr_shm));
    return 0;
}
