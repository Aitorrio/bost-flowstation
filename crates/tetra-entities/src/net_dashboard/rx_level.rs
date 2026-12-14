//! Dashboard glue for the RX alignment (receive levels in dBm from a measuring table per cell,
//! `tetra_core::rx_level`): the tables are kept in `<config>.rx-levels.json` next to the config
//! file, and the RF page reads and changes them through `/api/rf/rx-level`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::{Value, json};
use tetra_core::rx_level::{self, CellTables, Point, Table};

static PATH: Mutex<Option<String>> = Mutex::new(None);

fn path_for(config_path: &str) -> String {
    format!("{config_path}.rx-levels.json")
}

/// Loads the tables at start. A missing file is an empty set; a broken one is kept on disk under
/// another name and reported, never overwritten silently.
pub fn load(config_path: &str) {
    let path = path_for(config_path);
    *PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    if let Some(all) = read_or_set_aside(&path) {
        rx_level::set_all(all);
    }
}

fn read_or_set_aside(path: &str) -> Option<BTreeMap<u8, CellTables>> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<BTreeMap<u8, CellTables>>(&text) {
        Ok(all) => Some(all),
        Err(e) => {
            let keep = format!("{path}.unreadable");
            let _ = std::fs::rename(path, &keep);
            tracing::warn!("RX alignment: {path} could not be read ({e}); kept as {keep}, starting without tables");
            None
        }
    }
}

fn save(all: &BTreeMap<u8, CellTables>) -> Result<(), String> {
    let Some(path) = PATH.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return Err("no config file".to_string());
    };
    let text = serde_json::to_string_pretty(all).map_err(|e| e.to_string())?;
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("{path}: {e}"))
}

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
}

fn round1(v: f32) -> f64 {
    (v as f64 * 10.0).round() / 10.0
}

fn table_json(t: &Table, rx_ref: Option<u32>) -> Value {
    json!({
        "name": t.name,
        "created": t.created,
        "kind": t.kind,
        "rx_desc": t.rx_desc,
        "fits": rx_ref == Some(t.rx_ref),
        "problem": t.problem(),
        "coarse": t.coarse(),
        "range": t.range_dbm().map(|(lo, hi)| json!([round1(lo), round1(hi)])),
        "points": t.points.iter().map(|p| json!({
            "dbm": round1(p.dbm), "dbfs": round1(p.dbfs), "spread": round1(p.spread_db), "at": p.at,
        })).collect::<Vec<_>>(),
    })
}

fn cell_json(cell: u8, c: &CellTables) -> Value {
    let rx_ref = tetra_core::rx_level::rx_ref(cell);
    let live = rx_level::live(cell);
    let active = rx_ref.and_then(|r| c.active(r));
    json!({
        "cell": cell,
        "rx_desc": rx_level::rx_desc(cell),
        "live": live.map(|l| json!({
            "dbfs": round1(l.dbfs),
            "spread": round1(l.spread_db),
            "slots": l.slots,
            "dbm": rx_ref.and_then(|r| c.level(r, l.dbfs)).map(|v| json!({"dbm": round1(v.dbm), "continued": v.continued})),
        })),
        "offset_db": round1(c.offset_db),
        "method": c.method,
        "selected": c.selected,
        "active": active,
        "tables": c.tables.iter().map(|t| table_json(t, rx_ref)).collect::<Vec<_>>(),
    })
}

/// `GET /api/rf/rx-level`: every cell with an SDR, its live level and its tables.
pub fn state_json() -> Value {
    let all = rx_level::all();
    let cells: Vec<Value> = crate::rf_status::get_all()
        .into_iter()
        .map(|(id, _)| cell_json(id.0, &all.get(&id.0).cloned().unwrap_or_default()))
        .collect();
    json!({ "s9_dbm": rx_level::S9_DBM, "s_unit_db": rx_level::S_UNIT_DB, "cells": cells })
}

fn f32_of(v: &Value, key: &str) -> Option<f32> {
    match v.get(key)? {
        Value::Number(n) => n.as_f64().map(|x| x as f32),
        // Decimal comma from the form.
        Value::String(s) => s.trim().replace(',', ".").parse::<f32>().ok(),
        _ => None,
    }
}

fn table_index(c: &CellTables, v: &Value) -> Result<usize, String> {
    let i = v.get("table").and_then(Value::as_u64).ok_or("table missing")? as usize;
    if i < c.tables.len() { Ok(i) } else { Err("no such table".to_string()) }
}

fn name_of(v: &Value) -> Option<String> {
    let n: String = v.get("name")?.as_str()?.trim().chars().filter(|c| !c.is_control()).take(80).collect();
    (!n.is_empty()).then_some(n)
}

