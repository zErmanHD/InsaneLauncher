//! The two compute passes around FSR Ray Regeneration's dispatch
//! ([`super`]), and the textures they write:
//! - before it, `pack`: the title's reflection radiance (its spatial
//!   filter's full-resolution output, `R11G11B10`) and the half-resolution
//!   hit distance into the denoiser's indirect specular signal (`RGBA16F`,
//!   radiance in RGB, hit distance in A), and the world normals with linear
//!   roughness of the Ray Reconstruction guides ([`crate::rr::denoiser_guides`])
//!   into the denoiser's normals (`RGBA16F`: octahedral RG in `[0, 1]`,
//!   linear roughness in B, material type 0 in A), as the SDK's
//!   `denoising.md` asks (5.3, 5.4);
//! - after it, `encode`: the denoised radiance into the title's reflection
//!   history (`R32_UINT` holding `RGB9E5`, what the title's temporal resolve
//!   writes and its composition reads), in place of the title's own.

use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::barriers::{Texture, compute_uav_texture, record_textures, srv_to_uav_around};
use crate::host::HostList;

const GROUP: u32 = 8;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0), DescriptorTable(SRV(t0, numDescriptors=3), UAV(u0, numDescriptors=2))"
cbuffer Constants : register(b0) {
    uint width;
    uint height;
    uint has_hit;
    uint hit_max_x;
    uint hit_max_y;
    float hit_scale_x;
    float hit_scale_y;
    uint unused;
};

#if ENCODE

Texture2D<float4> denoised_in : register(t0);
Texture2D<float4> sharp_in : register(t1);
Texture2D<float4> normals_in : register(t2);
RWTexture2D<uint> history_out : register(u0);

// DXGI_FORMAT_R9G9B9E5_SHAREDEXP's packing (D3D's float rules, section
// 3.2.2): 9-bit mantissas, a 5-bit exponent of bias 15 shared by the three.
// Uses exact power-of-2 reciprocal multiply (exp2(9 - e)) instead of 4 divides/pixel.
uint rgb9e5(float3 c) {
    const float largest = 65408.0;
    c = clamp(c, 0.0, largest);
    float most = max(c.r, max(c.g, c.b));
    int e = max(-16, (int)floor(log2(max(most, 1e-30)))) + 1;
    float inv_step = exp2((float)(9 - e));
    if ((uint)floor(most * inv_step + 0.5) == 512u) {
        e += 1;
        inv_step *= 0.5;
    }
    uint3 q = min((uint3)floor(c * inv_step + 0.5), 511u);
    return q.r | (q.g << 9) | (q.b << 18) | ((uint)(e + 15) << 27);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    float3 denoised = denoised_in[id.xy].rgb;
    denoised = all(isfinite(denoised)) ? max(denoised, 0.0) : float3(0.0, 0.0, 0.0);
    // Insane: preserve crisp mirror reflections on glossy car paint/chrome/glass
    // (low roughness) while keeping full FSR Ray Regeneration denoising on rough
    // and matte surfaces.
    float3 sharp = max(sharp_in[id.xy].rgb, 0.0);
    float r = saturate(normals_in[id.xy].z);
    float denoise_weight = smoothstep(0.015, 0.16, r);
    float3 c = lerp(sharp, denoised, denoise_weight);
    history_out[id.xy] = rgb9e5(all(isfinite(c)) ? c : float3(0.0, 0.0, 0.0));
}

#else

Texture2D<float3> radiance_in : register(t0);
Texture2D<float> hit_in : register(t1);
Texture2D<float4> normals_in : register(t2);
RWTexture2D<float4> signal_out : register(u0);
RWTexture2D<float4> normals_out : register(u1);

