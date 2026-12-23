//! Dashboard side of Fleet Control (see `net_control::fleet` and `Docs/fleet-control.md`).
//!
//! The switch sits under the Brew line on the Infrastructure page (above the collapsible Server
//! features list, so it is always visible), the status field in the sidebar
//! (under Health). It works at once: the config gets `[command] fleet_control`, the running
//! station's state flag changes and the control worker sends a new hello. Only when the control
//! channel is not configured yet the dashboard asks for it in a small dialog (server, port, TLS,
//! user, password); saving that writes `[command]` and restarts the service, because the control
//! channel is started at boot.

use serde_json::{Value as JsonValue, json};
use tetra_config::bluestation::{CfgControl, SharedConfig, StackConfig, parsing};
use toml::{Table, Value as TomlValue};

use crate::net_control::fleet::EXT_FLEET_CONTROL;

/// State of `[command]` in the config file.
fn command_state(table: &Table) -> &'static str {
    match table.get("command").and_then(|v| v.as_table()) {
        None => "missing",
        Some(t) if t.get("enabled").and_then(|v| v.as_bool()) == Some(false) => "off",
        Some(t) if t.get("automatic").and_then(|v| v.as_bool()) == Some(true) => "on",
        Some(t) if t.get("host").and_then(|v| v.as_str()).is_none_or(|h| h.trim().is_empty()) => "missing",
        Some(_) => "on",
    }
}

/// Fleet Control as the dashboard shows it (`/api/fleet-control`, `fleet_control` in
/// `/api/roaming`). `offered`: the Brew link or the control channel offers it; the switch is shown
/// only then. `enabled`: the switch as the running station has it. `command`: `on`, `off`
/// (`enabled = false`) or `missing`. `brew_login` pre-fills the user field of the dialog (the
/// manual server address comes only from saved manual settings). `links`: the automatic mode of
/// the telemetry and the control link (see [`crate::auto_link::status_json`]); `automatic_target`
/// is the Brew login the automatic control link belongs to, `null` when the station has none
/// (`available`: the Brew server gave this login a control address and it was not refused). No
/// secrets in either.
pub fn status_json(table: &Table, cfg: &StackConfig, shared: Option<&SharedConfig>) -> JsonValue {
    let (fc, brew_offered) = match shared {
        Some(s) => {
            let st = s.state_read();
            (st.fleet_control.clone(), st.brew_server_extensions.iter().any(|e| e == EXT_FLEET_CONTROL))
        }
        None => (Default::default(), false),
    };
    let configured = table.get("command").and_then(|v| v.as_table()).and_then(|t| t.get("fleet_control")).and_then(|v| v.as_bool()).unwrap_or(false);
    let links = crate::auto_link::status_json(table, cfg, shared);
    let target = CfgControl::from_primary_brew(cfg, false).map(|c| {
        json!({"host": c.host, "port": c.port, "use_tls": true, "available": links["control"]["state"] == "address", "url": links["control"]["url"]})
    });
    let automatic = table.get("command").and_then(|t| t.get("automatic")).and_then(|v| v.as_bool()).unwrap_or(false);
    // Both connections must offer fleet-control. A successful Brew connection alone
    // does not imply that the control socket is up or accepted the extension.
    let suspended = automatic && configured && command_state(table) == "on"
        && (!fc.connected || !fc.offered || target.as_ref().is_none_or(|t| t["available"] != true));
    json!({
        "offered": fc.offered || brew_offered,
        "control_offered": fc.connected && fc.offered,
        "auth_failed": fc.auth_failed,
        "suspended": suspended,
        "enabled": if shared.is_some() { fc.enabled } else { configured },
        "connected": fc.connected,
        "command": command_state(table),
        "automatic_target": target,
        "links": links,
        "brew_login": cfg.brew.as_ref().and_then(|b| b.username.clone()),
        "maintenance": banner_maintenance(fc.enabled && shared.is_some(), crate::net_control::fleet::maintenance(), std::time::Instant::now()),
        "live_update": crate::net_dashboard::ota_remote::live_running().map(|p| json!({"stage": p.stage.as_str(), "percent": p.percent})),
    })
}

/// GET /api/fleet-banner: only what the red maintenance banner needs. This route is open to
/// visitors without a session (login page, public overview), so it carries nothing else: no
/// server address, no login, no switch state.
pub fn banner_json(shared: Option<&SharedConfig>) -> JsonValue {
    let enabled = shared.is_some_and(|s| s.state_read().fleet_control.enabled);
    json!({
        "maintenance": banner_maintenance(enabled, crate::net_control::fleet::maintenance(), std::time::Instant::now()),
        "live_update": crate::net_dashboard::ota_remote::live_running().map(|p| json!({"stage": p.stage.as_str(), "percent": p.percent})),
    })
}

