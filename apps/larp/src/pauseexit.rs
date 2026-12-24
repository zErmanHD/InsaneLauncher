//! An "Exit Game" row at the end of the pause menu, which asks before it ends the title. Ported
//! from PengVIn's menu (GPL-3.0-or-later).
//!
//! When the Pause page is attached, its Settings row is cloned with the title's own deep clone and
//! the clone added to the same list, with its own label, icon and flow event. That event opens the
//! title's own alert; CONFIRM ends the title as closing its window does.
//!
//! `LARP_PAUSE_EXIT=0`: no row, and the settings panel keeps its own Exit.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

use larp_loader::{DetourError, detour, patch};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(process: *mut c_void, from: *const c_void, to: *mut c_void, size: usize, done: *mut usize) -> i32;
}

const PAGE: usize = 0x61A_1AC0;
const GRID: usize = 0x631_AD00;
const LIST_ITEM: usize = 0x631_0470;
const TEXT: usize = 0x61A_2C90;
const IMAGE: usize = 0x619_DBA0;
const BEHAVIOR: usize = 0x61B_ED90;
const SHAPE: usize = 0x663_EF50;

/// Virtual functions replaced: table, slot, what the slot holds.
const PAGE_ATTACH: (usize, usize, usize) = (PAGE, 26, 0x594_9B30);
const GRID_DTOR: (usize, usize, usize) = (GRID, 0, 0x22C_C910);
const IMAGE_UPDATE: (usize, usize, usize) = (IMAGE, 31, 0x22C_AA20);

/// Functions detoured: address, first instructions.
const APPLY_TEXT: (usize, &[u8]) = (0x1F6_9AA0, &[0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28]);
const TEXT_OF_HASH: (usize, &[u8]) = (0x375_D280, &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40]);
const FLOW_EVENT: (usize, &[u8]) = (0x230_BB90, &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x28]);
const ALERT_ACTION: (usize, &[u8]) = (0x235_8620, &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54]);

/// Functions called.
const DEEP_CLONE: usize = 0x19D_49E0;
const CLONE_INIT: usize = 0x195_C2C0;
const SET_VISIBLE: usize = 0x0B8_44A0;
const INSERT_CHILD: usize = 0x199_8580;
const PUSH_ALLOCATOR: usize = 0x4FC_9930;
const POP_ALLOCATOR: usize = 0x4FD_9D80;
const ALLOC: usize = 0x4D9_C140;
const ALERT_PUSH: usize = 0x235_9940;
const BASE_UPDATE: usize = 0x059_1980;
const LAYOUT_SIZE: usize = 0x059_3E30;
const DISPLAY_VALID: usize = 0x530_D6F0;
const RESIZE_FILLS: usize = 0x025_EA80;
const START_PATH: usize = 0x059_A140;
const MOVE_TO: usize = 0x059_ADF0;
const LINE_TO: usize = 0x059_8EB0;
const SET_SHAPE: usize = 0x059_8D50;

/// The title's globals.
const UI_ALLOCATOR: usize = 0x697_35F0;
const ALERTS: usize = 0x9E2_4DF8;
const SHAPE_HEAP: usize = 0xABC_C310;

const PAUSE_APP: u32 = 0x770F_1A11;
const PAUSE_PAGE_ID: u64 = 0xF513_BA6D_770F_1A11;
const PAUSE_GRID_ID: u64 = 0x10E9_604E_770F_1A11;
const SETTINGS_ROW_ID: u64 = 0xB662_FC4E_770F_1A11;
const ACCEPT: u32 = 0xC427_433C;
/// The new row's event, and what makes its nodes' ids its own.
const EXIT_EVENT: u32 = 0x4558_4954;
const ALERT_CONFIRM: u32 = 0xBECD_815A;
const ALERT_STYLE: u32 = 0x9E28_94F1;

/// Node fields.
const PARENT: usize = 0x70;
const COMPONENTS: usize = 0x78;
const ID: usize = 0x80;
const CHILD_CAP: usize = 0x168;
const CHILD_COUNT: usize = 0x16C;
const CHILDREN: usize = 0x170;

