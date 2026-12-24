//! The Mods page's Discover list: aVIary's signed mod list (MIT, github.com/CrumbleCode/aVIary),
//! and installing from it into the runner's folder.
//!
//! Nothing here runs a mod. A program is placed only where the list's curators say that the mod uses
//! it, and only when the player agreed. A file is placed only when its download has the
//! signed list's SHA-256, and only below the runner's folder. What was there before is moved to
//! `mods/.insane-catalog/backups` and comes back when the mod is removed.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::Config,
    mods::{self, metadata, safe_name},
};

const SOURCES: [(&str, &str); 2] = [
    (
        "https://raw.githubusercontent.com/CrumbleCode/aVIary-registry/published/index.json",
        "https://raw.githubusercontent.com/CrumbleCode/aVIary-registry/published/index.json.sig",
    ),
    (
        "https://api.github.com/repos/CrumbleCode/aVIary-registry/contents/index.json?ref=published",
        "https://api.github.com/repos/CrumbleCode/aVIary-registry/contents/index.json.sig?ref=published",
    ),
];
/// aVIary's public key (`crates/core/src/crypto.rs`).
const PUBLIC_KEY: &str = "KKw72u6HhVBbzhwQ3R2Joe+0QqtFpDpha4jct1qmIPM=";
/// The list's name for the runners Insane descends from: `{exe}/mods` and the same plugin hosts.
const BUILD: &str = "vodka";
const FRESH: Duration = Duration::from_secs(6 * 3600);
const MAX_INDEX: u64 = 32 << 20;
const MAX_DOWNLOAD: u64 = 1 << 30;
const MAX_PLACED: u64 = 4 << 30;
const MAX_ENTRIES: usize = 20_000;
const STORE: &str = ".insane-catalog";
const HOOK: &str = "vicehook";
const HOOK_FILE: &str = "mods/ViceHook.dll";

#[derive(Deserialize)]
struct RawIndex {
    schema: u32,
    #[serde(default)]
    generated: String,
    mods: Vec<serde_json::Value>,
}

struct Index {
    generated: String,
    mods: BTreeMap<String, Mod>,
}

#[derive(Deserialize, Clone)]
struct Mod {
    id: String,
    name: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    homepage: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    category: Vec<String>,
    #[serde(default)]
    summary: BTreeMap<String, String>,
    #[serde(default)]
    how_to_use: BTreeMap<String, String>,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    requires: Vec<Need>,
    #[serde(default)]
    conflicts: Vec<String>,
    versions: Vec<Version>,
    #[serde(default)]
    downloads: Option<u64>,
}

#[derive(Deserialize, Clone)]
struct Need {
    id: String,
    #[serde(default)]
    min: Option<String>,
}

#[derive(Deserialize, Clone)]
struct Version {
    version: String,
    #[serde(default)]
    released: String,
    #[serde(default = "yes")]
    available: bool,
    asset: Asset,
    #[serde(default)]
    builds: BTreeMap<String, String>,
    #[serde(default)]
    install: Vec<Rule>,
    #[serde(default)]
    keep_on_update: Vec<String>,
    #[serde(default)]
    provides: Vec<Provide>,
    // Steps the launcher does not take: a mod with one is only linked to.
    installer: Option<serde_json::Value>,
    #[serde(default)]
    launch: Vec<Launch>,
    ini: Option<serde_json::Value>,
    extras: Option<serde_json::Value>,
}

/// A helper this version brings its own copy of: VISE has a ViceHook that loads from `plugins`.
#[derive(Deserialize, Clone)]
struct Provide {
    id: String,
    version: String,
    plugins: String,
}

fn yes() -> bool {
    true
}

/// A program of the mod for the player to start.
#[derive(Deserialize, Clone)]
struct Launch {
    from: String,
}

#[derive(Deserialize, Clone)]
struct Asset {
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Deserialize, Clone)]
struct Rule {
    from: String,
    to: String,
    #[serde(default)]
    program: bool,
    #[serde(default)]
    web: bool,
}

