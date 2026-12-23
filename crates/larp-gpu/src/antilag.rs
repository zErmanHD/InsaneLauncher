//! AMD Anti-Lag 2 low-latency pacing for AMD GPUs, working both standalone and
//! in combination with FSR 2x/3x/4x Frame Generation.
//!
//! Dual-mode architecture (adapted from PengVIn's `anti_lag.rs` + `frame_pacer.rs`
//! and Mesa 26.3's `radv_anti_lag.c` / `vk_frame_pacer.c`):
//!
//! 1. **Frame Generation OFF** (on Proton / vkd3d-proton + Mesa RADV 26.3+):
//!    Queries `ID3D12DXVKInteropDevice::GetVulkanHandles` on the host D3D12
//!    device, checks for `VK_AMD_anti_lag`, resolves `vkAntiLagUpdateAMD`, and
//!    drives native RADV Anti-Lag 2 at `INPUT` (`tick_begin`) and `PRESENT`
//!    (`present_begin`).
//!
//! 2. **Frame Generation ON (FSR 2x/3x/4x)** *(or fallback when `VK_AMD_anti_lag`
//!    is absent)*:
//!    Mesa 26.3's RADV `VK_AMD_anti_lag` delimits frames on every raw
//!    `vkQueuePresentKHR`, so multi-frame generated presents wipe `queuing_delay`
//!    and stall Mesa's 8-frame ringbuffer. While FSR FG is active, we explicitly
//!    turn RADV's `VK_AMD_anti_lag` OFF and run AMD Anti-Lag 2's exact
//!    `radv_anti_lag.c` control law in D3D12 using calibrated graphics-queue
//!    timestamps (`GetClockCalibration` + `ID3D12QueryHeap(TIMESTAMP)`),
//!    delimited strictly once per **real title frame**.
//!
//!    The title sends a frame in pieces, and the card stands idle between
//!    them. The span from the first piece to the last therefore grows with
//!    our own sleep, and pacing by it feeds back (30 ms a frame where the
//!    card needs 20). The pace is the card's work instead: the frame's
//!    period less the time the card had nothing queued ([`Work`]).

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_READBACK, D3D12_QUERY_HEAP_DESC, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, D3D12_QUERY_TYPE_TIMESTAMP,
    D3D12_RANGE, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12QueryHeap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, Interface};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
    fn QueryPerformanceFrequency(lp_frequency: *mut i64) -> i32;
}

use crate::host::Host;
use crate::reflex::Mode;

// --- Vulkan `VK_AMD_anti_lag` FFI --------------------------------------------

const VK_STRUCTURE_TYPE_ANTI_LAG_DATA_AMD: u32 = 1_000_476_001;
const VK_STRUCTURE_TYPE_ANTI_LAG_PRESENTATION_INFO_AMD: u32 = 1_000_476_002;
const VK_ANTI_LAG_MODE_ON_AMD: u32 = 1;
const VK_ANTI_LAG_MODE_OFF_AMD: u32 = 2;
const VK_ANTI_LAG_STAGE_INPUT_AMD: u32 = 0;
const VK_ANTI_LAG_STAGE_PRESENT_AMD: u32 = 1;

#[repr(C)]
struct VkAntiLagPresentationInfoAMD {
    s_type: u32,
    p_next: *mut c_void,
    stage: u32,
    frame_index: u64,
}

#[repr(C)]
struct VkAntiLagDataAMD {
    s_type: u32,
    p_next: *const c_void,
    mode: u32,
    max_fps: u32,
    p_presentation_info: *const VkAntiLagPresentationInfoAMD,
}

const _: () = {
    assert!(size_of::<VkAntiLagPresentationInfoAMD>() == 32);
    assert!(size_of::<VkAntiLagDataAMD>() == 32);
};

type PfnVkGetDeviceProcAddr = unsafe extern "system" fn(*mut c_void, *const c_char) -> *mut c_void;
type PfnVkAntiLagUpdateAMD = unsafe extern "system" fn(*mut c_void, *const VkAntiLagDataAMD);

/// vkd3d-proton `ID3D12DXVKInteropDevice` (`39da4e09-bd1c-4198-9fae-86bbe3be41fd`).
const IID_ID3D12_DXVK_INTEROP_DEVICE: GUID =
    GUID::from_values(0x39da_4e09, 0xbd1c, 0x4198, [0x9f, 0xae, 0x86, 0xbb, 0xe3, 0xbe, 0x41, 0xfd]);

struct VkAntiLag {
    vk_device: usize,
    update: PfnVkAntiLagUpdateAMD,
}

