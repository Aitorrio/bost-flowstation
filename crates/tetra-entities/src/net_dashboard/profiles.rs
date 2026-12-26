//! Visual configurator profiles (Cell × Brew), inspired by BTS Mia `bts-web`.
//!
//! Cell profiles store RF + network/cell identity (`phy_io`, `net_info`, `cell_info`),
//! plus Cell-bound `security` (ISSI whitelist) and `recovery` (proactive restart recovery).
//! Brew profiles store the optional `[brew]` backhaul. Apply merges a Cell × Brew
//! selection into the live `config.toml`, preserving Station/Integration sections,
//! then validates with the same parse+`validate()` path as the raw editor.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::fs;
use std::path::{Path, PathBuf};
use toml::Value as TomlValue;

use crate::net_dashboard::roaming;
use crate::net_lst_dispatch::LST_DISPATCH_PROFILE;

const MASKED_PASSWORD: &str = "••••••••";

/// Active profile selection on disk (`profiles/active.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveProfiles {
    pub cell: String,
    /// `None` / JSON null → offline (no `[brew]`).
    /// `Some("__lst_dispatch__")` → LST Dispatch profile (no Brew).
    /// `Some(name)` → named Brew profile.
    pub brew: Option<String>,
}

impl Default for ActiveProfiles {
    fn default() -> Self {
        Self {
            cell: "Default".to_string(),
            brew: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileListItem {
    pub name: String,
    pub active: bool,
}

fn profiles_root(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("profiles")
}

/// Directory containing Cell/Brew profile JSON (`…/profiles`).
pub fn profiles_dir(config_path: &str) -> PathBuf {
    profiles_root(config_path)
}

fn cell_dir(config_path: &str) -> PathBuf {
    profiles_root(config_path).join("cell")
}

fn brew_dir(config_path: &str) -> PathBuf {
    profiles_root(config_path).join("brew")
}

fn active_path(config_path: &str) -> PathBuf {
    profiles_root(config_path).join("active.json")
}

fn sanitize_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("profile name is empty".into());
    }
    if name.len() > 64 {
        return Err("profile name too long (max 64)".into());
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err("profile name contains illegal characters".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_' || c == '.')
    {
        return Err("profile name may only contain letters, digits, space, ._-".into());
    }
    Ok(name.to_string())
}

fn profile_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

/// Absolute path to a Cell profile JSON (creates dirs via [`ensure_seeded`]).
pub fn profile_file_for_cell(config_path: &str, name: &str) -> Result<PathBuf, String> {
    let _ = ensure_seeded(config_path);
    let name = sanitize_name(name)?;
    Ok(profile_file(&cell_dir(config_path), &name))
}

/// Ensure profile directories exist and seed from the live TOML on first run.
pub fn ensure_seeded(config_path: &str) -> Result<(), String> {
    let cell = cell_dir(config_path);
    let brew = brew_dir(config_path);
    fs::create_dir_all(&cell).map_err(|e| e.to_string())?;
    fs::create_dir_all(&brew).map_err(|e| e.to_string())?;

    let cell_empty = fs::read_dir(&cell)
        .map(|mut d| d.next().is_none())
        .unwrap_or(true);
    if !cell_empty {
        return Ok(());
    }

    let toml_txt = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let table: toml::Table = toml::from_str(&toml_txt).map_err(|e| format!("parse config: {e}"))?;

    save_json_profile(&cell, "Default", &cell_profile_from_table(&table))?;

    let mut active = ActiveProfiles::default();
    if let Some(brew_val) = table.get("brew") {
        let name = default_brew_profile_name(brew_val);
        save_json_profile(&brew, &name, &brew_profile_from_toml(brew_val))?;
        active.brew = Some(name);
    }
    write_active(config_path, &active)?;
    mark_live_base(config_path)?;
    Ok(())
}

/// The Cell profile part of a live config: RF + network/cell identity, Cell-bound access
/// control and restart recovery, plus `config_version` / `stack_mode`.
fn cell_profile_from_table(table: &toml::Table) -> JsonValue {
    let mut cell_json = Map::new();
    for key in ["phy_io", "net_info", "cell_info"] {
        if let Some(v) = table.get(key) {
            cell_json.insert(key.to_string(), toml_to_json(v));
        }
    }
    // Seed access control into the Default Cell so existing installs keep their whitelist
    // when they start using Cell-bound access (missing key = open network).
    if let Some(v) = table.get("security") {
        cell_json.insert("security".into(), toml_to_json(v));
    }
    // Restart recovery travels with the Cell (proactive D-LOCATION-UPDATE-COMMAND on boot).
    if let Some(v) = table.get("recovery") {
        cell_json.insert("recovery".into(), toml_to_json(v));
    }
    // Keep stack_mode / config_version for completeness when re-materialising.
    if let Some(v) = table.get("config_version") {
        cell_json.insert("config_version".into(), toml_to_json(v));
    }
    if let Some(v) = table.get("stack_mode") {
        cell_json.insert("stack_mode".into(), toml_to_json(v));
    }
    if let Some(ci) = cell_json.get_mut("cell_info") {
        strip_sds_command_control_json(ci);
    }
    JsonValue::Object(cell_json)
}

/// A friendly Brew profile name for a live `[brew]` section ("Brew <host>").
fn default_brew_profile_name(brew_val: &TomlValue) -> String {
    let name = brew_val
        .get("host")
        .and_then(|h| h.as_str())
        .map(|h| format!("Brew {h}"))
        .unwrap_or_else(|| "Default Brew".to_string());
    sanitize_name(&name).unwrap_or_else(|_| "Default Brew".into())
}

fn brew_profile_from_toml(brew_val: &TomlValue) -> JsonValue {
    match toml_to_json(brew_val) {
        JsonValue::Object(m) => JsonValue::Object(m),
        other => {
            let mut m = Map::new();
            m.insert("value".into(), other);
            JsonValue::Object(m)
        }
    }
}

fn live_base_path(config_path: &str) -> PathBuf {
    profiles_root(config_path).join("live-base.json")
}

/// The profile-relevant part of a live config, as [`sync_active_with_live`] last saw it.
fn live_base_of(table: &toml::Table) -> JsonValue {
    let lst_on = table
        .get("lst_dispatch")
        .and_then(|l| l.get("enabled"))
        .and_then(|e| e.as_bool())
        .unwrap_or(false);
    serde_json::json!({
        "cell": cell_profile_from_table(table),
        "brew": table.get("brew").map(brew_profile_from_toml),
        "lst": lst_on,
    })
}

/// Take the live config as it is now as the state the stored profiles were made against, so the
/// active profile (edited on its sheet, or just imported) is kept until the config changes.
pub fn mark_live_base(config_path: &str) -> Result<(), String> {
    let toml_txt = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let table: toml::Table = toml::from_str(&toml_txt).map_err(|e| format!("parse config: {e}"))?;
    let body = serde_json::to_string_pretty(&live_base_of(&table)).map_err(|e| e.to_string())?;
    fs::create_dir_all(profiles_root(config_path)).map_err(|e| e.to_string())?;
    atomic_write_str(&live_base_path(config_path), &body)
}

/// Forget that state: the next [`sync_active_with_live`] takes the active profiles from the live
/// config (after a station restore, whose profiles may be older than its config).
pub fn forget_live_base(config_path: &str) {
    let _ = fs::remove_file(live_base_path(config_path));
}

/// Keep the active profiles in step with the live config.
///
/// `config.toml` is the truth. The Default Cell profile is seeded once, often from the
/// installer's first-boot config, and Setup, the Config forms, the raw editor, the Security
/// page, Fleet Control or a hand edit change only `config.toml`; "Apply & Restart" with that
/// stale active profile then put old values back. So the part of the live config a profile
/// covers is remembered (`profiles/live-base.json`): when the live config no longer matches
/// what was remembered, or nothing was remembered yet, the active Cell profile and the Brew
/// selection are taken from the live config again. While it still matches, the active profile
/// is kept, so one edited on its sheet and not applied yet survives. File times are not used:
/// a station without a clock battery writes files with a wrong time after a boot. Returns
/// whether a profile or the selection was updated.
pub fn sync_active_with_live(config_path: &str) -> Result<bool, String> {
    let toml_txt = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let table: toml::Table = toml::from_str(&toml_txt).map_err(|e| format!("parse config: {e}"))?;
    let live = live_base_of(&table);
    let base: Option<JsonValue> = fs::read_to_string(live_base_path(config_path)).ok().and_then(|s| serde_json::from_str(&s).ok());
    if base.as_ref() == Some(&live) {
        return Ok(false);
    }
    let was = |key: &str| base.as_ref().and_then(|b| b.get(key));
    let mut active: ActiveProfiles = fs::read_to_string(active_path(config_path))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut changed = false;

    if was("cell") != live.get("cell") {
        let cell_name = sanitize_name(&active.cell)?;
        let cell_file = profile_file(&cell_dir(config_path), &cell_name);
        let stored: Option<JsonValue> = fs::read_to_string(&cell_file).ok().and_then(|s| serde_json::from_str(&s).ok());
        if stored.as_ref() != live.get("cell") {
            save_json_profile(&cell_dir(config_path), &cell_name, &live["cell"])?;
            changed = true;
        }
    }

    if !networks_managed(&table) && (was("brew") != live.get("brew") || was("lst") != live.get("lst")) {
        let brew_pick = match table.get("brew") {
            Some(brew_val) => {
                let name = match active.brew.as_deref() {
                    Some(n) if n != LST_DISPATCH_PROFILE => sanitize_name(n)?,
                    _ => default_brew_profile_name(brew_val),
                };
                let file = profile_file(&brew_dir(config_path), &name);
                let stored: Option<JsonValue> = fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str(&s).ok());
                if stored.as_ref() != live.get("brew") {
                    save_json_profile(&brew_dir(config_path), &name, &live["brew"])?;
                    changed = true;
                }
                Some(name)
            }
            None if live["lst"] == JsonValue::Bool(true) => Some(LST_DISPATCH_PROFILE.to_string()),
            None => None,
        };
        if active.brew != brew_pick {
            active.brew = brew_pick;
            write_active(config_path, &active)?;
            changed = true;
        }
    }
    let body = serde_json::to_string_pretty(&live).map_err(|e| e.to_string())?;
    fs::create_dir_all(profiles_root(config_path)).map_err(|e| e.to_string())?;
    atomic_write_str(&live_base_path(config_path), &body)?;
    Ok(changed)
}

fn save_json_profile(dir: &Path, name: &str, value: &JsonValue) -> Result<(), String> {
    let name = sanitize_name(name)?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = profile_file(dir, &name);
    let body = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    atomic_write_str(&path, &body)
}

fn atomic_write_str(path: &Path, body: &str) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub fn read_active(config_path: &str) -> ActiveProfiles {
    let _ = ensure_seeded(config_path);
    fs::read_to_string(active_path(config_path))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn write_active(config_path: &str, active: &ActiveProfiles) -> Result<(), String> {
    fs::create_dir_all(profiles_root(config_path)).map_err(|e| e.to_string())?;
    let body = serde_json::to_string_pretty(active).map_err(|e| e.to_string())?;
    atomic_write_str(&active_path(config_path), &body)
}

fn list_names(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return names;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            names.push(stem.to_string());
        }
    }
    names.sort();
    names
}

pub fn list_cell_profiles(config_path: &str) -> Result<Vec<ProfileListItem>, String> {
    let _ = ensure_seeded(config_path);
    let _ = sync_active_with_live(config_path);
    let active = read_active(config_path);
    Ok(list_names(&cell_dir(config_path))
        .into_iter()
        .map(|name| ProfileListItem {
            active: name == active.cell,
            name,
        })
        .collect())
}

pub fn list_brew_profiles(config_path: &str) -> Result<Vec<ProfileListItem>, String> {
    let _ = ensure_seeded(config_path);
    let _ = sync_active_with_live(config_path);
    let active = read_active(config_path);
    Ok(list_names(&brew_dir(config_path))
        .into_iter()
        .map(|name| ProfileListItem {
            active: active.brew.as_deref() == Some(name.as_str()),
            name,
        })
        .collect())
}

pub fn get_cell_profile(config_path: &str, name: &str) -> Result<JsonValue, String> {
    let name = sanitize_name(name)?;
    let path = profile_file(&cell_dir(config_path), &name);
    let txt = fs::read_to_string(&path).map_err(|e| format!("cell profile '{name}': {e}"))?;
    serde_json::from_str(&txt).map_err(|e| e.to_string())
}

pub fn get_brew_profile(config_path: &str, name: &str, mask_secrets: bool) -> Result<JsonValue, String> {
    let name = sanitize_name(name)?;
    let path = profile_file(&brew_dir(config_path), &name);
    let txt = fs::read_to_string(&path).map_err(|e| format!("brew profile '{name}': {e}"))?;
    let mut v: JsonValue = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
    if mask_secrets {
        if let Some(obj) = v.as_object_mut() {
            if let Some(JsonValue::String(p)) = obj.get("password") {
                if !p.is_empty() {
                    obj.insert("password".into(), JsonValue::String(MASKED_PASSWORD.into()));
                    obj.insert("password_set".into(), JsonValue::Bool(true));
                } else {
                    obj.insert("password_set".into(), JsonValue::Bool(false));
                }
            }
        }
    }
    Ok(v)
}

pub fn put_cell_profile(config_path: &str, name: &str, body: &JsonValue) -> Result<(), String> {
    let name = sanitize_name(name)?;
    if !body.is_object() {
        return Err("cell profile body must be a JSON object".into());
    }
    // Light shape check — full ETSI validation happens on apply against a merged TOML.
    let obj = body.as_object().unwrap();
    if !obj.contains_key("phy_io") && !obj.contains_key("net_info") && !obj.contains_key("cell_info") {
        return Err("cell profile must include phy_io, net_info and/or cell_info".into());
    }
    let mut cleaned = body.clone();
    if let Some(ci) = cleaned.get_mut("cell_info") {
        strip_sds_command_control_json(ci);
    }
    save_json_profile(&cell_dir(config_path), &name, &cleaned)
}

pub fn put_brew_profile(config_path: &str, name: &str, body: &JsonValue) -> Result<(), String> {
    let name = sanitize_name(name)?;
    let mut obj = body
        .as_object()
        .cloned()
        .ok_or_else(|| "brew profile body must be a JSON object".to_string())?;
    let host = obj
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if host.is_empty() {
        return Err("brew.host is required".into());
    }
    if needs_saved_brew_password(obj.get("password").and_then(JsonValue::as_str)) {
        let existing = get_brew_profile_raw(config_path, &name)
            .map_err(|_| "brew.password: enter a password when creating a new Brew profile")?;
        let saved = json_to_toml(&existing)?;
        let next = json_to_toml(body)?;
        let password = saved_brew_password(next.as_table().ok_or("invalid Brew profile")?, Some(&saved))?;
        obj.insert("password".into(), JsonValue::String(password.to_string()));
    }
    obj.remove("password_set");
    save_json_profile(&brew_dir(config_path), &name, &JsonValue::Object(obj))
}

fn get_brew_profile_raw(config_path: &str, name: &str) -> Result<JsonValue, String> {
    let path = profile_file(&brew_dir(config_path), name);
    let txt = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map_err(|e| e.to_string())
}

pub fn delete_cell_profile(config_path: &str, name: &str) -> Result<(), String> {
    let name = sanitize_name(name)?;
    let active = read_active(config_path);
    if active.cell == name {
        return Err("cannot delete the active cell profile".into());
    }
    let names = list_names(&cell_dir(config_path));
    if names.len() <= 1 {
        return Err("cannot delete the last cell profile".into());
    }
    let path = profile_file(&cell_dir(config_path), &name);
    fs::remove_file(&path).map_err(|e| e.to_string())
}

pub fn delete_brew_profile(config_path: &str, name: &str) -> Result<(), String> {
    let name = sanitize_name(name)?;
    let active = read_active(config_path);
    if active.brew.as_deref() == Some(name.as_str()) {
        return Err("cannot delete the active brew profile".into());
    }
    let path = profile_file(&brew_dir(config_path), &name);
    fs::remove_file(&path).map_err(|e| e.to_string())
}

/// Rename a cell profile file and update `active.json` when needed.
pub fn rename_cell_profile(config_path: &str, old_name: &str, new_name: &str) -> Result<(), String> {
    let old = sanitize_name(old_name)?;
    let new = sanitize_name(new_name)?;
    if old == new {
        return Ok(());
    }
    let dir = cell_dir(config_path);
    let from = profile_file(&dir, &old);
    let to = profile_file(&dir, &new);
    if !from.exists() {
        return Err(format!("cell profile '{old}' not found"));
    }
    if to.exists() {
        return Err(format!("cell profile '{new}' already exists"));
    }
    fs::rename(&from, &to).map_err(|e| e.to_string())?;
    let mut active = read_active(config_path);
    if active.cell == old {
        active.cell = new;
        write_active(config_path, &active)?;
    }
    Ok(())
}

/// Rename a brew profile file and update `active.json` when needed.
pub fn rename_brew_profile(config_path: &str, old_name: &str, new_name: &str) -> Result<(), String> {
    let old = sanitize_name(old_name)?;
    let new = sanitize_name(new_name)?;
    if old == new {
        return Ok(());
    }
    let dir = brew_dir(config_path);
    let from = profile_file(&dir, &old);
    let to = profile_file(&dir, &new);
    if !from.exists() {
        return Err(format!("brew profile '{old}' not found"));
    }
    if to.exists() {
        return Err(format!("brew profile '{new}' already exists"));
    }
    fs::rename(&from, &to).map_err(|e| e.to_string())?;
    let mut active = read_active(config_path);
    if active.brew.as_deref() == Some(old.as_str()) {
        active.brew = Some(new);
        write_active(config_path, &active)?;
    }
    Ok(())
}

pub fn duplicate_cell_profile(config_path: &str, name: &str, new_name: &str) -> Result<(), String> {
    let src = get_cell_profile(config_path, name)?;
    put_cell_profile(config_path, new_name, &src)
}

pub fn duplicate_brew_profile(config_path: &str, name: &str, new_name: &str) -> Result<(), String> {
    let src = get_brew_profile_raw(config_path, &sanitize_name(name)?)?;
    put_brew_profile(config_path, new_name, &src)
}

/// Extract a visual-config JSON view from the live TOML (secrets masked).
pub fn visual_config_from_toml(config_path: &str) -> Result<JsonValue, String> {
    // Before the read: a change in between then refuses the save instead of being overwritten.
    let rev = config_rev(config_path);
    let txt = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let table: toml::Table = toml::from_str(&txt).map_err(|e| format!("parse config: {e}"))?;
    let mut out = Map::new();
    out.insert("rev".into(), JsonValue::String(rev));
    for key in ["config_version", "stack_mode", "phy_io", "net_info", "cell_info"] {
        if let Some(v) = table.get(key) {
            out.insert(key.to_string(), toml_to_json(v));
        }
    }
    // Live access control for the visual Config form (MHz UI + Cell-bound whitelist).
    if let Some(v) = table.get("security") {
        out.insert("security".into(), toml_to_json(v));
    } else {
        let mut sec = Map::new();
        sec.insert("issi_whitelist".into(), JsonValue::Array(vec![]));
        out.insert("security".into(), JsonValue::Object(sec));
    }
    if let Some(v) = table.get("recovery") {
        out.insert("recovery".into(), toml_to_json(v));
    } else {
        let mut rec = Map::new();
        rec.insert("enabled".into(), JsonValue::Bool(false));
        out.insert("recovery".into(), JsonValue::Object(rec));
    }
    out.insert("networks_managed".into(), JsonValue::Bool(networks_managed(&table)));
    if let Some(brew) = table.get("brew") {
        let mut brew_json = toml_to_json(brew);
        if let Some(obj) = brew_json.as_object_mut() {
            let set = obj
                .get("password")
                .and_then(|p| p.as_str())
                .map(|p| !p.is_empty())
                .unwrap_or(false);
            if set {
                obj.insert("password".into(), JsonValue::String(MASKED_PASSWORD.into()));
            }
            obj.insert("password_set".into(), JsonValue::Bool(set));
            obj.insert("enabled".into(), JsonValue::Bool(true));
        }
        out.insert("brew".into(), brew_json);
    } else {
        let mut brew = Map::new();
        brew.insert("enabled".into(), JsonValue::Bool(false));
        brew.insert("host".into(), JsonValue::String(String::new()));
        brew.insert("port".into(), JsonValue::Number(3003.into()));
        brew.insert("tls".into(), JsonValue::Bool(true));
        brew.insert("username".into(), JsonValue::Number(0.into()));
        brew.insert("password".into(), JsonValue::String(String::new()));
        brew.insert("password_set".into(), JsonValue::Bool(false));
        brew.insert("reconnect_delay_secs".into(), JsonValue::Number(15.into()));
        brew.insert("feature_sds_enabled".into(), JsonValue::Bool(true));
        brew.insert("feature_rssi_export".into(), JsonValue::Bool(false));
        brew.insert("feature_lip_forward".into(), JsonValue::Bool(false));
        brew.insert("lip_forward_issi".into(), JsonValue::Null);
        out.insert("brew".into(), JsonValue::Object(brew));
    }
    out.insert(
        "active".into(),
        serde_json::to_value(read_active(config_path)).unwrap_or(JsonValue::Null),
    );
    Ok(JsonValue::Object(out))
}

/// Optional Soapy keys the visual Config form owns. Absent in a Save/Apply payload
/// means “use device defaults” — they must be removed from TOML, not left behind by
/// deep_merge (which only inserts/overwrites).
const SOAPY_VISUAL_OPTIONAL: &[&str] = &[
    "rx_gain_lna",
    "rx_gain_pga",
    "rx_gain_tia",
    "tx_gain_pad",
    "tx_gain_dac",
    "tx_gain_mixer",
    "tx_gain_iamp",
    "tx_gain_pga",
    "rx_antenna",
    "tx_antenna",
    "sample_rate",
    "tx_center_freq",
    "rx_center_freq",
];

/// After merging `phy_io` from the visual form / Cell profile, drop optional Soapy
/// keys that were intentionally cleared in the UI.
fn prune_soapysdr_visual_optional(table: &mut toml::Table, incoming_phy: &JsonValue) {
    let Some(incoming_soapy) = incoming_phy.get("soapysdr").and_then(|v| v.as_object()) else {
        return;
    };
    let Some(TomlValue::Table(phy)) = table.get_mut("phy_io") else {
        return;
    };
    let Some(TomlValue::Table(soapy)) = phy.get_mut("soapysdr") else {
        return;
    };
    for key in SOAPY_VISUAL_OPTIONAL {
        if !incoming_soapy.contains_key(*key) {
            soapy.remove(*key);
        }
    }
}

/// Optional `cell_info` keys the visual form owns (empty field = omit from JSON).
/// Timers: absent → engine defaults (hangtime 5, call_timeout 120, ul 3, T351 3600).
const CELL_VISUAL_OPTIONAL: &[&str] = &[
    "custom_duplex_spacing",
    "timezone",
    "hangtime_secs",
    "call_timeout_secs",
    "ul_inactivity_secs",
    "periodic_registration_secs",
    "secondary_carrier",
    "dual_carrier_enabled",
    "rxlev_access_min_dbm",
];

fn prune_cell_info_visual_optional(table: &mut toml::Table, incoming_cell: &JsonValue) {
    let Some(incoming) = incoming_cell.as_object() else {
        return;
    };
    let Some(TomlValue::Table(cell)) = table.get_mut("cell_info") else {
        return;
    };
    for key in CELL_VISUAL_OPTIONAL {
        if !incoming.contains_key(*key) {
            cell.remove(*key);
        }
    }
}

/// `[brew]` keys the Brew form and the Brew profile sheet have a field for. Every other key of
/// the section (`whitelisted_ssis`, `pbx_gateway_issis`, `jitter_initial_latency_frames`,
/// `backhaul_hysteresis_secs`, anything newer) is only set in the config file.
const BREW_FORM_KEYS: &[&str] = &[
    "host",
    "port",
    "tls",
    "username",
    "password",
    "reconnect_delay_secs",
    "feature_sds_enabled",
    "feature_rssi_export",
    "feature_lip_forward",
    "lip_forward_issi",
    "reregister_minutes",
    "live_wait_secs",
    "live_apply_immediately",
];

/// A `[brew]` built from the form replaces the section: put back what the live section holds
/// beyond the form's fields, so a save in the form does not delete it.
fn keep_unowned_brew_keys(brew_toml: &mut toml::Table, live: Option<&TomlValue>) {
    let Some(live) = live.and_then(|v| v.as_table()) else {
        return;
    };
    for (k, v) in live {
        if !BREW_FORM_KEYS.contains(&k.as_str()) && !brew_toml.contains_key(k) {
            brew_toml.insert(k.clone(), v.clone());
        }
    }
}

/// A short fingerprint of the config file as it is on disk. The dashboard gets it with every
/// config it loads and sends it back with a save, so a save based on an older state of the file
/// is refused instead of overwriting what changed in between.
pub fn config_rev(config_path: &str) -> String {
    let bytes = fs::read(config_path).unwrap_or_default();
    // FNV-1a, 64 bit.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// What a save answers when the config file changed since the page loaded it.
pub const CONFIG_CHANGED_ELSEWHERE: &str = "config changed since it was loaded";

/// Refuse a save that was made against an older state of the config file. `rev` is the
/// fingerprint the page got when it loaded the config; a client that sends none is not checked.
pub fn check_config_rev(config_path: &str, rev: Option<&str>) -> Result<(), String> {
    match rev {
        Some(r) if !r.is_empty() && r != config_rev(config_path) => Err(CONFIG_CHANGED_ELSEWHERE.to_string()),
        _ => Ok(()),
    }
}

/// Merge a visual-config POST body into the live TOML and validate.
pub fn write_visual_config(config_path: &str, body: &JsonValue) -> Result<(), String> {
    let obj = body
        .as_object()
        .ok_or_else(|| "body must be a JSON object".to_string())?;
    let current = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let mut table: toml::Table = toml::from_str(&current).map_err(|e| format!("parse config: {e}"))?;

    for key in ["phy_io", "net_info", "cell_info"] {
        if let Some(v) = obj.get(key) {
            let mut cleaned = v.clone();
            if key == "cell_info" {
                strip_sds_command_control_json(&mut cleaned);
            }
            deep_merge_toml(&mut table, key, json_to_toml(&cleaned)?);
            if key == "phy_io" {
                prune_soapysdr_visual_optional(&mut table, v);
            }
            if key == "cell_info" {
                prune_cell_info_visual_optional(&mut table, &cleaned);
            }
        }
    }
    // Optional: Save live may also write whitelist when the form includes security.
    if let Some(v) = obj.get("security") {
        deep_merge_toml(&mut table, "security", json_to_toml(v)?);
    }
    // Optional: proactive restart recovery (Cell-bound; default off).
    if let Some(v) = obj.get("recovery") {
        deep_merge_toml(&mut table, "recovery", json_to_toml(v)?);
    }

    // Core links under [networks] (Multi Network) are edited on the Infrastructure page.
    roaming::collapse_single_network(&mut table);
    if let Some(brew) = obj.get("brew").filter(|_| !roaming::core_links_in_networks(&table)) {
        let brew_obj = brew
            .as_object()
            .ok_or_else(|| "brew must be an object".to_string())?;
        let enabled = brew_obj.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
        if enabled {
            let mut brew_toml = json_to_toml(brew)?.as_table().cloned().unwrap_or_default();
            brew_toml.remove("enabled");
            brew_toml.remove("password_set");
            // Empty LIP dest in the form omits the key — drop any prior TOML value.
            if !brew_obj.contains_key("lip_forward_issi") {
                brew_toml.remove("lip_forward_issi");
            }
            rehydrate_brew_password(&mut brew_toml, table.get("brew"))?;
            // Also set on the Infrastructure page: a form without the field keeps it, 0 = off
            // removes it.
            if let Some(v) = table.get("brew").and_then(|b| b.get("reregister_minutes")).cloned() {
                brew_toml.entry("reregister_minutes").or_insert(v);
            }
            if brew_toml.get("reregister_minutes").and_then(|v| v.as_integer()) == Some(0) {
                brew_toml.remove("reregister_minutes");
            }
            // Live-change settings at their defaults are not written.
            if brew_toml.get("live_wait_secs").and_then(|v| v.as_integer()) == Some(60) {
                brew_toml.remove("live_wait_secs");
            }
            if brew_toml.get("live_apply_immediately").and_then(|v| v.as_bool()) == Some(false) {
                brew_toml.remove("live_apply_immediately");
            }
            keep_unowned_brew_keys(&mut brew_toml, table.get("brew"));
            table.insert("brew".into(), TomlValue::Table(brew_toml));
        } else {
            table.remove("brew");
        }
    }

    ensure_dual_carrier_rf_keys(&mut table)?;

    // Render the merged table back ONTO the original file text so comments, blank lines,
    // commented-out sections and the operator's own key ordering/number formatting all survive.
    // (A plain `toml::to_string_pretty` here rebuilds the file from the parsed struct and throws
    // every comment away — the long-standing "the editor eats my comments" bug.) If, for any
    // reason, the original can't be re-parsed as a format-preserving document, fall back to the
    // old full re-render rather than failing the save.
    let rendered = render_preserving_comments(&current, &table)
        .unwrap_or_else(|_| toml::to_string_pretty(&table).unwrap_or_default());
    validate_toml_str(&rendered)?;
    backup_and_write(config_path, &rendered)
}

/// Apply a fully-merged [`toml::Table`] back onto the ORIGINAL config text using `toml_edit`,
/// so comments, blank lines, commented-out blocks, key order and number formatting are preserved.
///
/// `desired` is the complete intended config (a parse of the original with the edited sections
/// merged in), so this is a surgical diff: only keys whose value actually changed are rewritten,
/// new keys are appended to their table, and keys the merge dropped (e.g. `[brew]` when Brew is
/// turned off, or pruned optionals) are removed. Everything the operator wrote around those keys
/// is left byte-for-byte intact.
pub(crate) fn render_preserving_comments(original: &str, desired: &toml::Table) -> Result<String, String> {
    let mut doc = original
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("re-parse config for comment-preserving write: {e}"))?;
    sync_table_into_doc(doc.as_table_mut(), desired);
    Ok(doc.to_string())
}

/// The config text for `desired`, written into `original` so its comments, order and spelling
/// stay ([`render_preserving_comments`]); a plain rendering only when `original` cannot be used.
/// Every page that changes a few settings writes through this, so none of them rewrites the file.
pub(crate) fn render_keeping_comments(original: &str, desired: &toml::Table) -> Result<String, String> {
    render_preserving_comments(original, desired).or_else(|_| toml::to_string_pretty(desired).map_err(|e| e.to_string()))
}

/// Recursively reconcile a `toml_edit` table (`dst`, carrying the original formatting/comments)
/// with the desired `toml::Table` (`src`). Values that already match are left untouched so their
/// original spelling and any attached comments survive; only genuine differences are written.
fn sync_table_into_doc(dst: &mut toml_edit::Table, src: &toml::map::Map<String, TomlValue>) {
    // Remove keys that the desired config no longer has (intentional deletions / pruned optionals).
    // Comment-only lines are decor in `toml_edit`, not keys, so they are never touched here.
    let stale: Vec<String> = dst
        .iter()
        .map(|(k, _)| k.to_string())
        .filter(|k| !src.contains_key(k))
        .collect();
    for k in stale {
        dst.remove(&k);
    }

    for (k, v) in src {
        match (v, dst.get_mut(k)) {
            // Both sides are tables → recurse so inner comments/formatting survive.
            (TomlValue::Table(src_t), Some(item)) if item.is_table() => {
                if let Some(dst_t) = item.as_table_mut() {
                    sync_table_into_doc(dst_t, src_t);
                }
            }
            // `[[cells]]` and the like with the same number of entries: entry by entry, so a
            // change in one entry leaves the comments of all of them alone.
            (TomlValue::Array(src_a), Some(toml_edit::Item::ArrayOfTables(dst_a)))
                if dst_a.len() == src_a.len() && src_a.iter().all(|e| e.is_table()) =>
            {
                for (dst_t, src_e) in dst_a.iter_mut().zip(src_a) {
                    if let TomlValue::Table(src_t) = src_e {
                        sync_table_into_doc(dst_t, src_t);
                    }
                }
            }
            // Key exists with a matching value → leave the original text exactly as written.
            (_, Some(item)) if item_matches_value(item, v) => {}
            // Key exists but the value changed → overwrite the item (keeps the key + its comment).
            (_, Some(item)) => {
                // A comment behind the old value stays behind the new one.
                let decor = item.as_value().map(|old| old.decor().clone());
                *item = build_item(v);
                if let (Some(d), Some(val)) = (decor, item.as_value_mut()) {
                    *val.decor_mut() = d;
                }
            }
            // New key → append it to this table.
            (_, None) => {
                dst.insert(k, build_item(v));
            }
        }
    }
}

/// Build a `toml_edit::Item` from a `toml::Value`, choosing explicit tables / arrays-of-tables so
/// freshly-inserted sections render with proper `[header]` / `[[header]]` syntax.
fn build_item(v: &TomlValue) -> toml_edit::Item {
    match v {
        TomlValue::Table(t) => {
            let mut tbl = toml_edit::Table::new();
            sync_table_into_doc(&mut tbl, t);
            toml_edit::Item::Table(tbl)
        }
        TomlValue::Array(a) if !a.is_empty() && a.iter().all(|e| matches!(e, TomlValue::Table(_))) => {
            let mut aot = toml_edit::ArrayOfTables::new();
            for e in a {
                if let TomlValue::Table(t) = e {
                    let mut tbl = toml_edit::Table::new();
                    sync_table_into_doc(&mut tbl, t);
                    aot.push(tbl);
                }
            }
            toml_edit::Item::ArrayOfTables(aot)
        }
        _ => toml_edit::Item::Value(build_value(v)),
    }
}

/// Build an inline `toml_edit::Value` from a `toml::Value` (scalars, value-arrays, inline tables).
fn build_value(v: &TomlValue) -> toml_edit::Value {
    match v {
        TomlValue::String(s) => toml_edit::Value::from(s.as_str()),
        TomlValue::Integer(i) => toml_edit::Value::from(*i),
        TomlValue::Float(f) => toml_edit::Value::from(*f),
        TomlValue::Boolean(b) => toml_edit::Value::from(*b),
        TomlValue::Datetime(d) => d
            .to_string()
            .parse::<toml_edit::Datetime>()
            .map(toml_edit::Value::from)
            .unwrap_or_else(|_| toml_edit::Value::from(d.to_string())),
        TomlValue::Array(a) => {
            let mut arr = toml_edit::Array::new();
            for e in a {
                arr.push(build_value(e));
            }
            toml_edit::Value::Array(arr)
        }
        TomlValue::Table(t) => {
            let mut it = toml_edit::InlineTable::new();
            for (k, iv) in t {
                it.insert(k, build_value(iv));
            }
            toml_edit::Value::InlineTable(it)
        }
    }
}

/// Semantic equality between an existing `toml_edit::Item` and a desired `toml::Value`, so an
/// unchanged value is recognised and its original text (and comments) left alone.
fn item_matches_value(item: &toml_edit::Item, v: &TomlValue) -> bool {
    edit_item_to_toml(item).as_ref() == Some(v)
}

/// Convert a `toml_edit::Item` back into a `toml::Value` for comparison (formatting discarded).
fn edit_item_to_toml(item: &toml_edit::Item) -> Option<TomlValue> {
    match item {
        toml_edit::Item::Value(val) => edit_value_to_toml(val),
        toml_edit::Item::Table(t) => {
            let mut m = toml::map::Map::new();
            for (k, i) in t.iter() {
                m.insert(k.to_string(), edit_item_to_toml(i)?);
            }
            Some(TomlValue::Table(m))
        }
        toml_edit::Item::ArrayOfTables(aot) => {
            let mut out = Vec::new();
            for t in aot.iter() {
                let mut m = toml::map::Map::new();
                for (k, i) in t.iter() {
                    m.insert(k.to_string(), edit_item_to_toml(i)?);
                }
                out.push(TomlValue::Table(m));
            }
            Some(TomlValue::Array(out))
        }
        toml_edit::Item::None => None,
    }
}

fn edit_value_to_toml(val: &toml_edit::Value) -> Option<TomlValue> {
    match val {
        toml_edit::Value::String(s) => Some(TomlValue::String(s.value().clone())),
        toml_edit::Value::Integer(i) => Some(TomlValue::Integer(*i.value())),
        toml_edit::Value::Float(f) => Some(TomlValue::Float(*f.value())),
        toml_edit::Value::Boolean(b) => Some(TomlValue::Boolean(*b.value())),
        toml_edit::Value::Datetime(d) => d.value().to_string().parse().ok().map(TomlValue::Datetime),
        toml_edit::Value::Array(a) => {
            let mut out = Vec::new();
            for e in a.iter() {
                out.push(edit_value_to_toml(e)?);
            }
            Some(TomlValue::Array(out))
        }
        toml_edit::Value::InlineTable(t) => {
            let mut m = toml::map::Map::new();
            for (k, iv) in t.iter() {
                m.insert(k.to_string(), edit_value_to_toml(iv)?);
            }
            Some(TomlValue::Table(m))
        }
    }
}

/// When Dual Carrier is on, ensure `sample_rate` + midway TX/RX centers exist so validate()
/// can prove the secondary fits the passband (Fs defaults to the driver's own default).
fn ensure_dual_carrier_rf_keys(table: &mut toml::Table) -> Result<(), String> {
    let Some(TomlValue::Table(cell)) = table.get("cell_info") else {
        return Ok(());
    };
    let dual_on = cell
        .get("dual_carrier_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let secondary = cell.get("secondary_carrier").and_then(|v| v.as_integer()).map(|n| n as u16);
    let main = cell.get("main_carrier").and_then(|v| v.as_integer()).map(|n| n as u16);
    if !dual_on || secondary.is_none() || main.is_none() {
        return Ok(());
    }
    let secondary = secondary.unwrap();
    let main = main.unwrap();

    let rendered = toml::to_string(table).map_err(|e| e.to_string())?;
    let cfg = tetra_config::bluestation::parsing::from_toml_str(&rendered).map_err(|e| e.to_string())?;
    // Temporarily force secondary into cfg view: cell_dto already has it if dual_on.
    let carriers = cfg.bs_phase_mod_carriers().map_err(|e| e)?;
    let (main_dl, main_ul) = carriers
        .iter()
        .find(|(n, _, _)| *n == main)
        .map(|(_, d, u)| (*d as f64, *u as f64))
        .ok_or_else(|| "main carrier missing from frequency table".to_string())?;
    let (sec_dl, sec_ul) = carriers
        .iter()
        .find(|(n, _, _)| *n == secondary)
        .map(|(_, d, u)| (*d as f64, *u as f64))
        .ok_or_else(|| "secondary carrier missing from frequency table".to_string())?;

    let phy = table
        .entry("phy_io".to_string())
        .or_insert_with(|| TomlValue::Table(toml::Table::new()));
    let TomlValue::Table(phy_t) = phy else {
        return Err("phy_io must be a table".into());
    };
    phy_t
        .entry("backend".to_string())
        .or_insert_with(|| TomlValue::String("SoapySdr".into()));
    let soapy = phy_t
        .entry("soapysdr".to_string())
        .or_insert_with(|| TomlValue::Table(toml::Table::new()));
    let TomlValue::Table(soapy_t) = soapy else {
        return Err("soapysdr must be a table".into());
    };
    if !soapy_t.contains_key("sample_rate") {
        let device = soapy_t.get("device").and_then(|v| v.as_str());
        let fs = crate::net_dashboard::dual_carrier::device_default_sample_rate_hz(device);
        soapy_t.insert("sample_rate".into(), TomlValue::Float(fs));
    }
    soapy_t.insert(
        "tx_center_freq".into(),
        TomlValue::Float((main_dl + sec_dl) / 2.0),
    );
    soapy_t.insert(
        "rx_center_freq".into(),
        TomlValue::Float((main_ul + sec_ul) / 2.0),
    );
    Ok(())
}

/// Whether the core links live in `[networks]` (Multi Network with more than the primary
/// network): Brew profiles and the Brew form then do not apply.
fn networks_managed(table: &toml::Table) -> bool {
    let mut t = table.clone();
    roaming::collapse_single_network(&mut t);
    roaming::core_links_in_networks(&t)
}

/// [`networks_managed`] for the config file (false when it cannot be read).
pub fn networks_managed_at(config_path: &str) -> bool {
    fs::read_to_string(config_path)
        .ok()
        .and_then(|txt| toml::from_str::<toml::Table>(&txt).ok())
        .is_some_and(|t| networks_managed(&t))
}

/// Apply named Cell × Brew profiles into the live config.toml.
///
/// `brew_name`:
/// - `None` → Offline (remove `[brew]` and `[lst_dispatch]`)
/// - `Some("__lst_dispatch__")` → LST Dispatch (remove `[brew]`, enable `[lst_dispatch]`)
/// - `Some(name)` → named Brew profile (remove `[lst_dispatch]`, set `[brew]`)
pub fn apply_profiles(config_path: &str, cell_name: &str, brew_name: Option<&str>) -> Result<(), String> {
    // A live config newer than the active profile is the truth: re-applying the active profile
    // must not put older values back, and switching away from it keeps it as it was live.
    let _ = ensure_seeded(config_path);
    sync_active_with_live(config_path)?;
    let cell = get_cell_profile(config_path, cell_name)?;
    let current = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let mut table: toml::Table = toml::from_str(&current).map_err(|e| format!("parse config: {e}"))?;

    // A [networks] left with only the primary network goes back to [net_info] + [brew]. With
    // more (Multi Network) the core links live under the networks: the Brew profile is left
    // out and only the Cell profile is applied.
    roaming::collapse_single_network(&mut table);
    let networks_managed = roaming::core_links_in_networks(&table);

    let cell_obj = cell
        .as_object()
        .ok_or_else(|| "cell profile is not an object".to_string())?;

    // Preserve live SDS command control — station-wide, not part of Cell profiles.
    let preserved_sds_cmd = table
        .get("cell_info")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("sds_command_control"))
        .cloned();

    // Deep-merge so advanced cell keys (neighbors, HMD, …) survive a partial Cell profile.
    // SDS command control is stripped from the profile payload and restored after merge.
    for key in ["phy_io", "net_info", "cell_info"] {
        if let Some(v) = cell_obj.get(key) {
            let mut cleaned = v.clone();
            if key == "cell_info" {
                strip_sds_command_control_json(&mut cleaned);
            }
            deep_merge_toml(&mut table, key, json_to_toml(&cleaned)?);
            if key == "phy_io" {
                prune_soapysdr_visual_optional(&mut table, v);
            }
            if key == "cell_info" {
                prune_cell_info_visual_optional(&mut table, &cleaned);
            }
        }
    }
    // Access control is part of the Cell profile. Missing key = open network for this
    // Cell (empty whitelist), so Apply switches access when changing profiles.
    let security_val = if let Some(v) = cell_obj.get("security") {
        v.clone()
    } else {
        let mut sec = Map::new();
        sec.insert("issi_whitelist".into(), JsonValue::Array(vec![]));
        JsonValue::Object(sec)
    };
    deep_merge_toml(&mut table, "security", json_to_toml(&security_val)?);
    // Restart recovery is part of the Cell profile. Missing key = proactive OFF for this Cell.
    let recovery_val = if let Some(v) = cell_obj.get("recovery") {
        v.clone()
    } else {
        let mut rec = Map::new();
        rec.insert("enabled".into(), JsonValue::Bool(false));
        JsonValue::Object(rec)
    };
    deep_merge_toml(&mut table, "recovery", json_to_toml(&recovery_val)?);
    if let Some(v) = cell_obj.get("stack_mode") {
        table.insert("stack_mode".into(), json_to_toml(v)?);
    }
    // Always keep schema version required by current parser.
    table.insert(
        "config_version".into(),
        TomlValue::String(
            cell_obj
                .get("config_version")
                .and_then(|v| v.as_str())
                .unwrap_or("0.6")
                .to_string(),
        ),
    );

    if let Some(sds) = preserved_sds_cmd {
        let cell_tbl = table
            .entry("cell_info".to_string())
            .or_insert_with(|| TomlValue::Table(toml::Table::new()));
        if let TomlValue::Table(t) = cell_tbl {
            t.insert("sds_command_control".into(), sds);
        }
    } else if let Some(TomlValue::Table(t)) = table.get_mut("cell_info") {
        t.remove("sds_command_control");
    }

    match brew_name {
        _ if networks_managed => {}
        Some(name) if name == LST_DISPATCH_PROFILE => {
            table.remove("brew");
            let mut lst = toml::Table::new();
            // Preserve operator_issi / default_gssi if already present.
            let prev = table
                .get("lst_dispatch")
                .and_then(|v| v.as_table())
                .cloned()
                .unwrap_or_default();
            lst.insert("enabled".into(), TomlValue::Boolean(true));
            lst.insert(
                "operator_issi".into(),
                prev.get("operator_issi")
                    .cloned()
                    .unwrap_or(TomlValue::Integer(9_990_001)),
            );
            if let Some(g) = prev.get("default_gssi") {
                lst.insert("default_gssi".into(), g.clone());
            }
            table.insert("lst_dispatch".into(), TomlValue::Table(lst));
        }
        Some(name) => {
            let brew = get_brew_profile_raw(config_path, &sanitize_name(name)?)?;
            let mut brew_toml = json_to_toml(&brew)?.as_table().cloned().unwrap_or_default();
            brew_toml.remove("enabled");
            brew_toml.remove("password_set");
            // Set on the Infrastructure page, not in a profile: keep it.
            if let Some(v) = table.get("brew").and_then(|b| b.get("reregister_minutes")).cloned() {
                brew_toml.entry("reregister_minutes").or_insert(v);
            }
            // The same link applied again (same server): what only the config file sets stays.
            let same_host = table.get("brew").and_then(|b| b.get("host")).and_then(|h| h.as_str()).is_some_and(|h| brew_toml.get("host").and_then(|x| x.as_str()) == Some(h));
            if same_host {
                keep_unowned_brew_keys(&mut brew_toml, table.get("brew"));
            }
            table.insert("brew".into(), TomlValue::Table(brew_toml));
            table.remove("lst_dispatch");
        }
        None => {
            table.remove("brew");
            table.remove("lst_dispatch");
        }
    }

    ensure_dual_carrier_rf_keys(&mut table)?;

    // Onto the original text, so comments and the operator's own order survive an Apply.
    let rendered = render_preserving_comments(&current, &table)
        .or_else(|_| toml::to_string_pretty(&table).map_err(|e| e.to_string()))?;
    validate_toml_str(&rendered)?;
    backup_and_write(config_path, &rendered)?;
    write_active(
        config_path,
        &ActiveProfiles {
            cell: sanitize_name(cell_name)?,
            brew: match brew_name {
                _ if networks_managed => read_active(config_path).brew,
                Some(name) if name == LST_DISPATCH_PROFILE => Some(LST_DISPATCH_PROFILE.to_string()),
                Some(name) => Some(sanitize_name(name)?),
                None => None,
            },
        },
    )?;
    Ok(())
}

/// Capture current visual form sections into a new Cell profile.
pub fn save_cell_from_visual(config_path: &str, name: &str, visual: &JsonValue) -> Result<(), String> {
    let obj = visual
        .as_object()
        .ok_or_else(|| "body must be a JSON object".to_string())?;
    let mut cell = Map::new();
    for key in ["config_version", "stack_mode", "phy_io", "net_info", "cell_info"] {
        if let Some(v) = obj.get(key) {
            let mut cleaned = v.clone();
            if key == "cell_info" {
                strip_sds_command_control_json(&mut cleaned);
            }
            cell.insert(key.to_string(), cleaned);
        }
    }
    // Always persist Access Control from the visual form (empty = open for this Cell).
    if let Some(v) = obj.get("security") {
        cell.insert("security".to_string(), v.clone());
    } else {
        let mut sec = Map::new();
        sec.insert("issi_whitelist".into(), JsonValue::Array(vec![]));
        cell.insert("security".into(), JsonValue::Object(sec));
    }
    // Always persist restart recovery from the visual form (default off).
    if let Some(v) = obj.get("recovery") {
        cell.insert("recovery".to_string(), v.clone());
    } else {
        let mut rec = Map::new();
        rec.insert("enabled".into(), JsonValue::Bool(false));
        cell.insert("recovery".into(), JsonValue::Object(rec));
    }
    put_cell_profile(config_path, name, &JsonValue::Object(cell))
}

fn strip_sds_command_control_json(v: &mut JsonValue) {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("sds_command_control");
    }
}

