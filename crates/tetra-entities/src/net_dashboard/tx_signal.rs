//! RF page: the ETSI TX measurement switch and the TX DC offset (carrier leakage trim) of the
//! primary cell's SDR, `[phy_io.soapysdr] etsi_tx_measurement`, `tx_dc_offset_i`,
//! `tx_dc_offset_q`. Both are off by default; off removes the keys, so the config is the same as
//! before they existed. Only these keys are touched (comments and the rest of the file stay).

use serde_json::Value;
use tetra_config::bluestation::config::MAX_TX_DC_OFFSET;
use tetra_config::bluestation::parsing;

/// Current settings for the page.
pub fn state_json(cfg: Option<&tetra_config::bluestation::StackConfig>) -> Value {
    let soapy = cfg.and_then(|c| c.phy_io.soapysdr.as_ref());
    serde_json::json!({
        "available": soapy.is_some(),
        "etsi": soapy.is_some_and(|s| s.etsi_tx_measurement),
        "dc_i": soapy.map_or(0.0, |s| s.tx_dc_offset.0),
        "dc_q": soapy.map_or(0.0, |s| s.tx_dc_offset.1),
        "max": MAX_TX_DC_OFFSET,
    })
}

fn number(v: &Value, key: &str) -> Result<Option<f64>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x
            .as_f64()
            .filter(|f| f.is_finite() && f.abs() <= MAX_TX_DC_OFFSET)
            .map(Some)
            .ok_or_else(|| format!("{key} must be a number between -{MAX_TX_DC_OFFSET} and {MAX_TX_DC_OFFSET}")),
    }
}

/// Apply `{"etsi": bool, "dc_i": f64, "dc_q": f64}` (each optional) to the config text.
/// Returns the new text, parsed and validated.
pub fn apply(original: &str, req: &Value) -> Result<String, String> {
    let etsi = match req.get("etsi") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("etsi must be true or false".into()),
    };
    let dc_i = number(req, "dc_i")?;
    let dc_q = number(req, "dc_q")?;
    let mut doc: toml_edit::DocumentMut = original.parse().map_err(|e| format!("config does not parse: {e}"))?;
    let soapy = doc
        .get_mut("phy_io")
        .and_then(|p| p.as_table_like_mut())
        .and_then(|p| p.get_mut("soapysdr"))
        .and_then(|s| s.as_table_like_mut())
        .ok_or("this station has no [phy_io.soapysdr]")?;
    if let Some(on) = etsi {
        if on {
            soapy.insert("etsi_tx_measurement", toml_edit::value(true));
        } else {
            soapy.remove("etsi_tx_measurement");
        }
    }
    for (key, val) in [("tx_dc_offset_i", dc_i), ("tx_dc_offset_q", dc_q)] {
        match val {
            // Rounded to 0.00001 of full scale (-100 dBFS): finer than any SDR resolves.
            Some(x) if x != 0.0 => {
                soapy.insert(key, toml_edit::value((x * 100_000.0).round() / 100_000.0));
            }
            Some(_) => {
                soapy.remove(key);
            }
            None => {}
        }
    }
    let text = doc.to_string();
    let cfg = parsing::from_toml_str(&text).map_err(|e| format!("resulting config does not parse: {e}"))?;
    cfg.validate().map_err(|e| format!("resulting config is invalid: {e}"))?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> String {
        include_str!("../../../../example_config/config.toml").to_string()
    }

    #[test]
    fn switching_on_and_off_again_gives_back_the_same_file() {
        let orig = example();
        let on = apply(&orig, &serde_json::json!({"etsi": true, "dc_i": 0.0012, "dc_q": -0.0034})).unwrap();
        let cfg = parsing::from_toml_str(&on).unwrap();
        let s = cfg.phy_io.soapysdr.unwrap();
        assert!(s.etsi_tx_measurement);
        assert_eq!(s.tx_dc_offset, (0.0012, -0.0034));
        let off = apply(&on, &serde_json::json!({"etsi": false, "dc_i": 0.0, "dc_q": 0.0})).unwrap();
        assert_eq!(off, orig, "off removes exactly what on added");
    }

    #[test]
    fn comments_and_other_settings_stay() {
        let orig = example();
        let on = apply(&orig, &serde_json::json!({"dc_i": 0.001})).unwrap();
        let removed: Vec<&str> = orig.lines().filter(|l| !on.lines().any(|n| n == *l)).collect();
        assert!(removed.is_empty(), "lines changed: {removed:?}");
    }

    #[test]
    fn out_of_range_or_wrong_types_are_refused() {
        let orig = example();
        assert!(apply(&orig, &serde_json::json!({"dc_i": 0.2})).is_err());
        assert!(apply(&orig, &serde_json::json!({"dc_q": "x"})).is_err());
        assert!(apply(&orig, &serde_json::json!({"etsi": 1})).is_err());
        assert!(apply("[phy_io]\nbackend = \"None\"\n", &serde_json::json!({"etsi": true})).is_err());
    }

    #[test]
    fn defaults_are_off() {
        let cfg = parsing::from_toml_str(&example()).unwrap();
        let v = state_json(Some(&cfg));
        assert_eq!(v["etsi"], false);
        assert_eq!(v["dc_i"], 0.0);
        assert_eq!(v["dc_q"], 0.0);
    }
}