impl VkAntiLag {
    fn probe(host: &Host) -> Option<Self> {
        let raw_device = host.device.as_raw();
        let mut interop: *mut c_void = null_mut();
        // SAFETY: `ID3D12Device` inherits `IUnknown`; slot 0 is `QueryInterface`.
        let hr = unsafe {
            let vtbl = *(raw_device as *const *const *const c_void);
            let qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl);
            qi(raw_device, &IID_ID3D12_DXVK_INTEROP_DEVICE, &mut interop)
        };
        if hr < 0 || interop.is_null() {
            return None;
        }
        let result = Self::from_interop(interop);
        // SAFETY: `IUnknown::Release` (slot 2) on the queried interop pointer.
        unsafe {
            let vtbl = *(interop as *const *const *const c_void);
            let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
            release(interop);
        }
        result
    }

    fn from_interop(interop: *mut c_void) -> Option<Self> {
        // SAFETY: vkd3d-proton `ID3D12DXVKInteropDevice` vtable layout:
        //   0: QueryInterface, 1: AddRef, 2: Release,
        //   3: GetDXGIAdapter, 4: GetInstanceExtensions,
        //   5: GetDeviceExtensions, 6: GetDeviceFeatures, 7: GetVulkanHandles.
        let vtbl = unsafe { *(interop as *const *const *const c_void) };
        let get_dev_exts: unsafe extern "system" fn(*mut c_void, *mut u32, *mut *const c_char) -> i32 =
            unsafe { std::mem::transmute(*vtbl.add(5)) };
        let get_vk_handles: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut c_void,
            *mut *mut c_void,
            *mut *mut c_void,
        ) -> i32 = unsafe { std::mem::transmute(*vtbl.add(7)) };

        // Verify `VK_AMD_anti_lag` is enabled on the underlying Vulkan device.
        let mut ext_count = 0u32;
        if unsafe { get_dev_exts(interop, &mut ext_count, null_mut()) } < 0 || ext_count == 0 {
            return None;
        }
        let mut exts = vec![null::<c_char>(); ext_count as usize];
        if unsafe { get_dev_exts(interop, &mut ext_count, exts.as_mut_ptr()) } < 0 {
            return None;
        }
        let has_ext = exts.into_iter().take(ext_count as usize).any(|p| {
            !p.is_null() && unsafe { CStr::from_ptr(p) }.to_bytes() == b"VK_AMD_anti_lag"
        });
        if !has_ext {
            tracing::debug!("AMD Anti-Lag 2: VK_AMD_anti_lag not enabled on vkd3d-proton device");
            return None;
        }

        let (mut vk_inst, mut vk_phys, mut vk_dev) = (null_mut(), null_mut(), null_mut());
        if unsafe { get_vk_handles(interop, &mut vk_inst, &mut vk_phys, &mut vk_dev) } < 0 || vk_dev.is_null() {
            return None;
        }

        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
        let dll_name: Vec<u16> = "vulkan-1.dll\0".encode_utf16().collect();
        // SAFETY: NUL-terminated UTF-16 module name.
        let module = unsafe {
            let h = GetModuleHandleW(dll_name.as_ptr());
            if !h.is_null() { h } else { LoadLibraryW(dll_name.as_ptr()) }
        };
        if module.is_null() {
            return None;
        }
        // SAFETY: valid module handle and NUL-terminated export name.
        let get_proc = unsafe { GetProcAddress(module, c"vkGetDeviceProcAddr".as_ptr().cast()) }?;
        let get_proc: PfnVkGetDeviceProcAddr = unsafe { std::mem::transmute(get_proc) };
        let fn_ptr = unsafe { get_proc(vk_dev, c"vkAntiLagUpdateAMD".as_ptr()) };
        if fn_ptr.is_null() {
            return None;
        }
        let update: PfnVkAntiLagUpdateAMD = unsafe { std::mem::transmute(fn_ptr) };
        tracing::info!("AMD Anti-Lag 2: resolved native VK_AMD_anti_lag (vkAntiLagUpdateAMD) via vkd3d-proton");
        Some(Self { vk_device: vk_dev as usize, update })
    }

    fn update_on(&self, stage: u32, frame: u64, max_fps: u32) {
        let info = VkAntiLagPresentationInfoAMD {
            s_type: VK_STRUCTURE_TYPE_ANTI_LAG_PRESENTATION_INFO_AMD,
            p_next: null_mut(),
            stage,
            frame_index: frame,
        };
        let data = VkAntiLagDataAMD {
            s_type: VK_STRUCTURE_TYPE_ANTI_LAG_DATA_AMD,
            p_next: null(),
            mode: VK_ANTI_LAG_MODE_ON_AMD,
            max_fps,
            p_presentation_info: &info,
        };
        // SAFETY: the host VkDevice outlives the process and RADV locks its internal state.
        unsafe { (self.update)(self.vk_device as *mut c_void, &data) };
    }

    fn update_off(&self) {
        let data = VkAntiLagDataAMD {
            s_type: VK_STRUCTURE_TYPE_ANTI_LAG_DATA_AMD,
            p_next: null(),
            mode: VK_ANTI_LAG_MODE_OFF_AMD,
            max_fps: 0,
            p_presentation_info: null(),
        };
        // SAFETY: the host VkDevice outlives the process and RADV locks its internal state.
        unsafe { (self.update)(self.vk_device as *mut c_void, &data) };
    }
}

static VK_API: OnceLock<Option<VkAntiLag>> = OnceLock::new();
static VK_ON: AtomicBool = AtomicBool::new(false);

fn vk_api(host: &Host) -> Option<&'static VkAntiLag> {
    VK_API.get_or_init(|| VkAntiLag::probe(host)).as_ref()
}

fn turn_off_vk(reason: &'static str) {
    if !VK_ON.swap(false, AcqRel) {
        return;
    }
    if let Some(Some(api)) = VK_API.get() {
        api.update_off();
        tracing::info!("{reason}");
    }
}

// --- Pure Anti-Lag 2 control law (Mesa 26.3 `radv_anti_lag.c`) ---------------

