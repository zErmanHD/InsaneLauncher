//! Each visible place has a latest view, at most one outstanding redraw
//! and a cached result (including "does not fit"). Only presents request
//! redraws, so input polls between two frames coalesce.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

use larp_overlay::settings::{Row, Target};
use larp_overlay::{Notice, PerfView, Point, SettingsView, Theme};
use super::copy::{self, Output, Pool, Prepared};
use super::fit::{self, Room};
use crate::host::Host;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Middle,
    Corner,
    Top,
    Alert,
    Toast,
    RadioArt,
}

// Notices avoid the panels recorded before them. F10 has the advisor's
// information already and must stay above the non-interactive F9 panel.
pub(super) const PLACES: [Place; 4] = [Place::Corner, Place::Top, Place::Alert, Place::Middle];

enum Scene {
    Settings(SettingsView),
    Perf(PerfView),
    Notice(Notice),
    Toast(Notice, u32),
    RadioArt(super::RadioArtOverlay),
}

struct Slot {
    scene: Arc<Scene>,
    pool: Arc<Mutex<Pool>>,
    pending: Option<Arc<Job>>,
    drawn: Option<Drawn>,
    presented: Option<Arc<Job>>,
}

pub(super) struct Job {
    scene: Arc<Scene>,
    output: Output,
    room: Room,
    pool: Arc<Mutex<Pool>>,
}

struct Drawn {
    job: Arc<Job>,
    panel: Option<Arc<Prepared>>,
}

static SLOTS: [Mutex<Option<Slot>>; 6] = [const { Mutex::new(None) }; 6];
static SHOWN: AtomicU32 = AtomicU32::new(0);
static LAST_TOAST_KEY: Mutex<Option<(String, u8, u8)>> = Mutex::new(None);
static LAST_RADIO_ART_KEY: Mutex<Option<(u64, [i32; 4], [i32; 4])>> = Mutex::new(None);

impl Place {
    fn slot(self) -> MutexGuard<'static, Option<Slot>> {
        SLOTS[self as usize].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn show(self, scene: Scene) {
        let mut guard = self.slot();
        let scene = Arc::new(scene);
        if let Some(slot) = guard.as_mut() {
            // Ordinary settings changes (a drag in particular) can arrive
            // faster than a redraw, and so can samples on a busy machine.
            // Let the redraw under way reach the screen unless its tab or
            // notice was replaced.
            let follows = match (&*slot.scene, &*scene) {
                (Scene::Settings(a), Scene::Settings(b)) => a.tab == b.tab,
                (Scene::Perf(_), Scene::Perf(_)) => true,
                _ => false,
            };
            if !follows {
                slot.pending = None;
            }
            slot.scene = scene;
        } else {
            *guard = Some(Slot {
                scene, pool: Arc::default(), pending: None, drawn: None, presented: None,
            });
            SHOWN.fetch_or(1 << self as u32, Ordering::Release);
        }
    }

    fn hide(self) {
        let previous = {
            let mut slot = self.slot();
            SHOWN.fetch_and(!(1 << self as u32), Ordering::Release);
            slot.take()
        };
        drop(previous);
    }

    pub(super) fn panel(self, host: &Host, output: Output, room: Room) -> Option<(Arc<Prepared>, Arc<Job>)> {
        let mut guard = self.slot();
        let slot = guard.as_mut()?;
        let room = if matches!(self, Self::Top | Self::Alert) { room } else { Room::default() };
        if let Some(job) = slot.request(output, room) {
            if matches!(self, Self::Middle | Self::Corner) && let Some(worker) = worker() {
                // A full channel already guarantees a scan of both slots.
                let _ = worker.try_send(());
            } else {
                // Small notices, or a machine where thread creation failed.
                drop(guard);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.draw(host)))
                    .unwrap_or_else(|_| {
                        tracing::warn!("overlay: drawing panicked");
                        Ok(None)
                    });
                guard = self.slot();
                // Another present may have replaced this request while we
                // were unlocked. Never draw its result into this back buffer.
                if !guard.as_mut()?.finish(job, result) {
                    return None;
                }
            }
        }
        let drawn = guard.as_ref()?.drawn.as_ref()?;
        Some((drawn.panel.clone()?, drawn.job.clone()))
    }
}