// denoising.md 5.3.1, NormalToOctahedronUv.
float2 octahedral(float3 n) {
    n.xy /= abs(n.x) + abs(n.y) + abs(n.z);
    float2 k = float2(n.x >= 0.0 ? 1.0 : -1.0, n.y >= 0.0 ? 1.0 : -1.0);
    if (n.z < 0.0) {
        n.xy = (1.0 - abs(n.yx)) * k;
    }
    return n.xy * 0.5 + 0.5;
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    float3 radiance = radiance_in[id.xy];
    radiance = all(isfinite(radiance)) ? max(radiance, 0.0) : float3(0.0, 0.0, 0.0);
    // Insane: 4-tap cross firefly suppression before FSR Ray Regeneration.
    // Cuts isolated single-pixel RT reflection spikes (car paint, chrome, night
    // wet roads) without softening real headlights or broad reflections.
    uint2 max_xy = uint2(width - 1u, height - 1u);
    float3 nb0 = max(radiance_in[uint2(id.x > 0u ? id.x - 1u : 0u, id.y)], 0.0);
    float3 nb1 = max(radiance_in[uint2(min(id.x + 1u, max_xy.x), id.y)], 0.0);
    float3 nb2 = max(radiance_in[uint2(id.x, id.y > 0u ? id.y - 1u : 0u)], 0.0);
    float3 nb3 = max(radiance_in[uint2(id.x, min(id.y + 1u, max_xy.y))], 0.0);
    float l0 = dot(nb0, float3(0.2126, 0.7152, 0.0722));
    float l1 = dot(nb1, float3(0.2126, 0.7152, 0.0722));
    float l2 = dot(nb2, float3(0.2126, 0.7152, 0.0722));
    float l3 = dot(nb3, float3(0.2126, 0.7152, 0.0722));
    float max_nb = max(max(l0, l1), max(l2, l3));
    float c_luma = dot(radiance, float3(0.2126, 0.7152, 0.0722));
    float cap = max_nb * 4.0 + 0.35;
    if (c_luma > cap && c_luma > 1e-5) {
        radiance *= cap / c_luma;
    }
    float hit = 0.0;
    if (has_hit != 0u) {
        uint2 hxy = min((uint2)(float2(id.xy) * float2(hit_scale_x, hit_scale_y)), uint2(hit_max_x, hit_max_y));
        hit = hit_in[hxy];
        hit = isfinite(hit) ? clamp(hit, 0.0, 65504.0) : 0.0;
    }
    signal_out[id.xy] = float4(radiance, hit);
    float4 guide = normals_in[id.xy];
    float3 n = guide.xyz;
    float length_squared = dot(n, n);
    n = length_squared > 1e-12 ? n * rsqrt(length_squared) : float3(0.0, 0.0, 1.0);
    // Insane: compress glossy roughness (<0.25) continuously (r^2 * 4, matching
    // at 0.25) so FSR Ray Regeneration treats metallic/clearcoat car paint as a
    // tight mirror lobe instead of over-blurring reflections.
    float raw_r = saturate(guide.w);
    float r = raw_r < 0.25 ? raw_r * raw_r * 4.0 : raw_r;
    normals_out[id.xy] = float4(octahedral(n), r, 0.0);
}

#endif
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Program {
    Pack,
    Encode,
    Prepare,
    Compose,
}

impl Program {
    fn source(self) -> String {
        match self {
            Program::Pack | Program::Encode => format!("#define ENCODE {}\n{SOURCE}", u32::from(self == Program::Encode)),
            Program::Prepare | Program::Compose => {
                format!("#define PREPARE {}\n{}", u32::from(self == Program::Prepare), include_str!("raw.hlsl"))
            }
        }
    }
}

struct Made {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are free-threaded.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

fn compile(device: &ID3D12Device, program: Program) -> Result<Made, String> {
    let code = crate::host::compile(&program.source(), windows::core::s!("main"), windows::core::s!("cs_5_1"))
        .map_err(|e| format!("HLSL compile of {program:?}: {e}"))?;
    // SAFETY: a compiled DXBC blob holding `[RootSignature(RS)]`.
    unsafe {
        let root: ID3D12RootSignature =
            device.CreateRootSignature(0, &code).map_err(|e| format!("CreateRootSignature: {e}"))?;
        let pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
            .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
        Ok(Made { root, pso })
    }
}

fn made(device: &ID3D12Device, program: Program) -> Result<&'static Made, String> {
    static PACK: OnceLock<Result<Made, String>> = OnceLock::new();
    static ENCODE: OnceLock<Result<Made, String>> = OnceLock::new();
    static PREPARE: OnceLock<Result<Made, String>> = OnceLock::new();
    static COMPOSE: OnceLock<Result<Made, String>> = OnceLock::new();
    let cell = match program {
        Program::Pack => &PACK,
        Program::Encode => &ENCODE,
        Program::Prepare => &PREPARE,
        Program::Compose => &COMPOSE,
    };
    cell.get_or_init(|| compile(device, program)).as_ref().map_err(Clone::clone)
}

