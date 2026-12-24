//! FSR Ray Regeneration given the reflections as the title traced them, ahead of the title's own
//! spatial filter ([`super::FILTER`]): the denoised radiance replaces the filter's input, and the
//! title's chain goes on from there.
//!
//! Ported from PengVIn 0.3.0 (GPL-3.0-or-later), `crates/pengvin-gpu/src/external/rr.rs` and
//! `apps/pengvin/src/setup/rr/denoiser.cpp`. `LARP_RAYREGEN_RAW=0`: the denoiser runs after the
//! title's temporal resolve instead, over its filtered reflections ([`super::after_resolve`]).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use super::pass;
use crate::ffx::{self, Header};
use crate::host::HostList;

/// Frames in a row without it before the denoiser goes back behind the temporal resolve.
const FALL_BACK_AFTER: u64 = 240;
/// Frames a camera may lag the next one's and still be its history.
const FRAME_JITTER: u64 = 2;
const DEPTH_BOUNDS: [f32; 2] = [0.01, 5000.0];

static MISSED: AtomicU64 = AtomicU64::new(0);

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_RAYREGEN_RAW"))
}

/// Whether the denoiser runs ahead of the spatial filter; the pass behind the resolve then stays out.
pub(crate) fn on() -> bool {
    asked() && MISSED.load(Relaxed) < FALL_BACK_AFTER
}

