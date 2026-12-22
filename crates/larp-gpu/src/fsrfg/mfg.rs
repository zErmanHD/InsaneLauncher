//! AMD FSR 4.0.2 ML Multi-Frame Generation (3x and 4x) over D3D12.
//!
//! Ported from PengVIn's FSR MFG technique (GPL-3.0-or-later): AMD's stock
//! `amd_fidelityfx_framegeneration_dx12.dll` 4.0.2 runs its ML optical-flow
//! network once per real frame (for `t = 1/2`) and finishes with its compositor
//! compute pass (`mlfi_4k_pass190` / `mlfi_8k_pass190`). By intercepting
//! `CreateComputePipelineState` on the host device and `SetPipelineState` /
//! `Dispatch` on the frame-generation command list during a multi-frame
//! dispatch, we re-run time-tilted variants of `pass190` at `t = 1/3, 2/3`
//! (3x) or `t = 1/4, 2/4, 3/4` (4x), copying each extra frame into
//! `outputs[1..count]` before writing `outputs[0]`.
//!
//! When `count == 1` (2x), nothing is intercepted and AMD's DLL runs untouched.
//! On non-ML providers (FSR 3.1) where `pass190` is never created, multi-frame
//! dispatches safely fall back to duplicating `outputs[0]`.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_SHADER_BYTECODE, ID3D12Device, ID3D12Device_Vtbl,
    ID3D12GraphicsCommandList, ID3D12GraphicsCommandList_Vtbl, ID3D12PipelineState,
    ID3D12Resource,
};
use windows::core::{GUID, HRESULT, Interface};

/// Size and FNV-1a 64-bit hashes of AMD's stock `mlfi_{4k,8k}_pass190` DXBC blobs
/// in `amd_fidelityfx_framegeneration_dx12.dll` 4.0.2.
const PASS190_SIZE: usize = 12_444;
const PASS190_4K_FNV: u64 = 0x2893_255f_203f_b8da;
const PASS190_8K_FNV: u64 = 0x7faa_30dd_cf05_c505;

static PASS190_4K_1_3: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_4k_1_3.dxil"));
static PASS190_4K_2_3: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_4k_2_3.dxil"));
static PASS190_4K_1_4: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_4k_1_4.dxil"));
static PASS190_4K_3_4: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_4k_3_4.dxil"));

static PASS190_8K_1_3: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_8k_1_3.dxil"));
static PASS190_8K_2_3: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_8k_2_3.dxil"));
static PASS190_8K_1_4: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_8k_1_4.dxil"));
static PASS190_8K_3_4: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pass190_8k_3_4.dxil"));

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn match_pass190(bytes: &[u8]) -> Option<usize> {
    if bytes.len() != PASS190_SIZE {
        return None;
    }
    match fnv1a(bytes) {
        PASS190_4K_FNV => Some(0),
        PASS190_8K_FNV => Some(1),
        _ => None,
    }
}

fn variant_blobs(model: usize) -> [&'static [u8]; 4] {
    if model == 0 {
        [PASS190_4K_1_3, PASS190_4K_2_3, PASS190_4K_1_4, PASS190_4K_3_4]
    } else {
        [PASS190_8K_1_3, PASS190_8K_2_3, PASS190_8K_1_4, PASS190_8K_3_4]
    }
}

type FnCreateComputePso = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnSetPso = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnDispatch = unsafe extern "system" fn(*mut c_void, u32, u32, u32);

static ORIG_CREATE_COMPUTE_PSO: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_PSO: AtomicUsize = AtomicUsize::new(0);
static ORIG_DISPATCH: AtomicUsize = AtomicUsize::new(0);
static DEVICE_HOOKED: OnceLock<bool> = OnceLock::new();
static LIST_HOOKED: OnceLock<bool> = OnceLock::new();
static SEEN_PASS190: AtomicBool = AtomicBool::new(false);

struct Pass190Entry {
    amd_pso: usize,
    /// `[t=1/3, t=2/3, t=1/4, t=3/4]`
    variants: [ID3D12PipelineState; 4],
}

// SAFETY: D3D12 pipeline state objects are immutable and free-threaded.
unsafe impl Send for Pass190Entry {}

static PASS190_TABLE: Mutex<Vec<Pass190Entry>> = Mutex::new(Vec::new());

struct ActiveReq {
    list: usize,
    outputs: [usize; 3],
    count: usize,
    bound_pso: usize,
    done: bool,
}