/// The textures of one render size: the signal the denoiser reads, its
/// normals, and its output.
#[derive(Clone)]
pub(super) struct Targets {
    pub size: [u32; 2],
    pub signal: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub denoised: ID3D12Resource,
}

struct HeldTargets(Option<Targets>);
// SAFETY: D3D12 resources are free-threaded; reached under `TARGETS`' lock.
unsafe impl Send for HeldTargets {}
static TARGETS: Mutex<HeldTargets> = Mutex::new(HeldTargets(None));

const DEFAULT_HEAP: D3D12_HEAP_PROPERTIES = D3D12_HEAP_PROPERTIES {
    Type: D3D12_HEAP_TYPE_DEFAULT,
    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
    MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
    CreationNodeMask: 0,
    VisibleNodeMask: 0,
};

/// A texture of ours in `LAYOUT_SHADER_RESOURCE`, counted in the memory
/// account until it is destroyed.
fn create_texture(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> windows::core::Result<ID3D12Resource> {
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: a committed texture made in `D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE`.
    unsafe {
        device.CreateCommittedResource(
            &DEFAULT_HEAP,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
            None,
            &mut texture,
        )?;
    }
    let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    crate::hostmem::committed(crate::hostmem::Pool::RayReconstruction, &DEFAULT_HEAP, &texture);
    Ok(texture)
}

/// This size's targets, made where the size changed (the old size's go
/// first: the card need not hold both).
pub(super) fn targets(size: [u32; 2]) -> Result<Targets, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let mut held = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = held.0.as_ref().filter(|t| t.size == size) {
        return Ok(t.clone());
    }
    held.0 = None;
    let make = || create_texture(&host.device, size, FORMAT).map_err(|e| format!("{}x{} denoiser texture: {e}", size[0], size[1]));
    let t = Targets { size, signal: make()?, normals: make()?, denoised: make()? };
    tracing::info!(size = format_args!("{}x{}", size[0], size[1]), "FSR Ray Regeneration: its textures made");
    held.0 = Some(t.clone());
    Ok(t)
}

pub(super) fn release_targets() {
    let t = TARGETS.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    let raw = RAW_TARGETS.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    let r = RING.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    drop(t);
    drop(raw);
    drop(r);
}

/// The most views of one pass: seven shader resource views and five unordered ([`prepare`]).
const VIEWS: u32 = 12;
const RING_SLOTS: usize = 16;
const RING_MOST: usize = 64;

struct Ring<H> {
    heap: H,
    tokens: Vec<Arc<()>>,
    next: usize,
}

impl<H> Ring<H> {
    fn new(heap: H, slots: usize) -> Self {
        Self { heap, tokens: (0..slots).map(|_| Arc::new(())).collect(), next: 0 }
    }

    fn take(&mut self) -> Option<(usize, Arc<()>)> {
        let len = self.tokens.len();
        let slot = (0..len).map(|i| (self.next + i) % len).find(|&s| Arc::strong_count(&self.tokens[s]) == 1)?;
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        self.next = (slot + 1) % len;
        Some((slot, self.tokens[slot].clone()))
    }
}

fn ring_descriptors(slots: usize) -> u32 {
    VIEWS * slots as u32
}

fn slot_offset(slot: usize, step: usize) -> usize {
    slot * VIEWS as usize * step
}

fn ring_slot<H: Clone, E>(
    ring: &mut Option<Ring<H>>,
    make: impl FnOnce(usize) -> Result<H, E>,
) -> Result<Option<(H, usize, Arc<()>)>, E> {
    if let Some(r) = ring.as_mut()
        && let Some((slot, token)) = r.take()
    {
        return Ok(Some((r.heap.clone(), slot, token)));
    }
    let slots = ring.as_ref().map_or(RING_SLOTS, |r| r.tokens.len() * 2);
    if slots > RING_MOST {
        return Ok(None);
    }
    let r = ring.insert(Ring::new(make(slots)?, slots));
    Ok(r.take().map(|(slot, token)| (r.heap.clone(), slot, token)))
}