impl Slot {
    fn request(&mut self, output: Output, room: Room) -> Option<Arc<Job>> {
        let current = |job: &Job| job.output == output && job.room == room;
        // While dragging a slider, let one in-flight raster finish. Keep
        // the last visible panel until its replacement is ready, including
        // its exact pointer transform. Never reuse it across a resize or move.
        let compatible = |job: &Job| job.output.size == output.size
            && job.output.position == output.position && job.room == room;
        if self.pending.as_ref().is_some_and(|job| compatible(job)) {
            return None;
        }
        self.pending = None;
        if let Some(drawn) = &self.drawn {
            if current(&drawn.job) && Arc::ptr_eq(&self.scene, &drawn.job.scene) {
                return None;
            }
            if !compatible(&drawn.job) || matches!(&*self.scene, Scene::Notice(_) | Scene::Toast(..) | Scene::RadioArt(_)) {
                self.drawn = None;
                self.presented = None;
            }
        }
        let job = Arc::new(Job { scene: self.scene.clone(), output, room, pool: self.pool.clone() });
        self.pending = Some(job.clone());
        Some(job)
    }

    fn finish(&mut self, job: Arc<Job>, result: Result<Option<Arc<Prepared>>, ()>) -> bool {
        // Never publish an upload from a previous session, resize or corner.
        if self.pending.as_ref().is_none_or(|pending| !Arc::ptr_eq(pending, &job)) {
            return false;
        }
        self.pending = None;
        self.drawn = result.ok().map(|panel| Drawn { job, panel });
        if self.drawn.as_ref().is_none_or(|d| d.panel.is_none()) {
            self.presented = None;
        }
        true
    }
}

impl Job {
    /// A frame-generation list rejected by cadence never moves hit targets.
    pub fn presented(self: Arc<Self>) {
        if let Some(slot) = Place::Middle.slot().as_mut()
            && Arc::ptr_eq(&slot.pool, &self.pool)
        {
            slot.presented = Some(self);
        }
    }

    /// A failure to fit or a caught panic is cached. Transient failures retry next present.
    fn draw(&self, host: &Host) -> Result<Option<Arc<Prepared>>, ()> {
        let size = self.output.size;
        if let Scene::RadioArt(art) = &*self.scene {
            let Some((picture, fit)) = rasterize_radio_art(size, art) else {
                return Ok(None);
            };
            return copy::prepare(host, &self.pool, self.output, &picture, fit).map(Some).ok_or(());
        }
        let fit = match &*self.scene {
            Scene::Settings(_) => fit::settings(size, self.output.percent),
            Scene::Perf(view) => fit::corner(size, view.size(), self.output.percent, self.output.position),
            Scene::Notice(view) => fit::notice(size, self.room, view),
            Scene::Toast(view, _) => fit::toast(size, view),
            Scene::RadioArt(_) => unreachable!(),
        };
        let Some(fit) = fit else { return Ok(None) };
        static THEME: OnceLock<Theme> = OnceLock::new();
        let theme = THEME.get_or_init(|| Theme::parse(&std::env::var("LARP_OVERLAY_THEME").unwrap_or_default()));
        let effective_opacity = match &*self.scene {
            Scene::Toast(_, op) => *op,
            _ => self.output.opacity,
        };
        let theme = &theme.for_opacity(effective_opacity);
        let picture = match &*self.scene {
            Scene::Settings(view) => view.draw_with_opacity(theme, fit.scale, effective_opacity),
            Scene::Perf(view) => view.draw_with_opacity(theme, fit.scale, effective_opacity),
            Scene::Notice(view) => view.draw_with_opacity(theme, fit.scale, fit.most, effective_opacity),
            Scene::Toast(view, _) => view.draw_with_opacity(theme, fit.scale, fit.most, effective_opacity),
            Scene::RadioArt(_) => unreachable!(),
        };
        copy::prepare(host, &self.pool, self.output, &picture, fit).map(Some).ok_or(())
    }
}