/// Read `security.issi_whitelist` from a Cell profile JSON. `None` = key absent (legacy).
pub fn extract_issi_whitelist(cell: &JsonValue) -> Option<Vec<u32>> {
    let sec = cell.get("security")?;
    let arr = sec.get("issi_whitelist")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|v| v.as_u64().map(|n| n as u32))
            .collect(),
    )
}

/// Patch only the Cell profile's ISSI whitelist. Returns `true` if that Cell is the active one.
pub fn set_cell_whitelist(config_path: &str, name: &str, list: &[u32]) -> Result<bool, String> {
    let name = sanitize_name(name)?;
    let path = profile_file(&cell_dir(config_path), &name);
    let txt = fs::read_to_string(&path).map_err(|e| format!("cell profile: {e}"))?;
    let mut v: JsonValue = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| "cell profile is not an object".to_string())?;
    let mut sec = Map::new();
    sec.insert(
        "issi_whitelist".into(),
        JsonValue::Array(
            list.iter()
                .map(|i| JsonValue::Number((*i).into()))
                .collect(),
        ),
    );
    obj.insert("security".into(), JsonValue::Object(sec));
    save_json_profile(&cell_dir(config_path), &name, &v)?;
    Ok(read_active(config_path).cell == name)
}

/// Capture brew form into a Brew profile.
pub fn save_brew_from_visual(config_path: &str, name: &str, visual: &JsonValue) -> Result<(), String> {
    let brew = visual
        .get("brew")
        .cloned()
        .ok_or_else(|| "missing brew object".to_string())?;
    put_brew_profile(config_path, name, &brew)
}