struct HeldRing(Option<Ring<ID3D12DescriptorHeap>>);
// SAFETY: a D3D12 descriptor heap is free-threaded; reached under `RING`'s lock.
unsafe impl Send for HeldRing {}
static RING: Mutex<HeldRing> = Mutex::new(HeldRing(None));

fn view_heap(device: &ID3D12Device, descriptors: u32) -> windows::core::Result<ID3D12DescriptorHeap> {
    // SAFETY: plain creation of a shader-visible heap.
    unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: descriptors,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            ..Default::default()
        })
    }
}

fn views_slot(list: &HostList, device: &ID3D12Device) -> Result<(ID3D12DescriptorHeap, usize), String> {
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    let mut grown = None;
    let taken = ring_slot(&mut ring.0, |slots| {
        grown = Some(slots);
        view_heap(device, ring_descriptors(slots))
    })
    .map_err(|e| format!("denoiser pass views: {e}"))?;
    if let Some(slots) = grown {
        tracing::info!(slots, "FSR Ray Regeneration: a ring of {} pass views made", ring_descriptors(slots));
    }
    if let Some((heap, slot, token)) = taken {
        list.hold(Box::new(token));
        return Ok((heap, slot));
    }
    let heap = view_heap(device, VIEWS).map_err(|e| format!("denoiser pass views: {e}"))?;
    Ok((heap, 0))
}

/// A slot of the shader-visible descriptor ring, set on `list` and kept by it
/// until it has run (zero per-frame heap allocations).
fn views(
    list: &HostList,
    device: &ID3D12Device,
    reads: &[Option<(&ID3D12Resource, DXGI_FORMAT)>],
    writes: &[Option<(&ID3D12Resource, DXGI_FORMAT)>],
) -> Result<D3D12_GPU_DESCRIPTOR_HANDLE, String> {
    let (heap, slot) = views_slot(list, device)?;
    // SAFETY: a shader-visible ring slot not held by any running list, writing live views.
    unsafe {
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let offset = slot_offset(slot, step);
        let start = heap.GetCPUDescriptorHandleForHeapStart().ptr + offset;
        let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * step };
        for (i, read) in reads.iter().enumerate() {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: read.map_or(DXGI_FORMAT_R32_FLOAT, |r| r.1),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
            };
            device.CreateShaderResourceView(read.map(|r| r.0), Some(&desc), at(i));
        }
        for (i, write) in writes.iter().enumerate() {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: write.map_or(FORMAT, |w| w.1),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
            };
            device.CreateUnorderedAccessView(write.map(|w| w.0), None, Some(&desc), at(reads.len() + i));
        }
        list.keep(&heap);
        list.list.SetDescriptorHeaps(&[Some(heap.clone())]);
        Ok(D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: heap.GetGPUDescriptorHandleForHeapStart().ptr + offset as u64,
        })
    }
}

fn run(list: &HostList, made: &Made, table: D3D12_GPU_DESCRIPTOR_HANDLE, size: [u32; 2], hit_dims: Option<[u32; 2]>) {
    let (has_hit, hit_max_x, hit_max_y, hit_scale_x, hit_scale_y) = match hit_dims {
        Some([hw, hh]) if hw > 0 && hh > 0 && size[0] > 0 && size[1] > 0 => (
            1u32,
            hw - 1,
            hh - 1,
            (hw as f32 / size[0] as f32).to_bits(),
            (hh as f32 / size[1] as f32).to_bits(),
        ),
        _ => (0u32, 0u32, 0u32, 0u32, 0u32),
    };
    let words = [size[0], size[1], has_hit, hit_max_x, hit_max_y, hit_scale_x, hit_scale_y, 0];
    dispatch(list, made, table, size, &words);
}

fn dispatch(list: &HostList, made: &Made, table: D3D12_GPU_DESCRIPTOR_HANDLE, size: [u32; 2], words: &[u32]) {
    list.note_gpu_work();
    // SAFETY: an open host list, our heap set, a compiled root signature and pipeline.
    unsafe {
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(&made.pso);
        list.list.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table);
        list.list.Dispatch(size[0].div_ceil(GROUP), size[1].div_ceil(GROUP), 1);
    }
}

