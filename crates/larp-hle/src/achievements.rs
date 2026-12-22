//! Offline Xbox Live achievements catalog, per-profile persistence, XSAPI v2
//! JSON responder, and in-game unlock toast queue (ported from PengVIn,
//! GPL-3.0-or-later, with zero external JSON dependencies so `Cargo.lock` and
//! shader-cache identity remain untouched).
//!
//! Files stored under `<LARP_DATA_DIR>/7952987A/`:
//! - `achievements.json` — unlocked/in-progress state shared with VODKA Launcher
//! - `achievements_catalog.json` — optional populated catalog (e.g. synced via OpenXBL)

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TITLE_ID: u32 = 0x7952_987A;
pub const DEFAULT_SCID: &str = "00000000-0000-0000-0000-00007952987a";

const TITLE_FOLDER: &str = "7952987A";
const STORE_FILE: &str = "achievements.json";
const CATALOG_FILE: &str = "achievements_catalog.json";

/// Toast lifecycle timings: fade-in, hold (with shrinking bar), fade-out.
const TOAST_IN: Duration = Duration::from_millis(350);
const TOAST_HOLD: Duration = Duration::from_millis(5000);
const TOAST_OUT: Duration = Duration::from_millis(550);
const TOAST_TOTAL: Duration = Duration::from_millis(5900);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AchievementDef {
    pub id: String,
    pub name: String,
    pub description: String,
    pub locked_description: String,
    pub gamerscore: u32,
    pub hidden: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AchievementProgress {
    pub unlocked: bool,
    pub unlocked_at: i64,
    pub progress: u32,
}

#[derive(Clone, Debug, Default)]
struct StoreData {
    entries: BTreeMap<String, AchievementProgress>,
    discovered: BTreeMap<String, AchievementDef>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToastView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub gamerscore: u32,
    /// Visual opacity `0.0..=1.0`.
    pub alpha: f32,
    /// Remaining bar fraction `1.0` -> `0.0` during hold.
    pub progress: f32,
}

struct ToastEntry {
    id: String,
    name: String,
    description: String,
    gamerscore: u32,
    shown_at: Option<Instant>,
}

static STORE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);
static TOAST_QUEUE: LazyLock<Mutex<VecDeque<ToastEntry>>> = LazyLock::new(Mutex::default);

fn data_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("LARP_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join(TITLE_FOLDER);
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(TITLE_FOLDER)
}

pub fn store_path() -> PathBuf {
    data_root().join(STORE_FILE)
}