fn worker() -> Option<&'static SyncSender<()>> {
    static WORKER: OnceLock<Option<SyncSender<()>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (wake, requests) = mpsc::sync_channel(1);
        match std::thread::Builder::new().name("larp-overlay".into()).spawn(move || draw_panels(requests)) {
            Ok(_) => Some(wake),
            Err(error) => {
                tracing::warn!(%error, "overlay: falling back to drawing on present");
                None
            }
        }
    }).as_ref()
}

fn draw_panels(requests: Receiver<()>) {
    while requests.recv().is_ok() {
        for place in [Place::Middle, Place::Corner] {
            let job = place.slot().as_ref().and_then(|s| s.pending.clone());
            let Some(job) = job else { continue };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                job.draw(crate::host::host().ok_or(())?)
            })).unwrap_or_else(|_| {
                tracing::warn!("overlay: drawing panicked");
                Ok(None)
            });
            if let Some(slot) = place.slot().as_mut() {
                slot.finish(job, result);
            }
        }
    }
}

pub fn show_settings(view: SettingsView) {
    Place::Middle.show(Scene::Settings(view));
}

/// A drag can retain the transform from its press even as F10 resizes.
#[derive(Clone, Copy)]
pub struct SettingsTransform {
    size: (u32, u32),
    fit: fit::Fit,
}

impl SettingsTransform {
    pub fn point(self, cursor: [f32; 2]) -> Point {
        self.fit.point(self.size, cursor)
    }
}

pub fn settings_transform() -> Option<SettingsTransform> {
    let output = Place::Middle.slot().as_ref()?.presented.as_ref()?.output;
    Some(SettingsTransform { size: output.size, fit: fit::settings(output.size, output.percent)? })
}

pub fn settings_point(cursor: [f32; 2]) -> Option<Point> {
    Some(settings_transform()?.point(cursor))
}

/// Whether the latest view has the same control at `point` as the picture on
/// screen, so a replacement cannot receive a click meant for the old one.
pub fn settings_point_is_current(point: Point) -> bool {
    let (presented, latest) = {
        let guard = Place::Middle.slot();
        let Some(slot) = guard.as_ref() else { return false };
        let Some(presented) = slot.presented.clone() else { return false };
        (presented, slot.scene.clone())
    };
    if Arc::ptr_eq(&presented.scene, &latest) {
        return true;
    }
    let (Scene::Settings(old), Scene::Settings(new)) = (&*presented.scene, &*latest) else { return false };
    same_target(old, new, point)
}

fn same_target(old: &SettingsView, new: &SettingsView, point: Point) -> bool {
    if old.tab != new.tab {
        return false;
    }
    let target = old.target(point);
    if target != new.target(point) {
        return false;
    }
    // A setting can appear or disappear without changing the number of
    // rows. Reset can also move to another selection at the same position.
    let row = match target {
        Some(Target::Reset) if old.selected == new.selected => old.selected,
        Some(Target::Reset) => return false,
        Some(Target::Row(i) | Target::Previous(i) | Target::Next(i) | Target::Switch(i)
            | Target::Slider(i, _) | Target::Press(i)) => i,
        _ => return true,
    };
    matches!((old.rows.get(row), new.rows.get(row)),
        (Some(Row::Setting(a)), Some(Row::Setting(b))) if a.label == b.label)
}

pub fn hide() {
    Place::Middle.hide();
}

pub(crate) fn show_perf(view: PerfView) {
    Place::Corner.show(Scene::Perf(view));
}

pub(crate) fn hide_corner() {
    Place::Corner.hide();
}

pub(crate) fn show_progress(notice: Notice) {
    Place::Top.show(Scene::Notice(notice));
}

pub(crate) fn hide_top() {
    Place::Top.hide();
}

