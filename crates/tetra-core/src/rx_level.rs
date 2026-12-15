//! Receive levels in dBm from a measuring table per cell (RX alignment).
//!
//! FlowStation measures every receive level in dBFS. How that relates to the level at the SDR's
//! input depends on the SDR, its receive gains and the frequency, and cannot be known: it has to
//! be measured. The operator feeds a signal of a known level into the SDR's receive input, and for
//! each level stores the pair (level in dBm, level measured in dBFS) in a table. This module holds
//! those tables, converts dBFS to dBm with them and gives the level a cell receives right now.
//!
//! Nothing here estimates: without a table of at least two points that was measured at the
//! current receive settings ([`rx_ref`]) there is no dBm value.
//!
//! **Where the arithmetic lives** (keep these in step when the method changes):
//! - dBFS to dBm: [`convert`] (linear between neighbouring points, the outermost straight line
//!   continued outside the measured range and marked as such).
//! - Correction for what sits in front of the SDR: [`CellTables::offset_db`], added in [`level`].
//! - S value: [`s_value`] (IARU Region 1 R.1 above 30 MHz: S9 = -93 dBm, 6 dB per S unit).
//! - The same three in the dashboard page: `rxlConvert`, `rxlS` in `net_dashboard/html.rs`.
//! - The same on the server: `rx_level.rs` in brew-server.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Most points of a table (1 dB steps over more than the range of any receiver).
pub const MAX_POINTS: usize = 400;
/// Most tables kept per cell.
pub const MAX_TABLES: usize = 32;
/// S9 above 30 MHz (IARU Region 1 Technical Recommendation R.1): 5 µV at 50 Ω.
pub const S9_DBM: f32 = -93.0;
/// One S unit.
pub const S_UNIT_DB: f32 = 6.0;
/// Uplink slots the live level is averaged over (about one second).
const LIVE_SLOTS: usize = 71;
/// A live level older than this is no longer shown.
const LIVE_MAX_AGE_MS: u128 = 3_000;
/// Neighbouring points further apart than this on average make a table "coarse".
const COARSE_STEP_DB: f32 = 1.5;

/// One measured pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Point {
    /// Level fed into the receive input, dBm (mean power in the channel).
    pub dbm: f32,
    /// What the cell measured then, dBFS.
    pub dbfs: f32,
    /// How much the measured level moved while it was taken, ± dB.
    #[serde(default)]
    pub spread_db: f32,
    /// When it was taken (local time, text).
    #[serde(default)]
    pub at: String,
}

/// One measuring table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Table {
    pub name: String,
    /// When it was created or imported (local time, text).
    #[serde(default)]
    pub created: String,
    /// The receive settings it applies to (see [`rx_ref`]).
    pub rx_ref: u32,
    /// The same in words, for the operator.
    #[serde(default)]
    pub rx_desc: String,
    /// `measured` on this device, `imported` from a file of this device, or `type`: a table of
    /// the device type that was not measured on this device.
    #[serde(default = "kind_measured")]
    pub kind: String,
    #[serde(default)]
    pub points: Vec<Point>,
}

fn kind_measured() -> String {
    "measured".to_string()
}

fn method_linear() -> String {
    "linear".to_string()
}

/// The tables of one cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellTables {
    #[serde(default)]
    pub tables: Vec<Table>,
    /// The table the operator picked. It is used while it fits the receive settings.
    #[serde(default)]
    pub selected: Option<usize>,
    /// Loss of everything between the reference point the operator wants (for example the
    /// antenna socket) and the SDR's input, dB; negative for a net gain. 0: the level is the one
    /// at the SDR's input.
    #[serde(default)]
    pub offset_db: f32,
    /// How levels between the points are computed. Only `linear` so far.
    #[serde(default = "method_linear")]
    pub method: String,
}

impl Default for CellTables {
    fn default() -> Self {
        Self { tables: Vec::new(), selected: None, offset_db: 0.0, method: method_linear() }
    }
}

impl Table {
    /// The points as (dBFS, dBm), lowest dBFS first.
    pub fn pairs(&self) -> Vec<(f32, f32)> {
        let mut v: Vec<(f32, f32)> = self.points.iter().map(|p| (p.dbfs, p.dbm)).collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v
    }