fn catalog_paths() -> [PathBuf; 2] {
    let root = data_root();
    let parent = root.parent().map_or_else(|| root.clone(), Path::to_path_buf);
    [root.join(CATALOG_FILE), parent.join(CATALOG_FILE)]
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

pub fn format_iso8601(unix_secs: i64) -> String {
    if unix_secs <= 0 {
        return "0001-01-01T00:00:00Z".into();
    }
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Built-in 55 GTA VI achievements (IDs, Gamerscore totaling 1000G, hidden flags).
/// Overridden automatically when `achievements_catalog.json` is present.
fn builtin_catalog() -> Vec<AchievementDef> {
    const SPECS: &[(&str, u32, bool)] = &[
        ("1", 5, true), ("2", 20, true), ("3", 20, true), ("4", 20, true), ("5", 20, true),
        ("6", 50, true), ("7", 10, true), ("8", 25, true), ("9", 15, true), ("10", 15, true),
        ("11", 25, true), ("12", 25, true), ("13", 100, false), ("14", 40, false), ("15", 20, false),
        ("16", 40, false), ("17", 15, false), ("18", 20, false), ("19", 10, false), ("20", 10, false),
        ("21", 15, true), ("22", 15, true), ("23", 15, true), ("24", 30, false), ("25", 20, true),
        ("26", 15, true), ("27", 10, false), ("28", 15, true), ("29", 30, false), ("30", 30, false),
        ("31", 5, false), ("32", 20, false), ("33", 20, false), ("34", 20, false), ("35", 10, false),
        ("36", 10, true), ("37", 10, true), ("38", 10, false), ("39", 40, false), ("40", 10, false),
        ("41", 20, false), ("42", 20, false), ("43", 5, true), ("44", 5, true), ("45", 5, true),
        ("46", 5, true), ("47", 5, true), ("48", 5, true), ("49", 5, true), ("50", 5, true),
        ("51", 20, false), ("52", 15, false), ("53", 15, false), ("54", 15, false), ("1000", 0, false),
    ];
    SPECS
        .iter()
        .map(|&(id, gs, hidden)| AchievementDef {
            id: id.into(),
            name: format!("Achievement #{id}"),
            description: "Unlocked in the title.".into(),
            locked_description: if hidden {
                "Keep playing to reveal this achievement.".into()
            } else {
                "Complete the requirement in the title.".into()
            },
            gamerscore: gs,
            hidden,
        })
        .collect()
}

// --- Minimal zero-dependency JSON parser & serializer ------------------------

#[derive(Clone, Debug, PartialEq)]
enum JVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    fn get(&self, key: &str) -> Option<&JVal> {
        let Self::Obj(pairs) = self else { return None };
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    fn as_str(&self) -> Option<&str> {
        match self { Self::Str(s) => Some(s), _ => None }
    }
    fn as_bool(&self) -> Option<bool> {
        match self { Self::Bool(b) => Some(*b), _ => None }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Num(n) if n.is_finite() && *n >= 0.0 => Some(n.round() as u64),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Num(n) if n.is_finite() => Some(n.round() as i64),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&[JVal]> {
        match self { Self::Arr(a) => Some(a), _ => None }
    }
    fn as_obj(&self) -> Option<&[(String, JVal)]> {
        match self { Self::Obj(o) => Some(o), _ => None }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self { bytes: input.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self) -> Option<JVal> {
        match self.peek()? {
            b'"' => self.parse_str().map(JVal::Str),
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b't' => self.eat(b"true").then_some(JVal::Bool(true)),
            b'f' => self.eat(b"false").then_some(JVal::Bool(false)),
            b'n' => self.eat(b"null").then_some(JVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num().map(JVal::Num),
            _ => None,
        }
    }

    fn eat(&mut self, lit: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_str(&mut self) -> Option<String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
                            let code = u32::from_str_radix(hex, 16).ok()?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return None,
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let s = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = s.chars().next()?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_num(&mut self) -> Option<f64> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
        {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        slice.parse::<f64>().ok()
    }

    fn parse_arr(&mut self) -> Option<JVal> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek()? == b']' {
            self.pos += 1;
            return Some(JVal::Arr(items));
        }
        loop {
            items.push(self.parse_val()?);
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_obj(&mut self) -> Option<JVal> {
        self.pos += 1; // '{'
        let mut pairs = Vec::new();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Some(JVal::Obj(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let val = self.parse_val()?;
            pairs.push((key, val));
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JVal::Obj(pairs));
                }
                _ => return None,
            }
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn load_catalog_from(paths: &[PathBuf]) -> BTreeMap<String, AchievementDef> {
    let mut map = BTreeMap::new();
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(JVal::Arr(arr)) = Parser::new(&text).parse_val()
        {
            let parsed: Vec<AchievementDef> = arr
                .iter()
                .filter_map(|v| {
                    let id = v.get("id")?.as_str()?.to_owned();
                    let name = v.get("name")?.as_str()?.to_owned();
                    let description = v.get("description").and_then(JVal::as_str).unwrap_or("").to_owned();
                    let locked_description = v.get("locked_description").and_then(JVal::as_str).unwrap_or("").to_owned();
                    let gamerscore = v.get("gamerscore").and_then(JVal::as_u64).unwrap_or(15) as u32;
                    let hidden = v.get("hidden").and_then(JVal::as_bool).unwrap_or(false);
                    Some(AchievementDef { id, name, description, locked_description, gamerscore, hidden })
                })
                .collect();
            if parsed.iter().any(|d| !d.name.trim().is_empty() && d.name != format!("Achievement #{}", d.id)) {
                for def in parsed {
                    map.insert(def.id.clone(), def);
                }
                return map;
            }
        }
    }
    for def in builtin_catalog() {
        map.insert(def.id.clone(), def);
    }
    map
}

fn read_store(path: &Path) -> StoreData {
    let Ok(text) = std::fs::read_to_string(path) else {
        return StoreData::default();
    };
    let Some(root) = Parser::new(&text).parse_val() else {
        return StoreData::default();
    };
    let mut store = StoreData::default();
    if let Some(entries) = root.get("entries").and_then(JVal::as_obj) {
        for (id, val) in entries {
            let unlocked = val.get("unlocked").and_then(JVal::as_bool).unwrap_or(false);
            let unlocked_at = val.get("unlocked_at").and_then(JVal::as_i64).unwrap_or(0);
            let progress = val.get("progress").and_then(JVal::as_u64).unwrap_or(0).min(100) as u32;
            store.entries.insert(id.clone(), AchievementProgress { unlocked, unlocked_at, progress });
        }
    }
    if let Some(disc) = root.get("discovered").and_then(JVal::as_obj) {
        for (id, val) in disc {
            let name = val.get("name").and_then(JVal::as_str).unwrap_or("Achievement").to_owned();
            let description = val.get("description").and_then(JVal::as_str).unwrap_or("Unlocked in the title.").to_owned();
            let locked_description = val.get("locked_description").and_then(JVal::as_str).unwrap_or("Unlocked in the title.").to_owned();
            let gamerscore = val.get("gamerscore").and_then(JVal::as_u64).unwrap_or(15) as u32;
            let hidden = val.get("hidden").and_then(JVal::as_bool).unwrap_or(false);
            store.discovered.insert(
                id.clone(),
                AchievementDef { id: id.clone(), name, description, locked_description, gamerscore, hidden },
            );
        }
    }
    store
}

fn write_store_atomic(path: &Path, store: &StoreData) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = String::from("{\n  \"entries\": {");
    for (i, (id, e)) in store.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "\n    {}: {{ \"unlocked\": {}, \"unlocked_at\": {}, \"progress\": {} }}",
            json_escape(id),
            e.unlocked,
            e.unlocked_at,
            e.progress
        ));
    }
    if !store.entries.is_empty() {
        out.push_str("\n  ");
    }
    out.push_str("},\n  \"discovered\": {");
    for (i, (id, d)) in store.discovered.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "\n    {}: {{ \"id\": {}, \"name\": {}, \"description\": {}, \"locked_description\": {}, \"gamerscore\": {}, \"hidden\": {} }}",
            json_escape(id),
            json_escape(&d.id),
            json_escape(&d.name),
            json_escape(&d.description),
            json_escape(&d.locked_description),
            d.gamerscore,
            d.hidden
        ));
    }
    if !store.discovered.is_empty() {
        out.push_str("\n  ");
    }
    out.push_str("}\n}\n");

    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sort_key(id: &str) -> (u8, u64, &str) {
    match id.parse::<u64>() {
        Ok(n) => (0, n, id),
        Err(_) => (1, 0, id),
    }
}

fn extract_update_entry(v: &JVal) -> Option<(String, u32)> {
    let id_val = v.get("id").or_else(|| v.get("AchievementId")).or_else(|| v.get("achievementId"))?;
    let id = match id_val {
        JVal::Str(s) => s.trim().to_owned(),
        JVal::Num(n) if n.is_finite() && *n >= 0.0 => (n.round() as u64).to_string(),
        _ => return None,
    };
    if id.is_empty() {
        return None;
    }
    let pct_val = v
        .get("percentComplete")
        .or_else(|| v.get("PercentComplete"))
        .or_else(|| v.get("progress"))?;
    let pct = match pct_val {
        JVal::Num(n) if n.is_finite() && *n >= 0.0 => (n.round() as u64).min(100) as u32,
        JVal::Str(s) => s.trim().parse::<u32>().ok()?.min(100),
        _ => return None,
    };
    Some((id, pct))
}

fn xsapi_list_json(store_file: &Path, catalog_files: &[PathBuf]) -> String {
    let store = read_store(store_file);
    let mut defs = load_catalog_from(catalog_files);
    for (id, def) in &store.discovered {
        defs.entry(id.clone()).or_insert_with(|| def.clone());
    }
    let mut items: Vec<(AchievementDef, AchievementProgress)> = defs
        .into_values()
        .map(|def| {
            let prog = store.entries.get(&def.id).cloned().unwrap_or_default();
            (def, prog)
        })
        .collect();
    items.sort_by(|(a, _), (b, _)| sort_key(&a.id).cmp(&sort_key(&b.id)));

    let mut out = String::from("{\"achievements\":[");
    for (i, (def, prog)) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let pct = if prog.unlocked { 100 } else { prog.progress.min(100) };
        let state = if prog.unlocked {
            "Achieved"
        } else if pct > 0 {
            "InProgress"
        } else {
            "NotStarted"
        };
        out.push_str(&format!(
            "{{\"id\":{},\"serviceConfigId\":{},\"name\":{},\"titleAssociations\":[{{\"name\":\"The Title\",\"id\":{}}}],\"progressState\":{},\"progression\":{{\"requirements\":[{{\"id\":\"00000000-0000-0000-0000-000000000000\",\"current\":\"{}\",\"target\":\"100\",\"operationType\":\"MAXIMUM\",\"valueType\":\"Integer\",\"ruleParticipationType\":\"Individual\"}}],\"timeUnlocked\":{}}},\"mediaAssets\":[],\"platforms\":[\"XboxSeries\",\"Scarlett\"],\"isSecret\":{},\"description\":{},\"lockedDescription\":{},\"productId\":\"\",\"achievementType\":\"Persistent\",\"participationType\":\"Individual\",\"timeWindow\":null,\"rewards\":[{{\"name\":null,\"description\":null,\"value\":\"{}\",\"type\":\"Gamerscore\",\"mediaAsset\":null,\"valueType\":\"Int\"}}],\"estimatedTime\":\"00:00:00\",\"deeplink\":null,\"isRevoked\":false}}",
            json_escape(&def.id),
            json_escape(DEFAULT_SCID),
            json_escape(&def.name),
            DEFAULT_TITLE_ID,
            json_escape(state),
            pct,
            json_escape(&format_iso8601(prog.unlocked_at)),
            def.hidden,
            json_escape(&def.description),
            json_escape(&def.locked_description),
            def.gamerscore,
        ));
    }
    out.push_str(&format!(
        "],\"pagingInfo\":{{\"continuationToken\":null,\"totalRecords\":{}}}}}",
        items.len()
    ));
    out
}