/// What `pack` reads: the title's reflection radiance, the
/// half-resolution hit distance (where noted) and the guides' normals.
pub(super) struct PackInputs<'a> {
    pub radiance: &'a ID3D12Resource,
    pub hit: Option<&'a ID3D12Resource>,
    pub normals: &'a ID3D12Resource,
}

/// Records `pack` into `list`: the denoiser's signal and normals in
/// `targets`, left in `LAYOUT_SHADER_RESOURCE`.
pub(super) fn pack(list: &HostList, targets: &Targets, inputs: &PackInputs<'_>) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let made = made(&host.device, Program::Pack)?;
    // SAFETY: live resources.
    let format = |t: &ID3D12Resource| unsafe { t.GetDesc() }.Format;
    let hit_dims = inputs.hit.map(|h| {
        let d = unsafe { h.GetDesc() };
        [d.Width as u32, d.Height]
    });
    let table = views(
        list,
        &host.device,
        &[
            Some((inputs.radiance, format(inputs.radiance))),
            inputs.hit.map(|h| (h, format(h))),
            Some((inputs.normals, FORMAT)),
        ],
        &[Some((&targets.signal, FORMAT)), Some((&targets.normals, FORMAT))],
    )?;
    list.keep(&targets.signal);
    list.keep(&targets.normals);
    let (to_uav, to_srv): (Vec<Texture>, Vec<Texture>) =
        [&targets.signal, &targets.normals].map(srv_to_uav_around).into_iter().map(|[a, b]| (a, b)).unzip();
    record_textures(&list.list, &to_uav);
    run(list, made, table, targets.size, hit_dims);
    record_textures(&list.list, &to_srv);
    Ok(())
}

/// Records `encode` into `list`: the denoised radiance of `targets` into
/// the title's history `history` (an `R32_UINT` texture the title's
/// temporal resolve just wrote, in its unordered access layout).
/// Batches `denoised_to_srv` with a scoped UAV barrier on `history` so
/// RADV GFX12 avoids a full-GPU global `SYNC_ALL_SHADING` L2 flush.
pub(super) fn encode(
    list: &HostList,
    targets: &Targets,
    history: &ID3D12Resource,
    denoised_to_srv: Texture,
) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let made = made(&host.device, Program::Encode)?;
    let table = views(
        list,
        &host.device,
        &[
            Some((&targets.denoised, FORMAT)),
            Some((&targets.signal, FORMAT)),
            Some((&targets.normals, FORMAT)),
        ],
        &[Some((history, DXGI_FORMAT_R32_UINT)), None],
    )?;
    list.keep(&targets.denoised);
    list.keep(&targets.signal);
    list.keep(&targets.normals);
    list.keep(history);
    // Scoped compute UAV-to-UAV barrier on `history` (written by the title's
    // temporal resolve compute pass), batched with `targets.denoised` UAV->SRV.
    let history_uav = compute_uav_texture(history);
    record_textures(&list.list, &[denoised_to_srv, history_uav]);
    run(list, made, table, targets.size, None);
    Ok(())
}

/// The textures of the traced reflections' passes ([`super::raw`]), which keep their contents from
/// frame to frame: the denoiser's five inputs and its output.
#[derive(Clone)]
pub(super) struct RawTargets {
    size: [u32; 2],
    pub depth: ID3D12Resource,
    pub motion: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub albedo: ID3D12Resource,
    pub noisy: ID3D12Resource,
    pub filtered: ID3D12Resource,
}

struct HeldRawTargets(Option<RawTargets>);
// SAFETY: D3D12 resources are free-threaded; reached under `RAW_TARGETS`' lock.
unsafe impl Send for HeldRawTargets {}
static RAW_TARGETS: Mutex<HeldRawTargets> = Mutex::new(HeldRawTargets(None));