thread_local! {
    static REQ: RefCell<Option<ActiveReq>> = const { RefCell::new(None) };
}

/// Patches one COM vtable function pointer using `VirtualProtect`.
unsafe fn patch_slot(slot: *mut usize, hook: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let mut old_prot: u32 = 0;
    // SAFETY: `slot` points to a live COM vtable entry.
    let ok = unsafe {
        VirtualProtect(
            slot.cast(),
            size_of::<usize>(),
            PAGE_READWRITE,
            &mut old_prot,
        )
    };
    if ok == 0 {
        return None;
    }
    let orig = unsafe { slot.read() };
    unsafe { slot.write(hook) };
    let mut dummy: u32 = 0;
    let _ = unsafe { VirtualProtect(slot.cast(), size_of::<usize>(), old_prot, &mut dummy) };
    Some(orig)
}

/// Hooks `ID3D12Device::CreateComputePipelineState` once so AMD's `mlfi_*_pass190`
/// PSOs get time-tilted 3x/4x variants created alongside them.
pub(crate) fn install_device_hook(device: &ID3D12Device) {
    DEVICE_HOOKED.get_or_init(|| {
        // SAFETY: `device` is a live COM object whose first field is its vtable pointer.
        let vtbl = unsafe { *(device.as_raw() as *const *mut ID3D12Device_Vtbl) };
        let slot = unsafe { std::ptr::addr_of_mut!((*vtbl).CreateComputePipelineState) } as *mut usize;
        match unsafe { patch_slot(slot, hook_create_compute_pso as *const () as usize) } {
            Some(orig) => {
                ORIG_CREATE_COMPUTE_PSO.store(orig, Ordering::Release);
                tracing::info!("FSR multi-frame generation: installed D3D12 pass190 device hook");
                true
            }
            None => {
                tracing::warn!("FSR multi-frame generation: could not patch device vtable");
                false
            }
        }
    });
}

/// Hooks `ID3D12GraphicsCommandList::SetPipelineState` and `Dispatch` once.
/// Outside an active multi-frame dispatch (`REQ` is `None`), overhead is a single
/// thread-local `Option::is_some` check.
pub(crate) fn install_list_hooks(list: &ID3D12GraphicsCommandList) {
    LIST_HOOKED.get_or_init(|| {
        // SAFETY: `list` is a live COM object whose first field is its vtable pointer.
        let vtbl = unsafe { *(list.as_raw() as *const *mut ID3D12GraphicsCommandList_Vtbl) };
        let set_slot = unsafe { std::ptr::addr_of_mut!((*vtbl).SetPipelineState) } as *mut usize;
        let disp_slot = unsafe { std::ptr::addr_of_mut!((*vtbl).Dispatch) } as *mut usize;
        let orig_set = unsafe { patch_slot(set_slot, hook_set_pso as *const () as usize) };
        let orig_disp = unsafe { patch_slot(disp_slot, hook_dispatch as *const () as usize) };
        if let (Some(s), Some(d)) = (orig_set, orig_disp) {
            ORIG_SET_PSO.store(s, Ordering::Release);
            ORIG_DISPATCH.store(d, Ordering::Release);
            tracing::info!("FSR multi-frame generation: installed D3D12 pass190 command-list hooks");
            true
        } else {
            tracing::warn!("FSR multi-frame generation: could not patch command-list vtable");
            false
        }
    });
}

/// Whether `mlfi_{4k,8k}_pass190` has been intercepted and its variants compiled.
pub(crate) fn active() -> bool {
    SEEN_PASS190.load(Ordering::Relaxed)
}

/// RAII guard bracketing AMD's `ffxDispatch(DISPATCH_FRAMEGENERATION)` for `count > 1`.
pub(crate) struct DispatchGuard<'a> {
    list: &'a ID3D12GraphicsCommandList,
    outputs: &'a [ID3D12Resource],
}

impl<'a> DispatchGuard<'a> {
    pub(crate) fn begin(list: &'a ID3D12GraphicsCommandList, outputs: &'a [ID3D12Resource]) -> Self {
        install_list_hooks(list);
        let mut raw = [0usize; 3];
        let count = outputs.len().min(3);
        for (slot, res) in raw.iter_mut().zip(outputs.iter().take(count)) {
            *slot = res.as_raw() as usize;
        }
        REQ.with(|cell| {
            *cell.borrow_mut() = Some(ActiveReq {
                list: list.as_raw() as usize,
                outputs: raw,
                count,
                bound_pso: 0,
                done: false,
            });
        });
        Self { list, outputs }
    }