const SLOTS: usize = 8;
const ONE_MS_NS: u64 = 1_000_000;
const MAX_FRAME_TIME_NS: u64 = 100_000_000; // 10 FPS floor, matching Mesa vk_frame_pacer.c
const RECALIBRATE_INTERVAL_NS: u64 = 8_000_000_000;
const SPIN_MARGIN_NS: u64 = 1_000_000; // 1 ms spin tail for sub-0.1 ms wakeup precision

/// Calibrated GPU-to-host clock mapping (25% EMA drift tracking, matching Mesa `vk_frame_pacer.c`).
#[derive(Clone, Copy, Debug)]
struct Calibration {
    base_device_ts: u64,
    base_host_ns: u64,
    timestamp_period_ns: f64,
}

impl Calibration {
    fn new(device_ts: u64, host_ns: u64, timestamp_period_ns: f64) -> Self {
        Self { base_device_ts: device_ts, base_host_ns: host_ns, timestamp_period_ns }
    }

    fn predicted_ticks(&self, host_ns: u64) -> u64 {
        let elapsed = host_ns.saturating_sub(self.base_host_ns);
        let ticks = (elapsed as f64 / self.timestamp_period_ns).round() as u64;
        self.base_device_ts.wrapping_add(ticks)
    }

    fn update(&mut self, device_ts: u64, host_ns: u64) {
        let predicted = self.predicted_ticks(host_ns);
        let error = device_ts.wrapping_sub(predicted) as i64;
        self.base_host_ns = host_ns;
        self.base_device_ts = predicted.wrapping_add_signed(error / 4);
    }

    fn device_to_host_ns(&self, device_ts: u64) -> i64 {
        let delta_ticks = device_ts.wrapping_sub(self.base_device_ts) as i64;
        let delta_ns = (delta_ticks as f64 * self.timestamp_period_ns) as i128;
        (self.base_host_ns as i128).saturating_add(delta_ns) as i64
    }
}

/// The frames the card's work is a mean of.
const WORK_FRAMES: usize = 8;

/// The card's work per title frame: when each of the last ticks began and how
/// long the card had been idle by then, nanoseconds, oldest first.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    ticks: [(u64, u64); WORK_FRAMES + 1],
    len: usize,
}

impl Work {
    fn tick(&mut self, now_ns: u64, idle_ns: Option<u64>) {
        let Some(idle_ns) = idle_ns else {
            self.len = 0;
            return;
        };
        // A pause, a load or a long hitch says nothing about the frames.
        if self.len > 0 && now_ns.saturating_sub(self.ticks[self.len - 1].0) > MAX_FRAME_TIME_NS {
            self.len = 0;
        }
        if self.len == self.ticks.len() {
            self.ticks.rotate_left(1);
            self.len -= 1;
        }
        self.ticks[self.len] = (now_ns, idle_ns);
        self.len += 1;
    }

    /// The mean, once there are enough ticks.
    fn per_frame(&self) -> Option<u64> {
        if self.len < self.ticks.len() {
            return None;
        }
        let (first, last) = (self.ticks[0], self.ticks[WORK_FRAMES]);
        let work = last.0.saturating_sub(first.0).saturating_sub(last.1.saturating_sub(first.1));
        Some(work / WORK_FRAMES as u64).filter(|&w| w > 0)
    }

    /// What a frame that spanned `span` on the queue costs the card.
    fn of(&self, span: u64) -> u64 {
        self.per_frame().map_or(span, |work| work.min(span))
    }
}

/// Pure Anti-Lag 2 control law matching Mesa 26.3's `radv_anti_lag.c`.
#[derive(Clone, Copy, Debug, Default)]
struct Controller {
    work: Work,
    avg_frame_time: u64,
    deviation: u64,
    prev_input_begin: u64,
    queuing_delay: i64,
    recalibrate_when: u64,
}

impl Controller {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Update state from one completed title frame's measured GPU execution time
    /// and GPU queuing delay (both in nanoseconds). Single-frame upward spikes
    /// (e.g. a streaming hitch) are clamped so Anti-Lag 2 never echoes a
    /// long phantom sleep onto the very next frame.
    fn on_frame(&mut self, frame_time: u64, min_delay: u64) {
        let clamped_delay = if self.avg_frame_time > 0 {
            min_delay.min(self.avg_frame_time.max(16 * ONE_MS_NS))
        } else {
            min_delay.min(32 * ONE_MS_NS)
        };
        if frame_time > 0 {
            let observed_ft = if self.avg_frame_time == 0 {
                frame_time
            } else {
                // Match PengVIn's outlier damping: allow at most +25% upward
                // step per frame so one 60 ms streaming hitch cannot spike
                // `avg_frame_time` and stall the following frame.
                frame_time.min(self.avg_frame_time + self.avg_frame_time / 4)
            };
            let expected_total = self.queuing_delay + self.avg_frame_time as i64;
            let current_total = clamped_delay as i64 + observed_ft as i64;
            let deviation = (expected_total - current_total).unsigned_abs();
            let diff = deviation as i64 - self.deviation as i64;
            self.deviation = (self.deviation as i64 + diff / 8).max(0) as u64;
            self.avg_frame_time = if self.avg_frame_time == 0 {
                observed_ft
            } else {
                (self.avg_frame_time + observed_ft) / 2
            };
        }
        self.queuing_delay = -self.queuing_delay / 4 + (clamped_delay as i64) / 2;
    }