// An omitted, empty or masked field asks to keep the current login.
fn needs_saved_brew_password(password: Option<&str>) -> bool {
    password.is_none_or(|p| p.chars().all(|c| c == '•'))
}

fn saved_brew_password<'a>(next: &toml::Table, existing: Option<&'a TomlValue>) -> Result<&'a str, String> {
    let saved = existing.and_then(TomlValue::as_table).ok_or("brew.password: enter a password for this Brew profile")?;
    roaming::check_brew_destination(saved, next)?;
    saved.get("password").and_then(TomlValue::as_str).ok_or_else(|| "brew.password: no saved password".into())
}

fn rehydrate_brew_password(brew_toml: &mut toml::Table, existing: Option<&TomlValue>) -> Result<(), String> {
    if needs_saved_brew_password(brew_toml.get("password").and_then(TomlValue::as_str)) {
        let password = saved_brew_password(brew_toml, existing)?;
        brew_toml.insert("password".into(), TomlValue::String(password.to_string()));
    }
    Ok(())
}

fn validate_toml_str(toml_str: &str) -> Result<(), String> {
    match tetra_config::bluestation::parsing::from_toml_str(toml_str) {
        Ok(cfg) => {
            cfg.validate()
                .map_err(|e| format!("config is invalid: {e}"))?;
            if let Some(soapy) = cfg.phy_io.soapysdr.as_ref() {
                tetra_config::bluestation::validate_soapysdr_driver_keys(soapy)?;
            }
            Ok(())
        }
        Err(e) => Err(format!("config does not parse: {e}")),
    }
}