/// `maintenance` for the dashboard banner: `{by, reason, left_secs}` while the server's flag is
/// on (and Fleet Control is on), else null.
pub fn banner_maintenance(enabled: bool, m: Option<crate::net_control::fleet::Maintenance>, now: std::time::Instant) -> JsonValue {
    match m {
        Some(m) if enabled => json!({"by": m.by, "reason": m.reason, "left_secs": m.until.saturating_duration_since(now).as_secs()}),
        _ => JsonValue::Null,
    }
}

/// GET /api/fleet-control payload.
pub fn status_from_file(config_path: &str, shared: Option<&SharedConfig>) -> Result<JsonValue, String> {
    let text = std::fs::read_to_string(config_path).map_err(|e| format!("cannot read config: {e}"))?;
    let table: Table = toml::from_str(&text).map_err(|e| format!("config does not parse: {e}"))?;
    let cfg = parsing::from_toml_str(&text).map_err(|e| format!("config does not parse: {e}"))?;
    Ok(status_json(&table, &cfg, shared))
}

/// What a switch request does.
#[derive(Debug, PartialEq)]
pub enum FleetChange {
    /// The control channel is not configured: the dashboard opens the dialog. Nothing written.
    NeedCommand,
    /// Write this config. `restart`: the control channel was (re)configured, the service has to
    /// restart to connect it; otherwise the switch is applied to the running station at once.
    Write { text: String, enabled: bool, restart: bool },
}