const LABEL: &std::ffi::CStr = c"Exit Game";
const TEXTS: u32 = 0x5056_0801;
const ALERT_TITLE: u32 = TEXTS;
const ALERT_BODY: u32 = TEXTS + 1;
const ALERT_YES: u32 = TEXTS + 2;
const ALERT_NO: u32 = TEXTS + 3;

static BASE: AtomicUsize = AtomicUsize::new(0);
static TITLES_ATTACH: AtomicUsize = AtomicUsize::new(0);
static TITLES_DTOR: AtomicUsize = AtomicUsize::new(0);
static TITLES_IMAGE: AtomicUsize = AtomicUsize::new(0);
static TITLES_TEXT: AtomicUsize = AtomicUsize::new(0);
static TITLES_TEXT_OF: AtomicUsize = AtomicUsize::new(0);
static TITLES_FLOW: AtomicUsize = AtomicUsize::new(0);
static TITLES_ACTION: AtomicUsize = AtomicUsize::new(0);

/// The live list the row is in, and the row's nodes.
static ROW_GRID: AtomicUsize = AtomicUsize::new(0);
static ROW_TEXT: AtomicUsize = AtomicUsize::new(0);
static ICON: AtomicUsize = AtomicUsize::new(0);
static ICON_FOCUSED: AtomicUsize = AtomicUsize::new(0);
/// The display objects the icons were last drawn on.
static DRAWN: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
/// Lists given a larger child array, with their own (address, capacity and count), which is put
/// back before the list goes.
static STOCK: std::sync::Mutex<Vec<(usize, usize, u32, u32)>> = std::sync::Mutex::new(Vec::new());
static ALERT: AtomicU64 = AtomicU64::new(0);

/// A value of the title's memory, `None` where nothing is mapped.
fn read<T: Copy + Default>(at: usize) -> Option<T> {
    if !(0x1_0000..1 << 47).contains(&at) {
        return None;
    }
    let mut value = T::default();
    let size = size_of::<T>();
    let mut done = 0;
    // SAFETY: a guarded copy into a local of that size.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), at as *const c_void, (&raw mut value).cast(), size, &mut done)
    };
    (ok != 0 && done == size).then_some(value)
}

fn pointer(at: usize) -> Option<usize> {
    read::<usize>(at).filter(|&p| p >= 0x1_0000)
}

/// # Safety
/// `at` is a field of the title's that is live and writable.
unsafe fn write<T>(at: usize, value: T) {
    // SAFETY: by contract.
    unsafe { (at as *mut T).write_volatile(value) }
}

/// The title's function at `$rva`, or what a hook stored, as a function of the given type.
macro_rules! title {
    ($at:expr, fn($($arg:ty),*) $(-> $ret:ty)?) => {{
        let at: usize = $at;
        // SAFETY: a function of the title of this signature; `install` compared the build.
        unsafe { std::mem::transmute::<usize, extern "system" fn($($arg),*) $(-> $ret)?>(at) }
    }};
}

fn at(rva: usize) -> usize {
    BASE.load(Relaxed) + rva
}

fn is(node: usize, class: usize) -> bool {
    read(node) == Some(at(class))
}

fn child(node: usize, i: usize) -> Option<usize> {
    let count = read::<u32>(node + CHILD_COUNT)? as usize;
    if i >= count || count > 64 {
        return None;
    }
    pointer(pointer(node + CHILDREN)? + i * 8)
}

/// An attached node's children with their slots. Only containers have a child array there; on any
/// other node nothing found this way names it as its parent.
fn children(node: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..64)
        .map_while(move |i| Some((i, child(node, i)?)))
        .filter(move |&(_, c)| read(c + PARENT) == Some(node))
}

fn find(node: usize, class: usize, id: Option<u64>, depth: usize) -> Option<usize> {
    if is(node, class) && id.is_none_or(|id| read(node + ID) == Some(id)) {
        return Some(node);
    }
    if depth == 0 {
        return None;
    }
    children(node).find_map(|(_, c)| find(c, class, id, depth - 1))
}