    /// Compute the target inter-input delay in nanoseconds, honoring `interval_ns` (0 = uncapped).
    fn wait_time(&self, interval_ns: u64) -> u64 {
        let slack = self.deviation.min(ONE_MS_NS) as i64;
        let raw = (self.avg_frame_time as i64 + self.queuing_delay - slack).max(0) as u64;
        let capped = if self.avg_frame_time > 0 {
            raw.min(self.avg_frame_time.saturating_add(8 * ONE_MS_NS))
        } else {
            raw
        };
        capped.max(interval_ns)
    }

    /// Advance input pacing to the next title frame at `now_ns`.
    /// Returns `(next_deadline_ns, should_recalibrate)`.
    fn next_deadline(&mut self, now_ns: u64, interval_ns: u64) -> (u64, bool) {
        if self.prev_input_begin == 0 {
            self.prev_input_begin = now_ns;
            self.recalibrate_when = now_ns.saturating_add(RECALIBRATE_INTERVAL_NS);
            return (now_ns, false);
        }
        let delay = self.wait_time(interval_ns).min(MAX_FRAME_TIME_NS);
        let next_deadline = self.prev_input_begin.saturating_add(delay);
        let should_recalibrate = next_deadline > self.recalibrate_when;
        if should_recalibrate {
            self.recalibrate_when = next_deadline.saturating_add(RECALIBRATE_INTERVAL_NS);
        }
        self.prev_input_begin = now_ns.max(next_deadline);
        (next_deadline, should_recalibrate)
    }
}

/// Anti-Lag 2's `maxFPS` for a frame interval in microseconds: rounded to the
/// nearest whole frame per second, 0 when uncapped.
fn max_fps_from_interval_us(interval_us: u32) -> u32 {
    if interval_us == 0 {
        return 0;
    }
    let iv = u64::from(interval_us);
    ((2_000_000 + iv) / (2 * iv)).clamp(1, u64::from(u32::MAX)) as u32
}

// --- Monotonic QPC clock (same timebase as `GetClockCalibration`) ------------

fn qpc_freq() -> u64 {
    static FREQ: OnceLock<u64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: standard Win32 QPC frequency query.
        unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    })
}

fn qpc_to_ns(ticks: u64, freq: u64) -> u64 {
    ((u128::from(ticks) * 1_000_000_000) / u128::from(freq.max(1))) as u64
}

fn qpc_now_ns() -> u64 {
    let mut now = 0i64;
    // SAFETY: standard Win32 QPC counter query.
    unsafe { QueryPerformanceCounter(&mut now) };
    qpc_to_ns(now.max(0) as u64, qpc_freq())
}

fn sleep_until_ns(deadline_ns: u64) {
    let now = qpc_now_ns();
    let total = deadline_ns.saturating_sub(now).min(MAX_FRAME_TIME_NS);
    if total == 0 {
        return;
    }
    if total > SPIN_MARGIN_NS {
        std::thread::sleep(Duration::from_nanos(total - SPIN_MARGIN_NS));
    }
    let target = now.saturating_add(total);
    while qpc_now_ns() < target {
        std::hint::spin_loop();
    }
}

// --- D3D12 Title-Frame GPU Pacer (FSR 2x/3x/4x FG compatible) ----------------

#[derive(Clone, Copy)]
struct PendingFrame {
    slot: usize,
    submit_start_ns: u64,
    fence_value: u64,
}

struct RingState {
    enabled: bool,
    calibration: Calibration,
    next_slot: usize,
    fence_value: u64,
    active_slot: Option<(usize, u64)>,
    pending: VecDeque<PendingFrame>,
    slot_fence: [u64; SLOTS],
}

struct TitlePacer {
    _allocator: ID3D12CommandAllocator,
    _query_heap: ID3D12QueryHeap,
    _readback: ID3D12Resource,
    mapped: *const u64,
    fence: ID3D12Fence,
    event: HANDLE,
    begin_lists: [ID3D12GraphicsCommandList; SLOTS],
    end_lists: [ID3D12GraphicsCommandList; SLOTS],
    ring: Mutex<RingState>,
    controller: Mutex<Controller>,
}

// SAFETY: D3D12 interfaces are free-threaded, `mapped` points to a permanently
// mapped readback buffer owned by `_readback`, and `ring`/`controller` serialize access.
unsafe impl Send for TitlePacer {}
unsafe impl Sync for TitlePacer {}

impl Drop for TitlePacer {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: event created by `CreateEventW`.
            let _ = unsafe { CloseHandle(self.event) };
        }
    }
}

impl TitlePacer {
    fn create(host: &Host) -> Result<Self, String> {
        let gpu_freq = host.graphics_timestamp_frequency().ok_or("no graphics timestamp frequency")?;
        let period_ns = 1e9 / gpu_freq as f64;
        if !period_ns.is_finite() || period_ns <= 0.0 {
            return Err("invalid GPU timestamp period".to_owned());
        }
        let (dev_ts, cpu_ts) = host.graphics_clock_calibration().ok_or("GetClockCalibration unsupported")?;
        let host_ns = qpc_to_ns(cpu_ts, qpc_freq());

        let heap_desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: (SLOTS * 2) as u32,
            NodeMask: 0,
        };
        let mut query_heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: plain D3D12 object creation on the live host device.
        unsafe { host.device.CreateQueryHeap(&heap_desc, &mut query_heap) }
            .map_err(|e| format!("CreateQueryHeap: {e}"))?;
        let query_heap = query_heap.ok_or("CreateQueryHeap returned null")?;

