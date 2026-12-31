//! Dashboard "Roaming" page: cell reselection parameters, location areas, presence checks and
//! the neighbour cell list of every cell of the station.
//!
//! Reads the config file (what is configured) and the running config (effective values, sibling
//! cells added at boot). Saving edits the config file: the prospective config is parsed and
//! validated before it is written, and the station restarts to apply it (as the Cells card does).

use serde_json::{Map, Value as JsonValue, json};
use tetra_config::bluestation::{SharedConfig, parsing};
use tetra_core::CellId;
use toml::{Table, Value as TomlValue};

/// Brew extensions shown as server features: `fleet-control` (Fleet Control, offered on the Brew link or the control channel, with its switch), the ones this station uses (FlowStation ↔ brew-server, opt-in), plus `issi-check` (a brew-server answers it for another server's Multi Network link) and `mni` (Multi Network visitors; this station does not use it yet).
const HANDOVER_EXTENSIONS: &[&str] = &["fleet-control", "link-announce", "bts-info", "handover-v1", "ms-cell", "ms-moved", "ms-reselection", "call-restore", "call-handoff", "group-release", "cell-directory", "group-access", "group-sds", "dgna-report", "issi-check", "mni", "sds-time", "emergency-end", "status-msg", "ms-disable", "server-notice", "rssi-dbm"];

/// Integer neighbour keys with their maximum (field widths, TS 100 392-2 table 18.64).
const NEIGHBOUR_INT_KEYS: &[(&str, i64)] = &[
    ("cell_identifier_ca", 31),
    ("cell_reselection_types_supported", 3),
    ("cell_load_ca", 3),
    ("main_carrier_number", 4095),
    ("main_carrier_number_extension", 1023),
    ("mcc", 1023),
    ("mnc", 16383),
    ("location_area", 16383),
    ("maximum_ms_transmit_power", 7),
    ("minimum_rx_access_level", 15),
    ("subscriber_class", 65535),
    ("timeshare_cell_information_or_security_parameters", 31),
    ("tdma_frame_offset", 63),
];
/// Neighbour keys a radio must have; the others are optional (absent = not broadcast).
const NEIGHBOUR_REQUIRED: &[&str] = &["cell_identifier_ca", "cell_reselection_types_supported", "cell_load_ca", "main_carrier_number"];
/// BS service details flags (table 18.26), all booleans.
const SERVICE_DETAILS: &[&str] = &[
    "registration",
    "deregistration",
    "priority_cell",
    "no_minimum_mode",
    "migration",
    "system_wide_services",
    "voice_service",
    "circuit_mode_data_service",
    "sndcp_service",
    "aie_service",
    "advanced_link",
];
/// `[cell_info.cell_reselect]` keys (dB, 0-30 in 2 dB steps; clause 18.5.4).
const RESELECT_KEYS: &[&str] = &["slow_threshold_db", "fast_threshold_db", "slow_hysteresis_db", "fast_hysteresis_db"];

fn toml_to_json(v: &TomlValue) -> JsonValue {
    match v {
        TomlValue::String(s) => json!(s),
        TomlValue::Integer(i) => json!(i),
        TomlValue::Float(f) => json!(f),
        TomlValue::Boolean(b) => json!(b),
        TomlValue::Datetime(d) => json!(d.to_string()),
        TomlValue::Array(a) => JsonValue::Array(a.iter().map(toml_to_json).collect()),
        TomlValue::Table(t) => JsonValue::Object(t.iter().map(|(k, v)| (k.clone(), toml_to_json(v))).collect()),
    }
}

fn cell_info_table(table: &Table) -> Option<&Table> {
    table.get("cell_info").and_then(|v| v.as_table())
}

/// The `[[cells]]` entry with `id` in the file.
pub(crate) fn extra_cell_entry(table: &Table, id: u8) -> Option<&Table> {
    table
        .get("cells")?
        .as_array()?
        .iter()
        .filter_map(|c| c.as_table())
        .find(|c| c.get("id").and_then(|v| v.as_integer()) == Some(id as i64))
}

pub(crate) fn extra_cell_entry_mut(table: &mut Table, id: u8) -> Option<&mut Table> {
    table
        .get_mut("cells")?
        .as_array_mut()?
        .iter_mut()
        .filter_map(|c| c.as_table_mut())
        .find(|c| c.get("id").and_then(|v| v.as_integer()) == Some(id as i64))
}

/// Name of the network the classic `[net_info]` + `[brew]` becomes when `[networks]` is created.
const CONVERTED_HOME: &str = "home";

/// Turn `[networks]` back into the classic `[net_info]` + `[brew]`: the primary network's MCC /
/// MNC and Brew link move to the root, every other network and every cell's `network` binding
/// go. Used when Multi Network is switched off.
pub(crate) fn collapse_networks(table: &mut Table) {
    let Some(TomlValue::Table(mut networks)) = table.remove("networks") else {
        return;
    };
    let primary = match table.remove("network") {
        Some(TomlValue::String(s)) => s,
        _ => String::new(),
    };
    if let Some(TomlValue::Table(mut home)) = networks.remove(&primary) {
        for key in ["mcc", "mnc"] {
            if let Some(v) = home.remove(key)
                && let Ok(net_info) = table_mut(table, "net_info")
            {
                net_info.insert(key.into(), v);
            }
        }
        if let Some(brew) = home.remove("brew") {
            table.insert("brew".into(), brew);
        }
    }
    if let Some(cells) = table.get_mut("cells").and_then(|v| v.as_array_mut()) {
        for c in cells.iter_mut().filter_map(|c| c.as_table_mut()) {
            c.remove("network");
        }
    }
}

/// A `[networks]` that holds only the primary network (no `via`) says nothing the classic form
/// cannot, so it goes back to `[net_info]` + `[brew]` (left over when the last added network
/// was removed). Returns whether it did.
pub(crate) fn collapse_single_network(table: &mut Table) -> bool {
    let primary = table.get("network").and_then(|v| v.as_str()).unwrap_or_default();
    let single = table.get("networks").and_then(|v| v.as_table()).is_some_and(|n| {
        n.len() == 1 && n.get(primary).and_then(|e| e.as_table()).is_some_and(|e| !e.contains_key("via"))
    });
    if single {
        collapse_networks(table);
    }
    single
}

/// Whether the core links live in `[networks]` (Multi Network): the root `[brew]` / Brew
/// profiles then do not apply.
pub(crate) fn core_links_in_networks(table: &Table) -> bool {
    table.contains_key("networks")
}

/// Apply the `networks` list of a POST /api/roaming body (see [`apply_roaming`]).
fn apply_networks(table: &mut Table, list: &JsonValue) -> Result<(), String> {
    let list = list.as_array().ok_or_else(|| "networks must be a list".to_string())?;
    if list.is_empty() || (!table.contains_key("networks") && list.iter().all(|n| n.get("remove").and_then(|v| v.as_bool()).unwrap_or(false))) {
        return Ok(());
    }
    let mn_on = table.get("multi_network").and_then(|v| v.get("enabled")).and_then(|v| v.as_bool()).unwrap_or(false);
    if !mn_on && list.iter().any(|n| !n.get("remove").and_then(|v| v.as_bool()).unwrap_or(false)) {
        return Err("switch Multi Network on before adding or changing networks".into());
    }
    if !table.contains_key("networks") {
        // Classic config: the one network becomes `home`, its Brew link with it. The primary
        // cell (and every cell without a binding) keeps serving it.
        let mut home = Table::new();
        if let Some(brew) = table.remove("brew") {
            home.insert("brew".into(), brew);
        }
        let mut networks = Table::new();
        networks.insert(CONVERTED_HOME.into(), TomlValue::Table(home));
        table.insert("networks".into(), TomlValue::Table(networks));
        table.insert("network".into(), TomlValue::String(CONVERTED_HOME.into()));
    }
    for (i, n) in list.iter().enumerate() {
        let what = format!("networks[{i}]");
        let name = n.get("name").and_then(|v| v.as_str()).map(str::trim).unwrap_or_default().to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err(format!("{what}: a network name is letters, digits, '_' or '-'"));
        }
        let networks = table_mut(table, "networks")?;
        if n.get("remove").and_then(|v| v.as_bool()).unwrap_or(false) {
            networks.remove(&name);
            continue;
        }
        let entry = table_mut(networks, &name)?;
        if let Some(v) = n.get("mcc") {
            entry.insert("mcc".into(), TomlValue::Integer(int_in(v, &format!("{what}.mcc"), 0, 1023)?));
        }
        if let Some(v) = n.get("mnc") {
            entry.insert("mnc".into(), TomlValue::Integer(int_in(v, &format!("{what}.mnc"), 0, 16383)?));
        }
        if let Some(v) = n.get("via") {
            match v.as_str().map(str::trim) {
                None | Some("") => {
                    entry.remove("via");
                }
                Some(via) => {
                    if entry.contains_key("brew") {
                        return Err(format!("networks.{name} has its own brew link; remove it in the config to reach it via {via}"));
                    }
                    entry.insert("via".into(), TomlValue::String(via.to_string()));
                }
            }
        }
        if let Some(b) = n.get("brew").filter(|b| !b.is_null()) {
            apply_network_brew(entry, b, &name)?;
        }
    }
    Ok(())
}

/// `"reregister": [{"network": s, "minutes": N}]`: re-registration per network with its own Brew
/// server (`reregister_minutes` in `[networks.<name>.brew]`, or `[brew]` for the classic single
/// network). 0 switches it off (key removed), otherwise 10..=600 minutes.
fn apply_reregister(table: &mut Table, list: &JsonValue) -> Result<(), String> {
    use tetra_config::bluestation::{REREGISTER_MINUTES_MAX, REREGISTER_MINUTES_MIN};
    let list = list.as_array().ok_or_else(|| "reregister must be a list".to_string())?;
    for (i, r) in list.iter().enumerate() {
        let what = format!("reregister[{i}]");
        let name = r.get("network").and_then(|v| v.as_str()).unwrap_or_default();
        let minutes = int_in(r.get("minutes").unwrap_or(&JsonValue::Null), &format!("{what}.minutes"), 0, REREGISTER_MINUTES_MAX as i64)?;
        if minutes != 0 && minutes < REREGISTER_MINUTES_MIN as i64 {
            return Err(format!("{what}.minutes: {REREGISTER_MINUTES_MIN} to {REREGISTER_MINUTES_MAX} minutes, or 0 for off"));
        }
        let in_networks = table
            .get("networks")
            .and_then(|n| n.get(name))
            .is_some_and(|e| e.get("brew").is_some_and(|b| b.is_table()));
        let brew = if in_networks {
            table_mut(table_mut(table_mut(table, "networks")?, name)?, "brew")?
        } else if name == tetra_config::bluestation::DEFAULT_NETWORK && !table.contains_key("networks") && table.get("brew").is_some_and(|b| b.is_table()) {
            table_mut(table, "brew")?
        } else {
            return Err(format!("{what}: network {name:?} has no Brew server of its own"));
        };
        if minutes == 0 {
            brew.remove("reregister_minutes");
        } else {
            brew.insert("reregister_minutes".into(), TomlValue::Integer(minutes));
        }
    }
    Ok(())
}

/// Include secondary links: any of them may later become the automatic control peer.
pub(crate) fn brew_links(root: &Table) -> impl Iterator<Item = (Option<&str>, &Table)> {
    let classic = root.get("brew").and_then(TomlValue::as_table).map(|b| (None, b));
    let networks = root.get("networks").and_then(TomlValue::as_table).into_iter().flatten();
    classic.into_iter().chain(networks.filter_map(|(name, network)| {
        Some((Some(name.as_str()), network.get("brew")?.as_table()?))
    }))
}

/// Never carry a hidden Brew password to a new login. Automatic control uses
/// Basic over TLS, even if the primary Brew session itself uses Digest.
pub(crate) fn check_brew_destination(saved: &Table, next: &Table) -> Result<(), String> {
    let port = |b: &Table| b.get("port").and_then(TomlValue::as_integer).unwrap_or(443);
    let tls = |b: &Table| b.get("tls").and_then(TomlValue::as_bool).unwrap_or(false);
    if saved.get("host") != next.get("host") || port(saved) != port(next)
        || tls(saved) != tls(next) || saved.get("username") != next.get("username")
    {
        return Err("brew.password: re-enter the password after changing the server, port, TLS or username".into());
    }
    Ok(())
}