    /// Why the table cannot be used (`None`: it can).
    pub fn problem(&self) -> Option<&'static str> {
        if self.points.len() < 2 {
            return Some("few_points");
        }
        if self.points.iter().any(|p| !p.dbm.is_finite() || !p.dbfs.is_finite()) {
            return Some("not_a_number");
        }
        // A higher level must measure higher: anything else is a wrong entry, not a curve.
        if self.pairs().windows(2).any(|w| w[1].0 <= w[0].0 || w[1].1 <= w[0].1) {
            return Some("not_rising");
        }
        None
    }

    /// The measured range in dBm.
    pub fn range_dbm(&self) -> Option<(f32, f32)> {
        let lo = self.points.iter().map(|p| p.dbm).fold(f32::INFINITY, f32::min);
        let hi = self.points.iter().map(|p| p.dbm).fold(f32::NEG_INFINITY, f32::max);
        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
    }

    /// Points further apart than 1 dB on average: the table says less between them.
    pub fn coarse(&self) -> bool {
        match self.range_dbm() {
            Some((lo, hi)) if self.points.len() >= 2 => (hi - lo) / (self.points.len() - 1) as f32 > COARSE_STEP_DB,
            _ => false,
        }
    }

    /// Stores a pair. A pair at the same level (to 0.05 dB) replaces the old one.
    pub fn put(&mut self, p: Point) -> Result<(), &'static str> {
        if !p.dbm.is_finite() || !p.dbfs.is_finite() || !(-200.0..=30.0).contains(&p.dbm) || !(-200.0..=10.0).contains(&p.dbfs) {
            return Err("not_a_number");
        }
        if let Some(old) = self.points.iter_mut().find(|o| (o.dbm - p.dbm).abs() < 0.05) {
            *old = p;
        } else {
            if self.points.len() >= MAX_POINTS {
                return Err("too_many_points");
            }
            self.points.push(p);
        }
        self.points.sort_by(|a, b| a.dbm.total_cmp(&b.dbm));
        Ok(())
    }
}

/// A converted level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Converted {
    pub dbm: f32,
    /// Outside the measured range: the outermost straight line was continued.
    pub continued: bool,
}

/// dBFS to dBm with the pairs of a table (`pairs`: (dBFS, dBm), lowest dBFS first, both rising).
/// Between two points the straight line through them; below the lowest and above the highest
/// point the line through the two outermost points, marked `continued`.
pub fn convert(pairs: &[(f32, f32)], dbfs: f32) -> Option<Converted> {
    if pairs.len() < 2 || !dbfs.is_finite() {
        return None;
    }
    let line = |a: (f32, f32), b: (f32, f32)| a.1 + (dbfs - a.0) * (b.1 - a.1) / (b.0 - a.0);
    let last = pairs.len() - 1;
    if dbfs < pairs[0].0 {
        return Some(Converted { dbm: line(pairs[0], pairs[1]), continued: true });
    }
    if dbfs > pairs[last].0 {
        return Some(Converted { dbm: line(pairs[last - 1], pairs[last]), continued: true });
    }
    let i = pairs.windows(2).position(|w| dbfs <= w[1].0).unwrap_or(last - 1);
    Some(Converted { dbm: line(pairs[i], pairs[i + 1]), continued: false })
}

/// An S value: `s` 0 to 9 and, at S9, the dB above it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SValue {
    pub s: u8,
    pub over_db: f32,
}

/// The S value of a level above 30 MHz: S9 is -93 dBm, an S unit is 6 dB (IARU Region 1 R.1).
/// Below S9 the S unit reached (S7 from -105 dBm on); from S9 on the whole dB above it.
pub fn s_value(dbm: f32) -> SValue {
    if dbm >= S9_DBM {
        return SValue { s: 9, over_db: (dbm - S9_DBM).round() };
    }
    let s = (9.0 + ((dbm - S9_DBM) / S_UNIT_DB).floor()).max(0.0);
    SValue { s: s as u8, over_db: 0.0 }
}

/// `S7`, `S9`, `S9 + 12 dB`.
pub fn s_text(dbm: f32) -> String {
    let v = s_value(dbm);
    if v.over_db >= 1.0 { format!("S9 + {} dB", v.over_db as i32) } else { format!("S{}", v.s) }
}