        let rb_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let rb_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: (SLOTS * 2 * size_of::<u64>()) as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain readback buffer creation.
        unsafe {
            host.device.CreateCommittedResource(
                &rb_heap,
                D3D12_HEAP_FLAG_NONE,
                &rb_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )
        }
        .map_err(|e| format!("CreateCommittedResource(readback): {e}"))?;
        let readback = readback.ok_or("readback buffer null")?;

        let mut mapped: *mut c_void = null_mut();
        let read_range = D3D12_RANGE { Begin: 0, End: SLOTS * 2 * size_of::<u64>() };
        // SAFETY: persistently map the readback buffer for reading resolved timestamps.
        unsafe { readback.Map(0, Some(&read_range), Some(&mut mapped)) }
            .map_err(|e| format!("Map(readback): {e}"))?;
        if mapped.is_null() {
            return Err("Map(readback) returned null".to_owned());
        }

        // SAFETY: plain D3D12 fence, allocator, and event creation.
        let fence: ID3D12Fence =
            unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(|e| format!("CreateFence: {e}"))?;
        let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
            .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| format!("CreateEventW: {e}"))?;

        let mut begin_vec = Vec::with_capacity(SLOTS);
        let mut end_vec = Vec::with_capacity(SLOTS);
        for slot in 0..SLOTS {
            let start_q = (slot * 2) as u32;
            let end_q = start_q + 1;
            // SAFETY: pre-record immutable timestamp lists on our private allocator.
            unsafe {
                let begin: ID3D12GraphicsCommandList =
                    host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                        .map_err(|e| format!("CreateCommandList(begin): {e}"))?;
                begin.EndQuery(&query_heap, D3D12_QUERY_TYPE_TIMESTAMP, start_q);
                begin.Close().map_err(|e| format!("Close(begin): {e}"))?;
                begin_vec.push(begin);

                let end: ID3D12GraphicsCommandList =
                    host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                        .map_err(|e| format!("CreateCommandList(end): {e}"))?;
                end.EndQuery(&query_heap, D3D12_QUERY_TYPE_TIMESTAMP, end_q);
                end.ResolveQueryData(
                    &query_heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    start_q,
                    2,
                    &readback,
                    (slot * 2 * size_of::<u64>()) as u64,
                );
                end.Close().map_err(|e| format!("Close(end): {e}"))?;
                end_vec.push(end);
            }
        }
        let begin_lists: [ID3D12GraphicsCommandList; SLOTS] = begin_vec.try_into().ok().ok_or("begin_lists")?;
        let end_lists: [ID3D12GraphicsCommandList; SLOTS] = end_vec.try_into().ok().ok_or("end_lists")?;

        tracing::info!(
            gpu_freq_hz = gpu_freq,
            "AMD Anti-Lag 2: D3D12 title-frame GPU pacer initialized (calibrated timestamps)"
        );

        Ok(Self {
            _allocator: allocator,
            _query_heap: query_heap,
            _readback: readback,
            mapped: mapped.cast::<u64>(),
            fence,
            event,
            begin_lists,
            end_lists,
            ring: Mutex::new(RingState {
                enabled: false,
                calibration: Calibration::new(dev_ts, host_ns, period_ns),
                next_slot: 0,
                fence_value: 0,
                active_slot: None,
                pending: VecDeque::with_capacity(SLOTS),
                slot_fence: [0; SLOTS],
            }),
            controller: Mutex::new(Controller::default()),
        })
    }

    fn enable(&self, host: &Host) {
        let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if ring.enabled {
            return;
        }
        if let Some((dev_ts, cpu_ts)) = host.graphics_clock_calibration() {
            let period_ns = ring.calibration.timestamp_period_ns;
            ring.calibration = Calibration::new(dev_ts, qpc_to_ns(cpu_ts, qpc_freq()), period_ns);
        }
        ring.active_slot = None;
        ring.pending.clear();
        ring.enabled = true;
        ctrl.reset();
    }

    fn disable(&self) {
        let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if !ring.enabled {
            return;
        }
        ring.enabled = false;
        ring.active_slot = None;
        ring.pending.clear();
        ctrl.reset();
    }

    fn submit_begin(&self, host: &Host) {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if !ring.enabled {
            return;
        }
        // SAFETY: live D3D12 fence.
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed == u64::MAX {
            return;
        }
        let slot = ring.next_slot;
        if ring.slot_fence[slot] > completed || ring.pending.len() >= SLOTS - 1 {
            return;
        }
        let next_val = ring.fence_value.saturating_add(1);
        let submit_start_ns = qpc_now_ns();
        if host.run_own(&self.begin_lists[slot], &self.fence, next_val).is_ok() {
            ring.fence_value = next_val;
            ring.slot_fence[slot] = next_val;
            ring.active_slot = Some((slot, submit_start_ns));
        }
    }

    fn present_finish(&self, host: &Host) {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if !ring.enabled {
            return;
        }
        let Some((slot, submit_start_ns)) = ring.active_slot.take() else {
            return;
        };
        let next_val = ring.fence_value.saturating_add(1);
        if host.run_own(&self.end_lists[slot], &self.fence, next_val).is_ok() {
            ring.fence_value = next_val;
            ring.slot_fence[slot] = next_val;
            ring.next_slot = (slot + 1) % SLOTS;
            ring.pending.push_back(PendingFrame { slot, submit_start_ns, fence_value: next_val });
        }
    }

    fn evaluate(&self, ctrl: &mut Controller) {
        let mut first = true;
        loop {
            let (front, should_wait, cal) = {
                let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
                if !ring.enabled {
                    return;
                }
                let Some(&front) = ring.pending.front() else {
                    return;
                };
                (front, first && ring.pending.len() >= 2, ring.calibration)
            };
            // SAFETY: live D3D12 fence.
            let mut completed = unsafe { self.fence.GetCompletedValue() };
            if completed == u64::MAX {
                return;
            }
            if completed < front.fence_value {
                if !should_wait {
                    return;
                }
                // SAFETY: live fence and Win32 auto-reset event.
                if unsafe { self.fence.SetEventOnCompletion(front.fence_value, self.event) }.is_err() {
                    return;
                }
                unsafe { WaitForSingleObject(self.event, 100) };
                completed = unsafe { self.fence.GetCompletedValue() };
                if completed == u64::MAX || completed < front.fence_value {
                    return;
                }
            }
            first = false;

            // SAFETY: GPU has completed `ResolveQueryData` for `front.slot` into the mapped readback buffer.
            let (gpu_start, gpu_end) = unsafe {
                (
                    std::ptr::read_volatile(self.mapped.add(front.slot * 2)),
                    std::ptr::read_volatile(self.mapped.add(front.slot * 2 + 1)),
                )
            };
            {
                let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
                ring.pending.pop_front();
            }

            if gpu_end > gpu_start {
                let frame_time_ns = (((gpu_end - gpu_start) as f64) * cal.timestamp_period_ns) as u64;
                if frame_time_ns > 0 && frame_time_ns <= MAX_FRAME_TIME_NS {
                    let gpu_start_ns = cal.device_to_host_ns(gpu_start);
                    let queuing_delay_ns =
                        (gpu_start_ns - front.submit_start_ns as i64).clamp(0, MAX_FRAME_TIME_NS as i64) as u64;
                    let work_ns = ctrl.work.of(frame_time_ns);
                    ctrl.on_frame(work_ns, queuing_delay_ns);
                    EVALUATED.fetch_add(1, Relaxed);
                    MAX_QUEUING_US.fetch_max(queuing_delay_ns / 1_000, Relaxed);
                }
            }
        }
    }

    fn tick_begin(&self, host: &Host, interval_ns: u64) {
        let (deadline, recal) = {
            let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.work.tick(qpc_now_ns(), host.card_idle_us().map(|us| us * 1_000));
            self.evaluate(&mut ctrl);
            let now = qpc_now_ns();
            ctrl.next_deadline(now, interval_ns)
        };
        if recal && let Some((dev_ts, cpu_ts)) = host.graphics_clock_calibration() {
            let host_ns = qpc_to_ns(cpu_ts, qpc_freq());
            let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.calibration.update(dev_ts, host_ns);
        }
        let before = qpc_now_ns();
        sleep_until_ns(deadline);
        let slept_us = qpc_now_ns().saturating_sub(before) / 1_000;
        crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept_us);
        SLEEPS.fetch_add(1, Relaxed);
        SLEPT_US.fetch_add(slept_us, Relaxed);
        LONGEST_US.fetch_max(slept_us, Relaxed);
    }
}