/// A network's own Brew server from the page (`"brew": {"host", "port", "tls", "username",
/// "password"}`) as `[networks.<name>.brew]`. Keys the page does not edit stay as they are; an
/// empty password keeps the saved one for an unchanged destination.
fn apply_network_brew(entry: &mut Table, b: &JsonValue, name: &str) -> Result<(), String> {
    if entry.contains_key("via") {
        return Err(format!("networks.{name}: give either its own Brew server or via, not both"));
    }
    apply_brew_link(entry, b, &format!("networks.{name}.brew"))
}

/// A Brew link (`{"host", "port", "tls", "username", "password"}`) as the `brew` table of `entry`
/// (a network entry, or the root for the classic `[brew]`). Keys not given here stay as they are;
/// an empty password keeps the saved one for the same login. `what` names it in errors.
pub(crate) fn apply_brew_link(entry: &mut Table, b: &JsonValue, what: &str) -> Result<(), String> {
    let what = what.to_string();
    let obj = b.as_object().ok_or_else(|| format!("{what} must be an object"))?;
    let host = obj.get("host").and_then(|v| v.as_str()).map(str::trim).unwrap_or_default();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(format!("{what}.host: a host name or address is required"));
    }
    let port = match obj.get("port") {
        None | Some(JsonValue::Null) => 443,
        Some(v) => int_in(v, &format!("{what}.port"), 1, 65535)?,
    };
    let tls = match obj.get("tls") {
        None | Some(JsonValue::Null) => true,
        Some(v) => v.as_bool().ok_or_else(|| format!("{what}.tls must be true or false"))?,
    };
    let username = int_in(obj.get("username").unwrap_or(&JsonValue::Null), &format!("{what}.username"), 0, u32::MAX as i64)?;
    let password = obj.get("password").and_then(|v| v.as_str()).unwrap_or_default();
    let brew = table_mut(entry, "brew")?;
    let mut next = Table::new();
    next.insert("host".into(), TomlValue::String(host.to_string()));
    next.insert("port".into(), TomlValue::Integer(port));
    next.insert("tls".into(), TomlValue::Boolean(tls));
    next.insert("username".into(), TomlValue::Integer(username));
    if password.is_empty() {
        if !brew.get("password").is_some_and(|p| p.is_str()) {
            return Err(format!("{what}.password is required"));
        }
        check_brew_destination(brew, &next)?;
    } else {
        brew.insert("password".into(), TomlValue::String(password.to_string()));
    }
    brew.extend(next);
    Ok(())
}

fn neighbours_in(cell_info: Option<&Table>) -> Option<JsonValue> {
    cell_info.and_then(|t| t.get("neighbor_cells_ca")).map(toml_to_json)
}

/// GET /api/roaming payload.
pub fn roaming_json(config_path: &str, shared: Option<&SharedConfig>) -> Result<JsonValue, String> {
    let text = std::fs::read_to_string(config_path).map_err(|e| format!("cannot read config: {e}"))?;
    let table: Table = toml::from_str(&text).map_err(|e| format!("config does not parse: {e}"))?;
    let mut cfg = parsing::from_toml_str(&text).map_err(|e| format!("config does not parse: {e}"))?;
    let configured: Vec<(CellId, Option<JsonValue>)> = std::iter::once((CellId::PRIMARY, neighbours_in(cell_info_table(&table))))
        .chain(cfg.extra_cells.iter().map(|c| {
            let own = extra_cell_entry(&table, c.id.0).and_then(|e| e.get("cell_info")).and_then(|v| v.as_table());
            (c.id, neighbours_in(own))
        }))
        .collect();
    // Sibling entries as the cells broadcast them (added at boot).
    cfg.add_sibling_neighbours();
    let carriers: Vec<u16> = cfg.cells().iter().map(|(_, c, _)| c.main_carrier).collect();

    let brew_login = cfg.brew.as_ref().and_then(|b| b.username.clone());
    let cells: Vec<JsonValue> = cfg
        .cells()
        .iter()
        .map(|(id, c, _)| {
            let own = configured.iter().find(|(i, _)| i == id).and_then(|(_, n)| n.clone());
            let la_own = if id.is_primary() {
                true
            } else {
                extra_cell_entry(&table, id.0)
                    .and_then(|e| e.get("cell_info"))
                    .and_then(|v| v.as_table())
                    .is_some_and(|ci| ci.contains_key("location_area"))
            };
            let siblings: Vec<JsonValue> = c
                .neighbor_cells_ca
                .iter()
                .filter(|n| carriers.contains(&n.main_carrier_number))
                .map(|n| json!({"cell_identifier_ca": n.cell_identifier_ca, "main_carrier_number": n.main_carrier_number, "location_area": n.location_area}))
                .collect();
            json!({
                "id": id.0,
                "primary": id.is_primary(),
                "global_id": brew_login.as_ref().map(|login| format!("{login}/{}", id.0)),
                "main_carrier": c.main_carrier,
                // Absolute band plan, to match this cell in the server's cell directory.
                "carrier_ext": tetra_config::bluestation::carrier_band_plan(c),
                "rxlev_access_min_dbm": c.rxlev_access_min_dbm,
                // MS_TXPWR_MAX_CELL code 1-7 = 15-45 dBm (table 18.57), 0 reserved.
                "ms_txpwr_max_dbm": (1..=7).contains(&c.ms_txpwr_max_cell).then(|| 10 + 5 * c.ms_txpwr_max_cell as u16),
                "colour_code": c.colour_code,
                "location_area": c.location_area,
                "location_area_own": la_own,
                // The network the cell serves (`[networks]`, else the one implicit network).
                "network": cfg.network_of_cell(*id).name,
                "own_list": own.is_some(),
                "neighbours": own.unwrap_or_else(|| json!([])),
                "siblings": siblings,
            })
        })
        .collect();

    let ci = cell_info_table(&table);
    let service_details: Map<String, JsonValue> = {
        let c = &cfg.cell;
        let flags = [
            c.registration,
            c.deregistration,
            c.priority_cell,
            c.no_minimum_mode,
            cfg.migration_supported(),
            // Broadcast while the network link is up (site trunking otherwise).
            c.system_wide_services || cfg.has_network_link(),
            c.voice_service,
            c.circuit_mode_data_service,
            c.sndcp_service,
            c.aie_service,
            c.advanced_link,
        ];
        SERVICE_DETAILS.iter().zip(flags).map(|(k, v)| (k.to_string(), json!(v))).collect()
    };
    let mut offered: Vec<String> = shared.map(|s| s.state_read().brew_server_extensions.clone()).unwrap_or_default();
    // Fleet Control is offered on the Brew link or on the control channel.
    if shared.is_some_and(|s| s.state_read().fleet_control.offered) {
        offered.push(crate::net_control::fleet::EXT_FLEET_CONTROL.to_string());
    }
    let link_up = shared.is_some_and(|s| s.state_read().brew_link_up);
    let directory = shared.and_then(|s| s.state_read().brew_cell_directory.clone());
    let server_networks = shared.and_then(|s| s.state_read().multi_network.server.clone());
    Ok(json!({
        "cells": cells,
        "networks": cfg.networks.iter().map(|n| json!({
            "name": n.name,
            "mcc": n.net.mcc,
            "mnc": n.net.mnc,
            "via": n.via,
            // core: own Brew link; via: through another network's Brew server (mni); local: none.
            "mode": if n.via.is_some() { "via" } else if n.brew.is_some() { "core" } else { "local" },
            "host": n.brew.as_ref().map(|b| b.host.clone()),
            // Registrations sent to its own Brew server again every N minutes (0 = off).
            "reregister_minutes": if n.via.is_none() { n.brew.as_ref().map(|b| b.reregister_minutes) } else { None },
            "server_check": server_check(&cfg, n, server_networks.as_ref()),
            // Cells broadcasting it; 0 = kept in the config but inactive (no Brew link).
            "cell_count": cfg.network_cells(&n.name).len(),
        })).collect::<Vec<_>>(),
        // What the primary network's Brew server says it is and reaches (`SERVICE_NETWORKS`,
        // extension `mni`), `null` until it sent that (Multi Network off, or no `mni`).
        "server_networks": server_networks.as_ref().map(|(this, list)| json!({
            "via": cfg.network,
            "this": {"mcc": this.mcc, "mnc": this.mnc},
            "networks": list.iter().map(|n| json!({"name": n.name, "mcc": n.mni.mcc, "mnc": n.mni.mnc, "up": n.up})).collect::<Vec<_>>(),
        })),
        "networks_explicit": cfg.networks_explicit,
        "mcc": cfg.net.mcc,
        "mnc": cfg.net.mnc,
        // The Brew server's cell list (extension `cell-directory`), `null` until one arrived.
        "directory": directory,
        "max_cells": CellId::MAX as usize + 1,
        "reselect": {
            "slow_threshold_db": cfg.cell.cell_reselect.slow_threshold_db,
            "fast_threshold_db": cfg.cell.cell_reselect.fast_threshold_db,
            "slow_hysteresis_db": cfg.cell.cell_reselect.slow_hysteresis_db,
            "fast_hysteresis_db": cfg.cell.cell_reselect.fast_hysteresis_db,
        },
        "rxlev_access_min_dbm": ci.and_then(|t| t.get("rxlev_access_min_dbm")).and_then(|v| v.as_integer()),
        "migration": cfg.cell.migration,
        // `[multi_network]` on: migration is supported whatever `migration` says.
        "migration_auto": cfg.multi_network.enabled,
        "multi_network_enabled": cfg.multi_network.enabled,
        "presence_check_secs": cfg.cell.presence_check_secs,
        "presence_response_secs": cfg.cell.presence_response_secs,
        "service_details": service_details,
        "telemetry": link_section_json(&table, "telemetry"),
        "command": link_section_json(&table, "command"),
        "fleet_control": crate::net_dashboard::fleet::status_json(&table, &cfg, shared),
        "brew": {
            "configured": cfg.brew.is_some(),
            "login": brew_login,
            "link_up": link_up,
            "extensions": HANDOVER_EXTENSIONS.iter().map(|e| json!({"name": e, "offered": offered.iter().any(|o| o == e)})).collect::<Vec<_>>(),
        },
    }))
}

/// The `[telemetry]` / `[command]` link as the Infrastructure page shows it, read from the raw
/// TOML so a switched-off section (`enabled = false`) still shows its values. `null` when the
/// section is missing. The password never leaves the station: only whether one is saved.
fn link_section_json(table: &Table, key: &str) -> JsonValue {
    let Some(t) = table.get(key).and_then(|v| v.as_table()) else { return JsonValue::Null };
    let s = |k: &str| t.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let f = |k: &str| t.get(k).and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)));
    let mut out = json!({
        "enabled": t.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
        "automatic": t.get("automatic").and_then(TomlValue::as_bool).unwrap_or(false),
        "host": s("host"),
        "port": t.get("port").and_then(|v| v.as_integer()),
        "use_tls": t.get("use_tls").and_then(|v| v.as_bool()).unwrap_or(false),
        "ca_cert": s("ca_cert"),
        "username": s("username"),
        "password_set": t.get("password").and_then(|v| v.as_str()).is_some_and(|p| !p.is_empty()),
    });
    if key == "telemetry" {
        out["site_name"] = json!(s("site_name"));
        out["latitude"] = json!(f("latitude"));
        out["longitude"] = json!(f("longitude"));
    }
    out
}