/// What the spatial filter is bound to: title textures by address, and the first words of its
/// constants `t1+1` (projection) and `t1+11` (view).
pub(crate) struct Title {
    pub radiance: Option<usize>,
    pub hit: Option<usize>,
    pub depth: Option<usize>,
    pub rays: Option<usize>,
    pub motion: Option<usize>,
    pub projection: Vec<u32>,
    pub view: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Camera {
    frame: u64,
    position: [f32; 3],
    right: [f32; 3],
    up: [f32; 3],
    forward: [f32; 3],
    /// Tangents of half the fields of view.
    tan_half: [f32; 2],
    planes: [f32; 2],
    /// Of the full-resolution frame.
    render: [u32; 2],
    /// The ray through the frame's center: off `forward` by the jitter.
    center: [f32; 3],
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl Camera {
    fn read(projection: &[u32], view: &[u32], frame: u64) -> Option<Self> {
        let c: Vec<f32> = projection.iter().map(|w| f32::from_bits(*w)).collect();
        if c.len() < 19 || !c[..19].iter().all(|v| v.is_finite()) {
            return None;
        }
        let render = [c[17] as u32, c[18] as u32];
        let whole = render[0] as f32 == c[17] && render[1] as f32 == c[18];
        if !whole || render.contains(&0) || !(c[0] > 0.0 && c[1] > 0.0 && c[13] > 0.0 && c[14] > c[13]) {
            return None;
        }
        let seen = crate::rr::View::of_constants(view)?;
        let column = |j: usize, sign: f32| std::array::from_fn(|i| sign * seen.world_to_view[i][j]);
        Some(Self {
            frame,
            position: seen.position,
            right: column(0, 1.0),
            up: column(1, 1.0),
            // The title looks down -z.
            forward: column(2, -1.0),
            tan_half: [c[0], c[1]],
            planes: [c[13], c[14]],
            render,
            center: [c[6], c[9], c[12]],
        })
    }

    /// Pixels of a frame of `size`.
    fn jitter(&self, size: [u32; 2]) -> [f32; 2] {
        [
            -dot(self.center, self.right) * size[0] as f32 * 0.5 / self.tan_half[0],
            dot(self.center, self.up) * size[1] as f32 * 0.5 / self.tan_half[1],
        ]
    }

    fn follows(&self, last: &Camera) -> bool {
        let delta: [f32; 3] = std::array::from_fn(|i| last.position[i] - self.position[i]);
        self.frame.checked_sub(last.frame).is_some_and(|gap| gap <= FRAME_JITTER)
            && (0..2).all(|i| (self.planes[i] / last.planes[i] - 1.0).abs() < 0.01)
            && (0..2).all(|i| (self.tan_half[i] / last.tan_half[i] - 1.0).abs() < 0.05)
            && dot(delta, delta) < 25.0
            && dot(last.forward, self.forward) > 0.94
            && dot(last.up, self.up) > 0.94
    }

    /// World to view, looking down +z, for row vectors.
    fn world_to_view(&self) -> [f32; 16] {
        let axes = [self.right, self.up, self.forward];
        let mut m = [0.0; 16];
        for (j, axis) in axes.into_iter().enumerate() {
            for i in 0..3 {
                m[i * 4 + j] = axis[i];
            }
            m[12 + j] = -dot(self.position, axis);
        }
        m[15] = 1.0;
        m
    }

    /// View to clip looking down +z, depth 1 at the near plane.
    fn view_to_clip(&self) -> [f32; 16] {
        let [near, far] = self.planes;
        let mut m = [0.0; 16];
        m[0] = 1.0 / self.tan_half[0];
        m[5] = 1.0 / self.tan_half[1];
        m[10] = near / (near - far);
        m[11] = 1.0;
        m[14] = -far * near / (near - far);
        m
    }

    /// What takes a point of this view to its depth in `last`'s.
    fn previous_z(&self, last: &Camera) -> [f32; 4] {
        let delta = std::array::from_fn(|i| last.position[i] - self.position[i]);
        let z = last.forward;
        [dot(self.right, z), dot(self.up, z), dot(self.forward, z), -dot(delta, z)]
    }
}

static LAST: Mutex<Option<Camera>> = Mutex::new(None);

/// Ahead of the title's spatial filter in `list`. Whether anything was recorded: the list's
/// pipeline, root signature and heaps are then ours.
pub(crate) fn before_filter(list: &HostList, title: &Title) -> bool {
    let mut touched = false;
    match record(list, title, &mut touched) {
        Ok(()) => {
            MISSED.store(0, Relaxed);
            super::FAILED_IN_A_ROW.store(0, Relaxed);
            if super::DENOISED.fetch_add(1, Relaxed) == 0 {
                tracing::info!("FSR Ray Regeneration: the first frame's reflections denoised, as traced");
            }
        }
        Err(why) => {
            if MISSED.fetch_add(1, Relaxed) + 1 == FALL_BACK_AFTER {
                tracing::warn!("FSR Ray Regeneration: no traced reflections ({why}); the title's filtered ones are used from now on");
            }
            super::skipped(&why);
        }
    }
    touched
}

fn size_of(texture: &ID3D12Resource) -> [u32; 2] {
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    [desc.Width as u32, desc.Height]
}

fn record(list: &HostList, title: &Title, touched: &mut bool) -> Result<(), String> {
    let api = ffx::api().ok_or("no FidelityFX runtime")?;
    let now = crate::queue::presented() + 1;
    let camera = Camera::read(&title.projection, &title.view, now).ok_or("the spatial filter's camera not read")?;

    *touched = true;
    let mut held = Vec::new();
    let mut get = |address, name, format| super::host_texture(list, address, name, format, &mut held, false);
    let radiance = get(title.radiance, "traced radiance", 26)?;
    let hit = get(title.hit, "traced hit distance", 34)?;
    let depth = get(title.depth, "reflection depth", 41)?;
    let rays = get(title.rays, "reflection rays", 42)?;
    let motion = get(title.motion, "motion vectors", 34)?;
    let size = size_of(&radiance);
    for (name, t) in [("hit distance", &hit), ("depth", &depth), ("rays", &rays)] {
        if size_of(t) != size {
            return Err(format!("reflection {name} is not of the radiance's size"));
        }
    }
    // Half the frame's resolution, or all of it (`full_reflections`).
    let step = camera.render[0].div_ceil(size[0]);
    if !(1..=2).contains(&step) || size != camera.render.map(|n| n / step) {
        return Err(format!("reflections of {size:?} in a frame of {:?}", camera.render));
    }
    if size_of(&motion) != camera.render {
        return Err("motion vectors not of the frame's size".to_owned());
    }
    let jitter = camera.jitter(size);
    if !jitter.iter().all(|j| j.is_finite()) {
        return Err("the spatial filter's jitter not read".to_owned());
    }
    let (normals, specular) = crate::rr::denoiser_materials(list, camera.render)?;
    let output = title.radiance.and_then(crate::resource::held_texture).ok_or("traced radiance: texture released")?;
    let (copy, _) = crate::resource::host_side(output.get()).ok_or("traced radiance: no host copy")?;
    crate::barriers::flush(list);
    let layout = list
        .layout_behind(&copy, crate::rrraw::Binding::Read)
        .filter(|layout| *layout != crate::barriers::LAYOUT_UNDEFINED)
        .ok_or("traced radiance: no defined layout")?;

    let targets = pass::raw_targets(size)?;
    let (runtime, new) = super::context(size)?;
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(camera);
    let last = last.filter(|last| !new && camera.follows(last));
    let reset = last.is_none();
    let previous = last.unwrap_or(camera);
    let constants = pass::RawConstants {
        size,
        tan_half: camera.tan_half,
        previous_z: camera.previous_z(&previous),
        reset: u32::from(reset),
        step,
        inv_full: camera.render.map(|n| 1.0 / n as f32),
    };
    pass::prepare(list, &targets, &constants, [&radiance, &hit, &depth, &motion, &normals, &specular, &rays])?;

    let read = |t: &ID3D12Resource| ffx::resource(t, ffx::STATE_PIXEL_COMPUTE_READ);
    let mut signal = super::DispatchSignal {
        header: Header::new(super::DISPATCH_INDIRECT_SPECULAR),
        signal: super::Signal {
            input: read(&targets.noisy),
            output: ffx::resource(&targets.filtered, ffx::STATE_UNORDERED_ACCESS),
            checkerboard_origin: 0,
        },
    };
    let mut d = super::DispatchDenoiser {
        header: Header::new(super::DISPATCH_DENOISER),
        command_list: list.list.as_raw(),
        linear_depth: read(&targets.depth),
        motion_vectors: read(&targets.motion),
        normals: read(&targets.normals),
        specular_albedo: read(&targets.albedo),
        diffuse_albedo: read(&targets.albedo),
        motion_vector_scale: [1.0; 3],
        jitter,
        camera_position_delta: std::array::from_fn(|i| previous.position[i] - camera.position[i]),
        view: camera.world_to_view(),
        projection: camera.view_to_clip(),
        linear_depth_bounds: DEPTH_BOUNDS,
        render: size,
        frame_index: super::next_frame_index(),
        flags: super::DISPATCH_NON_ENCODED_ALBEDO | if reset { super::DISPATCH_RESET } else { 0 },
    };
    d.header.next = &mut signal.header;
    let [to_uav, to_srv] = crate::barriers::srv_to_uav_around(&targets.filtered);
    crate::barriers::record_textures(&list.list, &[to_uav]);
    let result = {
        let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the runtime's context, an open host list, live resources
        // and a chain of descriptions alive for the call.
        unsafe { (api.dispatch)(&mut *context, &d.header) }
    };
    // The list's run needs the context: destroyed only after it.
    list.hold(Box::new(runtime));
    if result != ffx::OK {
        crate::barriers::record_textures(&list.list, &[to_srv]);
        if super::FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= super::GIVE_UP_AFTER {
            super::give_up(&format!("{} dispatches in a row refused", super::GIVE_UP_AFTER));
        }
        return Err(format!("the runtime refused the dispatch ({})", super::code_name(result)));
    }
    pass::compose(list, &targets, &constants, &rays, (&radiance, layout), to_srv)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spatial filter's constants as a run of the title had them.
    fn seen(frame: u64) -> Camera {
        let projection = [
            0.68674713f32, 0.38629526, -0.15000226, -1.000015, -0.4502536, -0.013681703, 0.7540995, -0.51854926, 0.01188026,
            -0.6550824, 6.859912e-7, 0.38587007, 0.046915717, 0.15, 10000.0, -1.8971202, 9.210338, 1712.0, 960.0,
        ];
        let view = [
            -0.6556323f32, -0.035417736, -0.7542493, 0.0, -0.75508034, 0.030754352, 0.65491056, 0.0, 9.988993e-7, 0.9988993,
            -0.04690678, 0.0, 0.0, 0.0, 0.0, 1.0, 1.45614, 0.0, 0.0, 0.0, 0.0, 2.5886934, 0.0, 0.0, 0.00033194327, 2.3163358e-5,
            1.5000226e-5, -1.0, 0.0, 0.0, 0.15000226, 0.0, -0.6556323, -0.75508034, 9.988993e-7, 0.0, -0.035417736, 0.030754352,
            0.9988993, 0.0, -0.7542493, 0.65491056, -0.04690678, 0.0, 0.0, 0.0, 0.0, 1.0, 2120.3657, -99.25666, -3.533614,
        ];
        let bits = |v: &[f32]| v.iter().map(|f| f.to_bits()).collect::<Vec<_>>();
        Camera::read(&bits(&projection), &bits(&view), frame).expect("a camera")
    }

    #[test]
    fn the_titles_camera_is_read_with_its_jitter() {
        let c = seen(1);
        assert_eq!((c.render, c.planes), ([1712, 960], [0.15, 10000.0]));
        assert!(dot(c.center, c.forward) > 0.999, "the center ray looks ahead");
        // The same offsets the view's constants give in clip space (words 24 and 25).
        let j = c.jitter([856, 480]);
        assert!((j[0].abs() - 0.00033194327 * 428.0).abs() < 2e-3, "{j:?}");
        assert!((j[1].abs() - 2.3163358e-5 * 240.0).abs() < 2e-3, "{j:?}");
    }

    #[test]
    fn a_point_ahead_lands_at_its_depth() {
        let c = seen(1);
        let world: [f32; 3] = std::array::from_fn(|i| c.position[i] + 10.0 * c.forward[i] + 2.0 * c.right[i]);
        let v = c.world_to_view();
        let at = |j: usize| (0..3).map(|i| world[i] * v[i * 4 + j]).sum::<f32>() + v[12 + j];
        assert!((at(0) - 2.0).abs() < 1e-2 && at(1).abs() < 1e-2 && (at(2) - 10.0).abs() < 1e-2);
        let p = c.view_to_clip();
        let depth = |z: f32| (z * p[10] + p[14]) / (z * p[11]);
        assert!((depth(0.15) - 1.0).abs() < 1e-5 && depth(10000.0).abs() < 1e-5);
    }

    #[test]
    fn a_step_ahead_is_the_previous_depths_gain() {
        let last = seen(1);
        let mut now = seen(2);
        now.position = std::array::from_fn(|i| last.position[i] + 0.5 * last.forward[i]);
        assert!(now.follows(&last));
        let [_, _, z, w] = now.previous_z(&last);
        assert!((10.0 * z + w - 10.5).abs() < 1e-3);
        now.frame = 5;
        assert!(!now.follows(&last), "a gap is no history");
        now.frame = 2;
        now.position[0] += 100.0;
        assert!(!now.follows(&last), "nor is a jump");
    }
}