impl CellTables {
    /// The table in use at the receive settings `rx_ref`: the picked one if it fits and can be
    /// used, else the newest one that does.
    pub fn active(&self, rx_ref: u32) -> Option<usize> {
        let fits = |i: usize| self.tables.get(i).is_some_and(|t| t.rx_ref == rx_ref && t.problem().is_none());
        match self.selected {
            Some(i) if fits(i) => Some(i),
            _ => (0..self.tables.len()).rev().find(|&i| fits(i)),
        }
    }

    /// `dbfs` in dBm at the receive settings `rx_ref`.
    pub fn level(&self, rx_ref: u32, dbfs: f32) -> Option<Level> {
        let t = &self.tables[self.active(rx_ref)?];
        let c = convert(&t.pairs(), dbfs)?;
        Some(Level {
            dbm: c.dbm + self.offset_db,
            continued: c.continued,
            at_antenna: self.offset_db != 0.0,
            type_table: t.kind == "type",
        })
    }
}

/// A level in dBm with what has to be said about it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Level {
    /// At the reference point: the SDR's input, or with a correction the point the operator
    /// measured the path to.
    pub dbm: f32,
    pub continued: bool,
    /// A correction is set: the level is not the one at the SDR's input.
    pub at_antenna: bool,
    /// From a table of the device type, not measured on this device.
    pub type_table: bool,
}

static CELLS: Mutex<BTreeMap<u8, CellTables>> = Mutex::new(BTreeMap::new());

static RX_DESC: Mutex<BTreeMap<u8, String>> = Mutex::new(BTreeMap::new());
static RX_REFS: Mutex<BTreeMap<u8, u32>> = Mutex::new(BTreeMap::new());

/// A number that stands for the receive settings of a cell's SDR (FNV-1a over `parts`): it changes
/// when one of them changes, and a table measured before no longer applies after.
pub fn rx_ref_of(parts: &[String]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0)) {
            h = (h ^ b as u32).wrapping_mul(0x0100_0193);
        }
    }
    h
}

/// The receive settings of cell `cell` are `rx_ref` from now on (see [`rx_ref_of`]).
pub fn set_rx_ref(cell: u8, rx_ref: u32) {
    RX_REFS.lock().unwrap_or_else(|e| e.into_inner()).insert(cell, rx_ref);
}

/// The receive settings of cell `cell`, if its PHY reported them.
pub fn rx_ref(cell: u8) -> Option<u32> {
    RX_REFS.lock().unwrap_or_else(|e| e.into_inner()).get(&cell).copied()
}

/// The receive settings of cell `cell` in words (set by its PHY together with
/// [`set_rx_ref`]).
pub fn set_rx_desc(cell: u8, desc: String) {
    RX_DESC.lock().unwrap_or_else(|e| e.into_inner()).insert(cell, desc);
}

pub fn rx_desc(cell: u8) -> String {
    RX_DESC.lock().unwrap_or_else(|e| e.into_inner()).get(&cell).cloned().unwrap_or_default()
}

/// Replaces the tables of all cells (after loading the file).
pub fn set_all(all: BTreeMap<u8, CellTables>) {
    *CELLS.lock().unwrap_or_else(|e| e.into_inner()) = all;
}

/// The tables of all cells.
pub fn all() -> BTreeMap<u8, CellTables> {
    CELLS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The tables of one cell.
pub fn cell(cell: u8) -> CellTables {
    CELLS.lock().unwrap_or_else(|e| e.into_inner()).get(&cell).cloned().unwrap_or_default()
}

/// Changes the tables of one cell and gives back what `f` returned and all tables (to save).
pub fn update<R>(cell: u8, f: impl FnOnce(&mut CellTables) -> R) -> (R, BTreeMap<u8, CellTables>) {
    let mut m = CELLS.lock().unwrap_or_else(|e| e.into_inner());
    let r = f(m.entry(cell).or_default());
    (r, m.clone())
}

/// `dbfs` of cell `cell` in dBm, if the cell has a table for its current receive settings.
pub fn level(cell: u8, dbfs: f32) -> Option<Level> {
    let rx_ref = rx_ref(cell)?;
    CELLS.lock().unwrap_or_else(|e| e.into_inner()).get(&cell)?.level(rx_ref, dbfs)
}

// ── The level a cell receives right now ──────────────────────────────────────

struct LiveCell {
    /// Mean power of the last slots, linear (1.0 = 0 dBFS).
    slots: VecDeque<f32>,
    last: Instant,
}

static LIVE: Mutex<BTreeMap<u8, LiveCell>> = Mutex::new(BTreeMap::new());

/// What a cell receives on its main carrier right now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Live {
    /// Mean power over about the last second, dBFS.
    pub dbfs: f32,
    /// How far the slots in it were apart, ± dB.
    pub spread_db: f32,
    /// Slots in the mean.
    pub slots: usize,
}

