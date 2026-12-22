// SPDX-License-Identifier: GPL-3.0-or-later
//! Spotify Radio integration for Insane (ported from PengVIn's `mods/spotify-radio`,
//! originally derived from SardineCat's LARP-SpotifyRadio).
//!
//! Adds a 23rd broadcast radio station (`"Spotify"`) to GTA VI 1.0.2.1 while
//! preserving all 22 stock stations:
//! - Captures desktop Spotify audio on Linux via the native companion daemon
//!   (`insane-spotify-radio`) over PipeWire + D-Bus MPRIS, communicating through
//!   a shared-memory file (`LARP_SPOTIFY_SHM`).
//! - Spatializes audio in-vehicle / on-foot (headgear & portable radio), applies
//!   GTA VI's radio/master volume sliders, dialogue ducking, interior muffling,
//!   and pause muting.
//! - Paints the Spotify logo or live album cover art into the radio wheel's empty
//!   Spotify tile via `larp_gpu::overlay::set_radio_art_source`, and binds the live
//!   track title + artist directly into the native radio wheel widgets.
//! - Controls while Spotify is selected and the radio wheel is open:
//!   - `J` or gamepad `X` (`Square`): previous track
//!   - `L` or gamepad `B` (`Circle`): next track
//!   - `Ctrl+Alt+K`: play / pause toggle
//!   - `Ctrl+Shift+H` / `Ctrl+Shift+P`: on-foot headgear / portable radio shortcuts

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use larp_gpu::overlay::RadioArtOverlay;
use larp_loader::callhook::{self, Regs};

// ---------------------------------------------------------------------------
// Win32 FFI (no extra crate dependencies in `apps/larp`)
// ---------------------------------------------------------------------------

unsafe extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const core::ffi::c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: isize,
    ) -> isize;
    fn CreateFileMappingW(
        h_file: isize,
        lp_file_mapping_attributes: *const core::ffi::c_void,
        fl_protect: u32,
        dw_maximum_size_high: u32,
        dw_maximum_size_low: u32,
        lp_name: *const u16,
    ) -> isize;
    fn MapViewOfFile(
        h_file_mapping_object: isize,
        dw_desired_access: u32,
        dw_file_offset_high: u32,
        dw_file_offset_low: u32,
        dw_number_of_bytes_to_map: usize,
    ) -> *mut core::ffi::c_void;
    fn UnmapViewOfFile(lp_base_address: *const core::ffi::c_void) -> i32;
    fn CloseHandle(h_object: isize) -> i32;
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
    fn ReadProcessMemory(
        h_process: *mut core::ffi::c_void,
        lp_base_address: *const core::ffi::c_void,
        lp_buffer: *mut core::ffi::c_void,
        n_size: usize,
        lp_number_of_bytes_read: *mut usize,
    ) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetWindowThreadProcessId(h_wnd: isize, lpdw_process_id: *mut u32) -> u32;
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

const INVALID_HANDLE_VALUE: isize = -1;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
const OPEN_EXISTING: u32 = 3;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;

// ---------------------------------------------------------------------------
// Shared-memory ABI (matches `linux/spotify-radio/shm_protocol.h` verbatim)
// ---------------------------------------------------------------------------

const SHM_MAGIC: u64 = 0x5253_4E49_544F_5053;
const SHM_VERSION: u32 = 1;
const CMD_CAP: usize = 32;
const ART_DIM: u32 = 256;
const ART_BYTES: usize = (ART_DIM as usize) * (ART_DIM as usize) * 4;
const SR_ABI: u32 = 2;

const SR_VALID: u32 = 1;
const SR_SELECTED: u32 = 2;
const SR_POWERED: u32 = 4;
const SR_PAUSED: u32 = 8;
const SR_INTERIOR: u32 = 16;
const SR_HEADPHONES: u32 = 32;
const SR_PORTABLE: u32 = 64;
const SR_DIALOGUE: u32 = 128;
const SR_CINEMATIC: u32 = 256;
const SR_FOCUSED: u32 = 512;
const SR_WHEEL: u32 = 1024;

const SR_NEXT: u32 = 1;
const SR_PREVIOUS: u32 = 2;
const SR_TOGGLE: u32 = 3;

#[inline]
fn radio_on(flags: u32) -> bool {
    flags & (SR_VALID | SR_SELECTED | SR_POWERED) == (SR_VALID | SR_SELECTED | SR_POWERED)
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SrState {
    size: u32,
    abi: u32,
    flags: u32,
    reserved: u32,
    timestamp_ns: u64,
    source: Vec3,
    listener: Vec3,
    camera: Vec3,
    camera_right: Vec3,
    receiver_volume: f32,
    radio_volume: f32,
}

impl SrState {
    fn new() -> Self {
        Self {
            size: core::mem::size_of::<Self>() as u32,
            abi: SR_ABI,
            timestamp_ns: monotonic_ns(),
            receiver_volume: 1.0,
            ..Self::default()
        }
    }
}

#[repr(C)]
#[derive(Clone)]
struct SrInfo {
    size: u32,
    abi: u32,
    title: [u8; 512],
    artist: [u8; 512],
    status: [u8; 256],
    captured_frames: u64,
    rendered_frames: u64,
    underruns: u64,
    overruns: u64,
    routed_streams: u32,
    playing: u32,
    artwork_revision: u64,
}

impl Default for SrInfo {
    fn default() -> Self {
        Self {
            size: core::mem::size_of::<Self>() as u32,
            abi: SR_ABI,
            title: [0; 512],
            artist: [0; 512],
            status: [0; 256],
            captured_frames: 0,
            rendered_frames: 0,
            underruns: 0,
            overruns: 0,
            routed_streams: 0,
            playing: 0,
            artwork_revision: 0,
        }
    }
}

#[repr(C)]
struct InsaneSrShm {
    magic: u64,
    version: u32,
    struct_size: u32,

    game_alive: AtomicU32,
    paused: AtomicU32,
    game_heartbeat: AtomicU64,

    state_seq: AtomicU32,
    _pad0: u32,
    state: SrState,

    cmd_write: AtomicU32,
    cmd_read: AtomicU32,
    cmd_ring: [u32; CMD_CAP],

    daemon_ready: AtomicU32,
    info_seq: AtomicU32,
    info: SrInfo,

    logo_width: u32,
    logo_height: u32,
    logo_rgba: [u8; ART_BYTES],

    art_seq: AtomicU32,
    art_valid: u32,
    art_revision: u64,
    art_width: u32,
    art_height: u32,
    art_rgba: [u8; ART_BYTES],
}

struct ShmBridge {
    file: isize,
    mapping: isize,
    ptr: *mut InsaneSrShm,
}

// SAFETY: `InsaneSrShm` is mapped into process memory for the lifetime of `ShmBridge`,
// and all cross-process fields use atomic operations / seqlocks.
unsafe impl Send for ShmBridge {}
unsafe impl Sync for ShmBridge {}

impl ShmBridge {
    fn open(path: &OsStr) -> Option<Self> {
        let mut wide: Vec<u16> = path.encode_wide().collect();
        wide.push(0);
        // Wait briefly if the companion daemon is still initializing the SHM file
        // (up to ~4 s for cold-start / Windows Defender / WIC initialization).
        for attempt in 0..80 {
            let file = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    core::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    0,
                )
            };
            if file == INVALID_HANDLE_VALUE {
                if attempt < 79 {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return None;
            }
            let mapping = unsafe {
                CreateFileMappingW(
                    file,
                    core::ptr::null(),
                    PAGE_READWRITE,
                    0,
                    core::mem::size_of::<InsaneSrShm>() as u32,
                    core::ptr::null(),
                )
            };
            if mapping == 0 {
                unsafe { CloseHandle(file) };
                if attempt < 79 {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return None;
            }
            let view = unsafe {
                MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, core::mem::size_of::<InsaneSrShm>())
            };
            if view.is_null() {
                unsafe {
                    CloseHandle(mapping);
                    CloseHandle(file);
                }
                if attempt < 79 {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return None;
            }
            let ptr = view as *mut InsaneSrShm;
            // Wait up to 2 s for daemon header + logo decode.
            let mut valid = false;
            for _ in 0..40 {
                let shm = unsafe { &*ptr };
                if shm.magic == SHM_MAGIC
                    && shm.version == SHM_VERSION
                    && shm.struct_size as usize == core::mem::size_of::<InsaneSrShm>()
                    && shm.daemon_ready.load(Ordering::Acquire) != 0
                {
                    valid = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !valid {
                unsafe {
                    UnmapViewOfFile(view);
                    CloseHandle(mapping);
                    CloseHandle(file);
                }
                return None;
            }
            unsafe {
                (*ptr).game_heartbeat.store(monotonic_ns(), Ordering::Release);
                (*ptr).game_alive.store(1, Ordering::Release);
            }
            return Some(Self { file, mapping, ptr });
        }
        None
    }

    fn shm(&self) -> &InsaneSrShm {
        // SAFETY: valid for the lifetime of `ShmBridge`.
        unsafe { &*self.ptr }
    }

    fn set_paused(&self, paused: bool) {
        let shm = self.shm();
        shm.paused.store(u32::from(paused), Ordering::Release);
        shm.game_heartbeat.store(monotonic_ns(), Ordering::Release);
    }

    fn publish_state(&self, state: &SrState) {
        let shm = self.shm();
        let seq = shm.state_seq.load(Ordering::Relaxed);
        shm.state_seq.store(seq.wrapping_add(1), Ordering::Release);
        core::sync::atomic::fence(Ordering::Release);
        // SAFETY: seqlock writer holds odd sequence number; single producer (script tick).
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.ptr).state, *state);
        }
        core::sync::atomic::fence(Ordering::Release);
        shm.state_seq.store(seq.wrapping_add(2), Ordering::Release);
        shm.game_heartbeat.store(monotonic_ns(), Ordering::Release);
    }

    fn push_command(&self, cmd: u32) {
        let shm = self.shm();
        let w = shm.cmd_write.load(Ordering::Relaxed);
        let r = shm.cmd_read.load(Ordering::Acquire);
        if w.wrapping_sub(r) as usize >= CMD_CAP {
            return;
        }
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.ptr).cmd_ring[(w as usize) % CMD_CAP], cmd);
        }
        shm.cmd_write.store(w.wrapping_add(1), Ordering::Release);
    }

    fn read_info(&self) -> Option<SrInfo> {
        let shm = self.shm();
        for _ in 0..4 {
            let s1 = shm.info_seq.load(Ordering::Acquire);
            if s1 == 0 || (s1 & 1) != 0 {
                return None;
            }
            // SAFETY: seqlock reader validates `s1 == s2` after copying.
            let copy = unsafe { core::ptr::read_volatile(&raw const (*self.ptr).info) };
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = shm.info_seq.load(Ordering::Acquire);
            if s1 == s2 {
                return Some(copy);
            }
        }
        None
    }

    fn read_logo(&self) -> Option<(u32, u32, Arc<[u8]>)> {
        let shm = self.shm();
        if shm.logo_width != ART_DIM || shm.logo_height != ART_DIM {
            return None;
        }
        Some((shm.logo_width, shm.logo_height, Arc::from(shm.logo_rgba.as_slice())))
    }

    fn read_cover(&self, wanted_revision: u64) -> Option<Option<(u32, u32, Arc<[u8]>)>> {
        let shm = self.shm();
        for _ in 0..4 {
            let s1 = shm.art_seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                continue;
            }
            let rev = unsafe { core::ptr::read_volatile(&raw const (*self.ptr).art_revision) };
            if rev != wanted_revision {
                return None;
            }
            let valid = unsafe { core::ptr::read_volatile(&raw const (*self.ptr).art_valid) };
            let w = unsafe { core::ptr::read_volatile(&raw const (*self.ptr).art_width) };
            let h = unsafe { core::ptr::read_volatile(&raw const (*self.ptr).art_height) };
            let data = if valid != 0 && w == ART_DIM && h == ART_DIM {
                let mut buf = vec![0u8; ART_BYTES];
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (*self.ptr).art_rgba.as_ptr(),
                        buf.as_mut_ptr(),
                        ART_BYTES,
                    );
                }
                Some((w, h, Arc::<[u8]>::from(buf)))
            } else {
                None
            };
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = shm.art_seq.load(Ordering::Acquire);
            if s1 == s2 {
                return Some(data);
            }
        }
        None
    }

    fn mark_shutdown(&self) {
        let shm = self.shm();
        shm.paused.store(1, Ordering::Release);
        shm.game_alive.store(0, Ordering::Release);
    }
}