/// A `[telemetry]` / `[command]` link from the page: `{"enabled": bool, "host": s, "port": N,
/// "use_tls": bool, "username": s, "password": s}` plus, for telemetry, `"site_name": s,
/// "latitude": x, "longitude": x` (both or neither). `"ca_cert": s` sets the CA certificate file
/// (an absolute path to a readable DER or PEM certificate, needs TLS); empty removes it, missing
/// keeps it (older pages and scripts). An empty password keeps the saved one, an empty username
/// removes the login. Mode-only requests leave the saved manual endpoint intact.
/// Only a full manual request can change it. Legacy forms still send the host directly.
pub(crate) fn apply_link_section(table: &mut Table, key: &str, v: &JsonValue) -> Result<(), String> {
    let obj = v.as_object().ok_or_else(|| format!("{key} must be an object"))?;
    let enabled = match obj.get("enabled") {
        None | Some(JsonValue::Null) => true,
        Some(v) => v.as_bool().ok_or_else(|| format!("{key}.enabled must be true or false"))?,
    };
    if key == "command" {
        let automatic = obj.get("automatic").map(|v| v.as_bool().ok_or("command.automatic must be true or false")).transpose()?.unwrap_or(false);
        if automatic || (!enabled && !obj.contains_key("host")) {
            if obj.keys().any(|k| !matches!(k.as_str(), "enabled" | "automatic")) {
                return Err("command: mode changes cannot override manual settings".into());
            }
            if enabled {
                let section = table_mut(table, key)?;
                section.remove("enabled");
                section.insert("automatic".into(), TomlValue::Boolean(true));
            } else if let Some(section) = table.get_mut(key).and_then(|v| v.as_table_mut()) {
                section.insert("enabled".into(), TomlValue::Boolean(false));
                section.remove("fleet_control");
            }
            return Ok(());
        }
    }
    if key == "telemetry" {
        let automatic = match obj.get("automatic") {
            None => false,
            Some(v) => v.as_bool().ok_or("telemetry.automatic must be true or false")?,
        };
        // Automatic: the receiver is the address the Brew server gives at the Brew login, with
        // the Brew login. Nothing is built in and the saved manual receiver is never a fallback;
        // it stays on file for a later switch back to Manual. The site name and position are
        // sent in both modes.
        if automatic || (!enabled && !obj.contains_key("host")) {
            if obj.keys().any(|k| !matches!(k.as_str(), "enabled" | "automatic" | "site_name" | "latitude" | "longitude")) {
                return Err("telemetry: mode changes cannot override manual settings".into());
            }
            let section = table_mut(table, key)?;
            if enabled {
                section.remove("enabled");
                section.insert("automatic".into(), TomlValue::Boolean(true));
            } else {
                // Off keeps the mode on file unless the request names one.
                if obj.contains_key("automatic") {
                    section.insert("automatic".into(), TomlValue::Boolean(automatic));
                }
                section.insert("enabled".into(), TomlValue::Boolean(false));
            }
            if ["site_name", "latitude", "longitude"].iter().any(|k| obj.contains_key(*k)) {
                apply_site(section, obj)?;
            }
            return Ok(());
        }
    }
    let text = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::trim).unwrap_or_default().to_string();
    let host = text("host");
    if host.contains(char::is_whitespace) {
        return Err(format!("{key}.host: a host name or address without spaces"));
    }
    if host.is_empty() {
        if enabled {
            return Err(format!("{key}.host: a host name or address is required"));
        }
        table.remove(key);
        return Ok(());
    }
    let port = match obj.get("port") {
        None | Some(JsonValue::Null) => 443,
        Some(v) => int_in(v, &format!("{key}.port"), 1, 65535)?,
    };
    let use_tls = match obj.get("use_tls") {
        None | Some(JsonValue::Null) => true,
        Some(v) => v.as_bool().ok_or_else(|| format!("{key}.use_tls must be true or false"))?,
    };
    // None: the page did not send it, keep the saved one. Some(""): remove it.
    let ca_cert = obj.get("ca_cert").filter(|v| !v.is_null()).map(|v| {
        v.as_str().map(|p| p.trim().to_string()).ok_or_else(|| format!("{key}.ca_cert must be a path"))
    }).transpose()?;
    if let Some(path) = ca_cert.as_deref().filter(|p| !p.is_empty()) {
        check_ca_cert(key, path, use_tls)?;
    }
    let username = text("username");
    // The password is taken as typed (no trim): spaces may be part of it.
    let password = obj.get("password").and_then(|v| v.as_str()).unwrap_or_default().to_string();

    let section = table_mut(table, key)?;
    if key == "command" {
        // A saved secret belongs only to its original manual destination and trust settings.
        if !username.is_empty() && password.is_empty() && section.contains_key("password") {
            let saved = |k: &str| section.get(k).and_then(|v| v.as_str()).unwrap_or_default();
            if saved("host") != host || saved("username") != username
                || section.get("port").and_then(|v| v.as_integer()) != Some(port)
                || section.get("use_tls").and_then(|v| v.as_bool()).unwrap_or(false) != use_tls
                || ca_cert.as_deref().is_some_and(|p| p != saved("ca_cert"))
            {
                return Err("command.password: enter a password for this manual destination".into());
            }
        }
        section.remove("automatic");
        if !enabled {
            section.remove("fleet_control");
        }
    }
    if key == "telemetry" {
        section.remove("automatic");
    }
    if enabled {
        section.remove("enabled");
    } else {
        section.insert("enabled".into(), TomlValue::Boolean(false));
    }
    section.insert("host".into(), TomlValue::String(host));
    section.insert("port".into(), TomlValue::Integer(port));
    section.insert("use_tls".into(), TomlValue::Boolean(use_tls));
    match ca_cert {
        Some(p) if p.is_empty() => {
            section.remove("ca_cert");
        }
        Some(p) => {
            section.insert("ca_cert".into(), TomlValue::String(p));
        }
        None => {
            // A kept CA file still needs TLS (the config check refuses it otherwise).
            if !use_tls && section.contains_key("ca_cert") {
                return Err(format!("{key}.ca_cert needs TLS: switch TLS on or remove the CA certificate"));
            }
        }
    }
    if username.is_empty() {
        section.remove("username");
        section.remove("password");
    } else {
        if password.is_empty() && !section.get("password").and_then(|p| p.as_str()).is_some_and(|p| !p.is_empty()) {
            return Err(format!("{key}.password is required with a username"));
        }
        section.insert("username".into(), TomlValue::String(username));
        if !password.is_empty() {
            section.insert("password".into(), TomlValue::String(password));
        }
    }
    if key == "telemetry" {
        apply_site(section, obj)?;
    }
    Ok(())
}

/// The site name and position of `[telemetry]` from the page: `"site_name": s, "latitude": x,
/// "longitude": x` (both or neither); empty or missing removes them.
fn apply_site(section: &mut Table, obj: &serde_json::Map<String, JsonValue>) -> Result<(), String> {
    let name = obj.get("site_name").and_then(|v| v.as_str()).map(str::trim).unwrap_or_default();
    if name.is_empty() {
        section.remove("site_name");
    } else {
        section.insert("site_name".into(), TomlValue::String(name.to_string()));
    }
    let coord = |k: &str, max: f64| -> Result<Option<f64>, String> {
        match obj.get(k) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|x| x.is_finite() && (-max..=max).contains(x))
                .map(Some)
                .ok_or_else(|| format!("telemetry.{k} must be a decimal number between -{max} and {max}")),
        }
    };
    match (coord("latitude", 90.0)?, coord("longitude", 180.0)?) {
        (Some(lat), Some(lon)) => {
            section.insert("latitude".into(), TomlValue::Float(lat));
            section.insert("longitude".into(), TomlValue::Float(lon));
        }
        (None, None) => {
            section.remove("latitude");
            section.remove("longitude");
        }
        _ => return Err("telemetry: give both latitude and longitude, or neither".to_string()),
    }
    Ok(())
}

/// A `ca_cert` from the page: an absolute path to a certificate the station can read now, so a
/// typo is refused at save instead of breaking the link after the restart.
fn check_ca_cert(key: &str, path: &str, use_tls: bool) -> Result<(), String> {
    if !use_tls {
        return Err(format!("{key}.ca_cert needs TLS: switch TLS on or remove the CA certificate"));
    }
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return Err(format!("{key}.ca_cert: an absolute path such as /etc/ssl/certs/ca.der"));
    }
    crate::network::transports::websocket::load_ca_certs(path).map(|_| ()).map_err(|e| format!("{key}.ca_cert: {e}"))
}

pub(crate) fn int_in(v: &JsonValue, what: &str, min: i64, max: i64) -> Result<i64, String> {
    v.as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{what} must be {min}-{max}"))
}

/// One neighbour entry from the page, checked key by key.
fn neighbour_to_toml(v: &JsonValue, what: &str) -> Result<TomlValue, String> {
    let obj = v.as_object().ok_or_else(|| format!("{what} must be an object"))?;
    let mut t = Table::new();
    for (key, val) in obj {
        if val.is_null() {
            continue;
        }
        if let Some((_, max)) = NEIGHBOUR_INT_KEYS.iter().find(|(k, _)| k == key) {
            t.insert(key.clone(), TomlValue::Integer(int_in(val, &format!("{what}.{key}"), 0, *max)?));
        } else if key == "neighbor_cell_synchronized" {
            let b = val.as_bool().ok_or_else(|| format!("{what}.{key} must be true/false"))?;
            t.insert(key.clone(), TomlValue::Boolean(b));
        } else if key == "bs_service_details" {
            let flags = val.as_object().ok_or_else(|| format!("{what}.bs_service_details must be an object"))?;
            let mut d = Table::new();
            for (flag, on) in flags {
                if !SERVICE_DETAILS.contains(&flag.as_str()) {
                    return Err(format!("{what}.bs_service_details: unknown flag {flag}"));
                }
                let on = on.as_bool().ok_or_else(|| format!("{what}.bs_service_details.{flag} must be true/false"))?;
                d.insert(flag.clone(), TomlValue::Boolean(on));
            }
            t.insert(key.clone(), TomlValue::Table(d));
        } else {
            return Err(format!("{what}: unknown field {key}"));
        }
    }
    for key in NEIGHBOUR_REQUIRED {
        if !t.contains_key(*key) {
            return Err(format!("{what}.{key} is required"));
        }
    }
    t.entry("neighbor_cell_synchronized").or_insert(TomlValue::Boolean(false));
    Ok(TomlValue::Table(t))
}