/// One uplink slot of cell `cell` was received at `level_dbfs` (RMS over the slot, with or
/// without a burst: a continuous test signal has none).
pub fn note_slot(cell: u8, level_dbfs: f32) {
    if !level_dbfs.is_finite() {
        return;
    }
    let mut m = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let c = m.entry(cell).or_insert_with(|| LiveCell { slots: VecDeque::with_capacity(LIVE_SLOTS), last: Instant::now() });
    if c.slots.len() >= LIVE_SLOTS {
        c.slots.pop_front();
    }
    c.slots.push_back(10f32.powf(level_dbfs / 10.0));
    c.last = Instant::now();
}

/// The live level of `cell` (`None`: nothing received lately).
pub fn live(cell: u8) -> Option<Live> {
    let m = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let c = m.get(&cell)?;
    if c.slots.is_empty() || c.last.elapsed().as_millis() > LIVE_MAX_AGE_MS {
        return None;
    }
    let mean = c.slots.iter().sum::<f32>() / c.slots.len() as f32;
    let lo = c.slots.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = c.slots.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let db = |p: f32| 10.0 * p.max(1e-20).log10();
    Some(Live { dbfs: db(mean), spread_db: (db(hi) - db(lo)) / 2.0, slots: c.slots.len() })
}

// ── Tables as a file of their own (export and import) ────────────────────────

/// A table as CSV: `#` lines with what it is, then `dbm;dbfs;spread_db;measured_at`.
pub fn to_csv(t: &Table, cell: u8, station: &str) -> String {
    let clean = |s: &str| s.replace(['\r', '\n'], " ");
    let mut out = String::new();
    out.push_str("# FlowStation RX alignment table\n");
    out.push_str(&format!("# name: {}\n", clean(&t.name)));
    out.push_str(&format!("# station: {}\n", clean(station)));
    out.push_str(&format!("# cell: {cell}\n"));
    out.push_str(&format!("# created: {}\n", clean(&t.created)));
    out.push_str(&format!("# kind: {}\n", clean(&t.kind)));
    out.push_str(&format!("# rx_ref: {}\n", t.rx_ref));
    out.push_str(&format!("# receive settings: {}\n", clean(&t.rx_desc)));
    out.push_str("# reference: RX input of the SDR, mean power in the channel\n");
    out.push_str("dbm;dbfs;spread_db;measured_at\n");
    for p in &t.points {
        out.push_str(&format!("{:.1};{:.1};{:.1};{}\n", p.dbm, p.dbfs, p.spread_db, clean(&p.at).replace(';', ",")));
    }
    out
}