    /// Finishes the dispatch guard. If AMD's provider did not run `pass190`
    /// (e.g. non-ML FSR 3.1 fallback or a reset frame), duplicates `outputs[0]`
    /// into `outputs[1..count]` so no generated texture is left uninitialized.
    pub(crate) fn finish(self) {
        let done = REQ.with(|cell| cell.borrow_mut().take().is_some_and(|r| r.done));
        if !done && self.outputs.len() > 1 {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::info!("FSR multi-frame generation: pass190 skipped on this frame; duplicating outputs[0]");
            }
            for dst in &self.outputs[1..] {
                // SAFETY: `list` is open and both outputs are in UNORDERED_ACCESS.
                unsafe { copy_out(self.list, &self.outputs[0], dst) };
            }
        }
        std::mem::forget(self);
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        REQ.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

unsafe extern "system" fn hook_create_compute_pso(
    this: *mut c_void,
    desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let orig: FnCreateComputePso = unsafe { std::mem::transmute(ORIG_CREATE_COMPUTE_PSO.load(Ordering::Acquire)) };
    let hr = unsafe { orig(this, desc, riid, out) };
    if hr.is_err() || desc.is_null() || out.is_null() {
        return hr;
    }
    let amd_pso = unsafe { *out };
    if amd_pso.is_null() {
        return hr;
    }
    let d = unsafe { &*desc };
    if d.CS.BytecodeLength != PASS190_SIZE || d.CS.pShaderBytecode.is_null() {
        return hr;
    }
    // SAFETY: bytecode pointer and length validated by successful PSO creation.
    let bytecode = unsafe { std::slice::from_raw_parts(d.CS.pShaderBytecode.cast::<u8>(), d.CS.BytecodeLength) };
    let Some(model) = match_pass190(bytecode) else {
        return hr;
    };
    let blobs = variant_blobs(model);
    let mut created: Vec<ID3D12PipelineState> = Vec::with_capacity(4);
    for blob in blobs {
        let mut vdesc = d.clone();
        vdesc.CS = D3D12_SHADER_BYTECODE {
            pShaderBytecode: blob.as_ptr().cast(),
            BytecodeLength: blob.len(),
        };
        vdesc.CachedPSO.pCachedBlob = std::ptr::null();
        vdesc.CachedPSO.CachedBlobSizeInBytes = 0;
        let mut raw: *mut c_void = std::ptr::null_mut();
        let vhr = unsafe { orig(this, &vdesc, &ID3D12PipelineState::IID, &mut raw) };
        if vhr.is_err() || raw.is_null() {
            tracing::warn!(model, hr = format_args!("{:#x}", vhr.0), "FSR multi-frame generation: pass190 variant PSO creation failed");
            return hr;
        }
        // SAFETY: `orig` returned a fresh owning COM pointer with refcount 1.
        created.push(unsafe { ID3D12PipelineState::from_raw(raw) });
    }
    if let Ok(variants) = <[ID3D12PipelineState; 4]>::try_from(created) {
        let mut table = PASS190_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        table.retain(|e| e.amd_pso != amd_pso as usize);
        if table.len() >= 8 {
            table.remove(0);
        }
        table.push(Pass190Entry { amd_pso: amd_pso as usize, variants });
        SEEN_PASS190.store(true, Ordering::Relaxed);
        tracing::info!(
            model = if model == 0 { "4k" } else { "8k" },
            "FSR multi-frame generation: pass190 3x/4x variants ready"
        );
    }
    hr
}

unsafe extern "system" fn hook_set_pso(this: *mut c_void, pso: *mut c_void) {
    REQ.with(|cell| {
        if let Ok(mut opt) = cell.try_borrow_mut()
            && let Some(req) = opt.as_mut()
            && req.list == this as usize
        {
            req.bound_pso = pso as usize;
        }
    });
    let orig: FnSetPso = unsafe { std::mem::transmute(ORIG_SET_PSO.load(Ordering::Acquire)) };
    unsafe { orig(this, pso) };
}

fn lookup_variants(amd_pso: usize) -> Option<[usize; 4]> {
    let table = PASS190_TABLE.lock().unwrap_or_else(|e| e.into_inner());
    table
        .iter()
        .find(|e| e.amd_pso == amd_pso)
        .map(|e| e.variants.each_ref().map(|p| p.as_raw() as usize))
}

unsafe fn transition_barrier(
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Copies `src` (just written in UAV state) into `dst` (in UAV state) and leaves both in UAV.
unsafe fn copy_out(list: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst: &ID3D12Resource) {
    // Transitioning out of UNORDERED_ACCESS already synchronizes prior UAV writes.
    let pre = [
        unsafe { transition_barrier(src, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE) },
        unsafe { transition_barrier(dst, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST) },
    ];
    unsafe { list.ResourceBarrier(&pre) };
    unsafe { list.CopyResource(dst, src) };
    let post = [
        unsafe { transition_barrier(src, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS) },
        unsafe { transition_barrier(dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS) },
    ];
    unsafe { list.ResourceBarrier(&post) };
}

unsafe extern "system" fn hook_dispatch(this: *mut c_void, x: u32, y: u32, z: u32) {
    let orig_disp: FnDispatch = unsafe { std::mem::transmute(ORIG_DISPATCH.load(Ordering::Acquire)) };
    let matched = REQ.with(|cell| {
        let Ok(opt) = cell.try_borrow() else { return None };
        let req = opt.as_ref()?;
        if req.list != this as usize || req.done || req.count <= 1 || req.bound_pso == 0 {
            return None;
        }
        let variants = lookup_variants(req.bound_pso)?;
        Some((req.bound_pso, req.count, req.outputs, variants))
    });
    let Some((amd_pso, count, outputs, [v_1_3, v_2_3, v_1_4, v_3_4])) = matched else {
        unsafe { orig_disp(this, x, y, z) };
        return;
    };
    let orig_set: FnSetPso = unsafe { std::mem::transmute(ORIG_SET_PSO.load(Ordering::Acquire)) };
    // Borrow COM interfaces without taking ownership (we forget them after use).
    let list_ref = unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&this).unwrap() };
    let out0_ptr = outputs[0] as *mut c_void;
    let out0 = unsafe { ID3D12Resource::from_raw_borrowed(&out0_ptr).unwrap() };
    if count == 2 {
        // 3x: outputs[0] = t=1/3, outputs[1] = t=2/3
        let out1_ptr = outputs[1] as *mut c_void;
        let out1 = unsafe { ID3D12Resource::from_raw_borrowed(&out1_ptr).unwrap() };
        unsafe {
            orig_set(this, v_2_3 as *mut c_void);
            orig_disp(this, x, y, z);
            copy_out(list_ref, out0, out1);
            orig_set(this, v_1_3 as *mut c_void);
            orig_disp(this, x, y, z);
            orig_set(this, amd_pso as *mut c_void);
        }
    } else if count >= 3 {
        // 4x: outputs[0] = t=1/4, outputs[1] = t=2/4 (stock AMD), outputs[2] = t=3/4
        let out1_ptr = outputs[1] as *mut c_void;
        let out2_ptr = outputs[2] as *mut c_void;
        let out1 = unsafe { ID3D12Resource::from_raw_borrowed(&out1_ptr).unwrap() };
        let out2 = unsafe { ID3D12Resource::from_raw_borrowed(&out2_ptr).unwrap() };
        unsafe {
            orig_set(this, v_3_4 as *mut c_void);
            orig_disp(this, x, y, z);
            copy_out(list_ref, out0, out2);
            orig_set(this, amd_pso as *mut c_void);
            orig_disp(this, x, y, z);
            copy_out(list_ref, out0, out1);
            orig_set(this, v_1_4 as *mut c_void);
            orig_disp(this, x, y, z);
            orig_set(this, amd_pso as *mut c_void);
        }
    }
    REQ.with(|cell| {
        if let Ok(mut opt) = cell.try_borrow_mut()
            && let Some(req) = opt.as_mut()
        {
            req.done = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_dxil_variants_are_valid_dxbc_containers() {
        for model in [0, 1] {
            for blob in variant_blobs(model) {
                assert!(blob.len() > 1024, "variant DXIL unexpectedly small: {}", blob.len());
                assert_eq!(&blob[..4], b"DXBC");
                let declared = u32::from_le_bytes(blob[24..28].try_into().unwrap()) as usize;
                assert_eq!(declared, blob.len());
            }
        }
    }

    #[test]
    fn fnv1a_rejects_wrong_length_and_hash() {
        assert_eq!(match_pass190(&[]), None);
        assert_eq!(match_pass190(&vec![0u8; PASS190_SIZE]), None);
    }
}