impl Drop for ShmBridge {
    fn drop(&mut self) {
        self.mark_shutdown();
        unsafe {
            UnmapViewOfFile(self.ptr as *const core::ffi::c_void);
            CloseHandle(self.mapping);
            CloseHandle(self.file);
        }
    }
}

fn monotonic_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

// ---------------------------------------------------------------------------
// Input handling (ported from PengVIn `input.rs`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Input {
    keys: [bool; 5],
    pads: [bool; 2],
    queue: VecDeque<(u32, u64)>,
    power: bool,
}

impl Input {
    fn push(&mut self, command: u32, now: u64) {
        if self.queue.len() < 32 {
            self.queue.push_back((command, now));
        }
    }

    fn keys(&mut self, held: &[u8], now: u64) {
        let ctrl = [0x11, 0xa2, 0xa3].iter().any(|v| held.contains(v));
        let shift = [0x10, 0xa0, 0xa1].iter().any(|v| held.contains(v));
        let alt = [0x12, 0xa4, 0xa5].iter().any(|v| held.contains(v));
        for (i, (key, command)) in [
            (b'L', SR_NEXT),
            (b'J', SR_PREVIOUS),
            (b'K', SR_TOGGLE),
            (b'H', 6),
            (b'P', 7),
        ]
            .into_iter()
            .enumerate()
        {
            let down = held.contains(&key)
                && match command {
                    SR_NEXT | SR_PREVIOUS => true,
                    SR_TOGGLE => ctrl && alt,
                    _ => ctrl && shift,
                };
            if down && !self.keys[i] {
                self.push(command, now);
            }
            self.keys[i] = down;
        }
    }

    fn pad(&mut self, buttons: u32, now: u64) {
        // GameInput bitmasks: A = 1 << 2 (0x4), B = 1 << 3 (0x8), X = 1 << 4 (0x10).
        self.power = buttons & (1 << 2) != 0;
        for (i, mask) in [1u32 << 3, 1u32 << 4].into_iter().enumerate() {
            let down = buttons & mask != 0;
            if down && !self.pads[i] {
                self.push(i as u32 + 1, now);
            }
            self.pads[i] = down;
        }
    }

    fn drain(&mut self, now: u64, eligible: bool) -> Vec<u32> {
        self.queue
            .drain(..)
            .filter_map(|(command, at)| {
                (eligible && now >= at && now - at <= 250_000_000).then_some(command)
            })
            .collect()
    }
}

fn in_view() -> bool {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd == 0 {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid == std::process::id()
}

fn poll_host_input(input: &mut Input, now: u64, focused: bool) {
    if !focused {
        input.drain(now, false);
        input.keys(&[], now);
        input.pad(0, now);
        return;
    }
    const WATCHED: [u8; 8] = [0x11, 0x10, 0x12, b'L', b'J', b'K', b'H', b'P'];
    let mut held = [0u8; 8];
    let mut len = 0usize;
    for &vk in &WATCHED {
        if unsafe { GetAsyncKeyState(i32::from(vk)) } < 0 {
            held[len] = vk;
            len += 1;
        }
    }
    input.keys(&held[..len], now);
    let buttons = larp_hle::modules::gameinput::physical_pad_buttons();
    input.pad(buttons, now);
}

// ---------------------------------------------------------------------------
// Vehicle & PersonalRadio state machines (ported from `receiver.rs` & `PersonalRadio.h`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Vehicle {
    selected: bool,
}