pub(crate) fn show_notice(notice: Notice) {
    Place::Alert.show(Scene::Notice(notice));
}

pub(crate) fn hide_alert() {
    Place::Alert.hide();
}

/// The progress card is at the top of the picture.
pub(crate) fn top_shown() -> bool {
    SHOWN.load(Ordering::Acquire) & (1 << Place::Top as u32) != 0
}

pub(crate) fn menu_shown() -> bool {
    SHOWN.load(Ordering::Acquire) & (1 << Place::Middle as u32) != 0
}

pub(crate) fn sync_toast() -> bool {
    let Some(toast) = super::poll_achievement_toast() else {
        if SHOWN.load(Ordering::Acquire) & (1 << Place::Toast as u32) != 0 {
            Place::Toast.hide();
            *LAST_TOAST_KEY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        return false;
    };
    let alpha_step = (toast.alpha.clamp(0.0, 1.0) * 20.0).round() as u8;
    let prog_step = (toast.progress.clamp(0.0, 1.0) * 40.0).round() as u8;
    if alpha_step == 0 {
        return false;
    }
    let key = (toast.id, alpha_step, prog_step);
    let mut last = LAST_TOAST_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&key) {
        *last = Some(key);
        drop(last);
        let base_opacity = super::overlay_opacity().max(85);
        let opacity = ((base_opacity as f32 * (f32::from(alpha_step) / 20.0)).round() as u32).clamp(1, 100);
        let notice = Notice::Achievement {
            headline: toast.headline,
            detail: toast.detail,
            gamerscore: toast.gamerscore,
            progress: f32::from(prog_step) / 40.0,
        };
        Place::Toast.show(Scene::Toast(notice, opacity));
    }
    true
}

pub(crate) fn sync_radio_art() -> bool {
    let Some(art) = super::poll_radio_art() else {
        if SHOWN.load(Ordering::Acquire) & (1 << Place::RadioArt as u32) != 0 {
            Place::RadioArt.hide();
            *LAST_RADIO_ART_KEY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        return false;
    };
    let quant = |v: [f32; 4]| v.map(|x| (x * 4096.0).round() as i32);
    let key = (art.revision, quant(art.rect), quant(art.clip));
    let mut last = LAST_RADIO_ART_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&key) {
        *last = Some(key);
        drop(last);
        Place::RadioArt.show(Scene::RadioArt(art));
    }
    true
}