fn backup_and_write(config_path: &str, body: &str) -> Result<(), String> {
    let backup = format!("{config_path}.bak");
    let _ = fs::copy(config_path, &backup);
    let tmp = format!("{config_path}.tmp");
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, config_path).map_err(|e| e.to_string())
}

/// Validate a full TOML document then atomically replace `config_path` (with `.bak`).
pub fn validate_and_write_toml(config_path: &str, body: &str) -> Result<(), String> {
    validate_toml_str(body)?;
    backup_and_write(config_path, body)
}

fn deep_merge_toml(table: &mut toml::Table, key: &str, incoming: TomlValue) {
    match (table.get_mut(key), incoming) {
        (Some(TomlValue::Table(dst)), TomlValue::Table(src)) => {
            for (k, v) in src {
                if let (Some(TomlValue::Table(d)), TomlValue::Table(s)) = (dst.get_mut(&k), v.clone()) {
                    for (ik, iv) in s {
                        d.insert(ik, iv);
                    }
                } else {
                    dst.insert(k, v);
                }
            }
        }
        (_, incoming) => {
            table.insert(key.to_string(), incoming);
        }
    }
}

fn toml_to_json(v: &TomlValue) -> JsonValue {
    match v {
        TomlValue::String(s) => JsonValue::String(s.clone()),
        TomlValue::Integer(i) => JsonValue::Number((*i).into()),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        TomlValue::Boolean(b) => JsonValue::Bool(*b),
        TomlValue::Datetime(d) => JsonValue::String(d.to_string()),
        TomlValue::Array(a) => JsonValue::Array(a.iter().map(toml_to_json).collect()),
        TomlValue::Table(t) => {
            let mut m = Map::new();
            for (k, v) in t {
                m.insert(k.clone(), toml_to_json(v));
            }
            JsonValue::Object(m)
        }
    }
}