/// Visits a fresh clone in step with its source, whose children tell which slots are nodes.
fn walk(source: usize, clone: usize, depth: usize, visit: &mut impl FnMut(usize, usize)) {
    visit(source, clone);
    if depth == 0 {
        return;
    }
    for (i, from) in children(source) {
        if let Some(to) = child(clone, i)
            && read::<usize>(to) == read::<usize>(from)
        {
            walk(from, to, depth - 1, visit);
        }
    }
}

/// The component of a row that sends its event when the row is chosen.
fn accept(row: usize) -> Option<usize> {
    let bag = pointer(row + COMPONENTS)?;
    let list = pointer(bag)?;
    let count = usize::from(read::<u16>(bag + 8)?).min(32);
    (0..count)
        .filter_map(|i| pointer(list + i * 8))
        .find(|&c| is(c, BEHAVIOR) && read(c + 0x38) == Some(ACCEPT))
}

/// Room for one more child. The list's own array is part of its loaded layout and must not be
/// freed, which the title's insert would do to grow it.
fn make_room(grid: usize) -> Option<()> {
    let cap = read::<u32>(grid + CHILD_CAP)?;
    let count = read::<u32>(grid + CHILD_COUNT)?;
    let array = pointer(grid + CHILDREN)?;
    if count == 0 || count > 32 {
        return None;
    }
    if count < cap {
        return Some(());
    }
    let room = 16.max(count + 4);
    let mut scope = [0usize; 4];
    title!(at(PUSH_ALLOCATOR), fn(*mut usize, u32))(scope.as_mut_ptr(), 0);
    let grown = title!(at(ALLOC), fn(usize, usize) -> usize)(8, room as usize * 8);
    title!(at(POP_ALLOCATOR), fn(usize))(scope[0]);
    if grown < 0x1_0000 {
        return None;
    }
    // SAFETY: `count` pointers from the live array into the new, larger one; the list is the
    // title's, on its own thread.
    unsafe {
        std::ptr::copy_nonoverlapping(array as *const usize, grown as *mut usize, count as usize);
        write(grid + CHILDREN, grown);
        write(grid + CHILD_CAP, room);
    }
    STOCK.lock().unwrap_or_else(|e| e.into_inner()).push((grid, array, cap, count));
    Some(())
}

fn add_row(page: usize) -> Result<(), &'static str> {
    let grid = find(page, GRID, Some(PAUSE_GRID_ID), 10).ok_or("no list")?;
    if ROW_GRID.load(Acquire) == grid {
        return Ok(());
    }
    let settings = children(grid)
        .map(|(_, c)| c)
        .find(|&c| is(c, LIST_ITEM) && read(c + ID) == Some(SETTINGS_ROW_ID))
        .ok_or("no Settings row")?;
    if accept(settings).is_none() {
        return Err("the Settings row sends no event");
    }
    let source_text = find(settings, TEXT, None, 8).ok_or("no label")?;
    let allocator = pointer(at(UI_ALLOCATOR)).ok_or("no allocator")?;
    let structure = title!(pointer(at(LIST_ITEM) + 0x10).ok_or("no class")?, fn(usize) -> usize)(settings);
    if structure == 0 {
        return Err("no structure");
    }
    make_room(grid).ok_or("no room")?;

    let mut row = 0usize;
    title!(at(DEEP_CLONE), fn(usize, usize, *mut usize, usize) -> u8)(settings, structure, &mut row, allocator);
    if row == 0 || row == settings {
        return Err("not cloned");
    }
    title!(at(CLONE_INIT), fn(usize))(row);
    let mut text = 0;
    let mut images = Vec::new();
    walk(settings, row, 8, &mut |from, node| {
        if from == source_text {
            text = node;
        }
        if let Some(id) = read::<u64>(node + ID)
            && id as u32 == PAUSE_APP
        {
            // SAFETY: a node of the clone just made.
            unsafe { write(node + ID, id ^ (u64::from(EXIT_EVENT) << 32)) };
        }
        if is(node, IMAGE) {
            images.push((node, read::<u8>(node + 0x154) == Some(1)));
        }
    });
    // Without its own event the clone would open Settings: it is then never shown.
    let event = accept(row).ok_or("the clone sends no event")?;
    // SAFETY: the clone's component.
    unsafe { write(event + 0x78, EXIT_EVENT) };
    title!(at(SET_VISIBLE), fn(usize, u8))(row, 1);

    // The focused icon is the one not shown now.
    let (plain, focused) = match images[..] {
        [(a, false), (b, true), ..] => (b, a),
        [(a, _), (b, _), ..] => (a, b),
        [(a, _)] => (a, 0),
        [] => (0, 0),
    };
    ICON.store(plain, Release);
    ICON_FOCUSED.store(focused, Release);
    DRAWN.iter().for_each(|d| d.store(0, Release));
    ROW_TEXT.store(text, Release);
    ROW_GRID.store(grid, Release);
    title!(at(INSERT_CHILD), fn(usize, usize, i32) -> u8)(grid, row, -1);
    Ok(())
}