/// `POST /api/rf/rx-level`: `{op, cell, …}`. Every change is saved at once.
///
/// - `new` (`name`): an empty table for the current receive settings, picked.
/// - `take` (`table`, `dbm`): the pair (`dbm`, the live level) into the table.
/// - `delete_point` (`table`, `dbm`), `clear` (`table`), `delete_table` (`table`),
///   `rename` (`table`, `name`), `select` (`table`).
/// - `offset` (`offset_db`): the correction for what sits in front of the SDR.
/// - `import` (`csv`, `name`): a table from a file, bound to the current receive settings.
/// - `export` (`table`, `station`): answers `{csv, filename}`, changes nothing.
pub fn change(body: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad JSON: {e}"))?;
    let cell = v.get("cell").and_then(Value::as_u64).filter(|c| *c <= u8::MAX as u64).ok_or("cell missing")? as u8;
    let op = v.get("op").and_then(Value::as_str).unwrap_or("");
    if op == "export" {
        let c = rx_level::cell(cell);
        let t = &c.tables[table_index(&c, &v)?];
        // The page says which station it is looking at (its address).
        let station: String = v.get("station").and_then(Value::as_str).unwrap_or("").chars().filter(|c| !c.is_control()).take(80).collect();
        let safe: String = t.name.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '_' }).take(40).collect();
        return Ok(json!({ "csv": rx_level::to_csv(t, cell, &station), "filename": format!("rx-alignment-cell{cell}-{safe}.csv") }));
    }
    // A table belongs to the receive settings it was measured at: without them nothing can be
    // measured or bound.
    let rx_ref = tetra_core::rx_level::rx_ref(cell);
    let rx_desc = rx_level::rx_desc(cell);
    let live = rx_level::live(cell);
    let (result, all) = rx_level::update(cell, |c| -> Result<(), String> {
        match op {
            "new" | "import" => {
                let rx_ref = rx_ref.ok_or("the cell's receiver is not running")?;
                if c.tables.len() >= rx_level::MAX_TABLES {
                    return Err("too many tables".to_string());
                }
                let mut t = if op == "import" {
                    rx_level::from_csv(v.get("csv").and_then(Value::as_str).unwrap_or("")).map_err(|e| format!("file: {e}"))?
                } else {
                    Table { kind: "measured".to_string(), ..Default::default() }
                };
                if let Some(n) = name_of(&v) {
                    t.name = n;
                }
                if t.name.is_empty() {
                    t.name = now();
                }
                t.created = now();
                t.rx_ref = rx_ref;
                t.rx_desc = rx_desc.clone();
                c.tables.push(t);
                c.selected = Some(c.tables.len() - 1);
            }
            "take" => {
                let i = table_index(c, &v)?;
                let dbm = f32_of(&v, "dbm").ok_or("level missing")?;
                let live = live.ok_or("no live level")?;
                let t = &mut c.tables[i];
                if rx_ref != Some(t.rx_ref) {
                    return Err("the table was measured at other receive settings".to_string());
                }
                t.put(Point { dbm, dbfs: live.dbfs, spread_db: live.spread_db, at: now() }).map_err(str::to_string)?;
            }
            "delete_point" => {
                let i = table_index(c, &v)?;
                let dbm = f32_of(&v, "dbm").ok_or("level missing")?;
                c.tables[i].points.retain(|p| (p.dbm - dbm).abs() >= 0.05);
            }
            "clear" => {
                let i = table_index(c, &v)?;
                c.tables[i].points.clear();
            }
            "delete_table" => {
                let i = table_index(c, &v)?;
                c.tables.remove(i);
                c.selected = match c.selected {
                    Some(s) if s == i => None,
                    Some(s) if s > i => Some(s - 1),
                    s => s,
                };
            }
            "rename" => {
                let i = table_index(c, &v)?;
                c.tables[i].name = name_of(&v).ok_or("name missing")?;
            }
            "select" => c.selected = Some(table_index(c, &v)?),
            "offset" => {
                let o = f32_of(&v, "offset_db").ok_or("value missing")?;
                if !(-60.0..=60.0).contains(&o) {
                    return Err("correction out of range (-60 to 60 dB)".to_string());
                }
                c.offset_db = (o * 10.0).round() / 10.0;
            }
            _ => return Err("unknown op".to_string()),
        }
        Ok(())
    });
    result?;
    save(&all)?;
    Ok(json!({ "ok": true, "state": state_json() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(cell: u8, name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("rxl-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("config.toml").to_string_lossy().to_string();
        let _ = std::fs::remove_file(path_for(&cfg));
        *PATH.lock().unwrap() = Some(path_for(&cfg));
        rx_level::update(cell, |c| *c = CellTables::default());
        cfg
    }

    /// The whole procedure on one cell: new table, take points at the live level, the level in
    /// dBm, the correction, a changed receive setting, and the file that survives a restart.
    /// One test: the tables and the path are process-wide.
    #[test]
    fn measuring_a_table_and_what_follows() {
        let cell = 77;
        let cfg = fresh(cell, "flow");
        // Without receive settings nothing can be bound.
        assert!(change(&json!({"op": "new", "cell": cell}).to_string()).is_err());
        tetra_core::rx_level::set_rx_ref(cell, 1001);
        rx_level::set_rx_desc(cell, "UL 432.975 MHz".to_string());
        change(&json!({"op": "new", "cell": cell, "name": "Pluto"}).to_string()).unwrap();
        // No live level yet.
        assert!(change(&json!({"op": "take", "cell": cell, "table": 0, "dbm": -90}).to_string()).is_err());
        for (dbm, dbfs) in [(-90.0f32, -82.0f32), (-80.0, -72.0)] {
            for _ in 0..80 {
                rx_level::note_slot(cell, dbfs);
            }
            // A decimal comma from the form is a number too.
            change(&json!({"op": "take", "cell": cell, "table": 0, "dbm": format!("{dbm}").replace('.', ",")}).to_string()).unwrap();
        }
        let s = state_json();
        let c = s["cells"].as_array().unwrap().iter().find(|c| c["cell"] == cell);
        // The cell is not an RF cell of this process, so the list does not carry it: read it directly.
        assert!(c.is_none());
        let c = cell_json(cell, &rx_level::cell(cell));
        assert_eq!((c["active"].as_u64(), c["tables"][0]["points"].as_array().unwrap().len()), (Some(0), 2));
        assert_eq!(c["tables"][0]["rx_desc"], "UL 432.975 MHz");
        assert_eq!(c["live"]["dbm"]["dbm"], -80.0);
        assert_eq!(rx_level::level(cell, -77.0).map(|l| l.dbm), Some(-85.0));
        // The correction for the path in front of the SDR.
        change(&json!({"op": "offset", "cell": cell, "offset_db": "2,5"}).to_string()).unwrap();
        assert_eq!(rx_level::level(cell, -77.0).map(|l| (l.dbm, l.at_antenna)), Some((-82.5, true)));
        assert!(change(&json!({"op": "offset", "cell": cell, "offset_db": 99}).to_string()).is_err());
        // Export, and the same file imported is a table of its own.
        let e = change(&json!({"op": "export", "cell": cell, "table": 0, "station": "OE1XYZ"}).to_string()).unwrap();
        assert_eq!(e["filename"], "rx-alignment-cell77-Pluto.csv");
        change(&json!({"op": "import", "cell": cell, "csv": e["csv"], "name": "Copy"}).to_string()).unwrap();
        let c = rx_level::cell(cell);
        assert_eq!((c.tables.len(), c.tables[1].kind.as_str(), c.tables[1].rx_ref, c.selected), (2, "imported", 1001, Some(1)));
        // The file holds it all.
        let text = std::fs::read_to_string(path_for(&cfg)).unwrap();
        let back: BTreeMap<u8, CellTables> = serde_json::from_str(&text).unwrap();
        assert_eq!(back[&cell], c);
        // Changed receive settings: the table stays, dBm is gone, and no point can be taken.
        tetra_core::rx_level::set_rx_ref(cell, 1002);
        assert_eq!(rx_level::level(cell, -77.0), None);
        assert!(change(&json!({"op": "take", "cell": cell, "table": 0, "dbm": -70}).to_string()).is_err());
        assert_eq!(cell_json(cell, &rx_level::cell(cell))["tables"][0]["fits"], false);
        // Back again: it applies again.
        tetra_core::rx_level::set_rx_ref(cell, 1001);
        change(&json!({"op": "delete_table", "cell": cell, "table": 1}).to_string()).unwrap();
        change(&json!({"op": "delete_point", "cell": cell, "table": 0, "dbm": -80}).to_string()).unwrap();
        assert_eq!(rx_level::level(cell, -77.0), None, "one point is no table");
        assert_eq!(cell_json(cell, &rx_level::cell(cell))["tables"][0]["problem"], "few_points");
    }

    #[test]
    fn a_broken_file_is_kept_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("rxl-broken-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("other.toml").to_string_lossy().to_string();
        std::fs::write(path_for(&cfg), "{ not json").unwrap();
        assert_eq!(read_or_set_aside(&path_for(&cfg)), None);
        assert!(!std::path::Path::new(&path_for(&cfg)).exists());
        assert_eq!(std::fs::read_to_string(format!("{}.unreadable", path_for(&cfg))).unwrap(), "{ not json");
        assert_eq!(read_or_set_aside(&path_for(&cfg)), None, "no file is no tables");
    }
}