pub(super) fn raw_targets(size: [u32; 2]) -> Result<RawTargets, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let mut held = RAW_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = held.0.as_ref().filter(|t| t.size == size) {
        return Ok(t.clone());
    }
    held.0 = None;
    let make = |format| {
        create_texture(&host.device, size, format).map_err(|e| format!("{}x{} denoiser texture: {e}", size[0], size[1]))
    };
    let t = RawTargets {
        size,
        depth: make(DXGI_FORMAT_R32_FLOAT)?,
        motion: make(FORMAT)?,
        normals: make(FORMAT)?,
        albedo: make(FORMAT)?,
        noisy: make(FORMAT)?,
        filtered: make(FORMAT)?,
    };
    tracing::info!(size = format_args!("{}x{}", size[0], size[1]), "FSR Ray Regeneration: textures for the traced reflections made");
    held.0 = Some(t.clone());
    Ok(t)
}

/// `raw.hlsl`'s constants.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct RawConstants {
    pub size: [u32; 2],
    pub tan_half: [f32; 2],
    pub previous_z: [f32; 4],
    pub reset: u32,
    pub step: u32,
    pub inv_full: [f32; 2],
}

impl RawConstants {
    fn words(&self) -> [u32; 12] {
        let [a, b, c, d] = self.previous_z.map(f32::to_bits);
        let ([w, h], [x, y], [u, v]) = (self.size, self.tan_half.map(f32::to_bits), self.inv_full.map(f32::to_bits));
        [w, h, x, y, a, b, c, d, self.reset, self.step, u, v]
    }
}

/// Records the denoiser's inputs from the title's: radiance, hit distance, depth, motion vectors,
/// normals with gloss, specular color and rays. The targets are left in `LAYOUT_SHADER_RESOURCE`.
pub(super) fn prepare(
    list: &HostList,
    targets: &RawTargets,
    constants: &RawConstants,
    inputs: [&ID3D12Resource; 7],
) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let made = made(&host.device, Program::Prepare)?;
    let reads = inputs.map(|t| {
        // SAFETY: a live resource.
        let format = unsafe { t.GetDesc() }.Format;
        // The title's color targets are made typeless.
        Some((t, if format == DXGI_FORMAT_R8G8B8A8_TYPELESS { DXGI_FORMAT_R8G8B8A8_UNORM } else { format }))
    });
    let written = [&targets.depth, &targets.motion, &targets.normals, &targets.albedo, &targets.noisy];
    let writes = written.map(|t| Some((t, if std::ptr::eq(t, &targets.depth) { DXGI_FORMAT_R32_FLOAT } else { FORMAT })));
    let table = views(list, &host.device, &reads, &writes)?;
    for t in written.into_iter().chain(inputs) {
        list.keep(t);
    }
    let (to_uav, to_srv): (Vec<Texture>, Vec<Texture>) =
        written.map(srv_to_uav_around).into_iter().map(|[a, b]| (a, b)).unzip();
    record_textures(&list.list, &to_uav);
    dispatch(list, made, table, constants.size, &constants.words());
    record_textures(&list.list, &to_srv);
    Ok(())
}