extern "system" fn page_attach(page: usize) {
    title!(TITLES_ATTACH.load(Acquire), fn(usize))(page);
    // SAFETY: the page the title has just attached.
    if unsafe { ((page + ID) as *const u64).read() } != PAUSE_PAGE_ID {
        return;
    }
    ALERT.store(0, Release);
    match add_row(page) {
        Ok(()) => tracing::debug!("pause menu: Exit Game added"),
        Err(why) => tracing::warn!("pause menu: Exit Game not added: {why}"),
    }
}

extern "system" fn grid_dtor(grid: usize, flags: u32) -> usize {
    if grid != 0 && ROW_GRID.compare_exchange(grid, 0, Acquire, Relaxed).is_ok() {
        for node in [&ROW_TEXT, &ICON, &ICON_FOCUSED] {
            node.store(0, Release);
        }
    }
    let mut stock = STOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = stock.iter().position(|s| s.0 == grid) {
        let (_, array, cap, count) = stock.swap_remove(i);
        // SAFETY: the list is live until the title's destructor below.
        unsafe {
            write(grid + CHILDREN, array);
            write(grid + CHILD_COUNT, count);
            write(grid + CHILD_CAP, cap);
        }
    }
    drop(stock);
    title!(TITLES_DTOR.load(Acquire), fn(usize, u32) -> usize)(grid, flags)
}

extern "system" fn apply_text(node: usize, display: usize, text: *const u8, dirty: u32) {
    let text = if node != 0 && node == ROW_TEXT.load(Acquire) { LABEL.as_ptr().cast() } else { text };
    title!(TITLES_TEXT.load(Acquire), fn(usize, usize, *const u8, u32))(node, display, text, dirty);
}

fn own_text(hash: u32) -> Option<&'static std::ffi::CStr> {
    Some(match hash {
        ALERT_TITLE => c"EXIT GAME",
        ALERT_BODY => c"Are you sure you want to exit the game? Progress since your last save is lost.",
        ALERT_YES => c"CONFIRM",
        ALERT_NO => c"CANCEL",
        _ => return None,
    })
}

extern "system" fn text_of(context: usize, hash: u32, flag: u32) -> *const u8 {
    match own_text(hash) {
        Some(text) => text.as_ptr().cast(),
        None => title!(TITLES_TEXT_OF.load(Acquire), fn(usize, u32, u32) -> *const u8)(context, hash, flag),
    }
}

fn ask() {
    if ALERT.load(Acquire) != 0 {
        return;
    }
    let Some(alerts) = pointer(at(ALERTS)) else {
        tracing::warn!("pause menu: Exit Game cannot ask: no alert manager");
        return;
    };
    // Five button texts, then which of them are held.
    let buttons: [u32; 6] = [ALERT_YES, ALERT_NO, 0, 0, 0, 0];
    let handle = title!(at(ALERT_PUSH), fn(usize, u32, u32, *const u32, u32) -> u64)(
        alerts, ALERT_TITLE, ALERT_BODY, buttons.as_ptr(), ALERT_STYLE,
    );
    ALERT.store(handle, Release);
}

extern "system" fn flow_event(hash: *const u32, context: *const c_void, flags: u32) -> u32 {
    // SAFETY: the title's argument, null or a live hash.
    if flags & 0x48 != 0 && unsafe { hash.as_ref() } == Some(&EXIT_EVENT) {
        ask();
        return 1;
    }
    title!(TITLES_FLOW.load(Acquire), fn(*const u32, *const c_void, u32) -> u32)(hash, context, flags)
}