/// POST /api/fleet-control: `command: {automatic: true}` selects the primary Brew peer.
/// For manual setup: `{"enabled": bool, "command": {host, port, use_tls, username,
/// password}?}`. An empty password there takes the Brew password (never sent to the browser),
/// as Brew and control logins are kept the same.
pub fn apply(original: &str, body: &JsonValue) -> Result<FleetChange, String> {
    let obj = body.as_object().ok_or_else(|| "body must be a JSON object".to_string())?;
    let enabled = obj.get("enabled").and_then(|v| v.as_bool()).ok_or_else(|| "enabled must be true or false".to_string())?;
    let mut table: Table = toml::from_str(original).map_err(|e| format!("config does not parse: {e}"))?;
    let mut restart = false;
    match obj.get("command").filter(|v| !v.is_null()) {
        Some(cmd) if cmd.get("automatic") == Some(&JsonValue::Bool(true)) => {
            if !enabled || cmd.as_object().is_none_or(|fields| fields.len() != 1) {
                return Err("command: automatic setup accepts only automatic = true with Fleet Control enabled".into());
            }
            let cfg = parsing::from_toml_str(original).map_err(|e| format!("config does not parse: {e}"))?;
            CfgControl::from_primary_brew(&cfg, true).ok_or("command: automatic mode needs a primary Brew login with TLS")?;
            crate::net_dashboard::roaming::apply_link_section(&mut table, "command", cmd)?;
            restart = true;
        }
        Some(cmd) => {
            if !enabled {
                return Err("command: no connection settings expected when switching off".into());
            }
            let mut cmd = cmd.as_object().ok_or_else(|| "command must be an object".to_string())?.clone();
            cmd.insert("enabled".into(), json!(true));
            let typed = cmd.get("password").and_then(|v| v.as_str()).is_some_and(|p| !p.is_empty());
            let stored = table
                .get("command")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("password"))
                .and_then(|v| v.as_str())
                .is_some_and(|p| !p.is_empty());
            let user = cmd.get("username").and_then(|v| v.as_str()).is_some_and(|u| !u.trim().is_empty());
            if user && !typed && !stored {
                // The password of the primary Brew login, from the same configuration snapshot.
                let cfg = parsing::from_toml_str(original).map_err(|e| format!("config does not parse: {e}"))?;
                let password = cfg.brew.as_ref().and_then(|b| b.password.as_ref()).filter(|p| !p.as_ref().is_empty())
                    .ok_or("command.password: no Brew password to take over, please type one")?;
                cmd.insert("password".into(), json!(password.as_ref()));
            }
            crate::net_dashboard::roaming::apply_link_section(&mut table, "command", &JsonValue::Object(cmd))?;
            restart = true;
        }
        None if enabled && command_state(&table) != "on" => return Ok(FleetChange::NeedCommand),
        None => {}
    }
    match table.get_mut("command").and_then(|v| v.as_table_mut()) {
        Some(section) if enabled => {
            section.insert("fleet_control".into(), TomlValue::Boolean(true));
        }
        Some(section) => {
            section.remove("fleet_control");
        }
        None => {} // switching off without a control channel: nothing to keep
    }
    let text = super::profiles::render_keeping_comments(original, &table)?;
    let cfg = parsing::from_toml_str(&text).map_err(|e| format!("resulting config does not parse: {e}"))?;
    if enabled && cfg.control.is_none() {
        return Err("command: no compatible control channel for this Brew profile".into());
    }
    Ok(FleetChange::Write { text, enabled, restart })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = include_str!("../../../../example_config/config.toml");

    fn with_command(extra: &str) -> String {
        format!("{BASE}\n[command]\nhost = \"brew.example\"\nport = 443\nuse_tls = true\nusername = \"1000001\"\npassword = \"pw\"\n{extra}")
    }

    fn written(c: FleetChange) -> (Table, bool, bool) {
        match c {
            FleetChange::Write { text, enabled, restart } => (toml::from_str(&text).unwrap(), enabled, restart),
            other => panic!("expected a write, got {other:?}"),
        }
    }

    #[test]
    fn switch_on_without_control_channel_asks_for_it() {
        let base = BASE.replace("[command]", "[command_unused]");
        assert_eq!(apply(&base, &json!({"enabled": true})).unwrap(), FleetChange::NeedCommand);
        let off = with_command("enabled = false\n");
        assert_eq!(apply(&off, &json!({"enabled": true})).unwrap(), FleetChange::NeedCommand);
    }

    #[test]
    fn switch_works_without_restart_when_the_channel_exists() {
        let (t, enabled, restart) = written(apply(&with_command(""), &json!({"enabled": true})).unwrap());
        assert!(enabled && !restart);
        assert_eq!(t["command"]["fleet_control"].as_bool(), Some(true));
        let on = with_command("fleet_control = true\n");
        let (t, enabled, restart) = written(apply(&on, &json!({"enabled": false})).unwrap());
        assert!(!enabled && !restart);
        assert!(t["command"].get("fleet_control").is_none());
        assert_eq!(t["command"]["host"].as_str(), Some("brew.example"), "the channel stays");
    }

    #[test]
    fn dialog_writes_the_channel_and_takes_the_brew_password() {
        let base = format!("{BASE}\n[brew]\nhost = \"brew.example.org\"\nport = 9000\ntls = false\nusername = 1000001\npassword = \"brewpw\"\n");
        // The control server is typed by hand: its address need not be the Brew server's.
        let body = json!({"enabled": true, "command": {"host": "fleet.example.org", "port": 443, "use_tls": true, "username": "1000001", "password": ""}});
        let (t, enabled, restart) = written(apply(&base, &body).unwrap());
        assert!(enabled && restart);
        let c = t["command"].as_table().unwrap();
        assert_eq!(c["host"].as_str(), Some("fleet.example.org"));
        assert_eq!(c["port"].as_integer(), Some(443));
        assert_eq!(c["use_tls"].as_bool(), Some(true));
        assert_eq!(c["username"].as_str(), Some("1000001"));
        assert_eq!(c["password"].as_str(), Some("brewpw"));
        assert_eq!(c["fleet_control"].as_bool(), Some(true));
        assert!(c.get("enabled").is_none(), "the channel is switched on");
        assert!(c.get("automatic").is_none(), "a typed server is a manual channel");
        // A typed password wins; no Brew password and none typed is refused.
        let mut typed = body.clone();
        typed["command"]["password"] = json!("own");
        let (t, ..) = written(apply(&base, &typed).unwrap());
        assert_eq!(t["command"]["password"].as_str(), Some("own"));
        assert!(apply(BASE, &body).is_err());
        assert!(apply(&base, &json!({"enabled":false, "command":body["command"]})).is_err());
        // A saved password stays with its destination: it is kept for the same one and has to
        // be typed again for another one.
        let saved = toml::to_string(&t).unwrap();
        let (kept, ..) = written(apply(&saved, &body).unwrap());
        assert_eq!(kept["command"]["password"].as_str(), Some("own"));
        for (key, value) in [("host", json!("other.example")), ("port", json!(8443)), ("use_tls", json!(false)), ("username", json!("other"))] {
            let mut other = body.clone();
            other["command"][key] = value;
            assert!(apply(&saved, &other).is_err(), "{key}");
        }
        // The server address is required.
        let mut nohost = body.clone();
        nohost["command"]["host"] = json!("");
        assert!(apply(&base, &nohost).is_err());
    }

    #[test]
    fn automatic_dialog_follows_brew_without_copying_the_login() {
        let base = format!("{BASE}\n[brew]\nhost = \"one.example\"\nport = 8443\ntls = true\nusername = 1000001\npassword = \"brew-secret\"\n");
        let request = json!({"enabled":true, "command":{"automatic":true}});
        let (table, on, restart) = written(apply(&base, &request).unwrap());
        assert!(on && restart);
        assert_eq!(table["command"].as_table().unwrap().len(), 2);
        let text = toml::to_string(&table).unwrap();
        let cfg = parsing::from_toml_str(&text).unwrap();
        let s = status_json(&table, &cfg, None);
        assert_eq!(s["command"], "on");
        assert_eq!(s["automatic_target"]["host"], "one.example");
        assert_eq!(s["automatic_target"]["port"], 8443);
        assert!(!s.to_string().contains("secret"));
        let live = SharedConfig::from_parts(cfg, None);
        // Nothing from the Brew server yet: the switch is on, the link waits.
        let s = status_json(&table, &live.config(), Some(&live));
        assert_eq!((&s["automatic_target"]["available"], &s["suspended"], &s["links"]["control"]["state"]), (&json!(false), &json!(true), &json!("waiting")));
        live.state_write().link_announce.replace(Some(("one.example".into(), 8443, "1000001".into())), true, None, Some("wss://ctl.one.example:9001/"));
        for (connected, offered, suspended) in [(false, true, true), (true, false, true), (true, true, false)] {
            {
                let mut st = live.state_write();
                st.fleet_control.connected = connected;
                st.fleet_control.offered = offered;
            }
            let s = status_json(&table, &live.config(), Some(&live));
            assert_eq!(s["automatic_target"]["available"], true);
            assert_eq!(s["automatic_target"]["url"], "wss://ctl.one.example:9001/");
            assert_eq!(s["suspended"], suspended);
        }
        let suspended = text.replace("tls = true", "tls = false");
        let suspended_cfg = parsing::from_toml_str(&suspended).unwrap();
        let state = SharedConfig::from_parts(suspended_cfg, None);
        let status = status_json(&table, &state.config(), Some(&state));
        assert_eq!(status["suspended"], true);
        let (revoked, ..) = written(apply(&suspended, &json!({"enabled":false})).unwrap());
        assert!(revoked["command"].get("fleet_control").is_none());
        let (off, on, restart) = written(apply(&text, &json!({"enabled":false})).unwrap());
        assert!(!on && !restart && off["command"]["automatic"].as_bool() == Some(true));
        assert!(off["command"].get("fleet_control").is_none());
        assert!(apply(BASE, &request).is_err());
        assert!(apply(&base.replace("tls = true", "tls = false"), &request).is_err());
        for k in ["host", "username", "password", "ca_cert", "port", "use_tls"] {
            let mut bad = request.clone();
            bad["command"][k] = json!("override");
            assert!(apply(&base, &bad).is_err());
        }
    }

    #[test]
    fn status_reports_the_command_section() {
        let cfg = parsing::from_toml_str(&with_command("fleet_control = true\n")).unwrap();
        let table: Table = toml::from_str(&with_command("fleet_control = true\n")).unwrap();
        let s = status_json(&table, &cfg, None);
        assert_eq!(s["command"], "on");
        assert_eq!(s["enabled"], true);
        assert_eq!(s["offered"], false);
        let shared = SharedConfig::from_parts(cfg, None);
        assert!(shared.state_read().fleet_control.enabled, "the running switch starts from the config");
        shared.state_write().fleet_control.offered = true;
        assert_eq!(status_json(&table, &shared.config(), Some(&shared))["offered"], true);
    }

    #[test]
    fn control_offer_and_authentication_are_separate_from_brew_discovery_and_the_public_banner() {
        let text = with_command("fleet_control = true\n");
        let table: Table = toml::from_str(&text).unwrap();
        let shared = SharedConfig::from_parts(parsing::from_toml_str(&text).unwrap(), None);
        {
            let mut state = shared.state_write();
            state.brew_server_extensions.push(EXT_FLEET_CONTROL.into());
            state.fleet_control.auth_failed = true;
        }
        let status = || status_json(&table, &shared.config(), Some(&shared));
        let rejected = status();
        assert_eq!(rejected["offered"], true);
        assert_eq!(rejected["auth_failed"], true);
        assert_eq!(rejected["control_offered"], false);
        let banner = banner_json(Some(&shared));
        assert!(banner.get("auth_failed").is_none() && banner.get("control_offered").is_none());
        for (connected, offered) in [(true, false), (false, true), (true, true)] {
            {
                let mut state = shared.state_write();
                state.fleet_control.auth_failed = false;
                state.fleet_control.connected = connected;
                state.fleet_control.offered = offered;
            }
            assert_eq!(status()["control_offered"], connected && offered);
            assert_eq!(status()["auth_failed"], false);
        }
    }

    #[test]
    fn banner_shows_maintenance_only_while_fleet_control_is_on() {
        let now = std::time::Instant::now();
        let m = crate::net_control::fleet::Maintenance { by: "admin".into(), reason: "carrier".into(), until: now + std::time::Duration::from_secs(90) };
        assert_eq!(banner_maintenance(true, Some(m.clone()), now), json!({"by": "admin", "reason": "carrier", "left_secs": 90}));
        assert_eq!(banner_maintenance(false, Some(m), now), JsonValue::Null, "switch off: no banner");
        assert_eq!(banner_maintenance(true, None, now), JsonValue::Null);
    }
}
