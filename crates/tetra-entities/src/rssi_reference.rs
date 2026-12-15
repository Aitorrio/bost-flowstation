//! Optional one-point reference for reporting an estimated uplink RSSI in dBm.

use std::sync::OnceLock;

use tetra_config::bluestation::SharedConfig;

const POWER_RANGE: std::ops::RangeInclusive<f32> = -300.0..=100.0;
const DBFS_RANGE: std::ops::RangeInclusive<f32> = -200.0..=10.0;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct ReferencedRssi {
    pub rssi_dbm: f32,
    pub rssi_dbm_mode: &'static str,
    pub rssi_offset_db: f32,
}

struct RssiReference {
    offset_db: f32,
    config: SharedConfig,
    generation: u64,
}

static REFERENCE: OnceLock<Option<RssiReference>> = OnceLock::new();

/// Read the optional measured reference at station startup. Only a fixed single-cell,
/// single-carrier station can associate untagged RSSI samples with one receive path.
pub fn initialize(config: SharedConfig) {
    REFERENCE.get_or_init(|| {
        let dbm = std::env::var("FLOWSTATION_RSSI_REFERENCE_DBM").unwrap_or_default();
        let dbfs = std::env::var("FLOWSTATION_RSSI_REFERENCE_DBFS").unwrap_or_default();
        if dbm.trim().is_empty() && dbfs.trim().is_empty() {
            return None;
        }
        let offset_db = match reference_offset(&dbm, &dbfs) {
            Some(offset) => offset,
            None => {
                tracing::warn!("Ignoring invalid RSSI reference: supply both measured dBm and simultaneous dBFS");
                return None;
            }
        };
        let stack = config.config();
        if !stack.extra_cells.is_empty() || stack.cell.secondary_carrier.is_some() {
            tracing::warn!("Ignoring RSSI reference on a multi-cell or multi-carrier station");
            return None;
        }
        let generation = config.config_generation();
        Some(RssiReference {
            offset_db,
            config,
            generation,
        })
    });
}

fn reference_offset(dbm: &str, dbfs: &str) -> Option<f32> {
    let dbm = dbm.trim().parse::<f32>().ok()?;
    let dbfs = dbfs.trim().parse::<f32>().ok()?;
    let offset = dbm - dbfs;
    (POWER_RANGE.contains(&dbm) && DBFS_RANGE.contains(&dbfs) && offset.abs() <= 300.0).then_some(offset)
}

pub(crate) fn reading_from_offset(dbfs: f32, offset_db: f32) -> Option<ReferencedRssi> {
    let dbm = dbfs + offset_db;
    (DBFS_RANGE.contains(&dbfs) && POWER_RANGE.contains(&dbm)).then_some(ReferencedRssi {
        rssi_dbm: dbm,
        rssi_dbm_mode: "one-point-reference",
        rssi_offset_db: offset_db,
    })
}

impl RssiReference {
    fn reading(&self, dbfs: f32) -> Option<ReferencedRssi> {
        // A live reload may have changed the receive path or introduced more cells.
        if self.config.config_generation() != self.generation {
            return None;
        }
        reading_from_offset(dbfs, self.offset_db)
    }
}

pub(crate) fn reading(dbfs: f32) -> Option<ReferencedRssi> {
    REFERENCE.get()?.as_ref()?.reading(dbfs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_reference_preserves_differences_in_signal_level() {
        let offset = reference_offset(" -87.5 ", "-35.0").unwrap();
        let first = reading_from_offset(-35.0, offset).unwrap();
        let second = reading_from_offset(-32.0, offset).unwrap();
        assert_eq!(first.rssi_dbm, -87.5);
        assert_eq!(second.rssi_dbm - first.rssi_dbm, 3.0);
        assert_eq!(first.rssi_dbm_mode, "one-point-reference");
    }

    #[test]
    fn incomplete_nonfinite_or_out_of_range_reference_is_rejected() {
        for (dbm, dbfs) in [
            ("", ""),
            ("-87", ""),
            ("", "-35"),
            ("NaN", "-35"),
            ("-87", "inf"),
            ("-301", "-35"),
            ("-87", "11"),
        ] {
            assert_eq!(reference_offset(dbm, dbfs), None, "{dbm}, {dbfs}");
        }
    }

    #[test]
    fn live_reload_disables_the_reference_until_restart() {
        let stack = tetra_config::bluestation::from_toml_str(include_str!("../../../example_config/config.toml")).unwrap();
        let config = SharedConfig::from_parts(stack, None);
        let reference = RssiReference {
            offset_db: -50.0,
            generation: config.config_generation(),
            config: config.clone(),
        };
        assert_eq!(reference.reading(-35.0).unwrap().rssi_dbm, -85.0);
        config.replace_config((*config.config()).clone()).unwrap();
        assert!(reference.reading(-35.0).is_none());
    }

    #[test]
    fn invalid_readings_have_no_estimate() {
        for dbfs in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -201.0] {
            assert!(reading_from_offset(dbfs, -50.0).is_none());
        }
        assert!(reading_from_offset(-190.0, -200.0).is_none());
    }
}