extern "system" fn alert_action(alerts: usize, event: usize) {
    let asked = ALERT.load(Acquire);
    let answered = asked != 0 && read(event + 8) == Some(asked);
    let confirmed = answered && read(event + 0x10) == Some(ALERT_CONFIRM);
    if answered {
        ALERT.store(0, Release);
    }
    title!(TITLES_ACTION.load(Acquire), fn(usize, usize))(alerts, event);
    if confirmed {
        larp_hle::settings::exit_from_pause_menu();
    }
}

/// A door with an arrow out of it, in a square of 24. The arrow joins the frame by a bridge of no
/// width.
const DOOR: [(f32, f32); 25] = [
    (15.0, 7.6), (15.0, 3.0), (3.0, 3.0), (3.0, 21.0), (15.0, 21.0), (15.0, 16.4), (13.0, 16.4),
    (13.0, 19.0), (5.0, 19.0), (5.0, 12.0), (10.0, 12.0), (10.0, 13.0), (18.6, 13.0), (16.8, 14.8),
    (18.2, 16.2), (22.2, 12.0), (18.2, 7.8), (16.8, 9.2), (18.6, 11.0), (10.0, 11.0), (10.0, 12.0),
    (5.0, 12.0), (5.0, 5.0), (13.0, 5.0), (13.0, 7.6),
];

/// The door as a shape of the title's vector library, from its heap, which frees it.
fn door(width: f32, height: f32, argb: u32) -> Option<usize> {
    let heap = pointer(at(SHAPE_HEAP))?;
    let class = pointer(heap)?;
    let alloc = title!(pointer(class + 0x50)?, fn(usize, usize, usize) -> usize);
    let realloc = title!(pointer(class + 0x58)?, fn(usize, usize, usize) -> usize);
    let shape = alloc(heap, 0x80, 0);
    if shape == 0 {
        return None;
    }
    let path = shape + 0x68;
    // SAFETY: the 0x80 bytes just allocated.
    unsafe {
        std::ptr::write_bytes(shape as *mut u8, 0, 0x80);
        write(shape, at(SHAPE));
        write(shape + 0x08, 1u32);
        write(shape + 0x48, path);
    }
    title!(at(RESIZE_FILLS), fn(usize, usize, usize))(shape + 0x18, shape + 0x18, 1);
    let fill = pointer(shape + 0x18)?;
    // SAFETY: the one fill just made.
    unsafe {
        write(fill, argb);
        write(fill + 8, 0usize);
    }
    // Twentieths of a pixel, mirrored: the arrow points left.
    let scale = width.min(height) * 0.78 / 24.0;
    let point = |(x, y): (f32, f32)| {
        (((width - 24.0 * scale) * 0.5 + (24.0 - x) * scale) * 20.0, ((height - 24.0 * scale) * 0.5 + y * scale) * 20.0)
    };
    title!(at(START_PATH), fn(usize, u32, u32))(shape, 1, 0);
    let (x, y) = point(DOOR[0]);
    title!(at(MOVE_TO), fn(usize, f32, f32))(shape, x, y);
    let line_to = title!(at(LINE_TO), fn(usize, f32, f32));
    for (x, y) in DOOR[1..].iter().chain(&DOOR[..1]).map(|&p| point(p)) {
        line_to(shape, x, y);
    }
    // The path's end mark.
    let size = read::<usize>(path + 8)?;
    let mut bytes = read::<usize>(path)?;
    if read::<usize>(path + 0x10)? <= size {
        let cap = (size + 1 + ((size + 1) >> 2) + 3) & !3;
        bytes = if bytes == 0 { alloc(heap, cap, 0) } else { realloc(heap, bytes, cap) };
        if bytes == 0 {
            return None;
        }
        // SAFETY: the path's array in our shape.
        unsafe {
            write(path, bytes);
            write(path + 0x10, cap);
        }
    }
    // SAFETY: `size` is below the capacity.
    unsafe {
        write(path + 8, size + 1);
        write(bytes + size, 6u8);
        write(shape + 0x10, 5u32);
    }
    Some(shape)
}