impl Vehicle {
    fn apply(&mut self, state: &mut SrState, seated: bool, ours: bool, powered: bool) {
        state.flags &= !(SR_INTERIOR | SR_POWERED);
        if seated {
            self.selected = ours;
            state.flags |= SR_INTERIOR;
            if ours && powered {
                state.flags |= SR_POWERED;
            }
        }
        if self.selected {
            state.flags |= SR_SELECTED;
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FootMode {
    #[default]
    Off,
    Headgear,
    Portable,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PortableStation {
    #[default]
    Unknown,
    Ours,
    Other,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PowerPrompt {
    #[default]
    Unknown,
    TurnOn,
    TurnOff,
}

#[derive(Clone, Copy, Default)]
struct Hints {
    station: u32,
    prompt: u32,
    volume: u32,
    style_off: u32,
    label_at: u64,
    prompt_at: u64,
}

fn portable_prompt(text: &[u8]) -> (u32, u32) {
    let mut words = [0u8; 128];
    let mut len = 0usize;
    for &b in text {
        if b == 0 || len + 1 >= words.len() {
            break;
        }
        let ch = if b.is_ascii_uppercase() { b + (b'a' - b'A') } else { b };
        if ch.is_ascii_lowercase() {
            words[len] = ch;
            len += 1;
        } else if len > 0 && words[len - 1] != b' ' {
            words[len] = b' ';
            len += 1;
        }
    }
    if len > 0 && words[len - 1] == b' ' {
        len -= 1;
    }
    let s = &words[..len];
    if s == b"turn on" || s == b"encender" {
        return (PowerPrompt::TurnOn as u32, 0);
    }
    if s == b"turn off" || s == b"apagar" {
        return (PowerPrompt::TurnOff as u32, 0);
    }
    let mut setting: Option<&[u8]> = None;
    let mut cur = s;
    while !cur.is_empty() {
        if let Some(rest) = cur.strip_prefix(b"volume ") {
            setting = Some(rest);
            break;
        }
        if let Some(rest) = cur.strip_prefix(b"volumen ") {
            setting = Some(rest);
            break;
        }
        let Some(pos) = cur.iter().position(|&c| c == b' ') else {
            break;
        };
        cur = &cur[pos + 1..];
    }
    let Some(setting) = setting else {
        return (0, 0);
    };
    if matches!(setting, b"high" | b"loud" | b"alto") {
        (0, 100)
    } else if matches!(setting, b"medium" | b"mid" | b"normal" | b"medio") {
        (0, 60)
    } else if matches!(setting, b"low" | b"quiet" | b"bajo") {
        (0, 30)
    } else {
        (0, 0)
    }
}

#[derive(Default)]
struct PortableSelector {
    idle_since: u64,
    started: u64,
    previous: bool,
    pending: bool,
    playing: bool,
}

impl PortableSelector {
    fn update(&mut self, now: u64, idle: bool, preview: bool, cancel: bool, resume: bool) -> bool {
        let rising = preview && !self.previous;
        self.previous = preview;
        if !idle || cancel {
            self.idle_since = 0;
            self.pending = false;
            self.playing = false;
            return false;
        }
        if self.idle_since == 0 {
            self.idle_since = now;
        }
        if resume && preview && !self.playing {
            self.pending = false;
            self.playing = true;
            return true;
        }
        if !preview {
            self.pending = false;
            self.playing = false;
        } else if rising && now.saturating_sub(self.idle_since) >= 800 {
            self.pending = true;
            self.started = now;
        }
        if self.pending && now.saturating_sub(self.started) >= 650 {
            self.pending = false;
            self.playing = true;
            return true;
        }
        false
    }
}

#[derive(Default)]
struct PortablePower {
    off: bool,
    held: bool,
    previous_prompt: PowerPrompt,
}

impl PortablePower {
    fn update(&mut self, candidate: bool, active: bool, prompt: PowerPrompt, button: bool, age: u64) -> bool {
        let pressed = button && !self.held;
        self.held = button;
        if !candidate {
            self.off = false;
            self.previous_prompt = PowerPrompt::Unknown;
            return false;
        }
        if prompt == PowerPrompt::TurnOn {
            self.off = true;
        } else if prompt == PowerPrompt::TurnOff && self.previous_prompt == PowerPrompt::TurnOn {
            self.off = false;
        } else if active && pressed && age <= 450 {
            self.off = true;
        }
        self.previous_prompt = prompt;
        self.off
    }
}

#[derive(Default)]
struct OnFoot {
    stable: u32,
    other_frames: u32,
    mode: FootMode,
    linked: bool,
    headgear_detuned: bool,
}

impl OnFoot {
    fn step(&mut self, selected: bool, retuning: bool, other_station: bool, receiver_off: bool, key: FootMode) -> bool {
        if key != FootMode::Off {
            let stop = key == self.mode;
            *self = Self::default();
            if !stop {
                self.mode = key;
                self.linked = selected;
            }
            return stop && key == FootMode::Headgear;
        }
        if retuning {
            self.stable = 0;
            return false;
        }
        if !selected {
            if self.mode == FootMode::Headgear {
                if other_station {
                    self.mode = FootMode::Off;
                    self.linked = false;
                    self.headgear_detuned = true;
                } else if self.linked && receiver_off {
                    *self = Self::default();
                    self.other_frames = 10;
                    return true;
                }
            } else if self.linked {
                *self = Self::default();
            }
            if self.other_frames < 10 {
                self.other_frames += 1;
            }
            self.stable = 0;
            return false;
        }
        if self.mode != FootMode::Off {
            self.linked = true;
            return false;
        }
        if (self.headgear_detuned || self.other_frames >= 10) && {
            self.stable += 1;
            self.stable >= 3
        } {
            self.mode = FootMode::Headgear;
            self.linked = true;
            self.headgear_detuned = false;
            self.stable = 0;
            self.other_frames = 0;
        }
        false
    }

    fn headgear_muted(&self, selected: bool, other_station: bool) -> bool {
        !selected
            && (self.headgear_detuned || (self.mode == FootMode::Headgear && (self.linked || other_station)))
    }
}

struct PersonalRadio {
    foot: OnFoot,
    portable: PortableSelector,
    power: PortablePower,
    anchor: Vec3,
    volume: u32,
    has_anchor: bool,
    was_off: bool,
    confirmed_off: bool,
}

impl Default for PersonalRadio {
    fn default() -> Self {
        Self {
            foot: OnFoot::default(),
            portable: PortableSelector::default(),
            power: PortablePower::default(),
            anchor: Vec3::default(),
            volume: 100,
            has_anchor: false,
            was_off: false,
            confirmed_off: false,
        }
    }
}

struct PersonalInput {
    now_ms: u64,
    eligible: bool,
    native_on_foot: bool,
    tuner_idle: bool,
    selected: bool,
    retuning: bool,
    paused: bool,
    power_button: bool,
    other_station: bool,
    headgear_receiver_off: bool,
    shortcut: FootMode,
    hints: Hints,
}

impl PersonalRadio {
    fn current(&self) -> FootMode {
        if self.portable.playing {
            FootMode::Portable
        } else {
            self.foot.mode
        }
    }

    fn recent(now: u64, tick: u64) -> bool {
        tick != 0 && now >= tick && now - tick <= 450
    }

    fn station_hint(v: u32) -> PortableStation {
        match v {
            1 => PortableStation::Ours,
            2 => PortableStation::Other,
            _ => PortableStation::Unknown,
        }
    }

    fn prompt_hint(v: u32) -> PowerPrompt {
        match v {
            1 => PowerPrompt::TurnOn,
            2 => PowerPrompt::TurnOff,
            _ => PowerPrompt::Unknown,
        }
    }

    fn listen_for_power(&self, input: &PersonalInput) -> bool {
        input.native_on_foot
            && input.tuner_idle
            && !input.retuning
            && self.foot.mode == FootMode::Off
            && Self::station_hint(input.hints.station) == PortableStation::Ours
    }

    fn poll_power_button(&self, input: &PersonalInput) -> bool {
        self.portable.playing
            && self.listen_for_power(input)
            && Self::prompt_hint(input.hints.prompt) == PowerPrompt::TurnOff
            && Self::recent(input.now_ms, input.hints.label_at)
            && Self::recent(input.now_ms, input.hints.prompt_at)
    }

    fn apply(&mut self, input: &PersonalInput, state: &mut SrState) {
        let placed = self.step(input);
        if placed {
            let p = state.listener;
            self.has_anchor = p.x.is_finite() && p.y.is_finite() && p.z.is_finite();
            if self.has_anchor {
                self.anchor = p;
            }
        }
        let headgear_muted = self.current() != FootMode::Portable
            && self.foot.headgear_muted(input.selected, input.other_station);
        if headgear_muted {
            state.flags &= !SR_SELECTED;
        } else if self.current() != FootMode::Off {
            state.flags &= !SR_INTERIOR;
            state.flags |= SR_SELECTED
                | SR_POWERED
                | if self.current() == FootMode::Headgear {
                    SR_HEADPHONES
                } else {
                    SR_PORTABLE
                };
            state.source = self.anchor;
            state.receiver_volume = if self.current() == FootMode::Portable {
                self.volume as f32 / 100.0
            } else {
                1.0
            };
        }
        if self.confirmed_off {
            state.flags |= SR_SELECTED;
            state.flags &= !SR_POWERED;
        }
    }

    fn step(&mut self, input: &PersonalInput) -> bool {
        if input.paused {
            return false;
        }
        if !input.eligible {
            *self = Self::default();
            return false;
        }
        let prev_device = self.current();
        let was_portable = self.portable.playing;
        let candidate = self.listen_for_power(input);
        let previously_off = self.power.off || self.was_off;
        let age = if input.hints.label_at != 0 && input.now_ms >= input.hints.label_at {
            input.now_ms - input.hints.label_at
        } else {
            u64::MAX
        };
        let blocked = self.power.update(
            candidate,
            was_portable,
            Self::prompt_hint(input.hints.prompt),
            input.power_button && self.poll_power_button(input),
            age,
        );
        let off = blocked || input.hints.style_off != 0;
        let restore = candidate && previously_off && !off && self.has_anchor;
        let placed = self.portable.update(
            input.now_ms,
            input.native_on_foot
                && input.tuner_idle
                && !input.retuning
                && self.foot.mode == FootMode::Off,
            candidate && !off,
            input.shortcut != FootMode::Off,
            restore,
        );
        let command = if input.shortcut == FootMode::Portable && was_portable {
            FootMode::Off
        } else {
            input.shortcut
        };
        let headgear_off = self.foot.step(
            input.selected,
            input.retuning || !input.native_on_foot,
            input.other_station,
            input.headgear_receiver_off,
            command,
        );
        let device = self.current();
        if device != FootMode::Off || input.other_station {
            self.confirmed_off = false;
        } else if headgear_off || (prev_device == FootMode::Portable && !input.retuning) {
            self.confirmed_off = true;
        }
        if (candidate || device == FootMode::Portable)
            && Self::station_hint(input.hints.station) == PortableStation::Ours
            && input.hints.volume != 0
        {
            self.volume = input.hints.volume;
        }
        if !candidate && self.current() != FootMode::Portable {
            self.volume = 100;
        }
        self.was_off = candidate && off;
        if self.current() != FootMode::Portable && !candidate {
            self.has_anchor = false;
        }
        (placed && !restore) || (command == FootMode::Portable && self.foot.mode == FootMode::Portable)
    }
}

// ---------------------------------------------------------------------------
// Title 1.0.2.1 memory & native contracts
// ---------------------------------------------------------------------------

const IMAGE_SIZE_1_0_2_1: usize = 0x0b06_d000;
const TIMESTAMP_1_0_2_1: u32 = 1_794_606_036;

const SCRIPT_INTERPRET: usize = 0x3de_2550;
const SCRIPT_INTERPRET_HEAD: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8,
    0x04, 0x00, 0x00,
];
const FRAME_NUMBER: usize = 0xa94_37ac;
const PLAYER_PED: usize = 0xab5_6e38;
const THREAD_CALLS: usize = 0x60;

const WKTT_KEY: u32 = 0x8aa1_5692;
const STATION_KEY: u32 = 0x5350_4f54;
const STOCK_COUNT: usize = 141;
const STOCK_UNLOCKED: usize = 22;
const TABLE_BYTES: usize = (STOCK_COUNT + 1) * 8;
const MANAGER_RVA: usize = 0xab5_cdf8;

const LOOKUP_RVA: usize = 0x4f_fe10;
const LOOKUP_SIG: &[u8] = &[
    0x56, 0x48, 0x83, 0xec, 0x20, 0x89, 0xc8, 0xf7, 0xd0, 0xa9, 0xff, 0xff, 0x3f, 0,
];

const LAYOUT_RVA: usize = 0x530_d5e0;
const LAYOUT_HEAD: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
const WIDGET_UPDATE_RVA: usize = 0x22b_8850;
const WIDGET_UPDATE_HEAD: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x30];

// Verified 1.0.2.1 script native handler RVAs (from PengVIn `native_catalog.rs`).
const NATIVE_GET_NUM_UNLOCKED_RADIO_STATIONS: usize = 0x04BF_4630;
const NATIVE_GET_PLAYER_RADIO_STATION_INDEX: usize = 0x04BF_4920;
const NATIVE_GET_RADIO_STATION_NAME: usize = 0x04BF_4A40;
const NATIVE_IS_RADIO_RETUNING: usize = 0x04BF_66A0;
const NATIVE_PLAYER_PED_ID: usize = 0x0450_4480;
const NATIVE_IS_PED_SITTING_IN_ANY_VEHICLE: usize = 0x04BF_6260;
const NATIVE_GET_VEHICLE_PED_IS_USING: usize = 0x04BF_5050;
const NATIVE_DOES_ENTITY_EXIST: usize = 0x03C0_7510;
const NATIVE_GET_ENTITY_COORDS: usize = 0x03C0_9D00;
const NATIVE_IS_PED_ON_FOOT: usize = 0x04BD_1280;
const NATIVE_GET_LOCAL_PLAYER_RADIO_IS_ON: usize = 0x04BF_4590;
const NATIVE_IS_ANY_SPEECH_OR_CONVERSATION_PLAYING: usize = 0x04BF_5520;
const NATIVE_IS_CINEMATIC_CAM_RENDERING: usize = 0x03CD_3D20;

const SIGNATURES: &[(usize, &[u8])] = &[
    (SCRIPT_INTERPRET, &SCRIPT_INTERPRET_HEAD),
    (LOOKUP_RVA, LOOKUP_SIG),
    (LAYOUT_RVA, &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x8b]),
    (0x530_d3f2, &[0x48, 0x89, 0xf1, 0xe8, 0xe6, 0x01, 0x00, 0x00]),
    (0x530_d61d, &[0x48, 0x8b, 0x86, 0xe8, 0x12, 0x00, 0x00, 0x48, 0x8b, 0x0c, 0xf8]),
    (WIDGET_UPDATE_RVA, &[0x56, 0x48, 0x83, 0xec, 0x30, 0x8b, 0x02, 0x3d, 0x31, 0xca, 0x44, 0x68]),
    (0x0b8_4d20, &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0xe8, 0x23, 0x03, 0, 0]),
    (
        0x53a_58c0,
        &[
            0x89, 0xc8, 0x48, 0x8d, 0x15, 0xcb, 0x05, 0xb7, 0x04, 0x8b, 0x04, 0x82, 0xc4, 0xe1,
            0xfa, 0x2a, 0xc0, 0xc5, 0xfa, 0x59, 0x05, 0x07, 0x61, 0xdb, 0x00, 0x8b, 0x05, 0xcd,
            0x05, 0xb7, 0x04, 0xc4, 0xe1, 0xf2, 0x2a, 0xc8, 0xc5, 0xfa, 0x59, 0xc1, 0xc3,
        ],
    ),
    (0x615_b9e0, &[0x0b, 0xd7, 0x23, 0x3c]),
    (
        0x57f_9a25,
        &[
            0x8b, 0x42, 0x34, 0x48, 0x89, 0xd6, 0x89, 0x05, 0x63, 0xc4, 0x71, 0x04, 0xc4, 0xe3,
            0x79, 0x04, 0x42, 0x38, 0x27, 0xc5, 0xf8, 0x11, 0x05, 0x58, 0xc4, 0x71, 0x04, 0x8b,
            0x42, 0x30, 0x89, 0x05, 0x63, 0xc4, 0x71, 0x04,
        ],
    ),
    (0x031_7c8e, &[0xb9, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x28, 0xdc, 0x08, 0x05]),
    (0x4c0_8390, &[0x48, 0x8b, 0x05, 0x61, 0x4a, 0xf5, 0x05, 0x8b, 0x80, 0x64, 0x09, 0, 0, 0xc3]),
    (
        0x533_5960,
        &[
            0x39, 0x91, 0x40, 0x08, 0, 0, 0x76, 0x08, 0x89, 0xd0, 0x48, 0x8b, 0x44, 0xc1, 0x40,
            0xc3, 0x31, 0xc0, 0xc3,
        ],
    ),
    (0x4f9_7130, &[0xba, 0x10, 0, 0, 0, 0xe9, 0x36, 0x50, 0xe0, 0xff]),
    (
        0x198_4410,
        &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38, 0xc5, 0xf8, 0x29, 0x74, 0x24,
            0x20, 0x48, 0x89, 0xd7, 0x48, 0x89, 0xce, 0xe8,
        ],
    ),
    (
        0x242_ecb0,
        &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x80, 0,
            0, 0, 0xc5, 0xf9, 0x7f, 0x7c, 0x24, 0x70, 0xc5,
        ],
    ),
    (
        0x198_43c9,
        &[
            0x48, 0x63, 0x87, 0x40, 0x08, 0, 0, 0x8d, 0x48, 0x01, 0x89, 0x8f, 0x40, 0x08, 0, 0,
            0x4c, 0x89, 0x64, 0xc7, 0x40,
        ],
    ),
    (
        0x000_4b40,
        &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x69,
            0x1c, 0x48,
        ],
    ),
    (
        0x4d9_dab0,
        &[
            0x48, 0x8b, 0x01, 0xff, 0x49, 0x10, 0x75, 0x2a, 0x49, 0xb8, 0, 0, 0, 0, 0xff, 0xff,
        ],
    ),
    (0x035_0170, &[0x56, 0x48, 0x83, 0xec, 0x20, 0xe8, 0x56, 0x71, 0x0e, 0x00]),
    (0x1be_5130, &[0x0f, 0xb6, 0x41, 0x30, 0x49, 0x89, 0xc8, 0x83, 0xf8, 0x02, 0x75, 0x08]),
    (0x4c0_83d2, &[0x8a, 0x80, 0xd7, 0x03, 0, 0]),
    (0x4c0_87fe, &[0x48, 0x8b, 0x80, 0xc0, 0x01, 0, 0, 0x48, 0x85, 0xc0]),
    (0x005_5580, &[0xe8, 0x6b, 0xe0, 0x0c, 0x05, 0x84, 0xc0, 0x74, 0x38]),
    (0x512_35f0, &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x85, 0xc9, 0x74, 0x3f]),
    (0x512_3651, &[0x8b, 0x80, 0x00, 0x02, 0x00, 0x00, 0x85, 0xc0, 0x0f, 0x45, 0xf8]),
    (
        0x520_bd90,
        &[
            0xc5, 0xf9, 0x6f, 0x15, 0xd8, 0x11, 0xe2, 0x04, 0xc5, 0xfc, 0x10, 0x05, 0xb0, 0x11,
            0xe2, 0x04, 0xc5, 0xfc, 0x10, 0x1d, 0x98, 0x11, 0xe2, 0x04,
        ],
    ),
    (0x006_e640, &[0x56, 0x66, 0x85, 0xd2, 0x74, 0x57, 0x0f, 0xb7, 0xd2]),
    (0x4ec_8b50, &[0x48, 0x8b, 0x05, 0x81, 0x20, 0xad, 0x04, 0xc3]),
    (0x4df_8430, &[0x48, 0x8d, 0x41, 0x18, 0xc3]),
    (
        0x119_a790,
        &[
            0x0f, 0xb7, 0x50, 0x28, 0x48, 0x8b, 0x48, 0x20, 0x41, 0xb8, 0x88, 0xb4, 0x46, 0x86,
        ],
    ),
    (
        0x119_a7b6,
        &[
            0x0f, 0xb7, 0x50, 0x28, 0x48, 0x8b, 0x48, 0x20, 0x41, 0xb8, 0xd2, 0x6a, 0xc4, 0x01,
        ],
    ),
    (
        0x012_ac20,
        &[
            0x48, 0x8b, 0x05, 0xb1, 0xff, 0x86, 0x09, 0x0f, 0xb7, 0x50, 0x28, 0x41, 0xb8, 0x9c,
            0x0e, 0x79, 0x2c, 0x48, 0x8b, 0x48, 0x20, 0xe9, 0x76, 0xdb, 0xfb, 0xff,
        ],
    ),
    (0x00e_87b0, &[0x56, 0x66, 0x85, 0xd2, 0x74, 0x57, 0x0f, 0xb7, 0xd2]),
    (0x522_9600, &[0x80, 0xf9, 0x02, 0x0f, 0x94, 0xc0, 0xc3]),
];