fn json_to_toml(v: &JsonValue) -> Result<TomlValue, String> {
    match v {
        JsonValue::Null => Err("null is not valid in TOML config values".into()),
        JsonValue::Bool(b) => Ok(TomlValue::Boolean(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TomlValue::Integer(i))
            } else if let Some(u) = n.as_u64() {
                Ok(TomlValue::Integer(u as i64))
            } else if let Some(f) = n.as_f64() {
                Ok(TomlValue::Float(f))
            } else {
                Err("unsupported number".into())
            }
        }
        JsonValue::String(s) => Ok(TomlValue::String(s.clone())),
        JsonValue::Array(a) => Ok(TomlValue::Array(
            a.iter().map(json_to_toml).collect::<Result<Vec<_>, _>>()?,
        )),
        JsonValue::Object(o) => {
            let mut t = toml::Table::new();
            for (k, v) in o {
                // Skip UI helper flags that must not land in TOML.
                if k == "password_set" || k == "enabled" {
                    continue;
                }
                // Optional form fields (e.g. lip_forward_issi) may be JSON null — omit them.
                if v.is_null() {
                    continue;
                }
                t.insert(k.clone(), json_to_toml(v)?);
            }
            Ok(TomlValue::Table(t))
        }
    }
}

/// Band-4 / non-reverse helper used by the dashboard Auto button (and unit-tested here).
pub fn auto_main_carrier_rx(
    tx_freq_hz: f64,
    duplex_hz: f64,
    freq_offset_hz: f64,
    freq_band: u8,
    reverse_operation: bool,
) -> Result<(u16, f64), String> {
    if freq_band != 4 {
        return Err("Auto currently supports freq_band = 4".into());
    }
    if reverse_operation {
        return Err("Auto currently supports reverse_operation = false".into());
    }
    let main = (tx_freq_hz - 400_000_000.0 - freq_offset_hz) / 25_000.0;
    if (main - main.round()).abs() > 1e-9 || main < 0.0 || main > u16::MAX as f64 {
        return Err("main_carrier is not an integer with the current values".into());
    }
    let rx = tx_freq_hz - duplex_hz;
    Ok((main.round() as u16, rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_carrier_without_sample_rate_takes_the_driver_default() {
        let mut table: toml::Table = toml::from_str(include_str!("../../../../example_config/config.toml")).unwrap();
        let main = table["cell_info"]["main_carrier"].as_integer().unwrap();
        {
            let cell = table.get_mut("cell_info").unwrap().as_table_mut().unwrap();
            cell.insert("dual_carrier_enabled".into(), TomlValue::Boolean(true));
            cell.insert("secondary_carrier".into(), TomlValue::Integer(main + 1));
            let soapy = table.get_mut("phy_io").unwrap().as_table_mut().unwrap()
                .get_mut("soapysdr").unwrap().as_table_mut().unwrap();
            soapy.remove("sample_rate");
            soapy.insert("device".into(), TomlValue::String("driver=plutosdr".into()));
        }
        ensure_dual_carrier_rf_keys(&mut table).unwrap();
        assert_eq!(table["phy_io"]["soapysdr"]["sample_rate"].as_float(), Some(1_000_000.0));
    }

    // ── Comment-preserving config write (the "editor eats my comments" fix) ──────────────
    #[test]
    fn comment_preserving_write_keeps_comments_and_commented_out_lines() {
        let original = r#"# Station config — hand-tuned, DO NOT let the editor mangle this
stack_mode = "Bs"

[phy_io.soapysdr]
tx_freq = 438025000.0   # calibrated 2026-11
# rx_gain = 40          # commented out on purpose — spare LNA
rx_freq = 433025000.0
"#;
        // Desired = parse of original with one value changed.
        let mut table: toml::Table = toml::from_str(original).unwrap();
        if let Some(TomlValue::Table(soapy)) = table
            .get_mut("phy_io")
            .and_then(|p| p.as_table_mut())
            .and_then(|p| p.get_mut("soapysdr"))
        {
            soapy.insert("rx_freq".into(), TomlValue::Float(433_500_000.0));
        }
        let out = render_preserving_comments(original, &table).unwrap();

        assert!(out.contains("# Station config — hand-tuned"), "header comment lost:\n{out}");
        assert!(out.contains("# rx_gain = 40"), "commented-out line lost:\n{out}");
        assert!(out.contains("# calibrated 2026-11"), "trailing comment lost:\n{out}");
        assert!(out.contains("433500000"), "edited value not applied:\n{out}");
        assert!(!out.contains("433025000"), "old value still present:\n{out}");
        // tx_freq was not touched → its original spelling survives verbatim.
        assert!(out.contains("tx_freq = 438025000.0"), "untouched value reformatted:\n{out}");
    }

    #[test]
    fn comment_preserving_write_adds_and_removes_keys() {
        let original = r#"stack_mode = "Bs"

[brew]
# backhaul to the core
host = "core.example"
port = 9000
"#;
        let mut table: toml::Table = toml::from_str(original).unwrap();
        // Add a new top-level key and drop the whole [brew] section.
        table.insert("config_version".into(), TomlValue::String("0.6".into()));
        table.remove("brew");
        let out = render_preserving_comments(original, &table).unwrap();

        assert!(out.contains(r#"config_version = "0.6""#), "new key not added:\n{out}");
        assert!(!out.contains("[brew]"), "removed section still present:\n{out}");
        assert!(!out.contains("backhaul to the core"), "removed section comment lingered:\n{out}");
        assert!(out.contains(r#"stack_mode = "Bs""#), "kept key lost:\n{out}");
    }

    #[test]
    fn comment_preserving_write_is_noop_when_nothing_changed() {
        let original = r#"stack_mode = "Bs"  # trailing
[cell_info]
main_carrier = 1_521   # underscore style kept
"#;
        let table: toml::Table = toml::from_str(original).unwrap();
        let out = render_preserving_comments(original, &table).unwrap();
        // Identical desired config → byte-for-byte identical output (formatting fully preserved).
        assert_eq!(out, original, "re-render changed an unmodified file");
    }

    fn minimal_toml() -> String {
        r#"
config_version = "0.6"
stack_mode = "Bs"

[phy_io]
backend = "SoapySdr"

[phy_io.soapysdr]
tx_freq = 438025000.0
rx_freq = 433025000.0

[net_info]
mcc = 204
mnc = 1337

[cell_info]
freq_band = 4
main_carrier = 1521
duplex_spacing = 4
freq_offset = 0
reverse_operation = false
location_area = 2
colour_code = 1
system_wide_services = true
late_entry_supported = true
voice_service = true

[brew]
host = "core.example"
port = 3003
tls = true
username = 12345
password = "secret"
"#
        .to_string()
    }

    #[test]
    fn seed_split_cell_and_brew() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        let cells = list_cell_profiles(cfg.to_str().unwrap()).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "Default");
        let brews = list_brew_profiles(cfg.to_str().unwrap()).unwrap();
        assert_eq!(brews.len(), 1);
        let active = read_active(cfg.to_str().unwrap());
        assert_eq!(active.cell, "Default");
        assert!(active.brew.is_some());
    }

    #[test]
    fn brew_profile_and_visual_edit_keep_password_only_for_the_same_destination() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, minimal_toml()).unwrap();
        ensure_seeded(path).unwrap();
        let name = read_active(path).brew.unwrap();
        let profile = get_brew_profile(path, &name, true).unwrap();
        assert_eq!(profile["password"], MASKED_PASSWORD);
        let visual = |brew: &JsonValue| serde_json::json!({"brew": brew});
        put_brew_profile(path, &name, &profile).unwrap();
        write_visual_config(path, &visual(&profile)).unwrap();
        let original = fs::read_to_string(&cfg).unwrap();
        assert_eq!(get_brew_profile_raw(path, &name).unwrap()["password"], "secret");
        assert_eq!(toml::from_str::<toml::Table>(&original).unwrap()["brew"]["password"].as_str(), Some("secret"));
        for (key, value) in [
            ("host", serde_json::json!("other.example")),
            ("port", serde_json::json!(8443)),
            ("tls", serde_json::json!(false)),
            ("username", serde_json::json!(12346)),
        ] {
            let mut changed = profile.clone();
            changed[key] = value;
            for password in [MASKED_PASSWORD, ""] {
                changed["password"] = serde_json::json!(password);
                assert!(put_brew_profile(path, &name, &changed).is_err(), "{key}");
                assert!(write_visual_config(path, &visual(&changed)).is_err(), "{key}");
            }
        }
        assert_eq!(get_brew_profile(path, &name, true).unwrap(), profile);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), original);
        let mut changed = profile;
        changed["host"] = serde_json::json!("other.example");
        changed["password"] = serde_json::json!("new-secret");
        put_brew_profile(path, &name, &changed).unwrap();
        write_visual_config(path, &visual(&changed)).unwrap();
        assert_eq!(get_brew_profile_raw(path, &name).unwrap()["password"], "new-secret");
        let live: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(live["brew"]["password"].as_str(), Some("new-secret"));
    }

    #[test]
    fn apply_offline_removes_brew() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        apply_profiles(cfg.to_str().unwrap(), "Default", None).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(!txt.contains("[brew]"), "brew section should be gone: {txt}");
        assert!(txt.contains("main_carrier"));
        let active = read_active(cfg.to_str().unwrap());
        assert!(active.brew.is_none());
    }

    /// `minimal_toml` with its Brew link moved into `[networks.home]`, plus `extra` networks.
    fn networks_toml(extra: &str) -> String {
        let base = minimal_toml().replace("[brew]\n", "[networks.home.brew]\n");
        format!("network = \"home\"\n{base}{extra}")
    }

    /// A `[networks]` holding only the primary network (left after Multi Network) does not block
    /// a Brew profile: it goes back to `[brew]` and the profile is applied.
    #[test]
    fn apply_brew_profile_with_only_the_primary_network() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        let brew = list_brew_profiles(cfg.to_str().unwrap()).unwrap()[0].name.clone();
        fs::write(&cfg, networks_toml("")).unwrap();
        tetra_config::bluestation::parsing::from_toml_str(&networks_toml("")).unwrap();
        apply_profiles(cfg.to_str().unwrap(), "Default", Some(&brew)).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(!txt.contains("[networks") && !txt.contains("network ="), "{txt}");
        let parsed = tetra_config::bluestation::parsing::from_toml_str(&txt).unwrap();
        assert_eq!(parsed.brew.as_ref().unwrap().host, "core.example");
        assert_eq!(read_active(cfg.to_str().unwrap()).brew, Some(brew));
        assert!(!networks_managed_at(cfg.to_str().unwrap()));
    }

    /// With several networks (Multi Network) the core links stay in `[networks]`: the Brew
    /// profile is left out, the Cell profile is still applied, and the Brew form is ignored.
    #[test]
    fn apply_cell_profile_with_networks_keeps_the_core_links() {
        let extra = "\n[networks.tp]\nmcc = 901\nmnc = 1638\nvia = \"home\"\n\n[[cells]]\nid = 1\nnetwork = \"tp\"\n\n[cells.cell_info]\nmain_carrier = 1525\n\n[cells.soapysdr]\ntx_freq = 438125000.0\nrx_freq = 433125000.0\ndevice = \"driver=other\"\n";
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        let brew = list_brew_profiles(cfg.to_str().unwrap()).unwrap()[0].name.clone();
        let mut cell = get_cell_profile(cfg.to_str().unwrap(), "Default").unwrap();
        cell["cell_info"]["location_area"] = serde_json::json!(7);
        cell["phy_io"]["soapysdr"]["device"] = serde_json::json!("driver=sx");
        let before = read_active(cfg.to_str().unwrap()).brew;
        let extra_cfg = networks_toml(extra).replacen("rx_freq = 433025000.0\n", "rx_freq = 433025000.0\ndevice = \"driver=sx\"\n", 1);
        fs::write(&cfg, &extra_cfg).unwrap();
        tetra_config::bluestation::parsing::from_toml_str(&extra_cfg).unwrap();
        // The profile is edited on its sheet, which the dashboard opens with the profile as the
        // config has it now, so Apply takes it as edited (a config changed after that would
        // win: `sync_active_with_live`).
        sync_active_with_live(cfg.to_str().unwrap()).unwrap();
        put_cell_profile(cfg.to_str().unwrap(), "Default", &cell).unwrap();
        assert!(networks_managed_at(cfg.to_str().unwrap()));

        apply_profiles(cfg.to_str().unwrap(), "Default", Some(&brew)).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        let parsed = tetra_config::bluestation::parsing::from_toml_str(&txt).unwrap();
        assert!(parsed.networks_explicit && !txt.contains("\n[brew]"), "{txt}");
        assert_eq!(parsed.network("home").unwrap().brew.as_ref().unwrap().host, "core.example");
        assert_eq!(parsed.cell.location_area, 7, "the Cell profile is applied");
        assert_eq!(read_active(cfg.to_str().unwrap()).brew, before, "Brew selection unchanged");

        // Saving the form (hangtime etc.) works too and does not write a root [brew].
        let mut visual = visual_config_from_toml(cfg.to_str().unwrap()).unwrap();
        assert_eq!(visual["networks_managed"], serde_json::json!(true));
        visual["brew"] = serde_json::json!({"enabled": true, "host": "other.example", "port": 1, "tls": false, "username": 1, "password": "x"});
        visual["cell_info"]["location_area"] = serde_json::json!(9);
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        let parsed = tetra_config::bluestation::parsing::from_toml_str(&txt).unwrap();
        assert!(parsed.networks_explicit && !txt.contains("other.example"), "{txt}");
        assert_eq!(parsed.cell.location_area, 9);
    }

    #[test]
    fn write_visual_clears_omitted_tx_gains() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let mut toml = minimal_toml();
        toml = toml.replace(
            "rx_freq = 433025000.0\n",
            "rx_freq = 433025000.0\ntx_gain_pad = 24.0\ntx_gain_dac = 24.0\n",
        );
        fs::write(&cfg, &toml).unwrap();
        let visual = serde_json::json!({
            "phy_io": {
                "backend": "SoapySdr",
                "soapysdr": {
                    "tx_freq": 438_025_000.0,
                    "rx_freq": 433_025_000.0,
                    "ppm_err": 0,
                    "device": "driver=sx"
                }
            },
            "net_info": { "mcc": 204, "mnc": 1337 },
            "cell_info": {
                "freq_band": 4,
                "main_carrier": 1521,
                "duplex_spacing": 4,
                "freq_offset": 0,
                "reverse_operation": false,
                "colour_code": 1,
                "location_area": 2,
                "system_wide_services": true,
                "late_entry_supported": true,
                "voice_service": true,
                "local_ssi_ranges": [[0, 90]]
            }
        });
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(
            !txt.contains("tx_gain_pad") && !txt.contains("tx_gain_dac"),
            "cleared gains must leave TOML: {txt}"
        );
        assert!(txt.contains("driver=sx"));
    }

    #[test]
    fn apply_profile_clears_omitted_tx_gains() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let mut toml = minimal_toml();
        toml = toml.replace(
            "rx_freq = 433025000.0\n",
            "rx_freq = 433025000.0\ntx_gain_pad = 24.0\n",
        );
        fs::write(&cfg, &toml).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        // Default seed comes from live TOML (with pad). Re-save Cell without gains.
        let mut cell = get_cell_profile(cfg.to_str().unwrap(), "Default").unwrap();
        if let Some(soapy) = cell
            .pointer_mut("/phy_io/soapysdr")
            .and_then(|v| v.as_object_mut())
        {
            soapy.remove("tx_gain_pad");
            soapy.remove("tx_gain_dac");
        }
        put_cell_profile(cfg.to_str().unwrap(), "Default", &cell).unwrap();
        apply_profiles(cfg.to_str().unwrap(), "Default", None).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(
            !txt.contains("tx_gain_pad"),
            "apply must drop omitted pad: {txt}"
        );
    }

    #[test]
    fn write_visual_writes_the_live_change_settings_only_when_not_default() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        let mut visual = serde_json::json!({
            "net_info": { "mcc": 204, "mnc": 1337 },
            "brew": { "enabled": true, "host": "core.example", "port": 3003, "tls": true, "username": 12345, "password": "••••••••",
                      "reconnect_delay_secs": 15, "live_wait_secs": 60, "live_apply_immediately": false }
        });
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(!txt.contains("live_wait_secs") && !txt.contains("live_apply_immediately"), "{txt}");
        visual["brew"]["live_wait_secs"] = serde_json::json!(120);
        visual["brew"]["live_apply_immediately"] = serde_json::json!(true);
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(txt.contains("live_wait_secs = 120") && txt.contains("live_apply_immediately = true"), "{txt}");
        let parsed = tetra_config::bluestation::parsing::from_file(cfg.to_str().unwrap()).unwrap();
        let brew = parsed.brew.unwrap();
        assert_eq!((brew.live_wait_secs, brew.live_apply_immediately), (120, true));
    }

    #[test]
    fn write_visual_keeps_the_reregistration_set_on_the_infrastructure_page() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml().replace("password = \"secret\"\n", "password = \"secret\"\nreregister_minutes = 30\n")).unwrap();
        let visual = serde_json::json!({
            "net_info": { "mcc": 204, "mnc": 1337 },
            "brew": { "enabled": true, "host": "core.example", "port": 3003, "tls": true, "username": 12345, "password": "••••••••", "reconnect_delay_secs": 15 }
        });
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(txt.contains("reregister_minutes = 30"), "{txt}");

        // Set in this form too (Brew, Advanced): a value, and 0 = off.
        let mut set = visual.clone();
        set["brew"]["reregister_minutes"] = serde_json::json!(45);
        write_visual_config(cfg.to_str().unwrap(), &set).unwrap();
        assert!(fs::read_to_string(&cfg).unwrap().contains("reregister_minutes = 45"));
        let v = visual_config_from_toml(cfg.to_str().unwrap()).unwrap();
        assert_eq!(v["brew"]["reregister_minutes"], 45, "shown in the form");
        set["brew"]["reregister_minutes"] = serde_json::json!(0);
        write_visual_config(cfg.to_str().unwrap(), &set).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(!txt.contains("reregister_minutes"), "{txt}");
    }

    #[test]
    fn write_visual_sets_and_clears_rxlev_access_min_and_migration() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, minimal_toml()).unwrap();
        let visual = |cell_extra: serde_json::Value| {
            let mut cell = serde_json::json!({
                "freq_band": 4,
                "main_carrier": 1521,
                "duplex_spacing": 4,
                "freq_offset": 0,
                "reverse_operation": false,
                "colour_code": 1,
                "location_area": 2,
                "system_wide_services": true,
                "late_entry_supported": true,
                "voice_service": true
            });
            for (k, v) in cell_extra.as_object().unwrap() {
                cell[k] = v.clone();
            }
            serde_json::json!({
                "phy_io": {
                    "backend": "SoapySdr",
                    "soapysdr": { "tx_freq": 438_025_000.0, "rx_freq": 433_025_000.0, "ppm_err": 0 }
                },
                "net_info": { "mcc": 204, "mnc": 1337 },
                "cell_info": cell
            })
        };
        write_visual_config(cfg.to_str().unwrap(), &visual(serde_json::json!({ "rxlev_access_min_dbm": -100, "migration": true }))).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(txt.contains("rxlev_access_min_dbm = -100"), "rxlev must be written: {txt}");
        assert!(txt.contains("migration = true"), "migration must be written: {txt}");

        // Default selected (key omitted) and migration unticked: back to -110 / off.
        write_visual_config(cfg.to_str().unwrap(), &visual(serde_json::json!({ "migration": false }))).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(!txt.contains("rxlev_access_min_dbm"), "omitted rxlev must be pruned: {txt}");
        assert!(txt.contains("migration = false"), "migration off must be written: {txt}");
    }

    #[test]
    fn write_visual_clears_omitted_timers_keeps_explicit_zero() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let mut toml = minimal_toml();
        toml = toml.replace(
            "voice_service = true\n",
            "voice_service = true\nhangtime_secs = 2\ncall_timeout_secs = 90\nul_inactivity_secs = 3\nperiodic_registration_secs = 1800\n",
        );
        fs::write(&cfg, &toml).unwrap();
        let visual = serde_json::json!({
            "phy_io": {
                "backend": "SoapySdr",
                "soapysdr": {
                    "tx_freq": 438_025_000.0,
                    "rx_freq": 433_025_000.0,
                    "ppm_err": 0
                }
            },
            "net_info": { "mcc": 204, "mnc": 1337 },
            "cell_info": {
                "freq_band": 4,
                "main_carrier": 1521,
                "duplex_spacing": 4,
                "freq_offset": 0,
                "reverse_operation": false,
                "colour_code": 1,
                "location_area": 2,
                "system_wide_services": true,
                "late_entry_supported": true,
                "voice_service": true,
                "local_ssi_ranges": [[0, 90]],
                // hangtime / ul / t351 omitted → prune to engine defaults
                "call_timeout_secs": 0 // explicit 0 = unlimited
            }
        });
        write_visual_config(cfg.to_str().unwrap(), &visual).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(
            !txt.contains("hangtime_secs"),
            "omitted hangtime must be pruned: {txt}"
        );
        assert!(
            !txt.contains("ul_inactivity_secs"),
            "omitted ul inactivity must be pruned: {txt}"
        );
        assert!(
            !txt.contains("periodic_registration_secs"),
            "omitted T351 must be pruned: {txt}"
        );
        assert!(
            txt.contains("call_timeout_secs = 0"),
            "explicit 0 call timeout must remain: {txt}"
        );
    }

    #[test]
    fn apply_profile_clears_omitted_timers() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let mut toml = minimal_toml();
        toml = toml.replace(
            "voice_service = true\n",
            "voice_service = true\nhangtime_secs = 2\nul_inactivity_secs = 8\n",
        );
        fs::write(&cfg, &toml).unwrap();
        ensure_seeded(cfg.to_str().unwrap()).unwrap();
        let mut cell = get_cell_profile(cfg.to_str().unwrap(), "Default").unwrap();
        if let Some(ci) = cell.get_mut("cell_info").and_then(|v| v.as_object_mut()) {
            ci.remove("hangtime_secs");
            ci.remove("ul_inactivity_secs");
            ci.remove("call_timeout_secs");
            ci.remove("periodic_registration_secs");
        }
        put_cell_profile(cfg.to_str().unwrap(), "Default", &cell).unwrap();
        apply_profiles(cfg.to_str().unwrap(), "Default", None).unwrap();
        let txt = fs::read_to_string(&cfg).unwrap();
        assert!(
            !txt.contains("hangtime_secs") && !txt.contains("ul_inactivity_secs"),
            "apply must drop omitted timers so engine defaults apply: {txt}"
        );
    }

    #[test]
    fn auto_helper_band4() {
        let (carrier, rx) = auto_main_carrier_rx(438_025_000.0, 5_000_000.0, 0.0, 4, false).unwrap();
        assert_eq!(carrier, 1521);
        assert_eq!(rx, 433_025_000.0);
    }

    /// The installer's first-boot config (`contrib/install/install-bost.sh`).
    const FIRST_BOOT_TOML: &str = r#"