/// Handles a virtual `achievements.xboxlive.com` XSAPI v2 HTTP request locally.
pub fn xsapi_request(verb: &str, body: &[u8]) -> (u16, String) {
    xsapi_request_in(&store_path(), &catalog_paths(), verb, body, true)
}

fn xsapi_request_in(
    store_file: &Path,
    catalog_files: &[PathBuf],
    verb: &str,
    body: &[u8],
    trigger_toast: bool,
) -> (u16, String) {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(verb, "POST" | "PUT") {
        return (200, xsapi_list_json(store_file, catalog_files));
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return (400, "{}".into());
    };
    let Some(val) = Parser::new(text).parse_val() else {
        tracing::warn!(bytes = body.len(), "achievements: unparseable XSAPI update body");
        return (400, "{}".into());
    };
    let mut updates = Vec::new();
    if let Some(arr) = val.get("achievements").and_then(JVal::as_arr) {
        for item in arr {
            if let Some(u) = extract_update_entry(item) {
                updates.push(u);
            }
        }
    } else if let Some(u) = extract_update_entry(&val) {
        updates.push(u);
    }
    if updates.is_empty() {
        return (200, "{}".into());
    }

    let defs = load_catalog_from(catalog_files);
    let mut store = read_store(store_file);
    let mut changed = false;
    let mut unlocked = Vec::new();

    for (id, pct) in updates {
        let def = defs.get(&id).cloned().unwrap_or_else(|| {
            store
                .discovered
                .entry(id.clone())
                .or_insert_with(|| AchievementDef {
                    id: id.clone(),
                    name: format!("Achievement #{id}"),
                    description: "Unlocked in the title.".into(),
                    locked_description: "Unlocked in the title.".into(),
                    gamerscore: 15,
                    hidden: false,
                })
                .clone()
        });
        let entry = store.entries.entry(id).or_default();
        if entry.unlocked || pct <= entry.progress {
            continue;
        }
        changed = true;
        entry.progress = pct.min(100);
        if entry.progress == 100 {
            entry.unlocked = true;
            entry.unlocked_at = unix_now();
            unlocked.push(def);
        }
    }

    if !changed {
        return (304, String::new());
    }
    if let Err(error) = write_store_atomic(store_file, &store) {
        tracing::warn!(%error, "achievements: could not persist achievements.json");
        return (500, "{}".into());
    }
    for def in unlocked {
        tracing::info!(
            id = %def.id,
            name = %def.name,
            gamerscore = def.gamerscore,
            "achievements: unlocked"
        );
        if trigger_toast {
            push_toast(&def);
        }
    }
    (200, "{}".into())
}