static PACER: OnceLock<Result<TitlePacer, String>> = OnceLock::new();

fn pacer(host: &Host) -> Result<&'static TitlePacer, &'static str> {
    PACER
        .get_or_init(|| {
            let res = TitlePacer::create(host);
            if let Err(ref why) = res {
                tracing::warn!(%why, "AMD Anti-Lag 2: title-frame GPU pacer unavailable");
            }
            res
        })
        .as_ref()
        .map_err(String::as_str)
}

// --- Public coordination layer (called from `crate::reflex` on AMD) ----------

const BACKEND_OFF: u8 = 0;
const BACKEND_VK: u8 = 1;
const BACKEND_PACER: u8 = 2;
static ACTIVE_BACKEND: AtomicU8 = AtomicU8::new(BACKEND_OFF);

/// Whether the title-frame pacer runs: it needs the card's clock.
pub(crate) fn paces() -> bool {
    ACTIVE_BACKEND.load(Relaxed) == BACKEND_PACER
}

static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static MAX_QUEUING_US: AtomicU64 = AtomicU64::new(0);

fn fg_generating() -> bool {
    crate::dlssfg::running().is_some() || crate::dlssfg::fsr_wanted()
}

pub(crate) fn disable() {
    let prev = ACTIVE_BACKEND.swap(BACKEND_OFF, AcqRel);
    turn_off_vk("AMD Anti-Lag 2: off (VK_AMD_anti_lag)");
    if let Some(Ok(p)) = PACER.get() {
        p.disable();
    }
    if prev == BACKEND_PACER {
        tracing::info!("AMD Anti-Lag 2: off (title-frame GPU pacer)");
    }
}