/// A table from CSV as [`to_csv`] writes it. Decimal commas are accepted. The receive settings
/// in the file are not taken over: the caller binds the table to the current ones.
pub fn from_csv(text: &str) -> Result<Table, &'static str> {
    let mut t = Table { kind: "imported".to_string(), ..Default::default() };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = line.strip_prefix('#') {
            if let Some((k, v)) = rest.split_once(':') {
                match k.trim() {
                    "name" => t.name = v.trim().chars().take(80).collect(),
                    "kind" if v.trim() == "type" => t.kind = "type".to_string(),
                    _ => {}
                }
            }
            continue;
        }
        let f: Vec<&str> = line.split(';').map(str::trim).collect();
        let num = |s: &str| s.replace(',', ".").parse::<f32>().ok();
        let (Some(dbm), Some(dbfs)) = (f.first().and_then(|s| num(s)), f.get(1).and_then(|s| num(s))) else {
            // The heading line.
            if t.points.is_empty() && f.first().is_some_and(|s| s.eq_ignore_ascii_case("dbm")) {
                continue;
            }
            return Err("bad_line");
        };
        t.put(Point {
            dbm,
            dbfs,
            spread_db: f.get(2).and_then(|s| num(s)).unwrap_or(0.0),
            at: f.get(3).map(|s| s.chars().take(40).collect()).unwrap_or_default(),
        })?;
    }
    if t.points.is_empty() {
        return Err("no_points");
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(f32, f32)]) -> Table {
        Table {
            name: "t".into(),
            rx_ref: 7,
            kind: "measured".into(),
            points: pairs.iter().map(|&(dbm, dbfs)| Point { dbm, dbfs, spread_db: 0.2, at: String::new() }).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn between_two_points_the_straight_line() {
        let t = table(&[(-100.0, -92.3), (-90.0, -82.5), (-80.0, -72.5)]);
        // The example of the concept: the middle of the two dBFS values is the middle in dBm.
        let c = convert(&t.pairs(), -87.4).unwrap();
        assert!((c.dbm + 95.0).abs() < 1e-3 && !c.continued, "{c:?}");
        // A measured point gives its own level.
        assert_eq!(convert(&t.pairs(), -82.5), Some(Converted { dbm: -90.0, continued: false }));
        assert_eq!(convert(&t.pairs(), -72.5), Some(Converted { dbm: -80.0, continued: false }));
    }

    #[test]
    fn outside_the_range_the_outermost_line_is_continued_and_marked() {
        let t = table(&[(-100.0, -92.0), (-90.0, -82.0), (-80.0, -73.0)]);
        let below = convert(&t.pairs(), -97.0).unwrap();
        assert!((below.dbm + 105.0).abs() < 1e-3 && below.continued, "{below:?}");
        // Above: the slope of the two highest points (10 dB over 9 dB), not of the lower ones.
        let above = convert(&t.pairs(), -64.0).unwrap();
        assert!((above.dbm + 70.0).abs() < 1e-3 && above.continued, "{above:?}");
    }

    #[test]
    fn no_level_without_two_points() {
        assert_eq!(convert(&table(&[(-90.0, -82.0)]).pairs(), -82.0), None);
        assert_eq!(convert(&[], -82.0), None);
        assert_eq!(convert(&table(&[(-90.0, -82.0), (-80.0, -72.0)]).pairs(), f32::NAN), None);
    }

    #[test]
    fn a_table_that_does_not_rise_is_refused() {
        assert_eq!(table(&[(-90.0, -82.0)]).problem(), Some("few_points"));
        assert_eq!(table(&[(-90.0, -82.0), (-80.0, -72.0)]).problem(), None);
        // A higher level that measured lower.
        assert_eq!(table(&[(-90.0, -82.0), (-80.0, -84.0)]).problem(), Some("not_rising"));
        assert_eq!(table(&[(-90.0, -82.0), (-80.0, -82.0)]).problem(), Some("not_rising"));
    }

    #[test]
    fn the_same_level_again_replaces_the_point() {
        let mut t = table(&[(-90.0, -82.0), (-80.0, -72.0)]);
        t.put(Point { dbm: -90.02, dbfs: -81.5, spread_db: 0.1, at: "x".into() }).unwrap();
        assert_eq!(t.points.len(), 2);
        assert_eq!(t.points[0].dbfs, -81.5);
        t.put(Point { dbm: -85.0, dbfs: -77.0, spread_db: 0.1, at: String::new() }).unwrap();
        assert_eq!(t.points.iter().map(|p| p.dbm).collect::<Vec<_>>(), vec![-90.02, -85.0, -80.0]);
        assert_eq!(t.put(Point { dbm: f32::NAN, dbfs: -1.0, spread_db: 0.0, at: String::new() }), Err("not_a_number"));
    }

    #[test]
    fn coarse_tables_are_told_apart() {
        let fine: Vec<(f32, f32)> = (0..=20).map(|i| (-100.0 + i as f32, -92.0 + i as f32)).collect();
        assert!(!table(&fine).coarse());
        assert!(table(&[(-100.0, -92.0), (-95.0, -87.0), (-90.0, -82.0)]).coarse());
    }

    #[test]
    fn s_values_above_30_mhz() {
        assert_eq!(s_text(-93.0), "S9");
        assert_eq!(s_text(-91.0), "S9 + 2 dB");
        assert_eq!(s_text(-31.0), "S9 + 62 dB");
        assert_eq!(s_text(-99.0), "S8");
        assert_eq!(s_text(-93.1), "S8");
        assert_eq!(s_text(-105.0), "S7");
        assert_eq!(s_text(-141.0), "S1");
        assert_eq!(s_text(-160.0), "S0");
    }

    #[test]
    fn the_table_must_fit_the_receive_settings() {
        let mut c = CellTables::default();
        c.tables.push(table(&[(-90.0, -82.0), (-80.0, -72.0)]));
        assert_eq!(c.level(7, -77.0).map(|l| l.dbm), Some(-85.0));
        // Other receive settings: no dBm.
        assert_eq!(c.level(8, -77.0), None);
        // A second table for the other settings is taken by itself.
        let mut other = table(&[(-90.0, -70.0), (-80.0, -60.0)]);
        other.rx_ref = 8;
        c.tables.push(other);
        assert_eq!(c.level(8, -65.0).map(|l| l.dbm), Some(-85.0));
        assert_eq!(c.level(7, -77.0).map(|l| l.dbm), Some(-85.0));
    }

    #[test]
    fn picked_table_wins_while_it_fits_and_the_correction_is_added() {
        let mut c = CellTables::default();
        c.tables.push(table(&[(-90.0, -82.0), (-80.0, -72.0)]));
        c.tables.push(table(&[(-90.0, -80.0), (-80.0, -70.0)]));
        // The newest by itself.
        assert_eq!(c.active(7), Some(1));
        c.selected = Some(0);
        assert_eq!(c.active(7), Some(0));
        let plain = c.level(7, -77.0).unwrap();
        assert_eq!((plain.dbm, plain.at_antenna, plain.continued, plain.type_table), (-85.0, false, false, false));
        c.offset_db = 2.5;
        let l = c.level(7, -77.0).unwrap();
        assert_eq!((l.dbm, l.at_antenna), (-82.5, true));
        // A picked table that cannot be used falls back to one that can.
        c.tables[0].points.truncate(1);
        assert_eq!(c.active(7), Some(1));
        c.tables[1].kind = "type".into();
        assert!(c.level(7, -77.0).unwrap().type_table);
    }

    #[test]
    fn live_level_is_the_mean_power_of_the_last_slots() {
        let cell = 231;
        assert_eq!(live(cell), None);
        for _ in 0..10 {
            note_slot(cell, -50.0);
        }
        let l = live(cell).unwrap();
        assert!((l.dbfs + 50.0).abs() < 0.01 && l.spread_db.abs() < 0.01 && l.slots == 10, "{l:?}");
        // Half the slots 3 dB up: the mean is the mean of the powers, the spread half the span.
        for i in 0..LIVE_SLOTS {
            note_slot(cell, if i % 2 == 0 { -50.0 } else { -47.0 });
        }
        let l = live(cell).unwrap();
        assert_eq!(l.slots, LIVE_SLOTS);
        assert!((l.spread_db - 1.5).abs() < 0.01, "{l:?}");
        assert!(l.dbfs > -48.5 && l.dbfs < -48.0, "{l:?}");
        note_slot(cell, f32::NEG_INFINITY);
        assert_eq!(live(cell).unwrap().slots, LIVE_SLOTS);
    }

    #[test]
    fn csv_round_trip_and_decimal_commas() {
        let mut t = table(&[(-100.0, -92.3), (-90.0, -82.5)]);
        t.name = "Pluto+ LNA 30".into();
        t.created = "2026-12-03 15:02".into();
        t.rx_desc = "433.0 MHz".into();
        let csv = to_csv(&t, 2, "OE1XYZ");
        assert!(csv.contains("# cell: 2\n") && csv.contains("# station: OE1XYZ\n") && csv.contains("-100.0;-92.3;0.2;"), "{csv}");
        let back = from_csv(&csv).unwrap();
        assert_eq!((back.name.as_str(), back.kind.as_str(), back.points.len()), ("Pluto+ LNA 30", "imported", 2));
        assert_eq!((back.points[0].dbm, back.points[0].dbfs), (-100.0, -92.3));
        // The receive settings of the file are not taken over.
        assert_eq!(back.rx_ref, 0);
        let typed = from_csv("# kind: type\ndbm;dbfs\n-90,5;-82,5\n-80;-72\n").unwrap();
        assert_eq!((typed.kind.as_str(), typed.points[0].dbm), ("type", -90.5));
        assert_eq!(from_csv("# name: x\n"), Err("no_points"));
        assert_eq!(from_csv("-90;abc\n"), Err("bad_line"));
    }
}