struct Host {
    base: usize,
    image_size: usize,
}

impl Host {
    #[inline]
    fn valid_user_addr(addr: usize, len: usize) -> bool {
        addr >= 0x1_0000 && addr.checked_add(len).is_some_and(|end| end < 0x7fff_ffff_0000)
    }

    fn bytes_safe(&self, address: usize, out: &mut [u8]) -> Option<()> {
        if !Self::valid_user_addr(address, out.len()) {
            return None;
        }
        let mut read = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const core::ffi::c_void,
                out.as_mut_ptr() as *mut core::ffi::c_void,
                out.len(),
                &mut read,
            )
        };
        (ok != 0 && read == out.len()).then_some(())
    }

    fn bytes(&self, address: usize, out: &mut [u8]) -> Option<()> {
        if !Self::valid_user_addr(address, out.len()) {
            return None;
        }
        // SAFETY: synchronous title-thread read of validated live title memory.
        unsafe {
            core::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), out.len());
        }
        Some(())
    }

    fn u8(&self, a: usize) -> Option<u8> {
        let mut b = [0u8; 1];
        self.bytes(a, &mut b)?;
        Some(b[0])
    }

    fn u16(&self, a: usize) -> Option<u16> {
        let mut b = [0u8; 2];
        self.bytes(a, &mut b)?;
        Some(u16::from_le_bytes(b))
    }

    fn u32(&self, a: usize) -> Option<u32> {
        let mut b = [0u8; 4];
        self.bytes(a, &mut b)?;
        Some(u32::from_le_bytes(b))
    }

    fn u64(&self, a: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        self.bytes(a, &mut b)?;
        Some(u64::from_le_bytes(b))
    }

    fn ptr(&self, a: usize) -> Option<usize> {
        self.u64(a).map(|v| v as usize).filter(|&v| Self::valid_user_addr(v, 8))
    }

    fn u8_safe(&self, a: usize) -> Option<u8> {
        let mut b = [0u8; 1];
        self.bytes_safe(a, &mut b)?;
        Some(b[0])
    }

    fn u16_safe(&self, a: usize) -> Option<u16> {
        let mut b = [0u8; 2];
        self.bytes_safe(a, &mut b)?;
        Some(u16::from_le_bytes(b))
    }

    fn u32_safe(&self, a: usize) -> Option<u32> {
        let mut b = [0u8; 4];
        self.bytes_safe(a, &mut b)?;
        Some(u32::from_le_bytes(b))
    }

    fn ptr_safe(&self, a: usize) -> Option<usize> {
        let mut b = [0u8; 8];
        self.bytes_safe(a, &mut b)?;
        let v = u64::from_le_bytes(b) as usize;
        Self::valid_user_addr(v, 8).then_some(v)
    }

    fn write(&self, address: usize, bytes: &[u8]) -> Option<()> {
        if !Self::valid_user_addr(address, bytes.len()) {
            return None;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len());
        }
        Some(())
    }

    fn matches(&self, rva: usize, expected: &[u8]) -> bool {
        if rva.checked_add(expected.len()).is_none_or(|end| end > self.image_size) {
            return false;
        }
        let actual = unsafe { core::slice::from_raw_parts((self.base + rva) as *const u8, expected.len()) };
        actual == expected
    }

    fn call0(&self, rva: usize) -> u64 {
        let f: unsafe extern "win64" fn() -> u64 = unsafe { core::mem::transmute(self.base + rva) };
        unsafe { f() }
    }

    fn call1(&self, rva: usize, a0: u64) -> u64 {
        let f: unsafe extern "win64" fn(u64) -> u64 = unsafe { core::mem::transmute(self.base + rva) };
        unsafe { f(a0) }
    }

    fn call2(&self, rva: usize, a0: u64, a1: u64) -> u64 {
        let f: unsafe extern "win64" fn(u64, u64) -> u64 = unsafe { core::mem::transmute(self.base + rva) };
        unsafe { f(a0, a1) }
    }

    fn native(&self, rva: usize, arguments: &[u64]) -> [u64; 4] {
        #[repr(C)]
        struct NativeContext {
            args: *mut u64,
            ret: *mut u64,
            argc: i32,
            retc: u32,
        }
        #[repr(align(32))]
        struct Scratch<const N: usize>([u64; N]);
        let mut args = Scratch([0u64; 32]);
        args.0[..arguments.len()].copy_from_slice(arguments);
        let mut ret = Scratch([0u64; 16]);
        let mut ctx = NativeContext {
            args: args.0.as_mut_ptr(),
            ret: ret.0.as_mut_ptr(),
            argc: arguments.len() as i32,
            retc: 4,
        };
        let handler: unsafe extern "win64" fn(*mut NativeContext) =
            unsafe { core::mem::transmute(self.base + rva) };
        unsafe { handler(&mut ctx) };
        [ret.0[0], ret.0[1], ret.0[2], ret.0[3]]
    }

    fn lock(&self) -> RadioLock<'_> {
        self.call1(0x4b40, (self.base + 0xaad_44e0) as u64);
        RadioLock(self)
    }

    fn radio_volume(&self) -> Option<f32> {
        let radio = self.u32(self.base + 0x9f1_5e98)?;
        let master = self.u32(self.base + 0x9f1_5eac)?;
        if radio > 10 || master > 10 {
            return None;
        }
        Some((radio as f32 * 0.01) * master as f32)
    }

    /// Guarded reads (`ReadProcessMemory`): safe to call from the background pause monitor thread.
    fn paused(&self) -> Option<bool> {
        let manager = self.ptr_safe(self.base + 0x999_abd8)?;
        let table = self.ptr_safe(manager + 0x20)?;
        let count = self.u16_safe(manager + 0x28)? as usize;
        if count == 0 || count > 1024 {
            return None;
        }
        let mut paused = false;
        for key in [0x8646_b488u32, 0x01c4_6ad2u32] {
            let (mut first, mut end) = (0, count);
            while first < end {
                let mid = first + (end - first) / 2;
                if self.u32_safe(table + mid * 16)? < key {
                    first = mid + 1;
                } else {
                    end = mid;
                }
            }
            if first == count || self.u32_safe(table + first * 16)? != key {
                continue;
            }
            let app = self.ptr_safe(table + first * 16 + 8)?;
            let vtable = self.ptr_safe(app)?;
            if self.ptr_safe(vtable + 0x28)? != self.base + 0x4df_8430 {
                return None;
            }
            paused |= self.u8_safe(app + 0x3a)? >= 2;
        }
        if self.ptr_safe(manager + 0x20)? != table || self.u16_safe(manager + 0x28)? as usize != count {
            return None;
        }
        Some(paused)
    }
}

struct RadioLock<'a>(&'a Host);
impl Drop for RadioLock<'_> {
    fn drop(&mut self) {
        self.0.call1(0x4d9_dab0, (self.0.base + 0xaad_44e0) as u64);
    }
}

// ---------------------------------------------------------------------------
// Station label detour (`0x4ffe10`, ported from `station_label.rs`)
// ---------------------------------------------------------------------------

#[repr(C)]
struct LocalizedText {
    vtable: usize,
    text: usize,
}

static LABEL_OBJECT: OnceLock<LocalizedText> = OnceLock::new();
static LABEL_AFTER_STUB: OnceLock<usize> = OnceLock::new();
static LABEL_UTF8: &[u8] = b"Spotify\0";
static LABEL_UTF16: [u16; 8] = [83, 112, 111, 116, 105, 102, 121, 0];

thread_local! {
    static LABEL_RETURNS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" fn station_label_before(regs: *mut Regs) {
    let regs = unsafe { &mut *regs };
    if regs.rdx as u32 == STATION_KEY {
        if let Some(&stub) = LABEL_AFTER_STUB.get() {
            regs.rdx = WKTT_KEY as u64;
            let orig_ret = regs.ret;
            LABEL_RETURNS.with(|s| s.borrow_mut().push(orig_ret));
            regs.ret = stub as u64;
        }
    }
}