config_version = "0.6"
stack_mode = "Bs"
service_name = "bluestation-bs"

[phy_io]
backend = "None"

[phy_io.soapysdr]
tx_freq = 438025000.0
rx_freq = 433025000.0

[net_info]
mcc = 204
mnc = 1337

[cell_info]
freq_band = 4
main_carrier = 1521
duplex_spacing = 4
freq_offset = 0
reverse_operation = false
location_area = 2
colour_code = 1
local_ssi_ranges = [[0, 90]]
system_wide_services = true
voice_service = true
"#;

    /// The station after Setup: real RF, network code and a Brew link.
    fn set_up_toml() -> String {
        minimal_toml()
            .replace("mcc = 204", "mcc = 901")
            .replace("mnc = 1337", "mnc = 9999")
            .replace("main_carrier = 1521", "main_carrier = 1569")
            .replace("tx_freq = 438025000.0", "tx_freq = 439225000.0")
            .replace("rx_freq = 433025000.0", "rx_freq = 434225000.0")
    }

    /// Wait so the next write gets a later modification time than the previous one.
    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(30));
    }

    /// Seeded on the first-boot config, then set up: "Apply & Restart" with the (stale) Default
    /// profile kept putting backend None, 204/1337 and carrier 1521 back (Isaac, 2026-12-12/14).
    #[test]
    fn apply_after_setup_keeps_the_live_values() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, FIRST_BOOT_TOML).unwrap();
        ensure_seeded(path).unwrap();
        tick();
        validate_and_write_toml(path, &set_up_toml()).unwrap();

        apply_profiles(path, "Default", None).unwrap();
        let t: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(t["phy_io"]["backend"].as_str(), Some("SoapySdr"));
        assert_eq!(t["net_info"]["mcc"].as_integer(), Some(901));
        assert_eq!(t["net_info"]["mnc"].as_integer(), Some(9999));
        assert_eq!(t["cell_info"]["main_carrier"].as_integer(), Some(1569));
    }

    /// What the dashboard shows after Setup: the active Brew is the live link, not Offline, so
    /// "Apply & Restart" with the shown selection keeps it.
    #[test]
    fn sync_after_setup_selects_the_live_brew() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, FIRST_BOOT_TOML).unwrap();
        ensure_seeded(path).unwrap();
        assert!(read_active(path).brew.is_none());
        tick();
        validate_and_write_toml(path, &set_up_toml()).unwrap();

        assert!(sync_active_with_live(path).unwrap());
        let active = read_active(path);
        assert_eq!(active.brew.as_deref(), Some("Brew core.example"));
        let cell = get_cell_profile(path, "Default").unwrap();
        assert_eq!(cell["phy_io"]["backend"].as_str(), Some("SoapySdr"));
        // Nothing new since: a second sync changes nothing.
        assert!(!sync_active_with_live(path).unwrap());

        apply_profiles(path, &active.cell, active.brew.as_deref()).unwrap();
        let t: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(t["brew"]["host"].as_str(), Some("core.example"));
        assert_eq!(t["brew"]["password"].as_str(), Some("secret"));
        assert_eq!(t["cell_info"]["main_carrier"].as_integer(), Some(1569));
    }

    /// A profile edited on its sheet after the last config write is still what Apply applies.
    #[test]
    fn apply_uses_a_profile_edited_after_the_config() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, set_up_toml()).unwrap();
        ensure_seeded(path).unwrap();
        tick();
        let mut cell = get_cell_profile(path, "Default").unwrap();
        cell["cell_info"]["main_carrier"] = JsonValue::from(1570);
        cell["phy_io"]["soapysdr"]["tx_freq"] = JsonValue::from(439_250_000.0);
        cell["phy_io"]["soapysdr"]["rx_freq"] = JsonValue::from(434_250_000.0);
        put_cell_profile(path, "Default", &cell).unwrap();

        apply_profiles(path, "Default", read_active(path).brew.as_deref()).unwrap();
        let t: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(t["cell_info"]["main_carrier"].as_integer(), Some(1570));
    }

    /// Switching to another profile first keeps the active one as it was live.
    #[test]
    fn switching_profiles_keeps_the_live_values_in_the_old_one() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, FIRST_BOOT_TOML).unwrap();
        ensure_seeded(path).unwrap();
        duplicate_cell_profile(path, "Default", "Other").unwrap();
        tick();
        validate_and_write_toml(path, &set_up_toml()).unwrap();

        apply_profiles(path, "Other", None).unwrap();
        let t: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(t["net_info"]["mcc"].as_integer(), Some(204));
        let old = get_cell_profile(path, "Default").unwrap();
        assert_eq!(old["net_info"]["mcc"].as_i64(), Some(901));
        assert_eq!(old["phy_io"]["backend"].as_str(), Some("SoapySdr"));
    }

    /// Sebastian 2026-12-15: the active profile followed the live config only when the config
    /// file was the newer file. A profile file written later (here: saved again unchanged) won,
    /// and "Apply & Restart" put its old values over the config. File times no longer count.
    #[test]
    fn apply_keeps_the_live_values_whatever_the_file_times_say() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, FIRST_BOOT_TOML).unwrap();
        ensure_seeded(path).unwrap();
        tick();
        validate_and_write_toml(path, &set_up_toml()).unwrap();
        tick();
        // The stale profile file becomes the newest file (a wrong clock after a boot does the same).
        let stale = fs::read_to_string(profile_file(&cell_dir(path), "Default")).unwrap();
        fs::write(profile_file(&cell_dir(path), "Default"), stale).unwrap();

        apply_profiles(path, "Default", read_active(path).brew.as_deref()).unwrap();
        let t: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(t["phy_io"]["backend"].as_str(), Some("SoapySdr"));
        assert_eq!(t["net_info"]["mcc"].as_integer(), Some(901));
        assert_eq!(t["cell_info"]["main_carrier"].as_integer(), Some(1569));
    }

    /// A raw edit after a sheet edit: the config file is the truth, the sheet edit is dropped.
    #[test]
    fn a_config_change_after_a_sheet_edit_wins() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, set_up_toml()).unwrap();
        ensure_seeded(path).unwrap();
        let mut cell = get_cell_profile(path, "Default").unwrap();
        cell["cell_info"]["location_area"] = JsonValue::from(7);
        put_cell_profile(path, "Default", &cell).unwrap();
        validate_and_write_toml(path, &set_up_toml().replace("location_area = 2", "location_area = 9")).unwrap();

        assert!(sync_active_with_live(path).unwrap());
        assert_eq!(get_cell_profile(path, "Default").unwrap()["cell_info"]["location_area"].as_i64(), Some(9));
        // A change outside the profile's sections leaves a sheet edit alone.
        let mut cell = get_cell_profile(path, "Default").unwrap();
        cell["cell_info"]["location_area"] = JsonValue::from(7);
        put_cell_profile(path, "Default", &cell).unwrap();
        let now = fs::read_to_string(&cfg).unwrap();
        fs::write(&cfg, format!("{now}\n[telegram]\nenabled = false\n")).unwrap();
        assert!(!sync_active_with_live(path).unwrap());
        assert_eq!(get_cell_profile(path, "Default").unwrap()["cell_info"]["location_area"].as_i64(), Some(7));
    }

    /// The Brew form replaced the whole `[brew]` section: what only the config file sets
    /// (`whitelisted_ssis`, `pbx_gateway_issis`, a key this form has never heard of) was deleted
    /// by a save in the form. Comments in the file survive an Apply as well.
    #[test]
    fn form_save_and_apply_keep_what_only_the_file_sets() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        let toml = set_up_toml().replace(
            "[brew]\n",
            "# our core link\n[brew]\nwhitelisted_ssis = [91, 92]\npbx_gateway_issis = [9000]\nbackhaul_hysteresis_secs = 20\n",
        );
        fs::write(&cfg, &toml).unwrap();
        ensure_seeded(path).unwrap();

        let mut form = visual_config_from_toml(path).unwrap();
        // What the browser sends: only the fields the Brew form has.
        form["brew"] = serde_json::json!({"enabled": true, "host": "core.example", "port": 3003, "tls": true, "username": 12345,
            "password": MASKED_PASSWORD, "reconnect_delay_secs": 20, "feature_sds_enabled": true, "feature_rssi_export": false,
            "feature_lip_forward": false, "reregister_minutes": 0, "live_wait_secs": 60, "live_apply_immediately": false});
        form["cell_info"]["location_area"] = JsonValue::from(5);
        write_visual_config(path, &form).unwrap();
        let text = fs::read_to_string(&cfg).unwrap();
        let t: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(t["brew"]["reconnect_delay_secs"].as_integer(), Some(20));
        assert_eq!(t["brew"]["whitelisted_ssis"].as_array().map(|a| a.len()), Some(2));
        assert_eq!(t["brew"]["pbx_gateway_issis"].as_array().map(|a| a.len()), Some(1));
        assert_eq!(t["brew"]["backhaul_hysteresis_secs"].as_integer(), Some(20));
        assert_eq!(t["brew"]["password"].as_str(), Some("secret"), "the masked password is not written");

        let active = read_active(path);
        apply_profiles(path, &active.cell, active.brew.as_deref()).unwrap();
        let text = fs::read_to_string(&cfg).unwrap();
        let t: toml::Table = toml::from_str(&text).unwrap();
        assert!(text.contains("# our core link"), "comments survive Apply");
        assert_eq!(t["brew"]["whitelisted_ssis"].as_array().map(|a| a.len()), Some(2));
        assert_eq!(t["cell_info"]["location_area"].as_integer(), Some(5));
    }

    /// A save carries the fingerprint of the file it was made against: after a change elsewhere
    /// it is refused, a client that sends none (an older page) is not checked.
    #[test]
    fn a_save_against_an_older_file_is_refused() {
        let dir = tempfile_dir();
        let cfg = dir.join("config.toml");
        let path = cfg.to_str().unwrap();
        fs::write(&cfg, set_up_toml()).unwrap();
        let form = visual_config_from_toml(path).unwrap();
        let rev = form["rev"].as_str().unwrap().to_string();
        assert_eq!(rev, config_rev(path));
        assert!(check_config_rev(path, Some(&rev)).is_ok());

        fs::write(&cfg, set_up_toml().replace("location_area = 2", "location_area = 9")).unwrap();
        assert_eq!(check_config_rev(path, Some(&rev)), Err(CONFIG_CHANGED_ELSEWHERE.to_string()));
        assert!(check_config_rev(path, None).is_ok());
        assert!(check_config_rev(path, Some(&config_rev(path))).is_ok());
    }

    fn tempfile_dir() -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("fs-profiles-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }
}