pub(crate) fn tick_begin(frame: u64) {
    let Some(host) = crate::host::host() else { return };
    let use_vk = !fg_generating() && vk_api(host).is_some();
    if use_vk {
        if let Some(Ok(p)) = PACER.get() {
            p.disable();
        }
        if let Some(api) = vk_api(host) {
            let max_fps = max_fps_from_interval_us(crate::frame::interval_us());
            let before = qpc_now_ns();
            api.update_on(VK_ANTI_LAG_STAGE_INPUT_AMD, frame, max_fps);
            let slept_us = qpc_now_ns().saturating_sub(before) / 1_000;
            crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept_us);
            SLEEPS.fetch_add(1, Relaxed);
            SLEPT_US.fetch_add(slept_us, Relaxed);
            LONGEST_US.fetch_max(slept_us, Relaxed);
            VK_ON.store(true, Release);
            if ACTIVE_BACKEND.swap(BACKEND_VK, AcqRel) != BACKEND_VK {
                tracing::info!(max_fps, "AMD Anti-Lag 2: active via native VK_AMD_anti_lag (FG off)");
            }
        }
        return;
    }

    // Frame Generation is active (or VK_AMD_anti_lag is unavailable): turn off
    // RADV's per-Present pacer so generated presents never stall Mesa's queue,
    // and pace title frames with the calibrated D3D12 title-frame GPU pacer.
    turn_off_vk("AMD Anti-Lag 2: handing off from VK_AMD_anti_lag to title-frame GPU pacer (FG active)");
    match pacer(host) {
        Ok(p) => {
            p.enable(host);
            if ACTIVE_BACKEND.swap(BACKEND_PACER, AcqRel) != BACKEND_PACER {
                tracing::info!("AMD Anti-Lag 2: active via title-frame GPU pacer (FSR FG compatible)");
            }
            let interval_ns = u64::from(crate::frame::interval_us()) * 1_000;
            p.tick_begin(host, interval_ns);
        }
        Err(_) => {
            ACTIVE_BACKEND.store(BACKEND_OFF, Release);
        }
    }
}

pub(crate) fn submit_begin() {
    if ACTIVE_BACKEND.load(Acquire) != BACKEND_PACER {
        return;
    }
    if let (Some(host), Some(Ok(p))) = (crate::host::host(), PACER.get()) {
        p.submit_begin(host);
    }
}

pub(crate) fn present_begin(frame: u64) {
    if !VK_ON.load(Acquire) {
        return;
    }
    if fg_generating() {
        turn_off_vk("AMD Anti-Lag 2: VK_AMD_anti_lag off (FSR FG starting)");
        return;
    }
    if let Some(Some(api)) = VK_API.get() {
        let max_fps = max_fps_from_interval_us(crate::frame::interval_us());
        api.update_on(VK_ANTI_LAG_STAGE_PRESENT_AMD, frame, max_fps);
    }
}

pub(crate) fn present_finish() {
    if ACTIVE_BACKEND.load(Acquire) != BACKEND_PACER {
        return;
    }
    if let (Some(host), Some(Ok(p))) = (crate::host::host(), PACER.get()) {
        p.present_finish(host);
    }
}

pub(crate) fn status(wanted: u8) -> String {
    if wanted == Mode::Off as u8 {
        return String::new();
    }
    match ACTIVE_BACKEND.load(Acquire) {
        BACKEND_VK => "AMD Anti-Lag 2 active (VK_AMD_anti_lag).".to_owned(),
        BACKEND_PACER => "AMD Anti-Lag 2 active (title-frame GPU pacer, FSR FG compatible).".to_owned(),
        _ => match PACER.get() {
            Some(Err(why)) => format!("AMD Anti-Lag 2 unavailable: {why}."),
            _ => "AMD Anti-Lag 2 ready at the title's next frame.".to_owned(),
        },
    }
}

pub(crate) fn line() {
    let backend = ACTIVE_BACKEND.load(Acquire);
    if backend == BACKEND_OFF {
        return;
    }
    let sleeps = SLEEPS.swap(0, Relaxed);
    let avg_ms = SLEPT_US.swap(0, Relaxed) as f64 / 1e3 / sleeps.max(1) as f64;
    let longest_ms = LONGEST_US.swap(0, Relaxed) as f64 / 1e3;
    let evaluated = EVALUATED.swap(0, Relaxed);
    let max_q_ms = MAX_QUEUING_US.swap(0, Relaxed) as f64 / 1e3;
    let mode = if backend == BACKEND_VK { "VK_AMD_anti_lag" } else { "title-frame GPU pacer" };
    tracing::debug!(
        mode,
        sleeps,
        avg_sleep_ms = format_args!("{avg_ms:.2}"),
        longest_sleep_ms = format_args!("{longest_ms:.2}"),
        evaluated,
        max_queuing_ms = format_args!("{max_q_ms:.2}"),
        "AMD Anti-Lag 2 stats"
    );
}

#[cfg(test)]
mod tests {
    use super::{Calibration, Controller, MAX_FRAME_TIME_NS, ONE_MS_NS, WORK_FRAMES, Work, max_fps_from_interval_us};

    /// A card that needs 20 ms a frame, whose pieces our own sleep spreads
    /// over the whole period: paced by the span, the period would never come
    /// back down from 30 ms.
    #[test]
    fn a_split_frame_is_paced_by_the_cards_work_not_its_span() {
        let mut ctrl = Controller::default();
        let (mut now, mut idle, mut period) = (1_000_000_000, 0, 30 * ONE_MS_NS);
        for _ in 0..200 {
            now += period;
            idle += period - 20 * ONE_MS_NS;
            ctrl.work.tick(now, Some(idle));
            let work = ctrl.work.of(period);
            ctrl.on_frame(work, ONE_MS_NS);
            period = ctrl.wait_time(0).max(20 * ONE_MS_NS);
        }
        assert!(period <= 21 * ONE_MS_NS, "still {:.2} ms", period as f64 / 1e6);
    }

