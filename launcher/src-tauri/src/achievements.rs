use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_TITLE_ID: u32 = 0x7952_987A;
const TITLE_FOLDER: &str = "7952987A";
const STORE_FILE: &str = "achievements.json";
const CATALOG_FILE: &str = "achievements_catalog.json";
const OPENXBL_BASE: &str = "https://api.xbl.io/v2/achievements/title";
const MAX_OPENXBL_PAGES: usize = 20;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AchievementDef {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub locked_description: String,
    #[serde(default)]
    pub gamerscore: u32,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AchievementProgress {
    #[serde(default)]
    pub unlocked: bool,
    #[serde(default)]
    pub unlocked_at: i64,
    #[serde(default)]
    pub progress: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoreData {
    #[serde(default)]
    entries: BTreeMap<String, AchievementProgress>,
    #[serde(default)]
    discovered: BTreeMap<String, AchievementDef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub gamerscore: u32,
    pub hidden: bool,
    pub unlocked: bool,
    pub unlocked_at: i64,
    pub progress: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AchievementsSummary {
    pub unlocked: usize,
    pub total: usize,
    pub gamerscore_unlocked: u32,
    pub gamerscore_total: u32,
    pub percent: u32,
    pub catalog_populated: bool,
    pub items: Vec<AchievementItem>,
}

fn title_root(data_dir: &Path) -> PathBuf {
    data_dir.join(TITLE_FOLDER)
}

fn store_path(data_dir: &Path) -> PathBuf {
    title_root(data_dir).join(STORE_FILE)
}

fn catalog_paths(data_dir: &Path) -> [PathBuf; 2] {
    [title_root(data_dir).join(CATALOG_FILE), data_dir.join(CATALOG_FILE)]
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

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

/// A missing file is an empty store. An unreadable or damaged one is an error,
/// so that the next unlock never replaces the player's progress with nothing.
fn load_store(path: &Path) -> Result<StoreData> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StoreData::default()),
        Err(e) => return Err(e).with_context(|| format!("Reading {}", path.display())),
    };
    serde_json::from_str(&raw).with_context(|| format!("Reading {}", path.display()))
}

fn save_json_atomic(path: &Path, json: &str) -> Result<()> {
    let dir = path.parent().ok_or_else(|| anyhow!("Missing parent directory"))?;
    fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("Creating temp file in {}", dir.display()))?;
    tmp.write_all(json.as_bytes())?;
    tmp.flush()?;
    tmp.persist(path)
        .map_err(|e| anyhow!("Replacing {}: {}", path.display(), e.error))?;
    Ok(())
}

fn save_store(path: &Path, store: &StoreData) -> Result<()> {
    let json = serde_json::to_string_pretty(store)?;
    save_json_atomic(path, &json)
}

fn load_custom_catalog(data_dir: &Path) -> Option<Vec<AchievementDef>> {
    for path in catalog_paths(data_dir) {
        let Ok(raw) = fs::read_to_string(&path) else { continue };
        let Ok(defs) = serde_json::from_str::<Vec<AchievementDef>>(&raw) else { continue };
        let cleaned: Vec<AchievementDef> = defs
            .into_iter()
            .filter(|d| !d.id.trim().is_empty())
            .collect();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    None
}

fn sort_key(id: &str) -> (u8, u64, &str) {
    match id.parse::<u64>() {
        Ok(n) => (0, n, id),
        Err(_) => (1, 0, id),
    }
}

pub fn list(data_dir: &Path) -> Result<AchievementsSummary> {
    let custom = load_custom_catalog(data_dir);
    let catalog_populated = custom.is_some();
    let mut defs: BTreeMap<String, AchievementDef> = custom
        .unwrap_or_else(builtin_catalog)
        .into_iter()
        .map(|d| (d.id.clone(), d))
        .collect();

    let store = load_store(&store_path(data_dir))?;
    for (id, def) in &store.discovered {
        defs.entry(id.clone()).or_insert_with(|| def.clone());
    }
    for id in store.entries.keys() {
        defs.entry(id.clone()).or_insert_with(|| AchievementDef {
            id: id.clone(),
            name: format!("Achievement #{id}"),
            description: "Unlocked in the title.".into(),
            locked_description: "Complete the requirement in the title.".into(),
            gamerscore: 0,
            hidden: false,
        });
    }

    let mut ordered: Vec<AchievementDef> = defs.into_values().collect();
    ordered.sort_by(|a, b| sort_key(&a.id).cmp(&sort_key(&b.id)));

    let mut unlocked = 0usize;
    let mut gamerscore_unlocked = 0u32;
    let mut gamerscore_total = 0u32;
    let mut items = Vec::with_capacity(ordered.len());

    for def in ordered {
        let state = store.entries.get(&def.id).cloned().unwrap_or_default();
        gamerscore_total = gamerscore_total.saturating_add(def.gamerscore);
        if state.unlocked {
            unlocked += 1;
            gamerscore_unlocked = gamerscore_unlocked.saturating_add(def.gamerscore);
        }
        let name = if def.hidden && !state.unlocked && catalog_populated {
            "Secret Achievement".into()
        } else {
            def.name.clone()
        };
        let description = if state.unlocked {
            def.description.clone()
        } else if !def.locked_description.is_empty() {
            def.locked_description.clone()
        } else if def.hidden {
            "Keep playing to reveal this achievement.".into()
        } else {
            def.description.clone()
        };
        items.push(AchievementItem {
            id: def.id,
            name,
            description,
            gamerscore: def.gamerscore,
            hidden: def.hidden,
            unlocked: state.unlocked,
            unlocked_at: if state.unlocked { state.unlocked_at } else { 0 },
            progress: if state.unlocked { 100 } else { state.progress.min(100) },
        });
    }

    let total = items.len();
    let percent = if total > 0 {
        ((unlocked * 100) / total) as u32
    } else {
        0
    };

    Ok(AchievementsSummary {
        unlocked,
        total,
        gamerscore_unlocked,
        gamerscore_total,
        percent,
        catalog_populated,
        items,
    })
}

pub fn set_unlocked(data_dir: &Path, id: &str, unlocked: bool) -> Result<AchievementsSummary> {
    let id = id.trim();
    if id.is_empty() {
        bail!("Achievement ID is required.");
    }
    let path = store_path(data_dir);
    let mut store = load_store(&path)?;
    if unlocked {
        let entry = store.entries.entry(id.to_owned()).or_default();
        if !entry.unlocked {
            entry.unlocked = true;
            entry.unlocked_at = unix_now();
            entry.progress = 100;
        }
    } else {
        store.entries.remove(id);
    }
    save_store(&path, &store)?;
    list(data_dir)
}

pub fn reset(data_dir: &Path) -> Result<AchievementsSummary> {
    let path = store_path(data_dir);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("Removing {}", path.display()))?;
    }
    list(data_dir)
}