fn rasterize_radio_art(size: (u32, u32), art: &super::RadioArtOverlay) -> Option<(larp_overlay::Picture, fit::Fit)> {
    let (ow, oh) = size;
    if ow == 0 || oh == 0 || art.width == 0 || art.height == 0 {
        return None;
    }
    let expected = (art.width as usize).checked_mul(art.height as usize)?.checked_mul(4)?;
    if art.rgba_premul.len() < expected {
        return None;
    }
    let (fw, fh) = (ow as f32, oh as f32);
    let rx = art.rect[0] * fw;
    let ry = art.rect[1] * fh;
    let rw = art.rect[2] * fw;
    let rh = art.rect[3] * fh;
    if !rx.is_finite() || !ry.is_finite() || !rw.is_finite() || !rh.is_finite() || rw < 1.0 || rh < 1.0 {
        return None;
    }
    let cx0 = (art.clip[0] * fw).clamp(0.0, fw);
    let cy0 = (art.clip[1] * fh).clamp(0.0, fh);
    let cx1 = ((art.clip[0] + art.clip[2]) * fw).clamp(0.0, fw);
    let cy1 = ((art.clip[1] + art.clip[3]) * fh).clamp(0.0, fh);

    let x0 = rx.floor().max(cx0.floor()).clamp(0.0, fw) as u32;
    let y0 = ry.floor().max(cy0.floor()).clamp(0.0, fh) as u32;
    let x1 = (rx + rw).ceil().min(cx1.ceil()).clamp(0.0, fw) as u32;
    let y1 = (ry + rh).ceil().min(cy1.ceil()).clamp(0.0, fh) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let w = x1 - x0;
    let h = y1 - y0;
    let sw = art.width as usize;
    let sh = art.height as usize;
    let src = &art.rgba_premul;
    let mut pixels = Vec::with_capacity((w * h) as usize);
    let mut alpha = Vec::with_capacity((w * h) as usize);

    for py in y0..y1 {
        let v = ((py as f32 + 0.5) - ry) / rh;
        let fy = (v * sh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let sy0 = fy.floor() as usize;
        let sy1 = (sy0 + 1).min(sh - 1);
        let wy = fy - sy0 as f32;
        for px in x0..x1 {
            let u = ((px as f32 + 0.5) - rx) / rw;
            if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                pixels.push([0, 0, 0]);
                alpha.push(0);
                continue;
            }
            let fx = (u * sw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let sx0 = fx.floor() as usize;
            let sx1 = (sx0 + 1).min(sw - 1);
            let wx = fx - sx0 as f32;
            let i00 = (sy0 * sw + sx0) * 4;
            let i10 = (sy0 * sw + sx1) * 4;
            let i01 = (sy1 * sw + sx0) * 4;
            let i11 = (sy1 * sw + sx1) * 4;
            let sample = |c: usize| -> u8 {
                let top = src[i00 + c] as f32 * (1.0 - wx) + src[i10 + c] as f32 * wx;
                let bot = src[i01 + c] as f32 * (1.0 - wx) + src[i11 + c] as f32 * wx;
                (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8
            };
            pixels.push([sample(0), sample(1), sample(2)]);
            alpha.push(sample(3));
        }
    }
    Some((
        larp_overlay::Picture { width: w, height: h, pixels, alpha, corner: 0 },
        fit::Fit { x: x0, y: y0, scale: 1.0, most: 1.0 },
    ))
}

pub(crate) fn shown() -> bool {
    let toast = sync_toast();
    let radio = sync_radio_art();
    toast || radio || SHOWN.load(Ordering::Acquire) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::PanelPosition;

    #[test]
    fn points_follow_the_last_recorded_picture_and_notice_replaced_controls() {
        use larp_overlay::settings::{Control, Setting};
        let mut view = SettingsView {
            version: String::new(), tabs: vec!["Graphics".into(), "Display".into()], tab: 0,
            limiter: None, fps: None, vram: None, selected: 0, scroll: 0.0,
            rows: vec![Row::Setting(Setting {
                label: "Shadows".into(), control: Control::Switch(false), changed: false, tag: None,
            })],
            info: Default::default(), status: None, hints: vec![], hover: None,
        };
        let output = Output {
            size: (1901, 1067), percent: 85, opacity: 80, position: PanelPosition::TopLeft,
        };
        let fit = fit::settings(output.size, output.percent).unwrap();
        let cursor = |p: Point| [
            (fit.x as f32 + p.x * fit.scale) / output.size.0 as f32,
            (fit.y as f32 + p.y * fit.scale) / output.size.1 as f32,
        ];
        let at = (0..640).map(|y| Point::new(100.0, y as f32 + 0.5))
            .find(|&p| view.target(p) == Some(Target::Row(0))).unwrap();
        show_settings(view.clone());
        assert!(settings_point(cursor(at)).is_none());
        {
            let mut guard = Place::Middle.slot();
            let slot = guard.as_mut().unwrap();
            slot.presented = slot.request(output, Room::default());
        }
        let press = settings_transform().unwrap();
        let p = settings_point(cursor(at)).unwrap();
        assert_eq!(view.target(p), Some(Target::Row(0)));
        view.hover = Some(Target::Row(0));
        show_settings(view.clone());
        assert!(settings_point_is_current(p));
        let Row::Setting(row) = &mut view.rows[0] else { unreachable!() };
        row.label = "Reflections".into();
        show_settings(view);
        assert!(!settings_point_is_current(p));
        assert_eq!(settings_point(cursor(at)), Some(p), "a drag or the wheel goes on");
        let resized = {
            let mut guard = Place::Middle.slot();
            let slot = guard.as_mut().unwrap();
            slot.pending = None;
            slot.request(Output { percent: 115, ..output }, Room::default()).unwrap()
        };
        assert_eq!(settings_point(cursor(at)), Some(p));
        resized.presented();
        assert_ne!(settings_point(cursor(at)), Some(p));
        assert_eq!(press.point(cursor(at)), p, "the original track stays captured");
        hide();
        assert!(settings_point(cursor(at)).is_none());
        assert!(!settings_point_is_current(p));
    }

    #[test]
    fn unfit_views_stay_cached_until_scene_output_or_room_changes() {
        let scene = || Arc::new(Scene::Perf(PerfView::default()));
        let mut slot = Slot {
            scene: scene(), pool: Arc::default(), pending: None, drawn: None, presented: None,
        };
        let small = Output {
            size: (160, 90), percent: 100, opacity: 80, position: PanelPosition::TopLeft,
        };
        let room = Room::default();
        let first = slot.request(small, room).unwrap();
        assert!(slot.request(small, room).is_none());
        slot.finish(first, Ok(None));
        assert!(slot.request(small, room).is_none());
        slot.scene = scene();
        let stale = slot.request(small, room).unwrap();
        let large = Output { size: (1920, 1080), ..small };
        let next = slot.request(large, room).unwrap();
        assert!(!slot.finish(stale, Ok(None)));
        assert!(slot.drawn.is_none());
        assert!(slot.request(large, room).is_none());
        slot.finish(next, Ok(None));
        let changed = Room { top_bottom: 200, ..room };
        let retry = slot.request(large, changed).unwrap();
        slot.finish(retry, Err(()));
        assert!(slot.request(large, changed).is_some());
    }

    #[test]
    fn redraws_coalesce_live_edits_without_starving_the_worker() {
        let mut slot = Slot {
            scene: Arc::new(Scene::Perf(PerfView::default())), pool: Arc::default(),
            pending: None, drawn: None, presented: None,
        };
        let room = Room::default();
        let base = Output { size: (1920, 1080), percent: 100, opacity: 80, position: PanelPosition::TopLeft };
        for output in [base, Output { percent: 75, ..base }, Output { opacity: 40, ..base },
            Output { position: PanelPosition::TopRight, ..base }]
        {
            let job = slot.request(output, room).unwrap();
            assert!(slot.request(Output { percent: 115, ..output }, room).is_none());
            assert!(slot.finish(job, Ok(None)));
        assert_eq!(slot.request(output, room).is_none(), true);
        }
    }

    #[test]
    fn radio_art_rasterizer_clips_to_viewport_and_scales_premultiplied_rgba() {
        let src: Arc<[u8]> = Arc::from(vec![
            200, 100, 50, 255,  200, 100, 50, 255,
            200, 100, 50, 255,  200, 100, 50, 255,
        ]);
        let art = crate::overlay::RadioArtOverlay {
            rect: [0.45, 0.25, 0.2, 0.2],
            clip: [0.5, 0.25, 0.2, 0.2],
            revision: 1,
            width: 2,
            height: 2,
            rgba_premul: src.clone(),
        };
        let (pic, fit) = rasterize_radio_art((100, 100), &art).unwrap();
        // Left edge of rect is 45, clipped to 50; right edge is 65 -> 15px wide.
        assert_eq!((fit.x, fit.y, pic.width, pic.height), (50, 25, 15, 20));
        assert_eq!(pic.pixels[0], [200, 100, 50]);
        assert_eq!(pic.alpha[0], 255);

        let offscreen = crate::overlay::RadioArtOverlay {
            rect: [0.0, 0.0, 0.1, 0.1],
            clip: [0.5, 0.5, 0.2, 0.2],
            revision: 2,
            width: 2,
            height: 2,
            rgba_premul: src,
        };
        assert!(rasterize_radio_art((100, 100), &offscreen).is_none());
    }
}