/// What the launcher placed: `mods/.insane-catalog/installed.json`.
#[derive(Serialize, Deserialize, Clone, Default)]
struct Installed {
    mods: BTreeMap<String, Placed>,
    /// `mods/ViceHook.dll` was switched off because VISE's runs.
    #[serde(default)]
    hook_off: bool,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Placed {
    name: String,
    version: String,
    files: Vec<PlacedFile>,
    /// Files that were in the way, by their path below the runner's folder.
    backups: Vec<String>,
    requires: Vec<String>,
    /// Its files for `mods` are in `plugins`, for VISE's ViceHook.
    #[serde(default)]
    hosted: bool,
    /// Set while files move: a run that was cut short shows as in need of repair.
    #[serde(default)]
    unfinished: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct PlacedFile {
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    generated: String,
    /// The list could not be refreshed; this is the last one.
    stale: bool,
    mods: Vec<Entry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    name: String,
    author: String,
    homepage: bool,
    license: Option<String>,
    category: Vec<String>,
    summary: String,
    how_to: String,
    image: Option<String>,
    version: String,
    released: String,
    size: u64,
    downloads: Option<u64>,
    works: bool,
    installable: bool,
    /// Why not: `installer`, `setup`, `included`, `hook` or `needs`.
    blocked: Option<&'static str>,
    /// Set when it places programs: those known by name.
    programs: Option<Vec<String>>,
    /// Programs the player starts, not the mod.
    start: Vec<String>,
    adult: bool,
    /// Names of what is installed along with it.
    needs: Vec<String>,
    installed: Option<String>,
    update: bool,
    broken: bool,
}

// ---------------------------------------------------------------- the list

fn client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .user_agent("Insane-Launcher")
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .build()
        .context("Preparing the download")
}

fn get(client: &Client, url: &str, limit: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github.raw, */*")
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "The mod list is too large");
    Ok(bytes)
}

fn verify(key: &str, bytes: &[u8], signature: &[u8]) -> Result<()> {
    let base64 = &base64::engine::general_purpose::STANDARD;
    let signature = base64
        .decode(signature.trim_ascii())
        .context("Reading the mod list's signature")?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, base64.decode(key)?)
        .verify(bytes, &signature)
        .map_err(|_| anyhow::anyhow!("The mod list's signature is not valid"))
}

/// The list has no field for it: such mods say "18+" in their summary.
fn adult(m: &Mod) -> bool {
    m.summary.values().any(|s| s.contains("18+"))
}

fn parse(bytes: &[u8]) -> Result<Index> {
    let raw: RawIndex = serde_json::from_slice(bytes).context("Reading the mod list")?;
    ensure!(raw.schema == 1, "The mod list needs a newer launcher");
    // An entry of a later form is left out, not the whole list.
    let mods = raw
        .mods
        .into_iter()
        .filter_map(|value| serde_json::from_value::<Mod>(value).ok())
        .map(|m| (m.id.clone(), m))
        .collect();
    Ok(Index { generated: raw.generated, mods })
}

fn cached(dir: &Path) -> Result<Index> {
    let bytes = fs::read(dir.join("index.json"))?;
    verify(PUBLIC_KEY, &bytes, &fs::read(dir.join("index.json.sig"))?)?;
    parse(&bytes)
}

/// The signed list, at most six hours old, and whether it could not be refreshed.
fn index(dir: &Path, refresh: bool) -> Result<(Index, bool)> {
    let old = cached(dir).ok();
    let fresh = fs::metadata(dir.join("index.json"))
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < FRESH));
    let old = match old {
        Some(old) if fresh && !refresh => return Ok((old, false)),
        old => old,
    };
    let fetch = || -> Result<(Vec<u8>, Vec<u8>, Index)> {
        let client = client(Duration::from_secs(60))?;
        let mut last = None;
        // The first source's two files may be of different ages for some minutes.
        for (list, signature) in SOURCES {
            let got = get(&client, list, MAX_INDEX).and_then(|bytes| {
                let signature = get(&client, signature, 4096)?;
                verify(PUBLIC_KEY, &bytes, &signature)?;
                let index = parse(&bytes)?;
                Ok((bytes, signature, index))
            });
            match got {
                Ok(got) => return Ok(got),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("there are sources"))
    };
    match (fetch(), old) {
        // An older signed list must not take a newer one's place.
        (Ok((_, _, new)), Some(old)) if new.generated < old.generated => Ok((old, true)),
        (Ok((bytes, signature, new)), _) => {
            fs::create_dir_all(dir)?;
            fs::write(dir.join("index.json.sig"), signature)?;
            fs::write(dir.join("index.json"), bytes)?;
            Ok((new, false))
        }
        (Err(_), Some(old)) => Ok((old, true)),
        (Err(e), None) => Err(e.context("The mod list could not be downloaded")),
    }
}

impl Mod {
    /// The newest version for this runner that can be downloaded.
    fn current(&self) -> Option<&Version> {
        self.versions
            .iter()
            .filter(|v| v.available && matches!(v.builds.get(BUILD).map(String::as_str), Some("works" | "untested")))
            .reduce(|a, b| if newer(&a.version, &b.version) { a } else { b })
    }
}

impl Version {
    fn placeable(&self) -> bool {
        self.installer.is_none()
            && self.ini.is_none()
            && self.extras.is_none()
            && self.provides.iter().all(|p| p.id == HOOK && p.plugins == "{exe}/plugins/")
            && self.asset.size <= MAX_DOWNLOAD
            && !self.install.is_empty()
            && self.install.iter().all(|r| {
                !r.from.contains(['?', '[', '{']) && folder_or_file(&r.to).is_ok()
            })
    }
}

/// The programs the mods' rules place, by name; a rule for a whole folder has none.
fn programs(steps: &[&Mod]) -> Option<Vec<String>> {
    let rules: Vec<_> =
        steps.iter().filter_map(|m| m.current()).flat_map(|v| &v.install).filter(|r| r.program).collect();
    (!rules.is_empty()).then(|| {
        rules.iter().filter(|r| !r.from.contains('*')).filter_map(|r| r.from.rsplit('/').next()).map(str::to_owned).collect()
    })
}

fn newer(a: &str, b: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect()
    };
    parts(a) > parts(b)
}

// ---------------------------------------------------------------- paths

fn is_program(path: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "exe" | "bat" | "cmd" | "com" | "scr" | "pif" | "ps1" | "psm1" | "vbs" | "vbe" | "js" | "jse"
            | "wsf" | "wsh" | "hta" | "msi" | "msp" | "lnk" | "url" | "cpl" | "reg" | "jar" | "sh"
            | "desktop"
    )
}

/// Files players edit: a changed one is never replaced or deleted.
fn is_settings(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, e)| {
        ["ini", "toml", "json", "cfg", "txt", "yaml", "yml"].iter().any(|x| e.eq_ignore_ascii_case(x))
    })
}

/// Checks a path below the runner's folder: safe names, and none of Insane's own files.
fn check_target(path: &str) -> Result<()> {
    let parts: Vec<_> = path.split('/').collect();
    ensure!(parts.iter().all(|p| safe_name(p)), "Unsafe path in a mod: {path}");
    let first = parts[0].to_ascii_lowercase();
    ensure!(!parts.iter().any(|p| p.eq_ignore_ascii_case(STORE)), "Unsafe path in a mod: {path}");
    if parts.len() > 1 {
        ensure!(
            !mods::runtime_folder(&first) && !["nr", "licenses", "linux"].contains(&first.as_str()),
            "A mod may not change {}",
            parts[0]
        );
    } else {
        ensure!(
            matches!(first.as_str(), "xinput1_4.dll" | "vise_core.dll")
                || (!mods::runtime_file(&first) && !["d3dcompiler_47.dll", "bindings.ini"].contains(&first.as_str())),
            "A mod may not change {path}"
        );
    }
    Ok(())
}

/// `{exe}/plugins/` as `plugins/`, `{mods}/a.dll` as `mods/a.dll`.
fn folder_or_file(to: &str) -> Result<String> {
    let path = if let Some(rest) = to.strip_prefix("{mods}/") {
        format!("mods/{rest}")
    } else {
        to.strip_prefix("{exe}/").context("Unknown target folder in a mod")?.to_owned()
    };
    let whole = path.trim_end_matches('/');
    if !whole.is_empty() {
        // As a folder: a file's own name is checked when it is known.
        let probe = if path.ends_with('/') { format!("{whole}/x") } else { whole.to_owned() };
        check_target(&probe)?;
    }
    Ok(path)
}

/// The path with the names the disk has: Windows, and Wine, take `Scripts` for `scripts`.
fn on_disk(root: &Path, path: &str) -> PathBuf {
    let mut at = root.to_owned();
    for part in path.split('/') {
        let exact = at.join(part);
        at = if exact.symlink_metadata().is_ok() {
            exact
        } else {
            fs::read_dir(&at)
                .into_iter()
                .flatten()
                .flatten()
                .find(|e| e.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(part)))
                .map_or(exact, |e| e.path())
        };
    }
    at
}

/// The file and its switched-off forms (`mods.rs`), those that exist.
fn copies(root: &Path, path: &str) -> Result<Vec<PathBuf>> {
    let (folder, name) = path.rsplit_once('/').map_or(("", path), |(f, n)| (f, n));
    let folder = if folder.is_empty() { String::new() } else { format!("{folder}/") };
    let mut found = Vec::new();
    for form in [
        path.to_owned(),
        format!("{path}.disabled"),
        format!("{path}.off"),
        format!("{folder}.disabled/{name}"),
    ] {
        let at = on_disk(root, &form);
        if metadata(&at)?.is_some() {
            found.push(at);
        }
    }
    Ok(found)
}

fn below(root: &Path, path: &Path) -> Result<String> {
    let parts: Option<Vec<_>> = path.strip_prefix(root)?.iter().map(|p| p.to_str()).collect();
    Ok(parts.context("File name is not Unicode")?.join("/"))
}

fn sha256(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Matches without case; `*` stays within a folder and `**` spans them.
fn matches(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.split_first(), path.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => (0..=path.len()).any(|n| (n > 0 || !rest.is_empty()) && matches(rest, &path[n..])),
        (Some((p, rest)), Some((name, below))) => name_matches(p.as_bytes(), name.as_bytes()) && matches(rest, below),
        _ => false,
    }
}

fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|n| name_matches(rest, &name[n..])),
        Some((c, rest)) => name.split_first().is_some_and(|(n, name)| n.eq_ignore_ascii_case(c) && name_matches(rest, name)),
    }
}

/// Which entry of the download goes where. Every rule must find a file; programs are left out.
fn plan(rules: &[Rule], entries: &[String]) -> Result<Vec<(usize, String)>> {
    let mut out: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for rule in rules {
        let to = folder_or_file(&rule.to)?;
        let pattern: Vec<_> = rule.from.split('/').collect();
        let fixed = pattern.iter().take_while(|p| !p.contains('*')).count();
        let glob = fixed < pattern.len();
        ensure!(!glob || to.is_empty() || to.ends_with('/'), "Several files with one target in a mod");
        let mut found = false;
        for (i, entry) in entries.iter().enumerate() {
            let parts: Vec<_> = entry.split('/').collect();
            if !matches(&pattern, &parts) {
                continue;
            }
            found = true;
            let ext = entry.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
            if is_program(entry) && !(rule.program && ext == "exe" || rule.web && ext == "js") {
                ensure!(glob, "This mod contains a program. Install it from its page.");
                continue;
            }
            let rest = if glob { parts[fixed..].join("/") } else { parts[parts.len() - 1].to_owned() };
            let target = if to.is_empty() || to.ends_with('/') { format!("{to}{rest}") } else { to.clone() };
            check_target(&target)?;
            if let Some((other, _)) = out.insert(target.to_lowercase(), (i, target.clone())) {
                ensure!(other == i, "Two files of a mod have the same target: {target}");
            }
        }
        ensure!(found, "The download does not contain {}", rule.from);
    }
    ensure!(!out.is_empty(), "The download contains no mod files");
    Ok(out.into_values().collect())
}

// ---------------------------------------------------------------- state

fn root(config: &Config) -> Result<PathBuf> {
    Ok(mods::runner(config)?.to_owned())
}

fn store(root: &Path) -> PathBuf {
    root.join("mods").join(STORE)
}

fn load(root: &Path) -> Result<Installed> {
    match fs::read(store(root).join("installed.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Reading the list of installed mods"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Installed::default()),
        Err(e) => Err(e).context("Reading the list of installed mods"),
    }
}

fn save(root: &Path, state: &Installed) -> Result<()> {
    let dir = store(root);
    mods::create_dir(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    file.write_all(&serde_json::to_vec_pretty(state)?)?;
    file.as_file().sync_all()?;
    file.persist(dir.join("installed.json")).context("Saving the list of installed mods")?;
    Ok(())
}

fn broken(root: &Path, placed: &Placed) -> bool {
    placed.unfinished
        || placed.files.iter().any(|f| {
            !is_settings(&f.path)
                && !copies(root, &f.path)
                    .is_ok_and(|c| c.first().and_then(|p| p.metadata().ok()).is_some_and(|m| m.len() == f.size))
        })
}

/// Whether the player put this mod there without the launcher, and it is on: its first library is.
fn by_hand(config: &Config, root: &Path, m: &Mod) -> bool {
    if m.id == "vise" {
        return mods::vise_ready(config);
    }
    let library = |r: &Rule| {
        let to = folder_or_file(&r.to).ok()?;
        let name = r.from.rsplit('/').next()?;
        let path = if to.is_empty() || to.ends_with('/') { format!("{to}{name}") } else { to };
        (!r.from.contains('*') && (path.ends_with(".dll") || path.ends_with(".asi"))).then_some(path)
    };
    m.current()
        .and_then(|v| v.install.iter().find_map(library))
        .is_some_and(|path| on_disk(root, &path).is_file())
}

/// Whether VISE runs with its own ViceHook, which must then be the only one.
fn vise_hosts(config: &Config, root: &Path) -> bool {
    mods::vise_ready(config) && on_disk(root, "ViceHook.dll").is_file()
}

/// A `.dll` straight in `mods` is loaded by the runner itself and stays there.
fn movable<'a>(mut paths: impl Iterator<Item = &'a str>) -> bool {
    !paths.any(|p| p.matches('/').count() == 1 && p.starts_with("mods/") && p.to_ascii_lowercase().ends_with(".dll"))
}

/// Gives ViceHook's mods the one ViceHook that runs: VISE's from `plugins`, else the one in `mods`.
fn settle(root: &Path, state: &mut Installed, hosts: bool) -> Result<()> {
    settle_only(root, state, hosts, None)
}

fn files_below(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        match metadata(&path)? {
            Some(m) if m.is_dir() => files_below(&path, out)?,
            Some(_) => out.push(path),
            None => (),
        }
    }
    Ok(())
}

/// `only`: just this mod, and ViceHook stays as it is.
fn settle_only(root: &Path, state: &mut Installed, hosts: bool, only: Option<&str>) -> Result<()> {
    let before = state.clone();
    let mut moves = Moves(Vec::new());
    let done = (|| -> Result<()> {
        for (id, p) in state.mods.iter_mut().filter(|(_, p)| p.requires.iter().any(|r| r == HOOK)) {
            if only.is_some_and(|only| only != id) {
                continue;
            }
            if p.hosted == hosts || (hosts && !movable(p.files.iter().map(|f| f.path.as_str()))) {
                continue;
            }
            let (from, to) = if hosts { ("mods/", "plugins/") } else { ("plugins/", "mods/") };
            for f in p.files.iter_mut().filter(|f| f.path.starts_with(from)) {
                let path = format!("{to}{}", &f.path[from.len()..]);
                for at in copies(root, &f.path)? {
                    let place = below(root, &at)?;
                    moves.take(&at, &on_disk(root, &format!("{to}{}", &place[from.len()..])))?;
                }
                f.path = path;
            }
            // What the mod itself wrote in its folder goes along: its settings.
            let folders: BTreeSet<_> =
                p.files.iter().filter_map(|f| f.path.strip_prefix(to)?.split_once('/').map(|(d, _)| d.to_owned())).collect();
            for folder in folders {
                let dir = on_disk(root, &format!("{from}{folder}"));
                if !dir.is_dir() || folder.eq_ignore_ascii_case("lib") {
                    continue;
                }
                let mut rest = Vec::new();
                files_below(&dir, &mut rest)?;
                for at in rest {
                    let place = below(root, &at)?;
                    let target = on_disk(root, &format!("{to}{}", &place[from.len()..]));
                    if metadata(&target)?.is_none() {
                        moves.take(&at, &target)?;
                    }
                }
            }
            p.hosted = hosts;
        }
        if only.is_some() {
            return Ok(());
        }
        let (on, off) = (on_disk(root, HOOK_FILE), on_disk(root, &format!("{HOOK_FILE}.disabled")));
        if hosts && on.is_file() && metadata(&off)?.is_none() {
            moves.take(&on, &off)?;
            state.hook_off = true;
        } else if !hosts && state.hook_off {
            if off.is_file() && metadata(&on)?.is_none() {
                moves.take(&off, &on)?;
            }
            state.hook_off = false;
        }
        Ok(())
    })();
    if let Err(e) = done {
        moves.undo();
        *state = before;
        return Err(e.context("Moving mods between ViceHook and VISE"));
    }
    save(root, state)
}

/// After VISE was switched on or off.
pub fn vise_changed(config: &Config) -> Result<()> {
    let root = root(config)?;
    let mut state = load(&root)?;
    if state.mods.is_empty() {
        return Ok(());
    }
    settle(&root, &mut state, vise_hosts(config, &root))
}

/// The ViceHook VISE brings, when VISE runs or is among what `id` needs: its version, if known.
fn brought_hook(config: &Config, root: &Path, state: &Installed, index: &Index, id: &str) -> Option<Option<String>> {
    let hook = |v: &Version| v.provides.iter().find(|p| p.id == HOOK).map(|p| p.version.clone());
    let vise = index.mods.get("vise")?;
    let (mut all, mut next) = (BTreeSet::new(), vec![id]);
    while let Some(id) = next.pop() {
        if all.insert(id) {
            next.extend(index.mods.get(id).into_iter().flat_map(|m| &m.requires).map(|n| n.id.as_str()));
        }
    }
    if vise_hosts(config, root) && id != "vise" {
        let has = state.mods.get("vise").and_then(|p| vise.versions.iter().find(|v| v.version == p.version));
        return Some(has.and_then(hook));
    }
    all.contains("vise").then(|| vise.current().and_then(hook)).flatten().map(Some)
}

/// The mod and what it needs that is not there yet, in the order to install them.
fn steps<'a>(config: &Config, root: &Path, state: &Installed, index: &'a Index, id: &str) -> Result<Vec<&'a Mod>> {
    type Around<'a, 'b> = (&'b Config, &'b Path, &'b Installed, &'a Index, &'b Option<Option<String>>);
    fn visit<'a>(
        around: Around<'a, '_>,
        id: &str,
        min: Option<&str>,
        asked: bool,
        seen: &mut BTreeSet<String>,
        out: &mut Vec<&'a Mod>,
    ) -> Result<()> {
        let (config, root, state, index, hook) = around;
        if id == HOOK && let Some(brought) = hook {
            ensure!(!asked, "VISE already brings ViceHook");
            if let (Some(min), Some(has)) = (min, brought) {
                ensure!(!newer(min, has), "ViceHook {min} is needed, and VISE brings {has}");
            }
            return Ok(());
        }
        if !seen.insert(id.to_owned()) {
            return Ok(());
        }
        let m = index.mods.get(id).with_context(|| format!("{id} is not in the mod list"))?;
        if !asked {
            let there = match state.mods.get(id) {
                Some(p) => !broken(root, p) && !min.is_some_and(|min| newer(min, &p.version)),
                // Its version is unknown.
                None => min.is_none() && by_hand(config, root, m),
            };
            if there {
                return Ok(());
            }
        }
        let version = m.current().filter(|v| v.placeable()).with_context(|| format!("{} must be installed from its page", m.name))?;
        ensure!(!min.is_some_and(|min| newer(min, &version.version)), "{} is too old in the mod list", m.name);
        for need in &m.requires {
            visit(around, &need.id, need.min.as_deref(), false, seen, out)?;
        }
        out.push(m);
        Ok(())
    }
    let mut out = Vec::new();
    let hook = brought_hook(config, root, state, index, id);
    visit((config, root, state, index, &hook), id, None, true, &mut BTreeSet::new(), &mut out)?;
    // Mods put in `mods` by hand need the ViceHook that VISE replaces: they become the list's, which
    // can move to `plugins`.
    if out.iter().any(|m| m.id == "vise") {
        for m in index.mods.values().filter(|m| m.requires.iter().any(|n| n.id == HOOK)) {
            let theirs = !state.mods.contains_key(&m.id) && !out.iter().any(|o| o.id == m.id) && by_hand(config, root, m);
            if theirs && m.current().is_some_and(Version::placeable) {
                out.push(m);
            }
        }
    }
    // VISE's ViceHook takes over for the mods that are there.
    if let Some(Some(has)) = &hook {
        for m in state.mods.keys().filter_map(|id| index.mods.get(id)) {
            let min = m.requires.iter().find(|n| n.id == HOOK).and_then(|n| n.min.as_deref());
            if let Some(min) = min.filter(|min| newer(min, has)) {
                anyhow::bail!("{} needs ViceHook {min}, and VISE brings {has}", m.name);
            }
        }
    }
    Ok(out)
}

pub fn list(config: &Config, cache: &Path, refresh: bool) -> Result<Catalog> {
    let root = root(config)?;
    let state = load(&root)?;
    let (index, stale) = index(cache, refresh)?;
    let text = |t: &BTreeMap<String, String>| t.get("en").cloned().unwrap_or_default();
    let mut mods = Vec::new();
    for m in index.mods.values() {
        let placed = state.mods.get(&m.id);
        let Some(v) = m.current() else { continue };
        let steps = steps(config, &root, &state, &index, &m.id);
        let blocked = steps.as_ref().err().map(|e| {
            let hosted = vise_hosts(config, &root);
            match v {
                _ if v.installer.is_some() => "installer",
                _ if !v.placeable() => "setup",
                _ if hosted && m.id == HOOK => "included",
                _ if e.to_string().contains("VISE brings") => "hook",
                _ => "needs",
            }
        });
        let steps = steps.unwrap_or_default();
        mods.push(Entry {
            id: m.id.clone(),
            name: m.name.clone(),
            author: m.author.clone(),
            homepage: page(m).is_some(),
            license: m.license.clone(),
            category: m.category.clone(),
            summary: text(&m.summary),
            how_to: text(&m.how_to_use),
            image: m.images.first().filter(|u| image_host(u)).cloned(),
            version: v.version.clone(),
            released: v.released.clone(),
            size: v.asset.size,
            downloads: m.downloads,
            works: v.builds.get(BUILD).is_some_and(|s| s == "works"),
            installable: blocked.is_none(),
            blocked,
            programs: programs(&steps),
            start: v.launch.iter().filter_map(|l| l.from.rsplit('/').next()).map(str::to_owned).collect(),
            adult: adult(m) || steps.iter().any(|s| adult(s)),
            needs: steps.iter().filter(|s| s.id != m.id).map(|s| s.name.clone()).collect(),
            installed: placed.map(|p| p.version.clone()),
            update: placed.is_some_and(|p| newer(&v.version, &p.version)),
            broken: placed.is_some_and(|p| broken(&root, p)),
        });
    }
    // A mod that left the list can still be removed.
    for (id, p) in &state.mods {
        if index.mods.get(id).and_then(Mod::current).is_none() {
            mods.push(Entry {
                id: id.clone(),
                name: p.name.clone(),
                author: String::new(),
                homepage: false,
                license: None,
                category: Vec::new(),
                summary: String::new(),
                how_to: String::new(),
                image: None,
                version: p.version.clone(),
                released: String::new(),
                size: 0,
                downloads: None,
                works: false,
                installable: false,
                blocked: None,
                programs: None,
                start: Vec::new(),
                adult: false,
                needs: Vec::new(),
                installed: Some(p.version.clone()),
                update: false,
                broken: false,
            });
        }
    }
    Ok(Catalog { generated: index.generated, stale, mods })
}

fn host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.port().is_none()).then(|| url.host_str().map(str::to_owned))?
}

/// The hosts `tauri.conf.json` lets the page load pictures from.
fn image_host(url: &str) -> bool {
    host(url).is_some_and(|h| h == "raw.githubusercontent.com" || h == "git.gtahub.st")
}

fn page(m: &Mod) -> Option<&str> {
    host(&m.homepage).filter(|h| h == "github.com" || h == "git.gtahub.st").map(|_| m.homepage.as_str())
}

pub fn homepage(cache: &Path, id: &str) -> Result<String> {
    let index = cached(cache)?;
    let m = index.mods.get(id).context("Unknown mod")?;
    Ok(page(m).context("This mod has no page")?.to_owned())
}

// ---------------------------------------------------------------- installing

fn download(asset: &Asset, dir: &Path, progress: &dyn Fn(u64, u64)) -> Result<tempfile::NamedTempFile> {
    ensure!(asset.size <= MAX_DOWNLOAD, "The download is too large");
    let mut response = client(Duration::from_secs(20 * 60))?
        .get(&asset.url)
        .send()
        .and_then(|r| r.error_for_status())
        .context("Downloading the mod")?
        .take(asset.size + 1);
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let (mut hash, mut done, mut told) = (Sha256::new(), 0u64, 0u64);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = response.read(&mut buffer).context("Downloading the mod")?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n])?;
        done += n as u64;
        if done - told >= asset.size / 50 + 1 {
            told = done;
            progress(done, asset.size);
        }
    }
    ensure!(
        done == asset.size && format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&asset.sha256),
        "The download differs from the signed mod list. Nothing was installed."
    );
    file.rewind()?;
    Ok(file)
}

struct Staged {
    file: PlacedFile,
    from: PathBuf,
}

/// Unpacks what the rules name into `dir`, flat.
fn stage(version: &Version, file: &mut fs::File, dir: &Path) -> Result<Vec<Staged>> {
    let mut magic = [0u8; 4];
    let zipped = file.read_exact(&mut magic).is_ok() && magic == *b"PK\x03\x04";
    file.rewind()?;
    let write = |n: usize, path: String, from: &mut dyn Read, limit: u64| -> Result<Staged> {
        let at = dir.join(n.to_string());
        let mut out = fs::File::create_new(&at)?;
        let size = std::io::copy(&mut from.take(limit + 1), &mut out)?;
        ensure!(size <= limit, "The mod is too large");
        Ok(Staged { file: PlacedFile { path, sha256: sha256(&at)?, size }, from: at })
    };
    if !zipped {
        let url = version.asset.url.split(['?', '#']).next().unwrap_or_default();
        let name = url.rsplit('/').next().unwrap_or_default().replace("%20", " ");
        let names = [name];
        let planned = plan(&version.install, &names)?;
        return planned.into_iter().enumerate().map(|(n, (_, path))| {
            file.rewind()?;
            write(n, path, file, MAX_DOWNLOAD)
        }).collect();
    }
    let mut zip = zip::ZipArchive::new(file).context("Opening the mod's archive")?;
    ensure!(zip.len() <= MAX_ENTRIES, "The mod's archive has too many files");
    let (mut names, mut at) = (Vec::new(), Vec::new());
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i)?;
        if !entry.is_dir() && !entry.is_symlink() {
            names.push(entry.name().replace('\\', "/").trim_start_matches("./").to_owned());
            at.push(i);
        }
    }
    let (mut out, mut left) = (Vec::new(), MAX_PLACED);
    for (n, (i, path)) in plan(&version.install, &names)?.into_iter().enumerate() {
        let staged = write(n, path, &mut zip.by_index(at[i])?, left)?;
        left -= staged.file.size;
        out.push(staged);
    }
    Ok(out)
}

/// Moves done so far, for putting everything back.
struct Moves(Vec<(PathBuf, PathBuf)>);

impl Moves {
    fn take(&mut self, from: &Path, to: &Path) -> Result<()> {
        mods::create_dir(to.parent().context("Missing parent folder")?)?;
        mods::move_file(from, to)?;
        self.0.push((from.to_owned(), to.to_owned()));
        Ok(())
    }

    fn undo(self) {
        for (from, to) in self.0.into_iter().rev() {
            let _ = mods::move_file(&to, &from);
        }
    }
}

/// Whether another installed mod has this file too.
fn shared<'a>(state: &'a Installed, id: &str, path: &str) -> Option<(&'a Placed, &'a PlacedFile)> {
    state
        .mods
        .iter()
        .filter(|(other, _)| *other != id)
        .find_map(|(_, p)| p.files.iter().find(|f| f.path.eq_ignore_ascii_case(path)).map(|f| (p, f)))
}

fn place(root: &Path, state: &mut Installed, m: &Mod, version: &Version, staged: &[Staged], work: &Path) -> Result<()> {
    let before = state.clone();
    let old = before.mods.get(&m.id).cloned().unwrap_or_default();
    let backup_dir = store(root).join("backups").join(&m.id);
    let kept: Vec<_> = version.keep_on_update.iter().filter_map(|k| folder_or_file(k).ok()).collect();

    // Look before anything moves.
    enum Act { Keep, Replace(PathBuf), New }
    let mut acts = Vec::new();
    let mut backups = Vec::new();
    for s in staged {
        let path = &s.file.path;
        let there = copies(root, path)?;
        let ours = old.files.iter().find(|f| f.path.eq_ignore_ascii_case(path));
        if let Some((owner, file)) = shared(&before, &m.id, path) {
            ensure!(file.sha256 == s.file.sha256, "{} already has {path}. Remove it first.", owner.name);
            acts.push(if there.is_empty() { Act::New } else { Act::Keep });
            continue;
        }
        let Some(first) = there.first() else {
            acts.push(Act::New);
            continue;
        };
        ensure!(first.is_file(), "{path} is a folder");
        let changed = match ours {
            Some(f) => sha256(first)? != f.sha256,
            None => true,
        };
        let keep = is_settings(path) || kept.iter().any(|k| k.eq_ignore_ascii_case(path));
        if changed && keep {
            acts.push(Act::Keep);
        } else if ours.is_some() {
            acts.push(Act::Replace(first.clone()));
        } else {
            let folder = path.split_once('/').map(|(f, _)| f.to_ascii_lowercase());
            ensure!(
                matches!(folder.as_deref(), Some("mods" | "plugins" | "scripts" | "profiles"))
                    || matches!(path.to_ascii_lowercase().as_str(), "xinput1_4.dll" | "vise_core.dll"),
                "{path} is already there and was not installed here. Move it away first."
            );
            for copy in there {
                backups.push(copy);
            }
            acts.push(Act::New);
        }
    }
    let gone: Vec<_> = old.files.iter().filter(|f| {
        !staged.iter().any(|s| s.file.path.eq_ignore_ascii_case(&f.path)) && shared(&before, &m.id, &f.path).is_none()
    }).cloned().collect();

    let mut placed = Placed {
        name: m.name.clone(),
        version: version.version.clone(),
        files: staged.iter().map(|s| s.file.clone()).chain(gone.iter().cloned()).collect(),
        backups: old.backups.clone(),
        requires: m.requires.iter().map(|n| n.id.clone()).collect(),
        hosted: false,
        unfinished: true,
    };
    for path in &backups {
        placed.backups.push(below(root, path)?);
    }
    state.mods.insert(m.id.clone(), placed);
    save(root, state)?;

    let mut moves = Moves(Vec::new());
    let done = (|| -> Result<()> {
        for path in &backups {
            moves.take(path, &backup_dir.join(below(root, path)?))?;
        }
        for (n, f) in gone.iter().enumerate() {
            if let Some(at) = copies(root, &f.path)?.first()
                && !(is_settings(&f.path) && sha256(at)? != f.sha256)
            {
                moves.take(at, &work.join(format!("gone-{n}")))?;
            }
        }
        for (n, (s, act)) in staged.iter().zip(&acts).enumerate() {
            let target = match act {
                Act::Keep => continue,
                Act::New => on_disk(root, &s.file.path),
                Act::Replace(at) => {
                    moves.take(at, &work.join(format!("old-{n}")))?;
                    at.clone()
                }
            };
            moves.take(&s.from, &target)?;
        }
        Ok(())
    })();
    if let Err(e) = done {
        moves.undo();
        *state = before;
        save(root, state)?;
        return Err(e);
    }
    let placed = state.mods.get_mut(&m.id).expect("inserted above");
    placed.unfinished = false;
    placed.files.retain(|f| !gone.contains(f));
    save(root, state)
}

/// `programs_ok`: the player agreed to the programs the mod brings.
pub fn install(config: &Config, cache: &Path, id: &str, programs_ok: bool, progress: &dyn Fn(&str, u64, u64)) -> Result<()> {
    let root = root(config)?;
    let index = cached(cache).context("Refresh the mod list and try again")?;
    let mut state = load(&root)?;
    let steps = steps(config, &root, &state, &index, id)?;
    ensure!(programs_ok || programs(&steps).is_none(), "This mod contains programs. Agree to them first.");
    for m in &steps {
        for (other, placed) in &state.mods {
            let against = m.conflicts.contains(other) || index.mods.get(other).is_some_and(|o| o.conflicts.contains(&m.id));
            ensure!(!against, "{} does not work together with {}. Remove it first.", m.name, placed.name);
        }
    }
    let store = store(&root);
    mods::create_dir(&store)?;
    for m in steps {
        let version = m.current().context("No version for this launcher")?;
        progress(&m.name, 0, version.asset.size);
        let work = tempfile::tempdir_in(&store)?;
        let mut file = download(&version.asset, work.path(), &|done, total| progress(&m.name, done, total))?;
        let staged = stage(version, file.as_file_mut(), work.path())?;
        // An update meets its files where the list has them; `settle` moves them again.
        if state.mods.get(&m.id).is_some_and(|p| p.hosted) {
            settle_only(&root, &mut state, false, Some(&m.id))?;
        }
        let placed = place(&root, &mut state, m, version, &staged, work.path());
        settle(&root, &mut state, vise_hosts(config, &root))?;
        placed.with_context(|| format!("Installing {}", m.name))?;
    }
    Ok(())
}

pub fn remove(config: &Config, id: &str) -> Result<()> {
    let root = root(config)?;
    remove_from(&root, id, vise_hosts(config, &root))?;
    let mut state = load(&root)?;
    settle(&root, &mut state, vise_hosts(config, &root))
}

fn remove_from(root: &Path, id: &str, hosts: bool) -> Result<()> {
    let mut state = load(root)?;
    let placed = state.mods.get(id).context("This mod was not installed here")?.clone();
    // Without VISE its ViceHook is gone too, unless there is one in `mods`.
    let hook_too = id == "vise" && hosts && copies(root, HOOK_FILE)?.is_empty();
    let users: Vec<_> = state.mods.values().filter(|p| p.requires.iter().any(|r| r == id || (hook_too && r == HOOK))).map(|p| p.name.as_str()).collect();
    ensure!(users.is_empty(), "{} is needed by {}. Remove them first.", placed.name, users.join(", "));
    for f in &placed.files {
        check_target(&f.path)?;
        if shared(&state, id, &f.path).is_some() {
            continue;
        }
        // A file put there by another hand since then has another hash, and stays.
        for at in copies(root, &f.path)?.into_iter().take(1) {
            if sha256(&at)? == f.sha256 {
                fs::remove_file(&at).with_context(|| format!("Removing {}", at.display()))?;
                for dir in at.ancestors().skip(1).take_while(|d| *d != root && d.parent() != Some(root)) {
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                }
            }
        }
    }
    let backup_dir = store(root).join("backups").join(id);
    for path in &placed.backups {
        check_target(path.trim_end_matches(".disabled").trim_end_matches(".off"))?;
        let (from, to) = (backup_dir.join(path), on_disk(root, path));
        if metadata(&from)?.is_some() && metadata(&to)?.is_none() {
            mods::create_dir(to.parent().context("Missing parent folder")?)?;
            mods::move_file(&from, &to)?;
        }
    }
    state.mods.remove(id);
    save(root, &state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(from: &str, to: &str) -> Rule {
        Rule { from: from.into(), to: to.into(), program: false, web: false }
    }

    fn a_mod(id: &str, version: &str, requires: &[&str]) -> Mod {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "requires": requires.iter().map(|r| serde_json::json!({ "id": r })).collect::<Vec<_>>(),
            "versions": [{ "version": version, "asset": { "url": "https://github.com/a/b.zip", "sha256": "", "size": 1 },
                "builds": { "vodka": "untested" }, "install": [{ "from": "**", "to": "{mods}/" }] }],
        }))
        .unwrap()
    }

    fn put(root: &Path, state: &mut Installed, m: &Mod, files: &[(&str, &str)]) -> Result<()> {
        mods::create_dir(&store(root))?;
        let work = tempfile::tempdir_in(store(root))?;
        let staged: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(n, (path, text))| {
                let from = work.path().join(n.to_string());
                fs::write(&from, text).unwrap();
                Staged { file: PlacedFile { path: (*path).into(), sha256: sha256(&from).unwrap(), size: text.len() as u64 }, from }
            })
            .collect();
        place(root, state, m, m.current().unwrap(), &staged, work.path())
    }

    fn read(root: &Path, path: &str) -> Option<String> {
        fs::read_to_string(root.join(path)).ok()
    }

    #[test]
    fn rules_place_files_only_below_the_runner() {
        let names: Vec<String> = ["a/plugins/x.asi", "a/plugins/sub/y.ini", "a/setup.exe", "a/readme.md"].map(Into::into).into();
        let paths = |rules: &[Rule]| plan(rules, &names).map(|p| p.into_iter().map(|(_, t)| t).collect::<Vec<_>>());
        assert_eq!(paths(&[rule("A/plugins/**", "{exe}/plugins/")]).unwrap(), ["plugins/sub/y.ini", "plugins/x.asi"]);
        assert_eq!(paths(&[rule("a/plugins/*.asi", "{mods}/")]).unwrap(), ["mods/x.asi"]);
        assert_eq!(paths(&[rule("a/**", "{mods}/")]).unwrap().len(), 3, "the program is left out");
        for bad in [
            rule("a/setup.exe", "{exe}/"), rule("a/none.asi", "{mods}/"), rule("a/readme.md", "{exe}/../"),
            rule("a/readme.md", "{root}/"), rule("a/readme.md", "{exe}/SDL3.dll"), rule("a/**", "{exe}/fsr/"),
            rule("a/readme.md", "{exe}/Insane.exe"), rule("a/readme.md", "{mods}/.insane-catalog/"), rule("a/readme.md", "/etc/"),
        ] {
            assert!(paths(std::slice::from_ref(&bad)).is_err(), "{} -> {}", bad.from, bad.to);
        }
        let program = |from: &str, web| Rule { program: true, web, ..rule(from, "{mods}/") };
        assert_eq!(paths(&[program("a/setup.exe", false)]).unwrap(), ["mods/setup.exe"]);
        assert_eq!(paths(&[program("a/**", false)]).unwrap().len(), 4);
        let scripts = ["a.bat", "b.ps1", "c.js", "d.exe"].map(String::from);
        assert_eq!(plan(&[program("**", false)], &scripts).unwrap(), [(3, "mods/d.exe".to_owned())]);
        assert_eq!(plan(&[program("**", true)], &scripts).unwrap().len(), 2);
        let climbing = ["../x.asi".to_owned()];
        assert!(plan(&[rule("**", "{mods}/")], &climbing).is_err());
    }

    #[test]
    fn what_was_there_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("mods")).unwrap();
        fs::write(root.join("mods/ViceHook.dll.disabled"), "shipped").unwrap();
        fs::write(root.join("xinput1_4.dll"), "pad").unwrap();
        let mut state = Installed::default();
        let hook = a_mod("hook", "1.0", &[]);
        put(root, &mut state, &hook, &[("mods/ViceHook.dll", "new"), ("xinput1_4.dll", "proxy"), ("mods/hook/a.ini", "x=1")]).unwrap();
        assert_eq!(read(root, "mods/ViceHook.dll").unwrap(), "new");
        assert!(read(root, "mods/ViceHook.dll.disabled").is_none());
        assert!(!broken(root, &state.mods["hook"]));

        // An update keeps a changed setting, drops what the version no longer has, and stays off if it was off.
        fs::write(root.join("mods/hook/a.ini"), "x=2").unwrap();
        fs::rename(root.join("mods/ViceHook.dll"), root.join("mods/ViceHook.dll.disabled")).unwrap();
        put(root, &mut state, &a_mod("hook", "1.1", &[]), &[("mods/ViceHook.dll", "newer"), ("mods/hook/a.ini", "x=3")]).unwrap();
        assert_eq!(read(root, "mods/hook/a.ini").unwrap(), "x=2");
        assert_eq!(read(root, "mods/ViceHook.dll.disabled").unwrap(), "newer");
        assert!(read(root, "xinput1_4.dll").is_none());

        put(root, &mut state, &a_mod("menu", "1.0", &["hook"]), &[("mods/menu.asi", "m")]).unwrap();
        assert!(remove_from(root, "hook", false).unwrap_err().to_string().contains("menu"));
        remove_from(root, "menu", false).unwrap();
        remove_from(root, "hook", false).unwrap();
        assert_eq!(read(root, "mods/ViceHook.dll.disabled").unwrap(), "shipped");
        assert_eq!(read(root, "xinput1_4.dll").unwrap(), "pad");
        assert_eq!(read(root, "mods/hook/a.ini").unwrap(), "x=2", "a changed setting is the player's");
        assert!(load(root).unwrap().mods.is_empty());
    }

    #[test]
    fn a_failed_install_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("mods/b.asi")).unwrap();
        fs::write(root.join("mods/a.asi"), "mine").unwrap();
        fs::write(root.join("winmm.dll"), "other").unwrap();
        let mut state = Installed::default();
        let m = a_mod("m", "1", &[]);
        assert!(put(root, &mut state, &m, &[("mods/a.asi", "1"), ("mods/b.asi", "2")]).is_err());
        assert!(put(root, &mut state, &m, &[("mods/a.asi", "1"), ("winmm.dll", "2")]).is_err());
        // Fails half way: a file stands where a folder is needed.
        assert!(put(root, &mut state, &m, &[("mods/a.asi", "1"), ("winmm.dll/c.asi", "2")]).is_err());
        assert_eq!(read(root, "mods/a.asi").unwrap(), "mine");
        assert!(state.mods.is_empty() && load(root).unwrap().mods.is_empty());
        put(root, &mut state, &m, &[("mods/c.asi", "1")]).unwrap();
        let other = put(root, &mut state, &a_mod("n", "1", &[]), &[("mods/c.asi", "2")]);
        assert!(other.unwrap_err().to_string().contains("m already has"));
    }

    #[test]
    fn one_vicehook_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("mods")).unwrap();
        let mut state = Installed::default();
        put(root, &mut state, &a_mod(HOOK, "1.0", &[]), &[(HOOK_FILE, "hook")]).unwrap();
        put(root, &mut state, &a_mod("menu", "1.0", &[HOOK]), &[("mods/menu.asi", "m"), ("mods/menu/a.txt", "t")]).unwrap();
        put(root, &mut state, &a_mod("own", "1.0", &[HOOK]), &[("mods/own.dll", "o")]).unwrap();
        for _ in 0..2 {
            settle(root, &mut state, true).unwrap();
            assert_eq!(read(root, "plugins/menu.asi").unwrap(), "m");
            assert_eq!(read(root, "plugins/menu/a.txt").unwrap(), "t");
            assert!(read(root, HOOK_FILE).is_none() && read(root, "mods/own.dll").is_some());
            assert!(!state.mods.values().any(|p| broken(root, p)));
            settle(root, &mut state, false).unwrap();
            assert_eq!(read(root, "mods/menu.asi").unwrap(), "m");
            assert_eq!(read(root, HOOK_FILE).unwrap(), "hook");
        }
        // What the mod wrote moves along; an update finds its files in `mods`.
        fs::write(root.join("mods/menu/own.ini"), "k=1").unwrap();
        settle(root, &mut state, true).unwrap();
        assert_eq!(read(root, "plugins/menu/own.ini").unwrap(), "k=1");
        settle_only(root, &mut state, false, Some("menu")).unwrap();
        assert!(read(root, "mods/menu.asi").is_some() && read(root, "mods/menu/own.ini").is_some());
        assert!(read(root, HOOK_FILE).is_none());
        settle(root, &mut state, false).unwrap();
        // A file in the way: nothing moves.
        fs::write(root.join("plugins/menu.asi"), "mine").unwrap();
        assert!(settle(root, &mut state, true).is_err());
        assert_eq!(read(root, "mods/menu.asi").unwrap(), "m");
        assert_eq!(read(root, HOOK_FILE).unwrap(), "hook");
    }

    #[test]
    fn adult_mods_are_marked_and_unknown_entries_left_out() {
        let entry = |id: &str, summary: &str| {
            serde_json::json!({ "id": id, "name": id, "summary": { "en": summary }, "versions": [] })
        };
        let list = serde_json::json!({ "schema": 1, "mods": [entry("a", "18+: x"), entry("b", "y"), { "later": 1 }] });
        let index = parse(&serde_json::to_vec(&list).unwrap()).unwrap();
        assert_eq!(index.mods.values().map(adult).collect::<Vec<_>>(), [true, false]);
    }

    #[test]
    fn versions_and_signatures() {
        assert!(newer("0.10.0", "0.9.5") && newer("v1.2", "1.1.9") && !newer("1.0", "1.0"));
        assert!(verify(PUBLIC_KEY, b"[]", base64::engine::general_purpose::STANDARD.encode([0u8; 64]).as_bytes()).is_err());
    }

    /// Kerosene and ViceHook copied in by hand, then a mod that brings VISE.
    #[test]
    #[ignore = "uses the network"]
    fn published_vise_takes_over_a_hand_made_setup() {
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("Insane.exe"), "MZ").unwrap();
        fs::create_dir_all(root.join("mods/Kerosene")).unwrap();
        for (path, text) in [("xinput1_4.dll", "pad"), ("mods/ViceHook.dll", "old"), ("mods/Kerosene.asi", "old"), ("mods/Kerosene/mine.ini", "k=1")] {
            fs::write(root.join(path), text).unwrap();
        }
        let mut config = Config::initial(&root);
        config.paths.larp_exe = root.join("Insane.exe");
        let needs = list(&config, cache.path(), true).unwrap().mods.into_iter().find(|m| m.id == "vise").unwrap().needs;
        assert_eq!(needs, ["Kerosene"]);
        install(&config, cache.path(), "vise", true, &|_, _, _| ()).unwrap();
        assert!(mods::vise_ready(&config) && vise_hosts(&config, &root));
        assert_eq!(read(&root, "mods/ViceHook.dll.disabled").unwrap(), "old");
        assert!(root.join("plugins/Kerosene.asi").is_file() && !root.join("mods/Kerosene.asi").exists());
        assert_eq!(read(&root, "plugins/Kerosene/mine.ini").unwrap(), "k=1");
        // Switched off and on again, as the page's switch does.
        mods::set_vise_enabled(&config, false).unwrap();
        vise_changed(&config).unwrap();
        assert!(root.join("mods/Kerosene.asi").is_file() && read(&root, "mods/ViceHook.dll").unwrap() == "old");
        mods::set_vise_enabled(&config, true).unwrap();
        vise_changed(&config).unwrap();
        install(&config, cache.path(), "kerosene", true, &|_, _, _| ()).unwrap();
        assert!(root.join("plugins/Kerosene.asi").is_file());
        remove(&config, "kerosene").unwrap();
        remove(&config, "vise").unwrap();
        for (path, text) in [("xinput1_4.dll", "pad"), ("mods/ViceHook.dll", "old"), ("mods/Kerosene.asi", "old")] {
            assert_eq!(read(&root, path).unwrap(), text, "{path}");
        }
    }

    /// The published list and one real download: `cargo test -- --ignored published`.
    #[test]
    #[ignore = "uses the network"]
    fn published_list_installs() {
        let (cache, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("Insane.exe"), "MZ").unwrap();
        fs::write(root.join("xinput1_4.dll"), "pad").unwrap();
        let mut config = Config::initial(&root);
        config.paths.larp_exe = root.join("Insane.exe");
        let catalog = list(&config, cache.path(), true).unwrap();
        println!("{} mods, {} installable", catalog.mods.len(), catalog.mods.iter().filter(|m| m.installable).count());
        let mut failed = Vec::new();
        for id in std::env::var("MODS").unwrap_or("always-non-lethal,auxvi,kerosene".into()).split(',') {
            if let Err(e) = install(&config, cache.path(), id, true, &|_, _, _| ()) {
                failed.push(format!("{id}: {e:#}"));
            }
        }
        let after = list(&config, cache.path(), false).unwrap();
        for m in after.mods.iter().filter(|m| m.installed.is_some()) {
            println!("{} {:?} broken={} update={}", m.id, m.installed, m.broken, m.update);
        }
        assert!(failed.is_empty(), "{failed:#?}");
        assert!(after.mods.iter().all(|m| !m.broken));
        println!("vise ready {}", mods::vise_ready(&config));
        while let Some(id) = load(&root).unwrap().mods.keys().find(|id| {
            !load(&root).unwrap().mods.values().any(|p| p.requires.contains(id))
        }).cloned() {
            remove(&config, &id).unwrap();
        }
        assert_eq!(read(&root, "xinput1_4.dll").unwrap(), "pad");
    }
}