/// Records the denoised radiance into the title's own `radiance`, and leaves that in the layout it
/// was found in.
pub(super) fn compose(
    list: &HostList,
    targets: &RawTargets,
    constants: &RawConstants,
    rays: &ID3D12Resource,
    (radiance, layout): (&ID3D12Resource, u32),
    filtered_to_srv: Texture,
) -> Result<(), String> {
    let [to_uav, back] = crate::barriers::uav_around(radiance, layout);
    let bound = crate::host::host().ok_or_else(|| "no host device".to_owned()).and_then(|host| {
        let made = made(&host.device, Program::Compose)?;
        let reads = [
            Some((&targets.filtered, FORMAT)),
            Some((&targets.noisy, FORMAT)),
            Some((&targets.normals, FORMAT)),
            Some((rays, DXGI_FORMAT_R32_UINT)),
            Some((&targets.depth, DXGI_FORMAT_R32_FLOAT)),
            None,
            None,
        ];
        let table = views(list, &host.device, &reads, &[Some((radiance, DXGI_FORMAT_R11G11B10_FLOAT)), None, None, None, None])?;
        Ok((made, table))
    });
    let (made, table) = match bound {
        Ok(bound) => bound,
        Err(why) => {
            record_textures(&list.list, &[filtered_to_srv]);
            return Err(why);
        }
    };
    list.keep(&targets.filtered);
    list.keep(radiance);
    record_textures(&list.list, &[filtered_to_srv, to_uav]);
    dispatch(list, made, table, constants.size, &constants.words());
    record_textures(&list.list, &[back]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_programs_compile_under_fxc() {
        for program in [Program::Pack, Program::Encode, Program::Prepare, Program::Compose] {
            let code = crate::host::compile(&program.source(), windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .unwrap_or_else(|e| panic!("{program:?}: {e}"));
            assert!(!code.is_empty());
        }
    }

    /// The shader's packing, as written in HLSL above.
    fn rgb9e5(c: [f32; 3]) -> u32 {
        let c = c.map(|v| v.clamp(0.0, 65408.0));
        let most = c[0].max(c[1]).max(c[2]);
        let mut e = (most.max(1e-30).log2().floor() as i32).max(-16) + 1;
        let mut inv_step = 2f32.powi(9 - e);
        if (most * inv_step + 0.5).floor() as u32 == 512 {
            e += 1;
            inv_step *= 0.5;
        }
        let q = c.map(|v| ((v * inv_step + 0.5).floor() as u32).min(511));
        q[0] | (q[1] << 9) | (q[2] << 18) | (((e + 15) as u32) << 27)
    }

    /// `R9G9B9E5_SHAREDEXP` as the card reads it.
    fn decode(v: u32) -> [f32; 3] {
        let scale = 2f32.powi((v >> 27) as i32 - 24);
        [v & 511, (v >> 9) & 511, (v >> 18) & 511].map(|m| m as f32 * scale)
    }

    #[test]
    fn rgb9e5_round_trips_within_its_precision() {
        for c in [[0.0, 0.0, 0.0], [1.0, 0.5, 0.25], [8.0, 12.5, 22.0], [624.0, 528.0, 472.0], [0.03, 0.001, 0.2]] {
            let back = decode(rgb9e5(c));
            let most = c.iter().copied().fold(0.0f32, f32::max);
            for (a, b) in c.iter().zip(back) {
                assert!((a - b).abs() <= most / 256.0 + 1e-6, "{c:?} came back as {back:?}");
            }
        }
        assert_eq!(decode(rgb9e5([1e9, 0.0, 0.0]))[0], 65408.0, "clamped to the format's largest");
    }

    #[test]
    fn the_shader_packs_as_the_test_does() {
        let shader = &SOURCE[SOURCE.find("uint rgb9e5").unwrap()..];
        for step in [
            "max(-16, (int)floor(log2(max(most, 1e-30)))) + 1",
            "exp2((float)(9 - e))",
            "== 512u",
            "q.r | (q.g << 9) | (q.b << 18) | ((uint)(e + 15) << 27)",
        ] {
            assert!(shader.contains(step), "the shader lost `{step}`");
        }
    }

    #[test]
    fn encode_and_pack_are_one_source_two_programs() {
        assert!(Program::Encode.source().starts_with("#define ENCODE 1"));
        assert!(Program::Pack.source().starts_with("#define ENCODE 0"));
    }

    #[test]
    fn ring_reuses_released_slots_and_grows_when_full() {
        let mut ring: Option<Ring<usize>> = None;
        let mut held = Vec::new();
        let mut made = 0usize;
        for expected in 0..RING_SLOTS {
            let (heap, slot, token) = ring_slot(&mut ring, |slots| -> Result<usize, ()> {
                made += 1;
                Ok(slots)
            })
            .unwrap()
            .unwrap();
            assert_eq!(heap, RING_SLOTS);
            assert_eq!(slot, expected);
            held.push(token);
        }
        assert_eq!(made, 1);
        // Releasing slot 0 allows immediate reuse without growing.
        held.remove(0);
        let (heap, slot, token) = ring_slot(&mut ring, |_| -> Result<usize, ()> {
            made += 1;
            Ok(999)
        })
        .unwrap()
        .unwrap();
        assert_eq!(heap, RING_SLOTS);
        assert_eq!(slot, 0);
        assert_eq!(made, 1);
        held.push(token);
        // When all slots are held, the ring doubles.
        let (heap, slot, _token) = ring_slot(&mut ring, |slots| -> Result<usize, ()> {
            made += 1;
            Ok(slots)
        })
        .unwrap()
        .unwrap();
        assert_eq!(heap, RING_SLOTS * 2);
        assert_eq!(slot, 0);
        assert_eq!(made, 2);
    }
}