unsafe extern "C" fn station_label_after(rax: *mut u64, ret: *mut u64) {
    let orig_ret = LABEL_RETURNS.with(|s| s.borrow_mut().pop().unwrap_or(0));
    unsafe { *ret = orig_ret };
    if let Some(host) = HOST.get() {
        let obj = unsafe { *rax } as usize;
        if let Some(label) = get_or_make_label(host, obj) {
            unsafe { *rax = label as *const LocalizedText as u64 };
        }
    }
}

fn get_or_make_label(h: &Host, object: usize) -> Option<&'static LocalizedText> {
    if let Some(label) = LABEL_OBJECT.get() {
        return Some(label);
    }
    let value = make_label(h, object)?;
    Some(LABEL_OBJECT.get_or_init(|| value))
}

fn make_label(h: &Host, object: usize) -> Option<LocalizedText> {
    let vtable = h.ptr(object)?;
    let end = h.base.checked_add(h.image_size)?;
    if !(h.base..end.checked_sub(16)?).contains(&vtable) {
        return None;
    }
    let getter = h.ptr(vtable + 8)?;
    if !(h.base..end).contains(&getter) {
        return None;
    }
    let text_ptr = h.ptr(object + 8)?;
    const NAMES: &[&str] = &[
        "WKTT",
        "NSLV",
        "WKTT (Sabemos la verdad)",
        "~fo|FontName=$font7~WKTT~fo~",
        "洞若观火",
        "真相大揭秘",
    ];
    let mut utf8 = Vec::new();
    for i in 0..128 {
        let b = h.u8(text_ptr + i)?;
        if b == 0 {
            break;
        }
        utf8.push(b);
    }
    let text = if NAMES.iter().any(|name| name.as_bytes() == utf8) {
        LABEL_UTF8.as_ptr() as usize
    } else {
        let mut utf16 = Vec::new();
        for i in 0..128 {
            let word = h.u16(text_ptr + i * 2)?;
            if word == 0 {
                break;
            }
            utf16.push(word);
        }
        let decoded = String::from_utf16(&utf16).ok()?;
        if !NAMES.contains(&decoded.as_str()) {
            return None;
        }
        LABEL_UTF16.as_ptr() as usize
    };
    Some(LocalizedText { vtable, text })
}

// ---------------------------------------------------------------------------
// Radio wheel geometry, artwork overlay, and UI metadata binding
// ---------------------------------------------------------------------------

const SCREEN: u32 = 0x2c79_0e9c;
const CLASS_TEXT: usize = 0x61a_2c90;
const CLASS_IMAGE: usize = 0x619_dba0;
const CLASS_LIST: usize = 0x631_b060;
const NAME_MEDIA: u32 = 0xf73e_c61a;
const NAME_SONG: u32 = 0x9809_dd82;
const NAME_ARTIST: u32 = 0x9cd9_cb41;
const PROP_TEXT: u32 = 0xb5a7_cd47;
const PROP_RAW: u32 = 0x6844_ca32;
const FIELD_NAMES: [u32; 3] = [NAME_MEDIA, NAME_SONG, NAME_ARTIST];

#[derive(Clone, Copy, Default)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn read(h: &Host, widget: usize) -> Option<Self> {
        let mut bytes = [0u8; 16];
        h.bytes(widget + 0x118, &mut bytes)?;
        let f: [f32; 4] = std::array::from_fn(|i| {
            f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
        });
        f.iter()
            .all(|v| v.is_finite() && v.abs() < 100_000.0)
            .then_some(Self {
                x: f[2],
                y: f[3],
                w: f[0],
                h: f[1],
            })
    }

    fn normalized(self, root: Self) -> Option<Self> {
        (root.w > 0.0 && root.h > 0.0 && self.w > 0.0 && self.h > 0.0).then_some(Self {
            x: self.x / root.w,
            y: self.y / root.h,
            w: self.w / root.w,
            h: self.h / root.h,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct WheelTile {
    rect: Rect,
    clip: Rect,
    selected: bool,
    visible: bool,
    at_ns: u64,
}

struct WidgetRegistry {
    context: usize,
    slots: usize,
    count: usize,
    fields: [Option<usize>; 3],
    list: usize,
    images: Vec<usize>,
}

struct WrittenText {
    context: usize,
    slots: usize,
    index: usize,
    widget: usize,
    original: Vec<u8>,
    value: Vec<u8>,
}

struct UiState {
    on_foot: bool,
    powered: bool,
    info: SrInfo,
    hints: Hints,
}

struct ArtState {
    logo: Option<(u32, u32, Arc<[u8]>)>,
    cover_revision: u64,
    cover: Option<(u32, u32, Arc<[u8]>)>,
    flags: u32,
    tile: WheelTile,
}

impl ArtState {
    fn current_image(&self) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        if radio_on(self.flags)
            && let Some((w, h, ref rgba)) = self.cover
        {
            return Some((self.cover_revision.wrapping_add(0x1000_0000), w, h, rgba.clone()));
        }
        let (w, h, rgba) = self.logo.as_ref()?;
        Some((1, *w, *h, rgba.clone()))
    }
}

static UI: Mutex<Option<UiState>> = Mutex::new(None);
static ART: Mutex<Option<ArtState>> = Mutex::new(None);

thread_local! {
    static WIDGET_REG: RefCell<Option<WidgetRegistry>> = const { RefCell::new(None) };
    static SETTING_WIDGET: Cell<bool> = const { Cell::new(false) };
    static WRITTEN: RefCell<[Option<WrittenText>; 3]> = const { RefCell::new([None, None, None]) };
}

fn check_widget(h: &Host, r: &WidgetRegistry, index: usize, class: usize, name: u32) -> Option<usize> {
    if index >= r.count {
        return None;
    }
    let w = h.ptr(r.slots + index * 8)?;
    (h.ptr(w)? == h.base + class
        && h.u32(w + 0x80)? == SCREEN
        && h.u32(w + 0x130)? == index as u32
        && h.u32(w + 0x134)? == name)
        .then_some(w)
}

fn wheel_fields(h: &Host, context: usize, slots: usize, count: usize) -> Option<[Option<usize>; 3]> {
    if h.u32(h.ptr(slots)? + 0x80)? != SCREEN {
        return None;
    }
    WIDGET_REG.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(r) = cache.as_ref()
            && (r.context, r.slots, r.count) == (context, slots, count)
            && FIELD_NAMES.iter().enumerate().all(|(i, n)| {
                r.fields[i].is_some_and(|idx| check_widget(h, r, idx, CLASS_TEXT, *n).is_some())
            })
        {
            return Some(r.fields);
        }
        let mut r = WidgetRegistry {
            context,
            slots,
            count,
            fields: [None; 3],
            list: 0,
            images: Vec::new(),
        };
        for i in 0..count {
            let Some(w) = h.ptr(slots + i * 8) else {
                continue;
            };
            if h.u32(w + 0x80) != Some(SCREEN) || h.u32(w + 0x130) != Some(i as u32) {
                continue;
            }
            let class = h.ptr(w)?;
            let name = h.u32(w + 0x134)?;
            if class == h.base + CLASS_TEXT {
                if let Some(f) = FIELD_NAMES.iter().position(|n| *n == name)
                    && r.fields[f].replace(i).is_some()
                {
                    return None;
                }
            } else if class == h.base + CLASS_LIST && name == 0x01d5_b133 {
                r.list = i;
            } else if class == h.base + CLASS_IMAGE && name == 0xfdfa_48e7 {
                r.images.push(i);
            }
        }
        r.fields[0]?;
        let fields = r.fields;
        *cache = Some(r);
        Some(fields)
    })
}

fn widget_visible(h: &Host, mut w: usize, root: usize) -> bool {
    for _ in 0..64 {
        if h.u8(w + 0x155) != Some(1) {
            return false;
        }
        if w == root {
            return true;
        }
        let Some(parent) = h.ptr(w + 0x70) else {
            return false;
        };
        w = parent;
    }
    false
}

fn measure_tile(h: &Host, r: &WidgetRegistry) -> Option<WheelTile> {
    let list = check_widget(h, r, r.list, CLASS_LIST, 0x01d5_b133)?;
    if h.u32(list + 0x1c4)? != 25 {
        return None;
    }
    let viewport = h.ptr(list + 0x70)?;
    if h.ptr(viewport)? != h.base + 0x631_1690 {
        return None;
    }
    let clip = Rect::read(h, viewport)?;
    let scroll = Rect::read(h, list)?;
    let root = Rect::read(h, r.context + 0x18)?;
    let mut empty = None;
    for &index in &r.images {
        let w = check_widget(h, r, index, CLASS_IMAGE, 0xfdfa_48e7)?;
        if h.u64(w + 0x178)? != 0 {
            continue;
        }
        let content = h.ptr(w + 0x70)?;
        let cell = h.ptr(content + 0x70)?;
        if h.ptr(cell + 0x70) != Some(list) {
            continue;
        }
        if empty.replace((w, content)).is_some() {
            return None;
        }
    }
    let (image, content) = empty?;
    let mut rect = Rect::read(h, content)?;
    rect.x += scroll.x - clip.x;
    rect.y += scroll.y - clip.y;
    let selected = (rect.x + rect.w * 0.5 - (clip.x + clip.w * 0.5)).abs() < 2.0;
    Some(WheelTile {
        rect: rect.normalized(root)?,
        clip: clip.normalized(root)?,
        selected,
        visible: widget_visible(h, image, r.context + 0x18),
        at_ns: monotonic_ns(),
    })
}

fn wheel_selected(h: &Host, context: usize) -> Option<bool> {
    WIDGET_REG.with(|r| {
        let r = r.borrow();
        let r = r.as_ref()?;
        (r.context == context).then_some(())?;
        Some(measure_tile(h, r)?.selected)
    })
}

fn wheel_update(h: &Host, context: usize) {
    let tile = WIDGET_REG.with(|r| {
        let r = r.borrow();
        let r = r.as_ref()?;
        (r.context == context).then_some(())?;
        measure_tile(h, r)
    });
    if let Ok(mut guard) = ART.try_lock()
        && let Some(art) = guard.as_mut()
    {
        art.tile = tile.unwrap_or_default();
    }
}

fn poll_overlay_art() -> Option<RadioArtOverlay> {
    if HOOK_GATE.load(Ordering::Acquire) == 0 {
        return None;
    }
    let guard = ART.try_lock().ok()?;
    let art = guard.as_ref()?;
    if art.flags & (SR_WHEEL | SR_PAUSED) != SR_WHEEL
        || !art.tile.visible
        || art.tile.at_ns == 0
        || monotonic_ns().saturating_sub(art.tile.at_ns) > 200_000_000
    {
        return None;
    }
    let (revision, width, height, rgba_premul) = art.current_image()?;
    let r = art.tile.rect;
    let c = art.tile.clip;
    Some(RadioArtOverlay {
        rect: [r.x, r.y, r.w, r.h],
        clip: [c.x, c.y, c.w, c.h],
        revision,
        width,
        height,
        rgba_premul,
    })
}