    #[test]
    fn work_needs_the_clock_and_whole_frames_and_never_exceeds_the_span() {
        let mut work = Work::default();
        for i in 0..=WORK_FRAMES as u64 {
            assert_eq!(work.of(7), 7, "too few ticks: the span");
            work.tick(1 + i * 25 * ONE_MS_NS, Some(i * 5 * ONE_MS_NS));
        }
        assert_eq!(work.per_frame(), Some(20 * ONE_MS_NS));
        assert_eq!(work.of(12 * ONE_MS_NS), 12 * ONE_MS_NS);
        work.tick(10_000_000_000, Some(0));
        assert_eq!(work.per_frame(), None, "a pause starts over");
        work.tick(10_020_000_000, None);
        assert_eq!(work.len, 0, "the clock is off");
    }

    #[test]
    fn max_fps_rounds_interval_microseconds_accurately() {
        assert_eq!(max_fps_from_interval_us(0), 0);
        assert_eq!(max_fps_from_interval_us(33_333), 30);
        assert_eq!(max_fps_from_interval_us(25_000), 40);
        assert_eq!(max_fps_from_interval_us(16_667), 60);
        assert_eq!(max_fps_from_interval_us(8_333), 120);
        assert_eq!(max_fps_from_interval_us(7_000), 143);
    }

    #[test]
    fn controller_drains_gpu_queue_and_converges_near_frame_time() {
        let mut ctrl = Controller::default();
        // Start with an 18 ms GPU frame sitting 14 ms in the queue (typical unpaced latency).
        ctrl.on_frame(18 * ONE_MS_NS, 14 * ONE_MS_NS);
        // First wait should exceed 18 ms to drain the 14 ms GPU queue.
        let initial_wait = ctrl.wait_time(0);
        assert!(initial_wait > 20 * ONE_MS_NS, "expected drain wait > 20 ms, got {initial_wait}");

        // Once the queue drains to ~1 ms, wait_time converges tightly around 18 ms.
        for _ in 0..24 {
            ctrl.on_frame(18 * ONE_MS_NS, ONE_MS_NS);
        }
        let steady = ctrl.wait_time(0);
        assert!(
            (17 * ONE_MS_NS..=19 * ONE_MS_NS).contains(&steady),
            "expected steady wait near 18 ms, got {:.2} ms",
            steady as f64 / 1e6
        );
    }

    #[test]
    fn controller_respects_frame_cap_and_cpu_bound_zero_sleep() {
        let mut ctrl = Controller::default();
        for _ in 0..16 {
            ctrl.on_frame(12 * ONE_MS_NS, 0);
        }
        // Under a 60 FPS cap (16.667 ms), wait_time honors the cap.
        let cap_ns = 16_667_000;
        assert_eq!(ctrl.wait_time(cap_ns), cap_ns);
        // Uncapped and CPU-bound (22 ms between inputs vs 12 ms GPU): deadline <= now -> no sleep.
        let t0 = 1_000_000_000u64;
        assert_eq!(ctrl.next_deadline(t0, 0).0, t0);
        let t1 = t0 + 22 * ONE_MS_NS;
        let (deadline, _) = ctrl.next_deadline(t1, 0);
        assert!(deadline <= t1, "CPU-bound frame should not sleep: deadline={deadline}, now={t1}");
    }

    #[test]
    fn calibration_tracks_clock_mapping_and_ema_drift() {
        // 100 MHz GPU clock => 10 ns per tick.
        let mut cal = Calibration::new(1_000, 5_000_000_000, 10.0);
        // 18 ms later = 1_800_000 ticks.
        let gpu_ts = 1_000 + 1_800_000;
        assert_eq!(cal.device_to_host_ns(gpu_ts), 5_018_000_000);
        // Recalibrate with +400 tick drift -> 25% EMA moves base by +100 ticks.
        cal.update(gpu_ts + 400, 5_018_000_000);
        assert_eq!(cal.base_device_ts, gpu_ts + 100);
        assert_eq!(cal.base_host_ns, 5_018_000_000);
    }

    #[test]
    fn controller_clamps_deadline_step_to_max_frame_time() {
        let mut ctrl = Controller::default();
        ctrl.on_frame(MAX_FRAME_TIME_NS * 2, MAX_FRAME_TIME_NS);
        let t0 = 10_000_000_000;
        ctrl.next_deadline(t0, 0);
        let (deadline, _) = ctrl.next_deadline(t0 + ONE_MS_NS, 0);
        assert_eq!(deadline, t0 + MAX_FRAME_TIME_NS);
    }

    #[test]
    fn controller_damps_single_frame_hitch_without_sleep_echo() {
        let mut ctrl = Controller::default();
        for _ in 0..16 {
            ctrl.on_frame(20 * ONE_MS_NS, ONE_MS_NS);
        }
        // Inject one 70 ms streaming hitch with 60 ms queuing spike.
        ctrl.on_frame(70 * ONE_MS_NS, 60 * ONE_MS_NS);
        let wait_after_hitch = ctrl.wait_time(0);
        // Must stay bounded near normal frame time (never echoing a 50 ms stall).
        assert!(
            wait_after_hitch <= 31 * ONE_MS_NS,
            "hitch echoed too much sleep: {:.2} ms",
            wait_after_hitch as f64 / 1e6
        );
    }
}