fn push_toast(def: &AchievementDef) {
    let mut q = TOAST_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() < 32 {
        q.push_back(ToastEntry {
            id: def.id.clone(),
            name: def.name.clone(),
            description: def.description.clone(),
            gamerscore: def.gamerscore,
            shown_at: None,
        });
    }
}

/// Optional test toast at startup (`LARP_ACHIEVEMENT_TEST_TOAST=1`) so users
/// can verify the in-game unlock banner immediately.
pub fn maybe_queue_test_toast() {
    if std::env::var_os("LARP_ACHIEVEMENT_TEST_TOAST").is_some_and(|v| v == "1") {
        push_toast(&AchievementDef {
            id: "test".into(),
            name: "Achievements Active".into(),
            description: "In-game Xbox achievement unlocks are ready.".into(),
            locked_description: String::new(),
            gamerscore: 15,
            hidden: false,
        });
    }
}

/// Plays the embedded achievement unlock chime asynchronously via Win32 `PlaySoundW`
/// (works on native Windows and Linux/Proton without blocking the render thread).
/// Disable with `LARP_ACHIEVEMENT_SOUND=0`.
#[cfg(windows)]
fn play_unlock_sound() {
    if matches!(
        std::env::var("LARP_ACHIEVEMENT_SOUND")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "off" | "false" | "no")
    ) {
        return;
    }
    static SOUND: &[u8] = include_bytes!("achievement_unlock.wav");
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(
            psz_sound: *const u16,
            hmod: *mut core::ffi::c_void,
            fdw_sound: u32,
        ) -> i32;
    }
    const SND_ASYNC: u32 = 0x0001;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_MEMORY: u32 = 0x0004;
    // SAFETY: `SOUND` is a `'static` valid PCM WAV byte slice; `PlaySoundW` with
    // `SND_MEMORY | SND_ASYNC` reads it asynchronously without blocking.
    unsafe {
        PlaySoundW(
            SOUND.as_ptr().cast::<u16>(),
            core::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

#[cfg(not(windows))]
fn play_unlock_sound() {}

/// Returns the currently active in-game achievement unlock toast (if any).
pub fn shown_toast() -> Option<ToastView> {
    shown_toast_at(Instant::now())
}

fn shown_toast_at(now: Instant) -> Option<ToastView> {
    let mut q = TOAST_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let front = q.front_mut()?;
        let is_new = front.shown_at.is_none();
        let started = *front.shown_at.get_or_insert(now);
        if is_new {
            play_unlock_sound();
        }
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= TOAST_TOTAL {
            q.pop_front();
            continue;
        }
        let (alpha, progress) = if elapsed < TOAST_IN {
            let t = elapsed.as_secs_f32() / TOAST_IN.as_secs_f32();
            (1.0 - (1.0 - t).powi(3), 1.0)
        } else if elapsed < TOAST_IN + TOAST_HOLD {
            let t = (elapsed - TOAST_IN).as_secs_f32() / TOAST_HOLD.as_secs_f32();
            (1.0, (1.0 - t).clamp(0.0, 1.0))
        } else {
            let t = (elapsed - TOAST_IN - TOAST_HOLD).as_secs_f32() / TOAST_OUT.as_secs_f32();
            ((1.0 - t).clamp(0.0, 1.0), 0.0)
        };
        return Some(ToastView {
            id: front.id.clone(),
            name: front.name.clone(),
            description: front.description.clone(),
            gamerscore: front.gamerscore,
            alpha,
            progress,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xsapi_update_persists_unlock_and_serves_achieved_state() {
        let dir = std::env::temp_dir().join(format!(
            "vodka_ach_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let store = dir.join("achievements.json");
        let catalog = dir.join("achievements_catalog.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &catalog,
            r#"[{"id":"1","name":"Welcome to Vice","description":"Complete the intro.","locked_description":"Secret","gamerscore":15,"hidden":true}]"#,
        )
        .unwrap();

        let (status, body) = xsapi_request_in(&store, &[catalog.clone()], "GET", &[], false);
        assert_eq!(status, 200);
        assert!(body.contains("\"Welcome to Vice\""));
        assert!(body.contains("\"NotStarted\""));

        let update = br#"{"achievements":[{"id":"1","percentComplete":100}]}"#;
        let (status, _) = xsapi_request_in(&store, &[catalog.clone()], "PUT", update, false);
        assert_eq!(status, 200);

        // Duplicate unlock returns 304 Not Modified.
        let (status, _) = xsapi_request_in(&store, &[catalog.clone()], "PUT", update, false);
        assert_eq!(status, 304);

        let (status, body) = xsapi_request_in(&store, &[catalog], "GET", &[], false);
        assert_eq!(status, 200);
        assert!(body.contains("\"Achieved\""));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_catalog_totals_1000_gamerscore() {
        let cat = builtin_catalog();
        assert_eq!(cat.len(), 55);
        let gs: u32 = cat.iter().map(|a| a.gamerscore).sum();
        assert_eq!(gs, 1000);
    }
}