fn widget_text(h: &Host, widget: usize) -> Option<Vec<u8>> {
    let p = h.u64(widget + 0x190)? as usize;
    if p == 0 {
        return Some(vec![0]);
    }
    let mut out = Vec::new();
    for i in 0..512 {
        let b = h.u8(p + i)?;
        out.push(b);
        if b == 0 {
            return Some(out);
        }
    }
    None
}

fn widget_name(h: &Host, widget: usize) -> Option<u32> {
    if h.ptr(widget)? != h.base + CLASS_TEXT || h.u32(widget + 0x80)? != SCREEN {
        return None;
    }
    h.u32(widget + 0x134)
}

fn is_our_label(text: &[u8]) -> bool {
    text.strip_suffix(&[0]).is_some_and(|t| {
        t.eq_ignore_ascii_case(b"Spotify") || t.eq_ignore_ascii_case(b"Spotify Radio")
    })
}

fn widget_registry(h: &Host, context: usize) -> Option<(usize, usize)> {
    let count = h.u32(context + 0x12e4)? as usize;
    if count == 0 || count > 4096 {
        return None;
    }
    Some((h.ptr(context + 0x12e8)?, count))
}

fn live_widget(h: &Host, context: usize, index: usize, expected: u32) -> Option<usize> {
    let (slots, count) = widget_registry(h, context)?;
    if index >= count {
        return None;
    }
    let w = h.ptr(slots + index * 8)?;
    (widget_name(h, w)? == expected && h.u32(w + 0x130)? as usize == index).then_some(w)
}

fn bounded_cstr(value: &[u8]) -> Vec<u8> {
    let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
    let mut end = end.min(191);
    while end > 0 && end < value.len() && value[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    let mut v = value[..end].to_vec();
    v.push(0);
    v
}

fn is_owned(h: &Host, context: usize, label: usize) -> bool {
    wheel_selected(h, context).unwrap_or_else(|| {
        live_widget(h, context, label, NAME_MEDIA)
            .and_then(|w| widget_text(h, w))
            .is_some_and(|v| is_our_label(&v))
    })
}

fn bind_widget(
    h: &Host,
    context: usize,
    label: usize,
    index: usize,
    expected: u32,
    value: &[u8],
) -> Option<()> {
    if !is_owned(h, context, label) {
        return None;
    }
    let w = live_widget(h, context, index, expected)?;
    let original = widget_text(h, w)?;
    if original.as_slice() == value {
        return Some(());
    }
    h.call2(WIDGET_UPDATE_RVA, w as u64, &PROP_TEXT as *const u32 as u64);
    if live_widget(h, context, index, expected)? != w || !is_owned(h, context, label) {
        return None;
    }
    h.call2(0x0b8_4d20, w as u64, value.as_ptr() as u64);
    if live_widget(h, context, index, expected)? != w {
        return None;
    }
    if let Some(field) = FIELD_NAMES.iter().position(|&n| n == expected) {
        let (slots, _) = widget_registry(h, context)?;
        WRITTEN.with(|written| {
            let mut written = written.borrow_mut();
            let original = match written[field].take() {
                Some(prev)
                    if prev.context == context
                        && prev.slots == slots
                        && prev.index == index
                        && prev.widget == w
                        && prev.value == original =>
                {
                    prev.original
                }
                _ => original,
            };
            written[field] = Some(WrittenText {
                context,
                slots,
                index,
                widget: w,
                original,
                value: value.to_vec(),
            });
        });
    }
    h.call2(WIDGET_UPDATE_RVA, w as u64, &PROP_RAW as *const u32 as u64);
    Some(())
}

fn clear_written(h: &Host, context: usize, label: usize) {
    let written = WRITTEN.with(|w| std::mem::take(&mut *w.borrow_mut()));
    for (entry, expected) in written.into_iter().zip(FIELD_NAMES) {
        let Some(entry) = entry else { continue };
        if entry.context != context
            || widget_registry(h, context).map(|r| r.0) != Some(entry.slots)
            || live_widget(h, context, entry.index, expected) != Some(entry.widget)
            || widget_text(h, entry.widget).as_deref() != Some(entry.value.as_slice())
            || is_owned(h, context, label)
            || (expected == NAME_SONG && entry.value == b"OFF\0")
        {
            continue;
        }
        let value = if expected == NAME_MEDIA {
            entry.original.as_slice()
        } else {
            b" \0"
        };
        h.call2(0x0b8_4d20, entry.widget as u64, value.as_ptr() as u64);
        if live_widget(h, context, entry.index, expected) == Some(entry.widget) {
            h.call2(WIDGET_UPDATE_RVA, entry.widget as u64, &PROP_RAW as *const u32 as u64);
        }
    }
}

fn refresh_ui(h: &Host, context: usize) -> Option<()> {
    let (slots, count) = widget_registry(h, context)?;
    let (info, powered, on_foot) = {
        let guard = UI.try_lock().ok()?;
        let ui = guard.as_ref()?;
        (ui.info.clone(), ui.powered, ui.on_foot)
    };
    let Some(fields) = wheel_fields(h, context, slots, count) else {
        return Some(());
    };
    let mut hint = Hints::default();
    let now_ms = monotonic_ns() / 1_000_000;
    if on_foot {
        for index in 0..count {
            let Some(w) = h.ptr(slots + index * 8) else {
                continue;
            };
            if widget_name(h, w).is_none() {
                continue;
            }
            if let Some(value) = widget_text(h, w) {
                let (power_prompt, volume) = portable_prompt(&value);
                if power_prompt != 0 {
                    hint.prompt = power_prompt;
                    hint.prompt_at = now_ms;
                }
                if volume != 0 {
                    hint.volume = volume;
                }
            }
        }
    }
    wheel_update(h, context);
    let label = fields[0]?;
    let preview = is_owned(h, context, label);
    hint.station = if preview { 1 } else { 2 };
    hint.label_at = if hint.station == 1 { now_ms } else { 0 };
    if let Some(song) = fields[1]
        && let Some(w) = live_widget(h, context, song, NAME_SONG)
    {
        hint.style_off = u32::from(h.u32(w + 0x12c) == Some(0x44fe_7615));
    }
    {
        let mut guard = UI.try_lock().ok()?;
        if let Some(ui) = guard.as_mut() {
            if ui.hints.station == hint.station {
                if hint.volume == 0 {
                    hint.volume = ui.hints.volume;
                }
                if hint.prompt == 0 {
                    hint.prompt = ui.hints.prompt;
                    hint.prompt_at = ui.hints.prompt_at;
                }
            }
            if ui.on_foot {
                ui.hints = hint;
            }
        }
    }
    if !preview {
        clear_written(h, context, label);
        return Some(());
    }
    bind_widget(h, context, label, label, NAME_MEDIA, b"Spotify\0")?;
    let song = fields[1]?;
    let mut title = if powered {
        bounded_cstr(&info.title)
    } else {
        b"OFF\0".to_vec()
    };
    if powered && info.artist[0] != 0 {
        title.pop();
        if !title.is_empty() {
            title.extend_from_slice(b" - ");
        }
        title.extend_from_slice(&bounded_cstr(&info.artist));
        title = bounded_cstr(&title);
    }
    let title = if title == [0] { b" \0".to_vec() } else { title };
    bind_widget(h, context, label, song, NAME_SONG, &title)?;
    if let Some(artist) = fields[2] {
        bind_widget(h, context, label, artist, NAME_ARTIST, b" \0")?;
    }
    Some(())
}

unsafe extern "C" fn layout_before(regs: *mut Regs) {
    let _ = std::panic::catch_unwind(|| {
        let Ok(_life) = LIFETIME.try_read() else { return };
        if HOOK_GATE.load(Ordering::Acquire) == 0 || SETTING_WIDGET.with(|v| v.replace(true)) {
            return;
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SETTING_WIDGET.with(|v| v.set(false));
            }
        }
        let _reset = Reset;
        if let Some(h) = HOST.get() {
            let _ = refresh_ui(h, unsafe { (*regs).rcx as usize });
        }
    });
}