fn neighbour_list(v: &JsonValue, what: &str) -> Result<TomlValue, String> {
    let list = v.as_array().ok_or_else(|| format!("{what} must be a list"))?;
    if list.len() > 7 {
        return Err(format!("{what}: at most 7 neighbours (D-NWRK-BROADCAST)"));
    }
    let entries = list
        .iter()
        .enumerate()
        .map(|(i, n)| neighbour_to_toml(n, &format!("{what}[{i}]")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(TomlValue::Array(entries))
}

pub(crate) fn table_mut<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table, String> {
    parent
        .entry(key.to_string())
        .or_insert_with(|| TomlValue::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| format!("{key} is not a table"))
}

/// Whether a network's MCC/MNC fits what the primary network's Brew server reported
/// (`SERVICE_NETWORKS`): for the primary network itself it must be the server's own network; for
/// a network reached `via` the primary one it must be the server's own or one it links to, or the
/// server cannot route it. `"ok"`, `"down"` (linked, link down), `"unknown"` (not on the server's
/// list), `"not_server_network"` (primary network with another MNI than the server's), or `null`
/// when nothing can be said (no list yet, a local network, or reached via another core).
fn server_check(
    cfg: &tetra_config::bluestation::StackConfig,
    n: &tetra_config::bluestation::CfgNetwork,
    server: Option<&(tetra_config::bluestation::Mni, Vec<tetra_config::bluestation::BrewNetwork>)>,
) -> JsonValue {
    let Some((this, list)) = server else { return JsonValue::Null };
    let mni = tetra_config::bluestation::Mni { mcc: n.net.mcc, mnc: n.net.mnc };
    if n.name == cfg.network && n.via.is_none() {
        return json!(if mni == *this { "ok" } else { "not_server_network" });
    }
    if n.via.as_deref() != Some(cfg.network.as_str()) {
        return JsonValue::Null;
    }
    if mni == *this {
        return json!("ok");
    }
    match list.iter().find(|l| l.mni == mni) {
        Some(l) if l.up => json!("ok"),
        Some(_) => json!("down"),
        None => json!("unknown"),
    }
}

/// Apply a POST /api/roaming body to the config text. Returns the new text (validated).
///
/// Body: `{"reselect": {4 × dB}, "rxlev_access_min_dbm": N|null, "migration": bool,
/// "presence_check_secs": N, "cells": [{"id": N, "location_area": N|null, "neighbours": [..]|null}]}`.
/// `"networks": [{"name": s, "mcc": N, "mnc": N, "via": s|null, "brew": {..}|null, "remove": bool}]`
/// adds, changes or removes networks (`[networks.<name>]`; `brew` = the network's own Brew server:
/// host, port, tls, username, password, an empty password keeps the saved one), and a cell's `"network": s` binds it (cell 0: the root `network` key). The first
/// network added to a classic config turns it into `[networks]`: `[net_info]` and `[brew]` become
/// the network `home`; networks can only be added or changed with Multi Network on, and a
/// `[networks]` left with only the primary network goes back to the classic form.
/// `"multi_network_enabled": bool` sets `[multi_network] enabled` (the switch on the Networks
/// card); off also removes `[networks]` (see [`collapse_networks`]), the visitor ranges stay.
/// `"telemetry": {..}` and `"command": {..}` set the `[telemetry]` / `[command]` links (see
/// [`apply_link_section`]).
/// Every key is optional; for a cell, `location_area: null` (extra cells only) inherits the
/// primary's and `neighbours: null` (extra cells only) drops the cell's own list.
pub fn apply_roaming(original: &str, body: &JsonValue) -> Result<String, String> {
    let obj = body.as_object().ok_or_else(|| "body must be a JSON object".to_string())?;
    let mut table: Table = toml::from_str(original).map_err(|e| format!("config does not parse: {e}"))?;
    {
        let cell_info = table_mut(&mut table, "cell_info")?;
        if let Some(r) = obj.get("reselect") {
            let r = r.as_object().ok_or_else(|| "reselect must be an object".to_string())?;
            let section = table_mut(cell_info, "cell_reselect")?;
            for key in RESELECT_KEYS {
                if let Some(v) = r.get(*key) {
                    let db = int_in(v, key, 0, 30)?;
                    if db % 2 != 0 {
                        return Err(format!("{key} must be a multiple of 2 dB"));
                    }
                    section.insert(key.to_string(), TomlValue::Integer(db));
                }
            }
        }
        if let Some(v) = obj.get("rxlev_access_min_dbm") {
            if v.is_null() {
                cell_info.remove("rxlev_access_min_dbm");
            } else {
                let dbm = int_in(v, "rxlev_access_min_dbm", -125, -50)?;
                if dbm % 5 != 0 {
                    return Err("rxlev_access_min_dbm must be in 5 dB steps".into());
                }
                cell_info.insert("rxlev_access_min_dbm".into(), TomlValue::Integer(dbm));
            }
        }
        if let Some(v) = obj.get("migration") {
            let on = v.as_bool().ok_or_else(|| "migration must be true/false".to_string())?;
            if on {
                cell_info.insert("migration".into(), TomlValue::Boolean(true));
            } else {
                cell_info.remove("migration");
            }
        }
        if let Some(v) = obj.get("presence_check_secs") {
            cell_info.insert("presence_check_secs".into(), TomlValue::Integer(int_in(v, "presence_check_secs", 0, 3600)?));
        }
    }

    if let Some(v) = obj.get("multi_network_enabled") {
        let on = v.as_bool().ok_or_else(|| "multi_network_enabled must be true/false".to_string())?;
        // The switch; the visitor ranges in the section stay as they are. Off also takes the
        // networks out: the primary one goes back to [net_info] + [brew].
        table_mut(&mut table, "multi_network")?.insert("enabled".into(), TomlValue::Boolean(on));
        if !on {
            collapse_networks(&mut table);
        }
    }

    if let Some(list) = obj.get("networks") {
        apply_networks(&mut table, list)?;
    }

    if let Some(list) = obj.get("reregister") {
        apply_reregister(&mut table, list)?;
    }

    for key in ["telemetry", "command"] {
        if let Some(v) = obj.get(key) {
            apply_link_section(&mut table, key, v)?;
        }
    }

    for c in obj.get("cells").and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or_default() {
        let id = c
            .get("id")
            .and_then(|v| v.as_u64())
            .and_then(|v| u8::try_from(v).ok())
            .ok_or_else(|| "cells[].id is required".to_string())?;
        let what = format!("cell {id}");
        if let Some(v) = c.get("network") {
            let name = v.as_str().ok_or_else(|| format!("{what} network must be a name"))?;
            // After a conversion in this same save the implicit network is called `home`.
            let has = |n: &str| table.get("networks").and_then(|t| t.as_table()).is_some_and(|t| t.contains_key(n));
            let name = if name == tetra_config::bluestation::DEFAULT_NETWORK && !has(name) && has(CONVERTED_HOME) { CONVERTED_HOME } else { name };
            let known = has(name);
            if !known {
                if name != tetra_config::bluestation::DEFAULT_NETWORK {
                    return Err(format!("{what}: no network {name:?}"));
                }
            } else if id == 0 {
                table.insert("network".into(), TomlValue::String(name.to_string()));
            } else {
                let entry = extra_cell_entry_mut(&mut table, id).ok_or_else(|| format!("{what} is not in the config"))?;
                entry.insert("network".into(), TomlValue::String(name.to_string()));
            }
        }
        let cell_info = if id == 0 {
            table_mut(&mut table, "cell_info")?
        } else {
            let entry = extra_cell_entry_mut(&mut table, id).ok_or_else(|| format!("{what} is not in the config"))?;
            table_mut(entry, "cell_info")?
        };
        if let Some(v) = c.get("location_area") {
            if v.is_null() {
                if id == 0 {
                    return Err("the primary cell needs a location_area".into());
                }
                cell_info.remove("location_area");
            } else {
                cell_info.insert("location_area".into(), TomlValue::Integer(int_in(v, &format!("{what} location_area"), 0, 16383)?));
            }
        }
        if let Some(v) = c.get("neighbours") {
            if v.is_null() || (id == 0 && v.as_array().is_some_and(|a| a.is_empty())) {
                cell_info.remove("neighbor_cells_ca");
            } else {
                cell_info.insert("neighbor_cells_ca".into(), neighbour_list(v, &format!("{what} neighbours"))?);
            }
        }
    }

    collapse_single_network(&mut table);
    let text = super::profiles::render_keeping_comments(original, &table)?;
    let mut cfg = parsing::from_toml_str(&text).map_err(|e| format!("resulting config does not parse: {e}"))?;
    // Refuse an unavailable new selection, but keep a previously chosen mode
    // suspended when the operator changes to an incompatible network.
    if obj.get("command").is_some_and(|cmd| {
        cmd.get("automatic").and_then(|v| v.as_bool()) == Some(true) && cmd.get("enabled").and_then(|v| v.as_bool()) != Some(false)
    }) && cfg.control.is_none() {
        return Err("command: automatic mode needs a primary Brew login with TLS".into());
    }
    if obj.get("telemetry").is_some_and(|tel| {
        tel.get("automatic").and_then(|v| v.as_bool()) == Some(true) && tel.get("enabled").and_then(|v| v.as_bool()) != Some(false)
    }) && cfg.telemetry.is_none() {
        return Err("telemetry: automatic mode needs a primary Brew login with TLS".into());
    }
    cfg.validate().map_err(|e| format!("resulting config is invalid: {e}"))?;
    // What the cells will broadcast: own list plus siblings must still fit and stay unique.
    cfg.add_sibling_neighbours();
    for (id, c, _) in cfg.cells() {
        if c.neighbor_cells_ca.iter().any(|n| n.main_carrier_number == c.main_carrier) {
            return Err(format!("cell {}: a neighbour uses the cell's own carrier", id.0));
        }
    }
    Ok(text)
}

/// `presence_check_secs` of every cell of a config (0 = off). A `[[cells]]` entry may set its own.
fn presence_by_cell(cfg: &tetra_config::bluestation::StackConfig) -> Vec<(u8, u32)> {
    cfg.cells().iter().map(|(id, c, _)| (id.0, c.presence_check_secs)).collect()
}

/// GET /api/presence-check: whether the presence check runs anywhere on this station, for the
/// notice after login. Looks at the running station and at the config file (a saved value that
/// is not applied yet counts too), on every cell (see [`presence_status_json`]), plus
/// `"answer"`: the operator's answer to the notice in `setup.json` (`null` = not answered yet,
/// `"off"`, `"keep_on"`); the notice only comes while it is `null`.
pub fn presence_check_status(config_path: &str, shared: Option<&SharedConfig>) -> JsonValue {
    let running = shared.map(|s| presence_by_cell(&s.config()));
    let configured = configured_presence(config_path);
    let mut v = presence_status_json(running.as_deref(), configured.as_deref());
    v["answer"] = json!(crate::net_dashboard::setup::read_setup_state(config_path).presence_notice);
    // What switching it off means for a radio that is gone without signing off.
    let periodic = shared.map(|s| periodic_signoff_secs(&s.config())).or_else(|| configured_config(config_path).map(|c| periodic_signoff_secs(&c)));
    v["periodic_secs"] = json!(periodic);
    v
}

/// Without the presence check, a radio that lost the connection without signing off stays
/// registered until the periodic registration check (`periodic_registration_secs`, T351) signs it
/// off: the longest interval of the cells, 0 when a cell has it off (never signed off there).
fn periodic_signoff_secs(cfg: &tetra_config::bluestation::StackConfig) -> u32 {
    let cells: Vec<u32> = cfg.cells().iter().map(|(_, c, _)| c.periodic_registration_secs).collect();
    if cells.contains(&0) { 0 } else { cells.into_iter().max().unwrap_or(0) }
}

fn configured_config(config_path: &str) -> Option<tetra_config::bluestation::StackConfig> {
    std::fs::read_to_string(config_path).ok().and_then(|t| parsing::from_toml_str(&t).ok())
}

fn configured_presence(config_path: &str) -> Option<Vec<(u8, u32)>> {
    configured_config(config_path).map(|c| presence_by_cell(&c))
}

/// After POST /api/presence-check/off was saved: remember the answer "off" when the saved config
/// really has the check off on every cell. Returns whether it was stored.
pub fn remember_presence_off(config_path: &str) -> bool {
    let off = configured_presence(config_path).is_some_and(|cells| cells.iter().all(|(_, s)| *s == 0));
    off && crate::net_dashboard::setup::set_presence_notice(config_path, Some(crate::net_dashboard::setup::PresenceNotice::Off)).is_ok()
}

/// POST /api/presence-check/answer: `{"answer": "keep_on"}` (the operator keeps the check on) or
/// `{"answer": null}` (ask again). "off" is only stored by switching the check off.
pub fn apply_presence_answer(config_path: &str, body: &JsonValue) -> Result<(), String> {
    use crate::net_dashboard::setup::{PresenceNotice, set_presence_notice};
    let answer = match body.get("answer") {
        Some(JsonValue::Null) => None,
        Some(v) if v == "keep_on" => Some(PresenceNotice::KeepOn),
        _ => return Err("answer must be \"keep_on\" or null".into()),
    };
    set_presence_notice(config_path, answer)
}

/// `{"active": bool, "secs": N, "running_secs": N|null, "configured_secs": N|null, "cells": [id, ..]}`:
/// `secs` is the shortest interval in use, the `*_secs` values the shortest per source (0 = off,
/// null = not known), `cells` the cells where either source has it on.
fn presence_status_json(running: Option<&[(u8, u32)]>, configured: Option<&[(u8, u32)]>) -> JsonValue {
    let shortest = |cells: &[(u8, u32)]| cells.iter().map(|(_, s)| *s).filter(|s| *s != 0).min().unwrap_or(0);
    let mut cells: Vec<u8> = running.into_iter().chain(configured).flatten().filter(|(_, s)| *s != 0).map(|(id, _)| *id).collect();
    cells.sort_unstable();
    cells.dedup();
    let secs = running.into_iter().chain(configured).map(shortest).filter(|s| *s != 0).min().unwrap_or(0);
    json!({
        "active": secs != 0,
        "secs": secs,
        "running_secs": running.map(shortest),
        "configured_secs": configured.map(shortest),
        "cells": cells,
    })
}

/// POST /api/presence-check/off: `presence_check_secs = 0` in `[cell_info]` and no own value in
/// any `[[cells]]` entry (they inherit the 0). Returns the new config text (validated).
pub fn presence_check_off(original: &str) -> Result<String, String> {
    let mut table: Table = toml::from_str(original).map_err(|e| format!("config does not parse: {e}"))?;
    table_mut(&mut table, "cell_info")?.insert("presence_check_secs".into(), TomlValue::Integer(0));
    for entry in table.get_mut("cells").and_then(|v| v.as_array_mut()).into_iter().flatten() {
        if let Some(cell_info) = entry.as_table_mut().and_then(|e| e.get_mut("cell_info")).and_then(|v| v.as_table_mut()) {
            cell_info.remove("presence_check_secs");
        }
    }
    let text = super::profiles::render_keeping_comments(original, &table)?;
    let cfg = parsing::from_toml_str(&text).map_err(|e| format!("resulting config does not parse: {e}"))?;
    cfg.validate().map_err(|e| format!("resulting config is invalid: {e}"))?;
    if let Some((id, secs)) = presence_by_cell(&cfg).into_iter().find(|(_, s)| *s != 0) {
        return Err(format!("cell {id} still runs the presence check ({secs} s)"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
config_version = "0.6"
stack_mode = "Bs"

[phy_io]
backend = "None"

[net_info]
mcc = 901
mnc = 9999

[cell_info]
main_carrier = 1521
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1

[brew]
host = "brew.example"
port = 3000
tls = false
username = 1000001
password = "x"

[[cells]]
id = 1

[cells.cell_info]
main_carrier = 1525
"#;

    /// BASE with Multi Network switched on (networks can only be added then).
    fn mn_base() -> String {
        format!("{BASE}\n[multi_network]\nenabled = true\n")
    }

    fn write(text: &str) -> tempfile_path::Path {
        tempfile_path::Path::new(text)
    }

    mod tempfile_path {
        pub struct Path(pub std::path::PathBuf);
        impl Path {
            pub fn new(text: &str) -> Self {
                let p = std::env::temp_dir().join(format!("roaming-test-{}-{}.toml", std::process::id(), rand_suffix()));
                std::fs::write(&p, text).unwrap();
                Path(p)
            }
            pub fn str(&self) -> &str {
                self.0.to_str().unwrap()
            }
        }
        impl Drop for Path {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        pub fn rand_suffix() -> u128 {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        }
    }

    fn neighbour(id: u8, carrier: u16) -> JsonValue {
        json!({
            "cell_identifier_ca": id,
            "cell_reselection_types_supported": 3,
            "cell_load_ca": 0,
            "main_carrier_number": carrier,
            "location_area": 2,
            "minimum_rx_access_level": 5,
            "bs_service_details": {"registration": true, "deregistration": true, "system_wide_services": true, "voice_service": true},
        })
    }

    #[test]
    fn get_shows_cells_siblings_and_effective_values() {
        let f = write(BASE);
        let v = roaming_json(f.str(), None).unwrap();
        let cells = v["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0]["global_id"], "1000001/0");
        assert_eq!(cells[1]["global_id"], "1000001/1");
        assert_eq!(cells[1]["location_area"], 1, "inherited");
        assert_eq!(cells[1]["location_area_own"], false);
        assert_eq!(cells[0]["siblings"][0]["main_carrier_number"], 1525);
        assert_eq!(cells[1]["siblings"][0]["main_carrier_number"], 1521);
        assert_eq!(cells[0]["own_list"], false);
        assert_eq!(v["reselect"]["slow_threshold_db"], 20, "default");
        assert_eq!(v["rxlev_access_min_dbm"], JsonValue::Null);
        assert_eq!(v["brew"]["configured"], true);
    }

    #[test]
    fn get_carries_the_servers_cell_directory_and_what_matching_needs() {
        let f = write(BASE);
        let cfg = parsing::from_toml_str(BASE).unwrap();
        let shared = SharedConfig::from_parts(cfg, None);
        let v = roaming_json(f.str(), Some(&shared)).unwrap();
        assert_eq!(v["directory"], JsonValue::Null, "nothing from the server yet");
        assert_eq!((v["mcc"].as_u64(), v["mnc"].as_u64()), (Some(901), Some(9999)));
        // band 4, offset 0, duplex spacing 4: (4 << 6) | (4 << 1)
        assert_eq!(v["cells"][0]["carrier_ext"], 264);
        assert_eq!(v["cells"][0]["rxlev_access_min_dbm"], -110, "effective value");
        assert!(v["brew"]["extensions"].as_array().unwrap().iter().any(|e| e["name"] == "cell-directory"));
        assert!(v["brew"]["extensions"].as_array().unwrap().iter().any(|e| e["name"] == "group-access"), "shown as a server feature");
        assert!(v["brew"]["extensions"].as_array().unwrap().iter().any(|e| e["name"] == "issi-check"), "Multi Network ISSI check shown too");
        assert!(v["brew"]["extensions"].as_array().unwrap().iter().any(|e| e["name"] == "mni"), "Multi Network visitors shown too");

        shared.state_write().brew_cell_directory = Some(vec![tetra_config::bluestation::BrewDirectoryCell {
            id: "1000002/0".into(),
            station: "1000002".into(),
            cell: 0,
            online: true,
            last_seen_ms: None,
            mcc: 901,
            mnc: 9999,
            carrier: 1530,
            carrier_ext: 264,
            location_area: 2,
            ms_txpwr_max_dbm: Some(30),
            rxlev_access_min_dbm: Some(-100),
            service_details: None,
            neighbours: Some(vec![]),
        }]);
        let v = roaming_json(f.str(), Some(&shared)).unwrap();
        assert_eq!(v["directory"][0]["id"], "1000002/0");
        assert_eq!(v["directory"][0]["rxlev_access_min_dbm"], -100);
        assert_eq!(v["directory"][0]["neighbours"], json!([]));
    }

    /// The presence check takes 0 (off) to 3600 s, the range the station reads; a body
    /// without the value leaves the config as it is (absent = off).
    #[test]
    fn presence_check_takes_0_to_3600_and_is_off_when_absent() {
        let cfg = |text: &str| parsing::from_toml_str(text).unwrap();
        assert_eq!(cfg(BASE).cell.presence_check_secs, 0, "absent = off");
        let untouched = apply_roaming(BASE, &json!({"migration": true})).unwrap();
        assert!(!untouched.contains("presence_check_secs"), "not written when the page does not send it");
        for (value, read) in [(0, 0), (30, 30), (3600, 3600)] {
            let text = apply_roaming(BASE, &json!({"presence_check_secs": value})).unwrap();
            assert_eq!(cfg(&text).cell.presence_check_secs, read);
        }
        for bad in [-1, 3601, 86_400] {
            let err = apply_roaming(BASE, &json!({"presence_check_secs": bad})).unwrap_err();
            assert!(err.contains("presence_check_secs must be 0-3600"), "{err}");
        }
    }

    /// BASE with `presence_check_secs` set in `[cell_info]` and / or in cell 1's own `cell_info`.
    fn with_presence(primary: Option<u32>, cell1: Option<u32>) -> String {
        let mut text = BASE.to_string();
        if let Some(v) = primary {
            text = text.replace("[cell_info]\n", &format!("[cell_info]\npresence_check_secs = {v}\n"));
        }
        if let Some(v) = cell1 {
            text = text.replace("[cells.cell_info]\n", &format!("[cells.cell_info]\npresence_check_secs = {v}\n"));
        }
        text
    }

    /// The notice after login (Sebastian 2026-12-11) only comes when the check really runs: on
    /// any cell, in the running station or in the saved config.
    #[test]
    fn presence_status_is_active_only_when_a_cell_runs_the_check() {
        let status = |file: &str, running: Option<&str>| {
            let f = write(file);
            let shared = running.map(|t| SharedConfig::from_parts(parsing::from_toml_str(t).unwrap(), None));
            presence_check_status(f.str(), shared.as_ref())
        };
        let off = status(BASE, Some(BASE));
        assert_eq!(off["active"], false, "{off}");
        assert_eq!((off["secs"].as_u64(), off["running_secs"].as_u64(), off["configured_secs"].as_u64()), (Some(0), Some(0), Some(0)));
        assert_eq!(off["cells"], json!([]));
        let zero = with_presence(Some(0), None);
        assert_eq!(status(&zero, Some(&zero))["active"], false, "an explicit 0 is off");

        let on = with_presence(Some(30), None);
        let v = status(&on, Some(&on));
        assert_eq!(v["active"], true, "{v}");
        assert_eq!(v["secs"], 30);
        assert_eq!(v["cells"], json!([0, 1]), "cell 1 inherits the primary's value");

        let only_cell1 = with_presence(None, Some(45));
        let v = status(&only_cell1, Some(&only_cell1));
        assert_eq!((v["active"].as_bool(), v["secs"].as_u64()), (Some(true), Some(45)), "{v}");
        assert_eq!(v["cells"], json!([1]));

        let v = status(&on, Some(BASE));
        assert_eq!(v["active"], true, "saved but not applied yet: {v}");
        assert_eq!((v["running_secs"].as_u64(), v["configured_secs"].as_u64()), (Some(0), Some(30)));
        let v = status(BASE, Some(&on));
        assert_eq!(v["active"], true, "still running although the file says off: {v}");
        assert_eq!((v["running_secs"].as_u64(), v["configured_secs"].as_u64()), (Some(30), Some(0)));

        let v = status(&on, None);
        assert_eq!((v["active"].as_bool(), v["running_secs"].clone()), (Some(true), JsonValue::Null), "no running config: the file decides");
        let v = presence_check_status("/nonexistent/config.toml", None);
        assert_eq!(v["active"], false, "nothing known, nothing shown: {v}");
    }

    /// The warning says when a radio that is gone without signing off is signed off once the
    /// check is off (Sebastian 2026-12-12): the periodic registration interval, from the config.
    #[test]
    fn presence_status_names_the_periodic_registration_interval() {
        let status = |file: &str, running: Option<&str>| {
            let f = write(file);
            let shared = running.map(|t| SharedConfig::from_parts(parsing::from_toml_str(t).unwrap(), None));
            presence_check_status(f.str(), shared.as_ref())["periodic_secs"].clone()
        };
        let periodic = |primary: u32, cell1: Option<u32>| {
            let mut text = with_presence(Some(30), None).replace("[cell_info]\n", &format!("[cell_info]\nperiodic_registration_secs = {primary}\n"));
            if let Some(v) = cell1 {
                text = text.replace("[cells.cell_info]\n", &format!("[cells.cell_info]\nperiodic_registration_secs = {v}\n"));
            }
            text
        };
        let on = with_presence(Some(30), None);
        assert_eq!(status(&on, Some(&on)), 3600, "default one hour");
        let p90 = periodic(5400, None);
        assert_eq!(status(&p90, Some(&p90)), 5400);
        assert_eq!(status(&on, Some(&p90)), 5400, "the running station decides");
        assert_eq!(status(&p90, None), 5400, "no running config: the file decides");
        let p0 = periodic(0, None);
        assert_eq!(status(&p0, Some(&p0)), 0, "periodic registration off: never signed off");
        let longest = periodic(1800, Some(7200));
        assert_eq!(status(&longest, Some(&longest)), 7200, "the longest cell");
        assert_eq!(presence_check_status("/nonexistent/config.toml", None)["periodic_secs"], JsonValue::Null);
    }

    #[test]
    fn presence_off_switches_every_cell_off() {
        for text in [with_presence(Some(30), None), with_presence(Some(30), Some(60)), with_presence(None, Some(45)), BASE.to_string()] {
            let out = presence_check_off(&text).unwrap();
            let cfg = parsing::from_toml_str(&out).unwrap();
            assert_eq!(presence_by_cell(&cfg), vec![(0, 0), (1, 0)], "{text}");
            assert!(out.contains("presence_check_secs = 0"), "written as off: {out}");
            assert_eq!(cfg.extra_cells[0].cell.main_carrier, 1525, "the rest stays");
            let f = write(&out);
            assert_eq!(presence_check_status(f.str(), None)["active"], false);
        }
        assert!(presence_check_off("not = [toml").unwrap_err().contains("does not parse"));
    }

    /// Sebastian 2026-12-11: the answer is kept like the first setup (`setup.json` next to the
    /// config): not answered = notice while the check is on; "off" / "keep_on" = no notice.
    #[test]
    fn presence_answer_is_stored_next_to_the_config() {
        let dir = std::env::temp_dir().join(format!("presence-answer-{}-{}", std::process::id(), tempfile_path::rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let path = config.to_str().unwrap();
        std::fs::write(&config, with_presence(Some(30), None)).unwrap();
        crate::net_dashboard::setup::mark_complete(path, false).unwrap();

        let v = presence_check_status(path, None);
        assert_eq!((v["active"].as_bool(), v["answer"].clone()), (Some(true), JsonValue::Null), "not answered yet: {v}");

        apply_presence_answer(path, &json!({"answer": "keep_on"})).unwrap();
        let v = presence_check_status(path, None);
        assert_eq!((v["active"].as_bool(), v["answer"].as_str()), (Some(true), Some("keep_on")), "{v}");
        assert!(crate::net_dashboard::setup::read_setup_state(path).setup_complete, "the first setup state stays");

        assert!(!remember_presence_off(path), "not stored while the saved config still runs the check");
        assert_eq!(presence_check_status(path, None)["answer"], "keep_on");
        std::fs::write(&config, presence_check_off(&with_presence(Some(30), Some(45))).unwrap()).unwrap();
        assert!(remember_presence_off(path));
        assert_eq!(presence_check_status(path, None)["answer"], "off");

        apply_presence_answer(path, &json!({"answer": null})).unwrap();
        assert_eq!(presence_check_status(path, None)["answer"], JsonValue::Null, "null asks again");
        for bad in [json!({"answer": "off"}), json!({"answer": 1}), json!({})] {
            assert!(apply_presence_answer(path, &bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_writes_every_roaming_setting_and_reads_back() {
        let body = json!({
            "reselect": {"slow_threshold_db": 10, "fast_threshold_db": 30, "slow_hysteresis_db": 8, "fast_hysteresis_db": 4},
            "rxlev_access_min_dbm": -100,
            "migration": true,
            "presence_check_secs": 45,
            "cells": [
                {"id": 0, "location_area": 3, "neighbours": [neighbour(5, 1530)]},
                {"id": 1, "location_area": 4, "neighbours": [neighbour(6, 1540), neighbour(7, 1541)]},
            ],
        });
        let text = apply_roaming(BASE, &body).unwrap();
        let mut cfg = parsing::from_toml_str(&text).unwrap();
        cfg.add_sibling_neighbours();
        cfg.validate().unwrap();
        let r = &cfg.cell.cell_reselect;
        assert_eq!((r.slow_threshold_db, r.fast_threshold_db, r.slow_hysteresis_db, r.fast_hysteresis_db), (10, 30, 8, 4));
        assert_eq!(cfg.cell.rxlev_access_min_dbm, -100);
        assert!(cfg.cell.migration);
        assert_eq!(cfg.cell.presence_check_secs, 45);
        assert_eq!(cfg.cell.location_area, 3);
        let carriers = |c: &tetra_config::bluestation::CfgCellInfo| c.neighbor_cells_ca.iter().map(|n| n.main_carrier_number).collect::<Vec<_>>();
        assert_eq!(carriers(&cfg.cell), vec![1530, 1525]);
        let cell1 = &cfg.extra_cells[0].cell;
        assert_eq!(cell1.location_area, 4);
        assert_eq!(carriers(cell1), vec![1540, 1541, 1521]);
        let n = &cfg.cell.neighbor_cells_ca[0];
        assert_eq!((n.cell_identifier_ca, n.cell_reselection_types_supported, n.location_area, n.minimum_rx_access_level), (5, 3, Some(2), Some(5)));
        let d = n.bs_service_details.as_ref().unwrap();
        assert!(d.registration && d.voice_service && d.system_wide_services && !d.migration);
        // The extra cell's sibling entry names the primary's other location area.
        assert_eq!(cell1.neighbor_cells_ca[2].location_area, Some(3));

        // Read back through the page's GET.
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["cells"][1]["neighbours"][1]["main_carrier_number"], 1541);
        assert_eq!(v["cells"][1]["own_list"], true);
        assert_eq!(v["rxlev_access_min_dbm"], -100);

        // Back to defaults: inherited LA, no own lists, default access level, no migration.
        let reset = json!({
            "rxlev_access_min_dbm": null,
            "migration": false,
            "cells": [{"id": 0, "neighbours": []}, {"id": 1, "location_area": null, "neighbours": null}],
        });
        let text = apply_roaming(&text, &reset).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert!(cfg.cell.neighbor_cells_ca.is_empty() && cfg.extra_cells[0].cell.neighbor_cells_ca.is_empty());
        assert_eq!(cfg.extra_cells[0].cell.location_area, 3);
        assert!(!text.contains("rxlev_access_min_dbm") && !text.contains("migration"));
    }

    /// The Multi Network switch writes `[multi_network] enabled` and keeps the rest of the
    /// section; while on, the page reports migration as automatic.
    #[test]
    fn multi_network_switch_turns_the_section_on_and_off() {
        let on = apply_roaming(BASE, &json!({"multi_network_enabled": true})).unwrap();
        let cfg = parsing::from_toml_str(&on).unwrap();
        assert!(cfg.multi_network.enabled && !cfg.cell.migration && cfg.migration_supported());
        let v = roaming_json(write(&on).str(), None).unwrap();
        assert_eq!((v["multi_network_enabled"].clone(), v["migration_auto"].clone()), (json!(true), json!(true)));
        assert_eq!(v["service_details"]["migration"], true);

        let with_list = format!("{BASE}\n[multi_network]\nenabled = true\nnetworks = [{{ mcc = 901, mnc = 1234 }}]\n");
        let off = apply_roaming(&with_list, &json!({"multi_network_enabled": false})).unwrap();
        let cfg = parsing::from_toml_str(&off).unwrap();
        assert!(!cfg.multi_network.enabled && !cfg.migration_supported());
        assert_eq!(cfg.multi_network.networks.len(), 1, "networks kept");
        assert!(apply_roaming(BASE, &json!({"multi_network_enabled": 1})).is_err());
    }

    /// The networks the Brew server reported are passed to the page, and each network is
    /// checked against them: a `via` network the server does not link to cannot be routed.
    #[test]
    fn networks_are_checked_against_the_servers_list() {
        use tetra_config::bluestation::{BrewNetwork, Mni};
        let body = json!({
            "networks": [{"name": "tp", "mcc": 901, "mnc": 1638, "via": "home"}],
            "cells": [{"id": 0, "network": "default"}, {"id": 1, "network": "tp"}],
        });
        let mut text = apply_roaming(&mn_base(), &body).unwrap();
        // Two more networks via home, each with a cell (every network needs one).
        for (id, net, mnc, carrier) in [(2, "lab", 1234, 1545), (3, "x", 77, 1549)] {
            text.push_str(&format!("\n[networks.{net}]\nmcc = 901\nmnc = {mnc}\nvia = \"home\"\n"));
            text.push_str(&format!("\n[[cells]]\nid = {id}\nnetwork = \"{net}\"\n[cells.cell_info]\nmain_carrier = {carrier}\n"));
        }
        parsing::from_toml_str(&text).unwrap();
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert!(v["server_networks"].is_null() && v["networks"][0]["server_check"].is_null(), "no list yet");

        let shared = SharedConfig::from_parts(parsing::from_toml_str(&text).unwrap(), None);
        let own = Mni { mcc: 901, mnc: 9999 };
        shared.state_write().multi_network.server = Some((own, vec![
            BrewNetwork { mni: Mni { mcc: 901, mnc: 1638 }, name: "TetraPack".into(), up: true },
            BrewNetwork { mni: Mni { mcc: 901, mnc: 1234 }, name: "Lab".into(), up: false },
        ]));
        let v = roaming_json(f.str(), Some(&shared)).unwrap();
        assert_eq!(v["server_networks"]["this"], json!({"mcc": 901, "mnc": 9999}));
        assert_eq!(v["server_networks"]["networks"][0], json!({"name": "TetraPack", "mcc": 901, "mnc": 1638, "up": true}));
        let check = |name: &str| v["networks"].as_array().unwrap().iter().find(|n| n["name"] == name).unwrap()["server_check"].clone();
        assert_eq!(check("home"), json!("ok"), "home has the server's own MNI");
        assert_eq!(check("tp"), json!("ok"));
        assert_eq!(check("lab"), json!("down"));
        assert_eq!(check("x"), json!("unknown"));

        shared.state_write().multi_network.server = Some((Mni { mcc: 204, mnc: 1337 }, vec![]));
        let v = roaming_json(f.str(), Some(&shared)).unwrap();
        let home = v["networks"].as_array().unwrap().iter().find(|n| n["name"] == "home").unwrap()["server_check"].clone();
        assert_eq!(home, json!("not_server_network"));
    }

    /// The first network added turns a classic config into `[networks]` (the Brew link goes with
    /// the converted `home` network), a cell is bound to it, and it is reached via `home`.
    #[test]
    fn networks_are_added_bound_and_removed() {
        let body = json!({
            "networks": [{"name": "tp", "mcc": 901, "mnc": 1638, "via": "home"}],
            "cells": [{"id": 0, "network": "default"}, {"id": 1, "network": "tp"}],
        });
        let text = apply_roaming(&mn_base(), &body).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert!(cfg.networks_explicit && !text.contains("\n[brew]"), "{text}");
        assert_eq!(cfg.network, "home");
        assert_eq!(cfg.network("home").unwrap().brew.as_ref().unwrap().host, "brew.example");
        let tp = cfg.network("tp").unwrap();
        assert_eq!((tp.net.mcc, tp.net.mnc, tp.via.as_deref()), (901, 1638, Some("home")));
        assert_eq!(cfg.network_of_cell(CellId(1)).name, "tp");
        let cell = cfg.for_extra_cell(CellId(1)).unwrap();
        assert!(cell.mni_enabled() && !cell.is_site_linked());

        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["cells"][1]["network"], "tp");
        assert_eq!(v["networks"].as_array().unwrap().iter().find(|n| n["name"] == "tp").unwrap()["mode"], "via");
        assert_eq!(v["networks"].as_array().unwrap().iter().find(|n| n["name"] == "home").unwrap()["mode"], "core");

        // Back: the cell to home, the network removed.
        // Only home is left, so [networks] goes back to [net_info] + [brew].
        let text = apply_roaming(&text, &json!({"networks": [{"name": "tp", "remove": true}], "cells": [{"id": 1, "network": "home"}]})).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert!(!cfg.networks_explicit && !text.contains("[networks") && !text.contains("network ="), "{text}");
        assert_eq!(cfg.brew.as_ref().unwrap().host, "brew.example", "the link is back in [brew]");

        for bad in [
            json!({"networks": [{"name": "bad name", "mcc": 1, "mnc": 1}]}),
            json!({"networks": [{"name": "x", "mcc": 1024, "mnc": 1}]}),
            json!({"cells": [{"id": 1, "network": "nowhere"}]}),
            json!({"networks": [{"name": "tp", "mcc": 901, "mnc": 1638, "via": "nowhere"}]}),
            json!({"networks": [{"name": "tp", "mcc": 901, "mnc": 9999}], "cells": [{"id": 1, "network": "tp"}]}),
        ] {
            assert!(apply_roaming(&mn_base(), &bad).is_err(), "{bad}");
        }
    }

    /// A network with its own Brew server (PR #38's `[networks.<name>.brew]`) can be added on
    /// the page too; an empty password on a later save keeps the saved one.
    #[test]
    fn a_network_with_its_own_brew_server_is_added() {
        let brew = json!({"host": "core.example.org", "port": 443, "tls": true, "username": 1000002, "password": "pw"});
        let body = json!({
            "networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "via": null, "brew": brew}],
            "cells": [{"id": 0, "network": "default"}, {"id": 1, "network": "lab"}],
        });
        let text = apply_roaming(&mn_base(), &body).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        let lab = cfg.network("lab").unwrap();
        let b = lab.brew.as_ref().expect("own brew link");
        assert_eq!((b.host.as_str(), b.port, b.tls, lab.via.as_deref()), ("core.example.org", 443, true, None));
        assert_eq!(b.username.as_deref(), Some("1000002"));
        assert_eq!(cfg.network("home").unwrap().brew.as_ref().unwrap().host, "brew.example", "home keeps its link");
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["networks"].as_array().unwrap().iter().find(|n| n["name"] == "lab").unwrap()["mode"], "core");

        // The saved login stays with this network's destination.
        let mut again = json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "brew": brew}]});
        again["networks"][0]["brew"]["password"] = json!("");
        assert!(apply_roaming(&text, &again).unwrap().contains("password = \"pw\""));
        again["networks"][0]["brew"]["host"] = json!("core2.example.org");
        assert!(apply_roaming(&text, &again).unwrap_err().contains("brew.password"));
        again["networks"][0]["brew"]["password"] = json!("pw2");
        let text = apply_roaming(&text, &again).unwrap();
        assert!(text.contains("core2.example.org") && text.contains("password = \"pw2\""), "{text}");

        for bad in [
            json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "via": "home", "brew": brew}]}),
            json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "brew": {"host": "", "username": 1, "password": "x"}}]}),
            json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "brew": {"host": "h", "port": 0, "username": 1, "password": "x"}}]}),
            json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "brew": {"host": "h", "username": 1, "password": ""}}]}),
            json!({"networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "brew": {"host": "h", "password": "x"}}]}),
        ] {
            assert!(apply_roaming(&mn_base(), &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reregistration_is_set_per_network_with_its_own_brew_server() {
        // Classic station: the one network's [brew].
        let text = apply_roaming(BASE, &json!({"reregister": [{"network": "default", "minutes": 30}]})).unwrap();
        assert_eq!(parsing::from_toml_str(&text).unwrap().brew.as_ref().unwrap().reregister_minutes, 30);
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["networks"][0]["reregister_minutes"], 30);
        let off = apply_roaming(&text, &json!({"reregister": [{"network": "default", "minutes": 0}]})).unwrap();
        assert!(!off.contains("reregister_minutes"), "{off}");

        // Several networks: each its own.
        let brew = json!({"host": "core.example.org", "port": 443, "tls": true, "username": 1000002, "password": "pw"});
        let body = json!({
            "networks": [{"name": "lab", "mcc": 901, "mnc": 1234, "via": null, "brew": brew}],
            "cells": [{"id": 0, "network": "default"}, {"id": 1, "network": "lab"}],
            "reregister": [{"network": "home", "minutes": 10}, {"network": "lab", "minutes": 600}],
        });
        let text = apply_roaming(&mn_base(), &body).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert_eq!(cfg.network("home").unwrap().brew.as_ref().unwrap().reregister_minutes, 10);
        assert_eq!(cfg.network("lab").unwrap().brew.as_ref().unwrap().reregister_minutes, 600);
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        let net = |name: &str| v["networks"].as_array().unwrap().iter().find(|n| n["name"] == name).unwrap()["reregister_minutes"].clone();
        assert_eq!((net("home"), net("lab")), (json!(10), json!(600)));

        for bad in [
            json!({"reregister": [{"network": "home", "minutes": 5}]}),
            json!({"reregister": [{"network": "home", "minutes": 601}]}),
            json!({"reregister": [{"network": "nowhere", "minutes": 30}]}),
        ] {
            assert!(apply_roaming(&text, &bad).is_err(), "{bad}");
        }
    }

    /// Multi Network off: networks cannot be added, and switching it off takes `[networks]`
    /// out again (the primary network's MCC / MNC and Brew link go back to the root).
    #[test]
    fn multi_network_off_removes_the_networks() {
        let add = json!({
            "networks": [{"name": "tp", "mcc": 901, "mnc": 1638, "via": "home"}],
            "cells": [{"id": 0, "network": "default"}, {"id": 1, "network": "tp"}],
        });
        let err = apply_roaming(BASE, &add).unwrap_err();
        assert!(err.contains("Multi Network on"), "{err}");

        let mut add = add;
        add["networks"].as_array_mut().unwrap().push(json!({"name": "home", "mnc": 4242}));
        let text = apply_roaming(&mn_base(), &add).unwrap();
        assert!(parsing::from_toml_str(&text).unwrap().networks_explicit);
        let off = apply_roaming(&text, &json!({"multi_network_enabled": false})).unwrap();
        let cfg = parsing::from_toml_str(&off).unwrap();
        assert!(!cfg.multi_network.enabled && !cfg.networks_explicit, "{off}");
        assert!(!off.contains("[networks") && !off.contains("network ="), "{off}");
        assert_eq!((cfg.net.mcc, cfg.net.mnc), (901, 4242), "home's MNC back in [net_info]");
        assert_eq!(cfg.brew.as_ref().unwrap().host, "brew.example");
        assert_eq!(cfg.networks.len(), 1);
    }

    #[test]
    fn automatic_control_and_telemetry_modes_do_not_touch_each_other() {
        let base = BASE.replace("tls = false", "tls = true");
        let auto = json!({"enabled": true, "automatic": true});
        let manual = json!({"enabled": true, "automatic": false, "host": "manual.example", "port": 9443, "use_tls": true});
        let both = apply_roaming(&base, &json!({"telemetry": manual, "command": auto})).unwrap();
        let cfg = parsing::from_toml_str(&both).unwrap();
        let control = cfg.control.unwrap();
        assert!(control.automatic && !control.fleet_control && control.use_tls);
        assert_eq!(control.port, 3000);
        assert_eq!(cfg.telemetry.unwrap().host, "manual.example");
        let table: Table = toml::from_str(&both).unwrap();
        let section = table["command"].as_table().unwrap();
        assert_eq!(section.len(), 1);
        assert_eq!(section["automatic"].as_bool(), Some(true));
        let only_control = apply_roaming(&both, &json!({"telemetry": {"enabled": false}})).unwrap();
        let cfg = parsing::from_toml_str(&only_control).unwrap();
        assert!(cfg.control.unwrap().automatic && cfg.telemetry.is_none());
        let only_telemetry = apply_roaming(&both, &json!({"command": {"enabled": false, "automatic": true}})).unwrap();
        let cfg = parsing::from_toml_str(&only_telemetry).unwrap();
        assert!(cfg.control.is_none());
        assert_eq!(cfg.telemetry.unwrap().host, "manual.example");
    }

    #[test]
    fn automatic_command_preserves_manual_settings_and_never_uses_them_as_fallback() {
        let base = BASE.replace("tls = false", "tls = true");
        let manual = json!({"command":{"enabled":true,"host":"manual.example","port":9443,"username":"u","password":"manual-secret"}});
        let auto = json!({"command":{"enabled":true,"automatic":true}});
        let original = apply_roaming(&base, &manual).unwrap();
        let text = apply_roaming(&original, &auto).unwrap();
        let c = parsing::from_toml_str(&text).unwrap().control.unwrap();
        assert_eq!((c.host.as_str(), c.port, c.use_tls), ("brew.example", 3000, true));
        assert!(c.automatic && !c.fleet_control);
        let s = roaming_json(write(&text).str(), None).unwrap();
        assert_eq!(s["command"]["automatic"], true);
        assert_eq!(s["command"]["host"], "manual.example");
        assert!(!s.to_string().contains("manual-secret"));
        let off = apply_roaming(&text, &json!({"command":{"enabled":false}})).unwrap();
        assert!(parsing::from_toml_str(&off).unwrap().control.is_none());
        let mut back = manual;
        back["command"]["password"] = json!("");
        let back = apply_roaming(&off, &back).unwrap();
        let c = parsing::from_toml_str(&back).unwrap().control.unwrap();
        assert!(!c.automatic && c.host == "manual.example" && c.credentials.unwrap().1.as_ref() == "manual-secret");
        assert!(apply_roaming(BASE, &auto).is_err());
        assert!(apply_roaming(&base, &json!({"command":{"automatic":true,"host":"bad.example"}})).is_err());
        assert!(apply_roaming(&base, &json!({"command":{"automatic":"true"}})).is_err());
    }

    #[test]
    fn telemetry_and_command_are_saved_switched_and_read_back_without_password() {
        // Nothing configured: both null.
        let f = write(BASE);
        let v = roaming_json(f.str(), None).unwrap();
        assert!(v["telemetry"].is_null() && v["command"].is_null());

        let body = json!({
            "telemetry": {"enabled": true, "host": " telemetry.example ", "port": 443, "use_tls": true, "username": "1000001",
                "password": "tele-secret", "site_name": "Vienna", "latitude": 48.2082, "longitude": 16.3738},
            "command": {"enabled": true, "host": "control.example", "port": 8443, "use_tls": false, "username": "1000002", "password": "ctl-secret"},
        });
        let text = apply_roaming(BASE, &body).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        let t = cfg.telemetry.as_ref().expect("telemetry on");
        assert_eq!((t.host.as_str(), t.port, t.use_tls), ("telemetry.example", 443, true));
        assert_eq!(
            t.credentials.as_ref().map(|(user, password)| (user.as_str(), password.as_ref())),
            Some(("1000001", "tele-secret")),
        );
        assert_eq!(t.site_name.as_deref(), Some("Vienna"));
        assert_eq!(t.site_location, Some((48.2082, 16.3738)));
        let c = cfg.control.as_ref().expect("command on");
        assert_eq!((c.host.as_str(), c.port, c.use_tls), ("control.example", 8443, false));
        assert_eq!(c.credentials.as_ref().map(|(u, p)| (u.as_str(), p.as_ref())), Some(("1000002", "ctl-secret")));

        // The page's GET shows the values but never a password.
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["telemetry"]["host"], "telemetry.example");
        assert_eq!(v["telemetry"]["latitude"], 48.2082);
        assert_eq!(v["telemetry"]["password_set"], true);
        assert_eq!(v["command"]["port"], 8443);
        assert!(!v.to_string().contains("secret"), "a password left the station: {v}");

        // Switched off with an empty password: values and the saved password stay, nothing connects.
        let off = json!({
            "telemetry": {"enabled": false, "host": "telemetry.example", "port": 443, "use_tls": true, "username": "1000001", "password": "",
                "site_name": "Vienna", "latitude": 48.2082, "longitude": 16.3738},
            "command": {"enabled": false, "host": "control.example", "port": 8443, "use_tls": false, "username": "1000002", "password": ""},
        });
        let text = apply_roaming(&text, &off).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert!(cfg.telemetry.is_none() && cfg.control.is_none());
        assert!(text.contains("tele-secret") && text.contains("ctl-secret"));
        let f = write(&text);
        let v = roaming_json(f.str(), None).unwrap();
        assert_eq!(v["telemetry"]["enabled"], false);
        assert_eq!(v["command"]["host"], "control.example");

        // Back on: the saved password is used again.
        let on = json!({"command": {"enabled": true, "host": "control.example", "port": 8443, "use_tls": false, "username": "1000002", "password": ""}});
        let text = apply_roaming(&text, &on).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        assert_eq!(cfg.control.unwrap().credentials.unwrap().1.as_ref(), "ctl-secret");

        // No login and no position; off with nothing filled in removes the section.
        let plain = json!({
            "telemetry": {"enabled": true, "host": "telemetry.example", "port": 443, "use_tls": true, "username": "", "password": "",
                "site_name": "", "latitude": null, "longitude": null},
            "command": {"enabled": false, "host": "", "port": 443},
        });
        let text = apply_roaming(&text, &plain).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        let t = cfg.telemetry.unwrap();
        assert!(t.credentials.is_none() && t.site_location.is_none() && t.site_name.is_none());
        assert!(cfg.control.is_none() && !text.contains("[command]") && !text.contains("ctl-secret"));
    }

    #[test]
    fn automatic_telemetry_uses_the_brew_login_and_builds_no_receiver_in() {
        use tetra_config::bluestation::{AutoLink, LinkAnnounce};
        let state = |text: &str| roaming_json(write(text).str(), None).unwrap();
        let auto = json!({"telemetry": {"enabled": true, "automatic": true}});
        // Without a Brew login over TLS there is no login an automatic link could send.
        assert!(apply_roaming(BASE, &auto).is_err());
        assert!(apply_roaming(&BASE.replace("tls = false", "tls = true").replace("password = \"x\"", "password = \"\""), &auto).is_err());
        // Whatever the Brew server is (the last one is the host an upstream build once had wired in).
        for host in ["brew.example", "core.tetrapack.online", "core.hamtetra.pt"] {
            let base = BASE.replace("brew.example", host).replace("tls = false", "tls = true")
                .replace("password = \"x\"", "password = \"synthetic-brew-secret\"");
            let before = state(&base);
            assert!(before["telemetry"].is_null(), "{host}");
            let text = apply_roaming(&base, &auto).unwrap();
            let table: Table = toml::from_str(&text).unwrap();
            assert_eq!(table["telemetry"].as_table().unwrap().len(), 1, "{host}: only the mode is written");
            let cfg = parsing::from_toml_str(&text).unwrap();
            let t = cfg.telemetry.clone().unwrap();
            assert!(t.automatic && t.use_tls && t.ca_cert.is_none());
            assert_eq!(t.brew_login(), Some((host, 3000, "1000001")));
            // The mode alone connects nowhere: only the Brew server's answer gives an address.
            assert_eq!(crate::auto_link::target(&cfg, &LinkAnnounce::default(), AutoLink::Telemetry), None, "{host}");
            let mut told = LinkAnnounce::default();
            told.replace(Some((host.into(), 3000, "1000001".into())), true, Some("wss://tel.example:9002/"), None);
            let target = crate::auto_link::target(&cfg, &told, AutoLink::Telemetry).unwrap();
            assert_eq!((target.host.as_str(), target.port, target.use_tls), ("tel.example", 9002, true));
            let v = state(&text);
            assert_eq!(v["telemetry"]["automatic"], true);
            assert!(v["telemetry"]["host"].is_null() && v["telemetry"]["username"].is_null());
            assert_eq!(v["fleet_control"]["links"]["telemetry"], json!({"selected": true, "state": "waiting", "url": null, "connected": false}));
            assert_eq!(v["fleet_control"]["links"]["login"], "1000001");
            assert!(!v.to_string().contains("synthetic-brew-secret"));
            // Other settings can still be saved. Off keeps the mode on file; On takes it up again.
            let other = apply_roaming(&text, &json!({"presence_check_secs": 60})).unwrap();
            assert!(parsing::from_toml_str(&other).unwrap().telemetry.unwrap().automatic);
            let off = apply_roaming(&text, &json!({"telemetry": {"enabled": false}})).unwrap();
            let table: Table = toml::from_str(&off).unwrap();
            assert_eq!(table["telemetry"]["automatic"].as_bool(), Some(true));
            assert!(parsing::from_toml_str(&off).unwrap().telemetry.is_none());
            assert_eq!(state(&off)["telemetry"]["enabled"], false);
            assert_eq!(state(&off)["fleet_control"]["links"]["telemetry"]["selected"], false);
            assert!(parsing::from_toml_str(&apply_roaming(&off, &auto).unwrap()).unwrap().telemetry.unwrap().automatic);
            // The site name and position go with both modes.
            let named = apply_roaming(&text, &json!({"telemetry": {"enabled": true, "automatic": true, "site_name": " Test ", "latitude": 10, "longitude": 20}})).unwrap();
            let t = parsing::from_toml_str(&named).unwrap().telemetry.unwrap();
            assert!(t.automatic);
            assert_eq!((t.site_name.as_deref(), t.site_location), (Some("Test"), Some((10.0, 20.0))));
            assert!(apply_roaming(&text, &json!({"telemetry": {"enabled": true, "automatic": true, "latitude": 10}})).is_err());
            // Automatic keeps a saved manual receiver on file and never falls back to it.
            let manual = json!({"telemetry": {"enabled": true, "automatic": false, "host": "manual.example", "port": 9443, "use_tls": true,
                "username": "manual-user", "password": "manual-secret"}});
            let kept = apply_roaming(&apply_roaming(&base, &manual).unwrap(), &auto).unwrap();
            let table: Table = toml::from_str(&kept).unwrap();
            assert_eq!(table["telemetry"]["host"].as_str(), Some("manual.example"));
            let cfg = parsing::from_toml_str(&kept).unwrap();
            let t = cfg.telemetry.clone().unwrap();
            assert_eq!(t.brew_login(), Some((host, 3000, "1000001")));
            assert_eq!(t.credentials.as_ref().unwrap().1.as_ref(), "synthetic-brew-secret", "the Brew login, not the manual one");
            assert_eq!(crate::auto_link::target(&cfg, &LinkAnnounce::default(), AutoLink::Telemetry), None, "{host}: no fallback");
        }
    }

    #[test]
    fn telemetry_off_keeps_the_manual_settings_and_manual_restores_them() {
        let mut manual = json!({"telemetry": {"enabled": true, "automatic": false,
            "host": "manual.example", "port": 9443, "use_tls": true, "site_name": "Test",
            "username": "manual-user", "password": "manual-secret", "latitude": 10, "longitude": 20}});
        let off = json!({"telemetry": {"enabled": false}});
        let saved = apply_roaming(BASE, &manual).unwrap();
        let disabled = apply_roaming(&saved, &off).unwrap();
        assert!(parsing::from_toml_str(&disabled).unwrap().telemetry.is_none());
        assert!(!roaming_json(write(&disabled).str(), None).unwrap().to_string().contains("manual-secret"));
        // A file in automatic mode with manual values on file: Manual takes them up again.
        let automatic = saved.replace("[telemetry]\n", "[telemetry]\nautomatic = true\n");
        assert_ne!(automatic, saved);
        assert!(parsing::from_toml_str(&automatic).unwrap().telemetry.is_none());
        manual["telemetry"]["password"] = json!("");
        for from in [&saved, &disabled, &automatic] {
            let restored = apply_roaming(from, &manual).unwrap();
            let table: Table = toml::from_str(&restored).unwrap();
            assert!(table["telemetry"].get("automatic").is_none());
            let t = parsing::from_toml_str(&restored).unwrap().telemetry.unwrap();
            assert_eq!((t.host.as_str(), t.port), ("manual.example", 9443));
            assert_eq!(t.site_location, Some((10.0, 20.0)));
            assert_eq!(t.credentials.unwrap().1.as_ref(), "manual-secret");
        }
    }

    #[test]
    fn bad_telemetry_and_command_input_is_refused() {
        let bad = [
            json!({"telemetry": {"enabled": true, "automatic": "true"}}),
            json!({"telemetry": {"enabled": true, "automatic": true, "host": "other.example"}}),
            json!({"telemetry": {"enabled": true, "automatic": true, "ca_cert": "/tmp/override"}}),
            json!({"telemetry": {"enabled": true, "host": ""}}),
            json!({"telemetry": {"enabled": true, "host": "a b", "port": 443}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 0}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 70000}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 443, "username": "u", "password": ""}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 443, "latitude": 91.0, "longitude": 16.0}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 443, "latitude": 48.2, "longitude": 181.0}}),
            json!({"telemetry": {"enabled": true, "host": "t", "port": 443, "latitude": 48.2}}),
            json!({"command": {"enabled": "yes", "host": "c", "port": 443}}),
            json!({"command": {"enabled": true, "host": "c", "port": 443, "username": "1000002"}}),
        ];
        for body in bad {
            assert!(apply_roaming(BASE, &body).is_err(), "accepted {body}");
        }
    }

    #[test]
    fn bad_input_is_refused_and_nothing_is_written() {
        let bad = [
            json!({"reselect": {"slow_threshold_db": 31}}),
            json!({"reselect": {"fast_threshold_db": 5}}),
            json!({"rxlev_access_min_dbm": -103}),
            json!({"cells": [{"id": 0, "location_area": null}]}),
            json!({"cells": [{"id": 0, "location_area": 16384}]}),
            json!({"cells": [{"id": 9, "location_area": 2}]}),
            json!({"cells": [{"id": 0, "neighbours": [neighbour(1, 1530), neighbour(1, 1531)]}]}),
            json!({"cells": [{"id": 0, "neighbours": [neighbour(1, 1521)]}]}),
            json!({"cells": [{"id": 0, "neighbours": [{"main_carrier_number": 1530}]}]}),
            json!({"cells": [{"id": 0, "neighbours": [{"cell_identifier_ca": 1, "cell_reselection_types_supported": 4, "cell_load_ca": 0, "main_carrier_number": 1530}]}]}),
            json!({"cells": [{"id": 0, "neighbours": [{"cell_identifier_ca": 1, "cell_reselection_types_supported": 1, "cell_load_ca": 0, "main_carrier_number": 1530, "colour": 1}]}]}),
            json!({"cells": [{"id": 0, "neighbours": (0..8).map(|i| neighbour(i, 1530 + i as u16)).collect::<Vec<_>>()}]}),
        ];
        for body in bad {
            assert!(apply_roaming(BASE, &body).is_err(), "accepted {body}");
        }
    }

    /// `ca_cert` from the page: set (DER or PEM, needs TLS and a readable file), kept when the
    /// page does not send it, removed when the field is empty.
    #[test]
    fn link_ca_cert_is_set_checked_kept_and_cleared() {
        let dir = std::env::temp_dir().join(format!("roaming-ca-{}-{}", std::process::id(), tempfile_path::rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let der = dir.join("ca.der");
        std::fs::write(&der, [0x30u8, 0x82, 0x01, 0x0a, 0x30, 0x82]).unwrap();
        let pem = dir.join("ca.pem");
        std::fs::write(&pem, "-----BEGIN CERTIFICATE-----\nMAMCAQA=\n-----END CERTIFICATE-----\n").unwrap();
        let junk = dir.join("junk.txt");
        std::fs::write(&junk, "hello").unwrap();
        let (der, pem, junk) = (der.to_str().unwrap(), pem.to_str().unwrap(), junk.to_str().unwrap());
        let link = |ca: JsonValue, tls: bool| json!({"command": {"enabled": true, "host": "control.example", "port": 443, "use_tls": tls, "username": "", "password": "", "ca_cert": ca}});

        // Set, with surrounding spaces trimmed: the config check and the start-up read it.
        let text = apply_roaming(BASE, &link(json!(format!(" {der} ")), true)).unwrap();
        assert_eq!(parsing::from_toml_str(&text).unwrap().control.unwrap().ca_cert.as_deref(), Some(der));
        let f = write(&text);
        assert_eq!(roaming_json(f.str(), None).unwrap()["command"]["ca_cert"], der);
        let text = apply_roaming(&text, &link(json!(pem), true)).unwrap();
        assert!(text.contains(pem), "{text}");

        // Not sent (older page or script): kept.
        let mut keep = link(JsonValue::Null, true);
        keep["command"].as_object_mut().unwrap().remove("ca_cert");
        let kept = apply_roaming(&text, &keep).unwrap();
        assert!(kept.contains(pem), "{kept}");
        // ... but a kept CA file still needs TLS.
        keep["command"]["use_tls"] = json!(false);
        assert!(apply_roaming(&text, &keep).unwrap_err().contains("needs TLS"));

        // Empty field: removed, the link trusts the system CAs again.
        let cleared = apply_roaming(&text, &link(json!(""), true)).unwrap();
        assert!(!cleared.contains("ca_cert"), "{cleared}");
        assert!(parsing::from_toml_str(&cleared).unwrap().control.unwrap().ca_cert.is_none());

        // Refused: no TLS, relative path, missing file, not a certificate.
        for (ca, tls, why) in [
            (der.to_string(), false, "needs TLS"),
            ("certs/ca.der".to_string(), true, "absolute path"),
            (format!("{der}.missing"), true, "cannot read"),
            (junk.to_string(), true, "not a DER or PEM"),
        ] {
            let err = apply_roaming(BASE, &link(json!(ca), tls)).unwrap_err();
            assert!(err.contains(why), "{ca}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