fn json_string_or_u64(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(n) => n.as_u64().map(|v| v.to_string()),
        _ => None,
    }
}

fn extract_gamerscore(item: &Value) -> u32 {
    if let Some(rewards) = item.get("rewards").and_then(Value::as_array) {
        for reward in rewards {
            let is_gs = reward
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("Gamerscore"));
            if is_gs {
                if let Some(v) = reward.get("value").and_then(Value::as_str).and_then(|s| s.trim().parse::<u32>().ok()) {
                    return v;
                }
                if let Some(v) = reward.get("value").and_then(Value::as_u64) {
                    return v as u32;
                }
            }
        }
    }
    item.get("gamerscore").and_then(Value::as_u64).unwrap_or(0) as u32
}

fn parse_openxbl_page(body: &str) -> Result<(Vec<AchievementDef>, Option<String>)> {
    let val: Value = serde_json::from_str(body).context("Invalid OpenXBL JSON response")?;
    if let Some(msg) = val
        .get("message")
        .or_else(|| val.get("error"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        bail!("OpenXBL error: {msg}");
    }
    let list = val
        .get("achievements")
        .and_then(Value::as_array)
        .or_else(|| {
            val.get("titles")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|t| t.get("achievements"))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            val.get("content")
                .and_then(|c| c.get("achievements"))
                .and_then(Value::as_array)
        })
        .ok_or_else(|| anyhow!("Unexpected OpenXBL response format."))?;

    let mut defs = Vec::with_capacity(list.len());
    for item in list {
        let Some(id) = json_string_or_u64(item.get("id")) else { continue };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let hidden = item.get("isSecret").and_then(Value::as_bool).unwrap_or(false);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unlocked in the title.")
            .to_owned();
        let locked_description = item
            .get("lockedDescription")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if hidden {
                    "Keep playing to reveal this achievement.".into()
                } else {
                    description.clone()
                }
            });
        let gamerscore = extract_gamerscore(item);
        defs.push(AchievementDef {
            id,
            name,
            description,
            locked_description,
            gamerscore,
            hidden,
        });
    }

    let token = val
        .get("pagingInfo")
        .and_then(|p| p.get("continuationToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok((defs, token))
}

pub fn sync_openxbl(data_dir: &Path, api_key: &str) -> Result<AchievementsSummary> {
    let key = api_key.trim();
    if key.is_empty() {
        bail!("Enter an OpenXBL API key.");
    }
    if key.chars().any(char::is_control) {
        bail!("OpenXBL API key contains invalid control characters.");
    }
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()?;

    let mut all_defs = Vec::new();
    let mut token: Option<String> = None;
    let mut seen_tokens = BTreeSet::new();

    for _ in 0..MAX_OPENXBL_PAGES {
        let mut req = client
            .get(format!("{OPENXBL_BASE}/{DEFAULT_TITLE_ID}"))
            .header("X-Authorization", key)
            .header("Accept", "application/json")
            .header("Accept-Language", "en-US");
        if let Some(tok) = token.as_deref() {
            req = req.query(&[("continuationToken", tok)]);
        }
        let resp = req.send().context("Contacting OpenXBL API")?;
        let status = resp.status();
        let body = resp.text().context("Reading OpenXBL response")?;
        if !status.is_success() {
            match status.as_u16() {
                401 | 403 => bail!("OpenXBL rejected the API key (HTTP {}).", status.as_u16()),
                429 => bail!("OpenXBL rate limit reached; try again shortly."),
                code => bail!("OpenXBL returned HTTP {code}."),
            }
        }
        let (defs, next_token) = parse_openxbl_page(&body)?;
        all_defs.extend(defs);
        match next_token {
            Some(tok) if seen_tokens.insert(tok.clone()) => token = Some(tok),
            _ => break,
        }
    }

    if all_defs.is_empty() {
        bail!("OpenXBL returned no achievements for Title ID {DEFAULT_TITLE_ID}.");
    }

    let catalog_dest = data_dir.join(CATALOG_FILE);
    let json = serde_json::to_string_pretty(&all_defs)?;
    save_json_atomic(&catalog_dest, &json)?;
    list(data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_has_55_items_and_1000_gamerscore() {
        let tmp = tempfile::tempdir().unwrap();
        let summary = list(tmp.path()).unwrap();
        assert_eq!(summary.total, 55);
        assert_eq!(summary.unlocked, 0);
        assert_eq!(summary.gamerscore_total, 1000);
        assert_eq!(summary.gamerscore_unlocked, 0);
        assert_eq!(summary.percent, 0);
        assert!(!summary.catalog_populated);
    }

    #[test]
    fn toggle_unlock_and_reset_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let s1 = set_unlocked(tmp.path(), "13", true).unwrap();
        assert_eq!(s1.unlocked, 1);
        assert_eq!(s1.gamerscore_unlocked, 100);
        assert!(s1.items.iter().find(|i| i.id == "13").unwrap().unlocked);
        assert!(store_path(tmp.path()).is_file());

        let s2 = set_unlocked(tmp.path(), "13", false).unwrap();
        assert_eq!(s2.unlocked, 0);
        assert_eq!(s2.gamerscore_unlocked, 0);

        let _ = set_unlocked(tmp.path(), "1", true).unwrap();
        let s3 = reset(tmp.path()).unwrap();
        assert_eq!(s3.unlocked, 0);
        assert!(!store_path(tmp.path()).exists());
    }

    #[test]
    fn a_damaged_store_is_reported_and_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = store_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let damaged = r#"{"entries":{"2":{"unlocked":true"#;
        fs::write(&path, damaged).unwrap();
        assert!(list(tmp.path()).is_err());
        assert!(set_unlocked(tmp.path(), "13", true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
        assert_eq!(reset(tmp.path()).unwrap().unlocked, 0);
    }

    #[test]
    fn reads_larp_hle_store_json_and_masks_hidden_custom_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let title_dir = tmp.path().join(TITLE_FOLDER);
        fs::create_dir_all(&title_dir).unwrap();
        fs::write(
            tmp.path().join(CATALOG_FILE),
            r#"[
              {"id":"1","name":"Secret Mission","description":"Finished secret.","locked_description":"Hidden","gamerscore":25,"hidden":true},
              {"id":"2","name":"First Steps","description":"Started out.","locked_description":"Start the game.","gamerscore":15,"hidden":false}
            ]"#,
        )
        .unwrap();
        fs::write(
            title_dir.join(STORE_FILE),
            r#"{"entries":{"2":{"unlocked":true,"unlocked_at":1700000000,"progress":100}},"discovered":{}}"#,
        )
        .unwrap();

        let s = list(tmp.path()).unwrap();
        assert!(s.catalog_populated);
        assert_eq!(s.total, 2);
        assert_eq!(s.unlocked, 1);
        assert_eq!(s.gamerscore_unlocked, 15);
        assert_eq!(s.gamerscore_total, 40);
        assert_eq!(s.items[0].name, "Secret Achievement");
        assert!(!s.items[0].unlocked);
        assert_eq!(s.items[1].name, "First Steps");
        assert!(s.items[1].unlocked);
        assert_eq!(s.items[1].unlocked_at, 1_700_000_000);
    }

    #[test]
    fn parses_openxbl_response_with_rewards_and_paging() {
        let body = r#"{
          "achievements": [
            {
              "id": "13",
              "name": "Vice Legend",
              "description": "Reach 100% completion.",
              "lockedDescription": "Complete everything in Leonida.",
              "isSecret": false,
              "rewards": [{"type": "Gamerscore", "value": "100"}]
            }
          ],
          "pagingInfo": {"continuationToken": "next-page-2"}
        }"#;
        let (defs, token) = parse_openxbl_page(body).unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].id, "13");
        assert_eq!(defs[0].name, "Vice Legend");
        assert_eq!(defs[0].gamerscore, 100);
        assert_eq!(token.as_deref(), Some("next-page-2"));
    }
}