extern "system" fn image_update(node: usize, display: usize, dirty: usize) {
    let focused = node == ICON_FOCUSED.load(Acquire);
    if node == 0 || !(focused || node == ICON.load(Acquire)) {
        title!(TITLES_IMAGE.load(Acquire), fn(usize, usize, usize))(node, display, dirty);
        return;
    }
    title!(at(BASE_UPDATE), fn(usize, usize, usize))(node, display, dirty);
    if display == 0 || title!(at(DISPLAY_VALID), fn(usize) -> u8)(display) == 0 {
        return;
    }
    let drawn = &DRAWN[usize::from(focused)];
    if drawn.load(Acquire) == display && read::<u8>(node + 0x14D).is_none_or(|f| f & 6 == 0) {
        return;
    }
    let size = title!(at(LAYOUT_SIZE), fn(usize) -> usize)(node);
    let [width, height] = read::<[f32; 2]>(size).unwrap_or([64.0; 2]);
    if width > 1.0
        && height > 1.0
        && let Some(shape) = door(width, height, if focused { 0xFF00_0000 } else { 0xFFFF_FFFF })
    {
        title!(at(SET_SHAPE), fn(usize, usize))(display, shape);
        drawn.store(display, Release);
    }
}

/// # Safety
/// `base` is the mapped retail title, and no thread of it runs yet.
unsafe fn place(base: usize) -> Result<(), DetourError> {
    BASE.store(base, Release);
    // The page's hook goes last: without it there is no row, and the others change nothing.
    for ((rva, entry), hook, titles) in [
        (APPLY_TEXT, apply_text as *const () as usize, &TITLES_TEXT),
        (TEXT_OF_HASH, text_of as *const () as usize, &TITLES_TEXT_OF),
        (FLOW_EVENT, flow_event as *const () as usize, &TITLES_FLOW),
        (ALERT_ACTION, alert_action as *const () as usize, &TITLES_ACTION),
    ] {
        // SAFETY: by contract; `detour` compares the entry.
        unsafe { detour(base + rva, entry, &[], hook, titles)? };
    }
    for ((class, slot, held), hook, titles) in [
        (GRID_DTOR, grid_dtor as *const () as usize, &TITLES_DTOR),
        (IMAGE_UPDATE, image_update as *const () as usize, &TITLES_IMAGE),
        (PAGE_ATTACH, page_attach as *const () as usize, &TITLES_ATTACH),
    ] {
        let held = base + held;
        titles.store(held, Release);
        // SAFETY: by contract; `patch` compares what the slot holds.
        unsafe { patch(base + class + slot * 8, &held.to_le_bytes(), &hook.to_le_bytes())? };
    }
    Ok(())
}

pub fn install(hash: &str, base: usize) {
    if std::env::var("LARP_PAUSE_EXIT").is_ok_and(|v| matches!(v.trim(), "0" | "off"))
        || larp_game::identify(hash).is_none()
    {
        return;
    }
    // SAFETY: the retail image for this hash, before the title's threads start.
    match unsafe { place(base) } {
        Ok(()) => {
            larp_hle::settings::pause_menu_has_exit();
            tracing::info!("pause menu: Exit Game ready (LARP_PAUSE_EXIT=0 leaves it out)");
        }
        Err(e) => tracing::warn!("pause menu: no Exit Game: {e}"),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_texts_are_answered() {
        assert_eq!(own_text(ALERT_YES), Some(c"CONFIRM"));
        assert_eq!(own_text(TEXTS - 1), None);
        assert_eq!(own_text(TEXTS + 4), None);
    }

    #[test]
    fn unmapped_memory_reads_as_nothing() {
        let value = 7u32;
        assert_eq!(read(&raw const value as usize), Some(7u32));
        assert_eq!(read::<u32>(0), None);
        assert_eq!(read::<u32>(0x1_0000), None);
    }

    #[test]
    fn other_code_is_left_alone() {
        let code = vec![0u8; 0x1000];
        // SAFETY: refused at the first comparison, which reads the vector.
        assert!(unsafe { place((code.as_ptr() as usize).wrapping_sub(APPLY_TEXT.0)) }.is_err());
        assert!(code.iter().all(|&b| b == 0));
    }
}