unsafe extern "C" fn widget_update_before(regs: *mut Regs) {
    let _ = std::panic::catch_unwind(|| {
        let Ok(_life) = LIFETIME.try_read() else { return };
        if HOOK_GATE.load(Ordering::Acquire) == 0 || SETTING_WIDGET.with(|v| v.get()) {
            return;
        }
        let Some(h) = HOST.get() else { return };
        let widget = unsafe { (*regs).rcx as usize };
        let property = unsafe { (*regs).rdx as usize };
        if !matches!(h.u32(property), Some(PROP_TEXT | PROP_RAW)) {
            return;
        }
        let Some(n) = widget_name(h, widget) else { return };
        let Some(value) = widget_text(h, widget) else { return };
        let Ok(mut guard) = UI.try_lock() else { return };
        let Some(ui) = guard.as_mut() else { return };
        if !ui.on_foot {
            return;
        }
        let now_ms = monotonic_ns() / 1_000_000;
        if n == NAME_MEDIA {
            let station = if is_our_label(&value) { 1 } else { 2 };
            if ui.hints.station != station {
                ui.hints = Hints::default();
            }
            ui.hints.station = station;
            ui.hints.label_at = if station == 1 { now_ms } else { 0 };
        } else if n != NAME_SONG && n != NAME_ARTIST && ui.hints.station == 1 {
            let (power_prompt, volume) = portable_prompt(&value);
            if power_prompt != 0 {
                ui.hints.prompt = power_prompt;
                ui.hints.prompt_at = now_ms;
            }
            if volume != 0 {
                ui.hints.volume = volume;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Station registration + frame sampler + controller
// ---------------------------------------------------------------------------

struct TitleRadio {
    vehicle: Vehicle,
    personal: PersonalRadio,
    station: usize,
    manager: usize,
    original: Vec<u8>,
    published: Vec<u8>,
}

impl Default for TitleRadio {
    fn default() -> Self {
        Self {
            vehicle: Vehicle::default(),
            personal: PersonalRadio::default(),
            station: 0,
            manager: 0,
            original: Vec::new(),
            published: Vec::new(),
        }
    }
}

impl TitleRadio {
    fn register(&mut self, h: &Host) -> Result<bool, &'static str> {
        let Some(manager) = h.ptr(h.base + MANAGER_RVA) else {
            return Ok(false);
        };
        if self.station != 0 {
            return if manager == self.manager
                && h.ptr(manager + 0x40 + STOCK_UNLOCKED * 8) == Some(self.station)
                && h.u32(manager + 0x840) == Some((STOCK_COUNT + 1) as u32)
                && h.u32(manager + 0x964) == Some((STOCK_UNLOCKED + 1) as u32)
            {
                Ok(true)
            } else {
                Err("radio registry changed")
            };
        }
        if h.native(NATIVE_GET_NUM_UNLOCKED_RADIO_STATIONS, &[])[0] != STOCK_UNLOCKED as u64 {
            return Ok(false);
        }
        let index = h.native(NATIVE_GET_PLAYER_RADIO_STATION_INDEX, &[])[0];
        if index >= STOCK_UNLOCKED as u64 && index != 255 {
            return Ok(false);
        }
        let _lock = h.lock();
        if h.ptr(h.base + MANAGER_RVA) != Some(manager)
            || h.u32(manager + 0x840) != Some(STOCK_COUNT as u32)
            || h.u32(manager + 0x964) != Some(STOCK_UNLOCKED as u32)
        {
            return Err("unsupported registry counts");
        }
        let mut descriptor: Option<Box<[u8; 80]>> = None;
        let mut original = vec![0u8; TABLE_BYTES];
        h.bytes(manager + 0x40, &mut original)
            .ok_or("unreadable station table")?;
        let mut order = 0u32;
        for i in 0..STOCK_COUNT {
            let station = h.ptr(manager + 0x40 + i * 8).ok_or("unreadable station")?;
            let data = h.ptr(station + 0x360).ok_or("unreadable descriptor")?;
            let key = h.u32(data + 8).ok_or("unreadable station key")?;
            let flags = h.u32(data + 1).ok_or("unreadable flags")?;
            if h.u8(data) != Some(0x10)
                || (key == WKTT_KEY) != (i == 20)
                || key == STATION_KEY
                || (i < STOCK_UNLOCKED && flags & 0x3c != 0)
            {
                return Err("unsupported registry identity");
            }
            if i == 20 && h.u32(data + 12) != Some(22000) {
                return Err("unsupported station order");
            }
            if i < STOCK_UNLOCKED {
                order = order.max(h.u32(data + 12).ok_or("unreadable station order")?);
            }
            if key == 0xc774_fde1 && flags & 0x3c == 0x10 && h.u32(data + 0x3c) == Some(0) {
                let mut d = Box::new([0u8; 80]);
                h.bytes(data, &mut *d).ok_or("unreadable template")?;
                d[1..5].copy_from_slice(&(flags & !0x3c).to_le_bytes());
                d[8..12].copy_from_slice(&STATION_KEY.to_le_bytes());
                descriptor = Some(d);
            }
        }
        let mut d = descriptor.ok_or("silent station template missing")?;
        d[12..16].copy_from_slice(
            &order
                .checked_add(1000)
                .ok_or("station order overflow")?
                .to_le_bytes(),
        );
        let station = h.call1(0x4f9_7130, 0x660) as usize;
        if station == 0 {
            return Err("station allocation failed");
        }
        let d = Box::leak(d);
        h.call2(0x198_4410, station as u64, d.as_ptr() as u64);
        h.call1(0x242_ecb0, station as u64);

        let mut current = vec![0u8; TABLE_BYTES];
        h.bytes(manager + 0x40, &mut current)
            .ok_or("unreadable station table")?;
        if current != original {
            return Err("station changed during construction");
        }
        let mut published = original.clone();
        published.copy_within(STOCK_UNLOCKED * 8..STOCK_COUNT * 8, (STOCK_UNLOCKED + 1) * 8);
        published[STOCK_UNLOCKED * 8..(STOCK_UNLOCKED + 1) * 8]
            .copy_from_slice(&(station as u64).to_le_bytes());

        if h.write(manager + 0x40, &published).is_none()
            || h.write(manager + 0x840, &((STOCK_COUNT + 1) as u32).to_le_bytes()).is_none()
            || h.write(manager + 0x964, &((STOCK_UNLOCKED + 1) as u32).to_le_bytes()).is_none()
        {
            let _ = h.write(manager + 0x40, &original);
            let _ = h.write(manager + 0x840, &(STOCK_COUNT as u32).to_le_bytes());
            let _ = h.write(manager + 0x964, &(STOCK_UNLOCKED as u32).to_le_bytes());
            return Err("station publication failed");
        }
        self.published = published;
        self.station = station;
        self.original = original;
        self.manager = manager;
        HOOK_GATE.store(1, Ordering::Release);
        tracing::info!("spotify-radio: Spotify station added; all 22 original stations retained");
        Ok(true)
    }

    fn coords(h: &Host, entity: [u64; 2]) -> Vec3 {
        let v = h.native(NATIVE_GET_ENTITY_COORDS, &[entity[0], entity[1], 1]);
        Vec3 {
            x: f32::from_bits(v[0] as u32),
            y: f32::from_bits((v[0] >> 32) as u32),
            z: f32::from_bits(v[1] as u32),
        }
    }

    fn sample(&mut self, h: &Host, focused: bool, shortcut: FootMode, power: bool) -> Option<SrState> {
        let mut out = SrState::new();
        let paused = h.paused()?;
        out.radio_volume = h.radio_volume()?;
        out.flags = SR_VALID
            | if paused { SR_PAUSED } else { 0 }
            | if focused { SR_FOCUSED } else { 0 };
        let p = h.native(NATIVE_PLAYER_PED_ID, &[]);
        let ped = [p[0], p[1]];
        if ped == [0; 2] {
            return None;
        }
        let seated = h.native(NATIVE_IS_PED_SITTING_IN_ANY_VEHICLE, &ped)[0] & 255 != 0;
        let index = h.native(NATIVE_GET_PLAYER_RADIO_STATION_INDEX, &[])[0] as u32;
        let selected = index < (STOCK_COUNT + 1) as u32
            && h.native(NATIVE_GET_RADIO_STATION_NAME, &[u64::from(index)])[0] as u32 == STATION_KEY;
        let retuning = h.native(NATIVE_IS_RADIO_RETUNING, &[])[0] & 255 != 0;
        let on_foot = h.native(NATIVE_IS_PED_ON_FOOT, &ped)[0] & 255 != 0;
        let local_on = h.native(NATIVE_GET_LOCAL_PLAYER_RADIO_IS_ON, &[])[0] & 255 != 0;
        if selected {
            out.flags |= SR_SELECTED;
        }
        if h.native(NATIVE_IS_ANY_SPEECH_OR_CONVERSATION_PLAYING, &[])[0] & 255 != 0 {
            out.flags |= SR_DIALOGUE;
        }
        if h.native(NATIVE_IS_CINEMATIC_CAM_RENDERING, &[])[0] & 255 != 0 {
            out.flags |= SR_CINEMATIC;
        }
        out.listener = Self::coords(h, ped);
        let mut vehicle_ours = false;
        let mut vehicle_powered = false;
        if seated {
            let v = h.native(NATIVE_GET_VEHICLE_PED_IS_USING, &[ped[0], ped[1], 0]);
            let vehicle = [v[0], v[1]];
            if vehicle != [0; 2] && h.native(NATIVE_DOES_ENTITY_EXIST, &vehicle)[0] & 255 != 0 {
                out.source = Self::coords(h, vehicle);
                let _lock = h.lock();
                let entity = h.call1(0x035_0170, vehicle.as_ptr() as u64);
                let receiver = if entity != 0 {
                    h.call1(0x1be_5130, entity) as usize
                } else {
                    0
                };
                if receiver != 0 {
                    vehicle_ours = h.ptr(receiver + 0x1c0) == Some(self.station);
                    vehicle_powered = vehicle_ours
                        && selected
                        && !retuning
                        && h.u8(receiver + 0x3d7) == Some(1)
                        && h.call1(0x512_35f0, entity) & 255 != 0;
                }
            }
        }
        self.vehicle.apply(&mut out, seated, vehicle_ours, vehicle_powered);

        #[repr(C, align(16))]
        struct Camera([f32; 16]);
        let mut camera = Camera([0.0; 16]);
        {
            let _lock = h.lock();
            h.call1(0x520_bd90, camera.0.as_mut_ptr() as u64);
        }
        out.camera = Vec3 {
            x: camera.0[12],
            y: camera.0[13],
            z: camera.0[14],
        };
        out.camera_right = Vec3 {
            x: camera.0[0],
            y: camera.0[1],
            z: camera.0[2],
        };
        if h.call0(0x012_ac20) & 255 != 0 {
            out.flags |= SR_WHEEL;
        }
        let hints = {
            let mut guard = UI.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ui) = guard.as_mut() {
                ui.on_foot = on_foot;
                if !on_foot {
                    ui.hints = Hints::default();
                }
                ui.hints
            } else {
                Hints::default()
            }
        };
        let p_in = PersonalInput {
            now_ms: out.timestamp_ns / 1_000_000,
            eligible: on_foot,
            native_on_foot: on_foot,
            tuner_idle: index == 255,
            selected,
            retuning,
            paused,
            power_button: power,
            other_station: index < (STOCK_COUNT + 1) as u32 && !selected,
            headgear_receiver_off: on_foot && index == 255 && !local_on,
            shortcut,
            hints,
        };
        self.personal.apply(&p_in, &mut out);
        Some(out)
    }
}

struct PauseMonitor {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl PauseMonitor {
    fn start(h: &'static Host, shm: Arc<ShmBridge>) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let worker = stop.clone();
        let thread = std::thread::Builder::new()
            .name("insane-radio-pause".into())
            .spawn(move || {
                let (lock, wake) = &*worker;
                loop {
                    {
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if *guard {
                            break;
                        }
                    }
                    shm.set_paused(h.paused() != Some(false));
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                    let _ = wake.wait_timeout(guard, Duration::from_millis(20));
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for PauseMonitor {
    fn drop(&mut self) {
        let (lock, wake) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Controller {
    title: TitleRadio,
    input: Input,
    shm: Arc<ShmBridge>,
    monitor: Option<PauseMonitor>,
    stopped: bool,
}

static HOST: OnceLock<Host> = OnceLock::new();
static CONTROLLER: Mutex<Option<Controller>> = Mutex::new(None);
static COMPANION: Mutex<Option<Child>> = Mutex::new(None);
static HOOK_GATE: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME: AtomicU32 = AtomicU32::new(u32::MAX);
static LIFETIME: RwLock<()> = RwLock::new(());

thread_local! {
    static IN_SCRIPT_TICK: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "C" fn script_interpret_before(regs: *mut Regs) {
    if IN_SCRIPT_TICK.with(|c| c.get()) {
        return;
    }
    let Some(h) = HOST.get() else { return };
    let thread = unsafe { (*regs).rcx as usize };
    if !Host::valid_user_addr(thread, 0x64) {
        return;
    }
    // Only tick on the outermost script interpreter call (script_call increments +0x60 to 1).
    let calls = unsafe { ((thread + THREAD_CALLS) as *const u32).read_volatile() };
    if calls != 1 {
        return;
    }
    let frame = unsafe { ((h.base + FRAME_NUMBER) as *const u32).read_volatile() };
    if LAST_FRAME.swap(frame, Ordering::AcqRel) == frame {
        return;
    }
    let player = unsafe { ((h.base + PLAYER_PED) as *const usize).read_volatile() } != 0;

    IN_SCRIPT_TICK.with(|c| c.set(true));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            IN_SCRIPT_TICK.with(|c| c.set(false));
        }
    }
    let _reset = Reset;
    let _ = std::panic::catch_unwind(|| run_tick(h, player));
}

fn publish_ui_and_art(shm: &ShmBridge, info: Option<SrInfo>, flags: u32) {
    if let Ok(mut guard) = UI.lock()
        && let Some(ui) = guard.as_mut()
    {
        ui.powered = radio_on(flags);
        if let Some(ref i) = info {
            ui.info = i.clone();
        }
    }
    if let Ok(mut guard) = ART.lock()
        && let Some(art) = guard.as_mut()
    {
        art.flags = flags;
        if radio_on(flags)
            && let Some(ref i) = info
            && art.cover_revision != i.artwork_revision
        {
            if let Some(decoded) = shm.read_cover(i.artwork_revision) {
                art.cover_revision = i.artwork_revision;
                art.cover = decoded;
            }
        }
    }
}

fn run_tick(h: &'static Host, player: bool) {
    let mut guard = CONTROLLER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = guard.as_mut() else { return };
    if c.stopped {
        return;
    }
    let now = monotonic_ns();
    if !player {
        if let Ok(mut u) = UI.lock()
            && let Some(ui) = u.as_mut()
        {
            ui.on_foot = false;
            ui.hints = Hints::default();
        }
        publish_ui_and_art(&c.shm, None, 0);
        c.shm.publish_state(&SrState::new());
        c.input.drain(now, false);
        return;
    }
    match c.title.register(h) {
        Ok(false) => return,
        Err(err) => {
            tracing::warn!("spotify-radio: disabled ({err})");
            c.stopped = true;
            HOOK_GATE.store(0, Ordering::Release);
            c.monitor.take();
            c.shm.mark_shutdown();
            return;
        }
        Ok(true) => {}
    }
    let focused = in_view();
    poll_host_input(&mut c.input, now, focused);
    let commands = c.input.drain(now, focused && h.paused() == Some(false));
    let power = c.input.power;
    let shortcut = match commands.iter().rev().find(|&&v| v == 6 || v == 7) {
        Some(6) => FootMode::Headgear,
        Some(7) => FootMode::Portable,
        _ => FootMode::Off,
    };
    let state = c
        .title
        .sample(h, focused, shortcut, power)
        .unwrap_or_else(SrState::new);
    if c.monitor.is_none() && state.flags & SR_VALID != 0 {
        match PauseMonitor::start(h, c.shm.clone()) {
            Ok(m) => c.monitor = Some(m),
            Err(e) => {
                tracing::warn!("spotify-radio: pause monitor failed: {e}");
                c.stopped = true;
                HOOK_GATE.store(0, Ordering::Release);
                c.shm.mark_shutdown();
                return;
            }
        }
    }
    c.shm.publish_state(&state);
    for cmd in commands {
        if (SR_NEXT..=SR_TOGGLE).contains(&cmd) {
            c.shm.push_command(cmd);
        }
    }
    let info = c.shm.read_info();
    publish_ui_and_art(&c.shm, info, state.flags);
}

// ---------------------------------------------------------------------------
// Public entry points wired into `apps/larp/src/run.rs`
// ---------------------------------------------------------------------------

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn spawn_windows_companion() -> Option<(OsString, Child)> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let helper = exe_dir.join("insane-spotify-radio.exe");
    if !helper.is_file() {
        return None;
    }
    let shm_path = std::env::temp_dir().join(format!("insane-spotify-radio-{}.shm", std::process::id()));
    let logo_path = exe_dir.join("spotify.png");
    let mut cmd = Command::new(&helper);
    cmd.arg("--shm")
        .arg(&shm_path)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW);
    if logo_path.is_file() {
        cmd.arg("--logo").arg(&logo_path);
    }
    let child = cmd.spawn().ok()?;
    Some((shm_path.into_os_string(), child))
}

pub fn install(base: usize, image_size: usize) {
    if !std::env::var_os("LARP_SPOTIFY_RADIO").is_some_and(|v| v == "1") {
        return;
    }
    let external_shm = std::env::var_os("LARP_SPOTIFY_SHM").filter(|v| !v.is_empty());
    if external_shm.is_none()
        && !std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("insane-spotify-radio.exe").is_file()))
            .unwrap_or(false)
    {
        tracing::info!("spotify-radio: neither LARP_SPOTIFY_SHM nor insane-spotify-radio.exe found; skipping");
        return;
    }
    if image_size != IMAGE_SIZE_1_0_2_1 {
        tracing::warn!(
            image_size = format_args!("{image_size:#x}"),
            "spotify-radio: unsupported title image size; skipping"
        );
        return;
    }
    let timestamp = unsafe {
        let nt = ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((base + nt + 8) as *const u32).read_unaligned()
    };
    if timestamp != TIMESTAMP_1_0_2_1 {
        tracing::warn!(timestamp, "spotify-radio: unsupported title build timestamp; skipping");
        return;
    }
    let host = Host { base, image_size };
    for &(rva, sig) in SIGNATURES {
        if !host.matches(rva, sig) {
            tracing::warn!(
                rva = format_args!("{rva:#x}"),
                "spotify-radio: signature mismatch; refusing to hook"
            );
            return;
        }
    }
    if host.ptr(base + CLASS_TEXT + 0x168) != Some(base + WIDGET_UPDATE_RVA) {
        tracing::warn!("spotify-radio: widget vtable contract mismatch; refusing to hook");
        return;
    }
    let is_windows_companion = external_shm.is_none();
    let shm_path = match external_shm {
        Some(path) => path,
        None => match spawn_windows_companion() {
            Some((path, child)) => {
                *COMPANION.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
                path
            }
            None => {
                tracing::warn!("spotify-radio: failed to launch insane-spotify-radio.exe; skipping");
                return;
            }
        },
    };
    let Some(shm) = ShmBridge::open(&shm_path) else {
        tracing::warn!(
            path = %shm_path.to_string_lossy(),
            "spotify-radio: companion daemon SHM unavailable; skipping"
        );
        shutdown();
        return;
    };
    let shm = Arc::new(shm);
    let after_stub = match callhook::after_stub_mut(station_label_after) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "spotify-radio: after_stub_mut failed");
            return;
        }
    };
    let _ = LABEL_AFTER_STUB.set(after_stub);
    let _ = HOST.set(host);

    let logo = shm.read_logo();
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = Some(UiState {
        on_foot: false,
        powered: false,
        info: SrInfo::default(),
        hints: Hints::default(),
    });
    *ART.lock().unwrap_or_else(|e| e.into_inner()) = Some(ArtState {
        logo,
        cover_revision: 0,
        cover: None,
        flags: 0,
        tile: WheelTile::default(),
    });
    *CONTROLLER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Controller {
        title: TitleRadio::default(),
        input: Input::default(),
        shm,
        monitor: None,
        stopped: false,
    });

    // SAFETY: title image is mapped, all signatures verified above, and no title thread runs yet.
    let hooked = unsafe {
        callhook::hook_entry(base + LOOKUP_RVA, &LOOKUP_SIG[..5], station_label_before)
            .and_then(|()| callhook::hook_entry(base + LAYOUT_RVA, &LAYOUT_HEAD, layout_before))
            .and_then(|()| {
                callhook::hook_entry(
                    base + WIDGET_UPDATE_RVA,
                    &WIDGET_UPDATE_HEAD,
                    widget_update_before,
                )
            })
            .and_then(|()| {
                callhook::hook_entry(
                    base + SCRIPT_INTERPRET,
                    &SCRIPT_INTERPRET_HEAD,
                    script_interpret_before,
                )
            })
    };
    if let Err(e) = hooked {
        tracing::warn!(error = %e, "spotify-radio: hook installation failed");
        shutdown();
        return;
    }
    larp_gpu::overlay::set_radio_art_source(poll_overlay_art);
    if is_windows_companion {
        println!("spotify radio  enabled (Windows WASAPI + SMTC companion active)");
    } else {
        println!("spotify radio  enabled (PipeWire + MPRIS companion active)");
    }
}

pub fn shutdown() {
    HOOK_GATE.store(0, Ordering::Release);
    let _life = LIFETIME.write().unwrap_or_else(|e| e.into_inner());
    let prev = CONTROLLER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut c) = prev {
        c.stopped = true;
        c.monitor.take();
        c.shm.mark_shutdown();
    }
    if let Some(mut child) = COMPANION.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn shm_abi_matches_cpp_daemon_layout_exactly() {
        assert_eq!(size_of::<SrState>(), 80);
        assert_eq!(size_of::<SrInfo>(), 1336);
        assert_eq!(size_of::<InsaneSrShm>(), 525_920);
        assert_eq!(offset_of!(InsaneSrShm, state), 40);
        assert_eq!(offset_of!(InsaneSrShm, cmd_write), 120);
        assert_eq!(offset_of!(InsaneSrShm, info), 264);
        assert_eq!(offset_of!(InsaneSrShm, logo_rgba), 1608);
        assert_eq!(offset_of!(InsaneSrShm, art_rgba), 263_776);
    }

    #[test]
    fn controller_and_keyboard_bindings_match_pengvin() {
        let mut input = Input::default();
        // X (bit 4) -> Previous (2), B (bit 3) -> Next (1), A (bit 2) -> power
        input.pad(1 << 4, 1);
        assert_eq!(input.drain(1, true), vec![SR_PREVIOUS]);
        input.pad(1 << 3, 2);
        assert_eq!(input.drain(2, true), vec![SR_NEXT]);
        input.pad(1 << 2, 3);
        assert!(input.power);

        input.keys(&[b'J'], 10);
        assert_eq!(input.drain(10, true), vec![SR_PREVIOUS]);
        input.keys(&[b'L'], 20);
        assert_eq!(input.drain(20, true), vec![SR_NEXT]);
        input.keys(&[0x11, 0x12, b'K'], 30);
        assert_eq!(input.drain(30, true), vec![SR_TOGGLE]);
        // Stale commands (>250 ms) are discarded.
        input.keys(&[], 31);
        input.keys(&[b'J'], 40);
        assert!(input.drain(300_000_000, true).is_empty());
    }

    #[test]
    fn vehicle_receiver_stops_on_exit_until_reentry() {
        let mut vehicle = Vehicle::default();
        let cases = [
            (true, true, true, SR_SELECTED | SR_POWERED | SR_INTERIOR),
            (false, true, true, SR_SELECTED),
            (false, false, false, SR_SELECTED),
            (true, true, true, SR_SELECTED | SR_POWERED | SR_INTERIOR),
            (true, true, false, SR_SELECTED | SR_INTERIOR),
            (true, false, true, SR_INTERIOR),
            (false, false, false, 0),
        ];
        for (seated, ours, powered, expected) in cases {
            let mut state = SrState {
                flags: SR_VALID,
                ..SrState::default()
            };
            vehicle.apply(&mut state, seated, ours, powered);
            assert_eq!(state.flags, SR_VALID | expected);
        }
    }

    #[test]
    fn portable_prompt_parses_english_and_spanish() {
        assert_eq!(portable_prompt(b"Turn On\0"), (1, 0));
        assert_eq!(portable_prompt(b"Turn Off\0"), (2, 0));
        assert_eq!(portable_prompt(b"Encender\0"), (1, 0));
        assert_eq!(portable_prompt(b"Apagar\0"), (2, 0));
        assert_eq!(portable_prompt(b"X Volume Loud\0"), (0, 100));
        assert_eq!(portable_prompt(b"Volume Medium\0"), (0, 60));
        assert_eq!(portable_prompt(b"Volumen Bajo\0"), (0, 30));
    }

    #[test]
    fn radio_off_falls_back_to_spotify_logo_even_when_cover_cached() {
        let logo = Some((256, 256, Arc::<[u8]>::from(vec![1u8; 4])));
        let cover = Some((256, 256, Arc::<[u8]>::from(vec![2u8; 4])));
        let mut art = ArtState {
            logo,
            cover_revision: 42,
            cover,
            flags: SR_VALID | SR_SELECTED | SR_POWERED | SR_WHEEL,
            tile: WheelTile::default(),
        };
        assert_eq!(art.current_image().unwrap().0, 42 + 0x1000_0000);
        art.flags &= !SR_POWERED;
        assert_eq!(art.current_image().unwrap().0, 1);
    }
}
