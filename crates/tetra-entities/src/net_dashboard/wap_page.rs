//! The WAP gateway as set on the page "WAP/Packet data": on or off, its timeslots, and what it shows. Saved in the
//! config and used at once, without a restart.

use tetra_config::bluestation::{CfgWapPage, SharedConfig};
use toml_edit::{DocumentMut, Item, TableLike, value};

const SECTION: &str = "[cell_info.wap_ip]";

const URL_MAX: usize = 300;

/// The setting that `{"brew": bool, "custom": bool, "url": string, "open": bool}` asks for. Without
/// `open` it stays as it is in `current`.
fn requested(json: &serde_json::Value, current: &CfgWapPage) -> Result<CfgWapPage, String> {
    let brew = json.get("brew").and_then(|v| v.as_bool()).unwrap_or(false);
    let open = json.get("open").and_then(|v| v.as_bool()).unwrap_or(current.open);
    let custom = json.get("custom").and_then(|v| v.as_bool()).ok_or("\"custom\" is missing")?;
    let url = json.get("url").and_then(|v| v.as_str()).ok_or("\"url\" is missing")?.trim();
    let url = match url {
        "" => String::new(),
        // The host alone is how people write it down
        url if !url.contains("://") => format!("http://{url}"),
        url => url.to_string(),
    };
    if url.is_empty() && custom {
        return Err("The address of the web page is missing".to_string());
    }
    if !url.is_empty() {
        let parsed = reqwest::Url::parse(&url).map_err(|_| "This is not a web address")?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("The address has to begin with http:// or https://".to_string());
        }
        if url.len() > URL_MAX || url.chars().any(char::is_control) {
            return Err("This is not a web address".to_string());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("Addresses with user name and password are not supported".to_string());
        }
    }
    Ok(CfgWapPage {
        brew,
        custom: custom && !brew,
        url,
        open,
    })
}

/// `[cell_info.wap_ip]` of a config as plain values, `None` without the section
fn section_of(config: &toml::Table) -> Option<&toml::Table> {
    config.get("cell_info")?.get("wap_ip")?.as_table()
}

/// `text` as a config whose `[cell_info.wap_ip]` differs from the one of `before` by `change`,
/// and nothing else
fn only_changes_the_section(text: &str, before: &toml::Table, change: impl FnOnce(&mut toml::Table)) -> bool {
    let Ok(got) = toml::from_str::<toml::Table>(text) else { return false };
    let mut expected = before.clone();
    let Some(cell) = expected.entry("cell_info").or_insert_with(|| toml::Value::Table(toml::Table::new())).as_table_mut() else { return false };
    let Some(wap) = cell.entry("wap_ip").or_insert_with(|| toml::Value::Table(toml::Table::new())).as_table_mut() else { return false };
    change(wap);
    got == expected
}

/// A commented line made a real one: `# enabled = true  # switch` becomes `enabled = true  # switch`
fn uncommented(line: &str) -> String {
    let at = line.find('#').unwrap_or(0);
    let rest = &line[at + 1..];
    format!("{}{}", &line[..at], rest.strip_prefix(' ').unwrap_or(rest))
}

/// `config` with line `at` replaced
fn with_line(lines: &[&str], at: usize, new: &str) -> String {
    let ending = &lines[at][lines[at].trim_end_matches(['\r', '\n']).len()..];
    lines.iter().enumerate().map(|(i, line)| if i == at { format!("{}{ending}", new.trim_end_matches(['\r', '\n'])) } else { line.to_string() }).collect()
}

/// `config` with a `[cell_info.wap_ip]` to write `keys` into, and with nothing else changed.
///
/// The dashboard used to add a missing section right behind the settings of `[cell_info]`. The
/// settings that the example config documents below that place then belonged to the new section,
/// and the documented `[cell_info.wap_ip]` became a second one: whoever followed the comments
/// ended up with a config the station could not read. So a config that documents the section
/// gets it there, with the documented lines of `keys` as the settings, as if typed by hand. Any
/// other config gets it at the end of the file. No other line changes its section either way.
pub(crate) fn with_section(config: &str, keys: &[&str]) -> Result<String, String> {
    let mut parsed: toml::Table = toml::from_str(config).map_err(|e| format!("config does not parse: {e}"))?;
    let mut text = config.to_string();
    if section_of(&parsed).is_none() {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let documented = lines.iter().position(|line| line.trim_start().starts_with('#') && uncommented(line).trim() == SECTION);
        let there = documented.map(|at| with_line(&lines, at, SECTION)).filter(|there| only_changes_the_section(there, &parsed, |_| {}));
        let at_the_end = || match text.trim_end_matches(['\r', '\n']) {
            "" => format!("{SECTION}\n"),
            config => format!("{config}\n\n{SECTION}\n"),
        };
        text = there.unwrap_or_else(at_the_end);
        if !only_changes_the_section(&text, &parsed, |_| {}) {
            return Err(format!("{SECTION} does not fit into this config"));
        }
        parsed = toml::from_str(&text).map_err(|e| e.to_string())?;
    }
    for key in keys {
        if section_of(&parsed).is_some_and(|wap| wap.contains_key(*key)) {
            continue;
        }
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let Some(start) = lines.iter().position(|line| line.trim() == SECTION) else { break };
        let end = lines[start + 1..].iter().position(|line| line.trim_start().starts_with('[')).map_or(lines.len(), |n| start + 1 + n);
        let is_the_key = |line: &&str| {
            let line = line.trim_start();
            line.starts_with('#') && uncommented(line).trim_start().strip_prefix(*key).is_some_and(|rest| rest.trim_start().starts_with('='))
        };
        let Some(at) = lines[start + 1..end].iter().position(|line| is_the_key(line)).map(|n| start + 1 + n) else { continue };
        let there = with_line(&lines, at, &uncommented(lines[at]));
        let mut value = None;
        if let Ok(got) = toml::from_str::<toml::Table>(&there)
            && let Some(set) = section_of(&got).and_then(|wap| wap.get(*key))
        {
            value = Some(set.clone());
        }
        let Some(value) = value else { continue };
        if only_changes_the_section(&there, &parsed, |wap| {
            wap.insert(key.to_string(), value);
        }) {
            text = there;
            parsed = toml::from_str(&text).map_err(|e| e.to_string())?;
        }
    }
    Ok(text)
}

/// `[cell_info.wap_ip]` of a config that has it
fn section(doc: &mut DocumentMut) -> Result<&mut dyn TableLike, String> {
    let wap = doc.get_mut("cell_info").and_then(|cell| cell.get_mut("wap_ip")).and_then(Item::as_table_like_mut);
    wap.ok_or_else(|| format!("{SECTION} is not a table"))
}

/// `key` of the section set to `new`; a comment behind the old value stays
fn set(wap: &mut dyn TableLike, key: &str, new: Item) {
    match wap.get_mut(key) {
        Some(Item::Value(old)) => {
            let decor = old.decor().clone();
            *old = new.into_value().expect("it is one");
            *old.decor_mut() = decor;
        }
        _ => {
            wap.insert(key, new);
        }
    }
}

/// The config text with the setting in `[cell_info.wap_ip]`, everything else as it was
fn with_page(config: &str, page: &CfgWapPage) -> Result<String, String> {
    // Versions before `brew_page` do not start with it, so it is only written where it matters
    let brew_known = toml::from_str::<toml::Table>(config).ok().is_some_and(|c| section_of(&c).is_some_and(|wap| wap.contains_key("brew_page")));
    // Nor do versions before `open_web`
    let open_known = toml::from_str::<toml::Table>(config).ok().is_some_and(|c| section_of(&c).is_some_and(|wap| wap.contains_key("open_web")));
    let mut keys: Vec<&str> = if page.brew || brew_known { vec!["brew_page", "custom_page", "custom_url"] } else { vec!["custom_page", "custom_url"] };
    if page.open || open_known {
        keys.push("open_web");
    }
    let keys = keys.as_slice();
    let mut doc: DocumentMut = with_section(config, keys)?.parse().map_err(|e| format!("config does not parse: {e}"))?;
    let wap = section(&mut doc)?;
    for (key, new) in [("brew_page", value(page.brew)), ("custom_page", value(page.custom)), ("custom_url", value(&page.url)), ("open_web", value(page.open))] {
        if keys.contains(&key) {
            set(wap, key, new);
        }
    }
    Ok(doc.to_string())
}

/// The config text with the gateway switched on or off, everything else as it was
fn with_enabled(config: &str, enabled: bool) -> Result<String, String> {
    let mut doc: DocumentMut = with_section(config, &["enabled"])?.parse().map_err(|e| format!("config does not parse: {e}"))?;
    set(section(&mut doc)?, "enabled", value(enabled));
    Ok(doc.to_string())
}

/// The config text with the most timeslots of a packet data channel, everything else as it was
fn with_timeslots(config: &str, timeslots: i64) -> Result<String, String> {
    let known = toml::from_str::<toml::Table>(config).ok().is_some_and(|c| section_of(&c).is_some_and(|wap| wap.contains_key("timeslots")));
    // Versions before `timeslots` do not start with it, and one is the default
    if timeslots == 1 && !known {
        return Ok(config.to_string());
    }
    let mut doc: DocumentMut = with_section(config, &["timeslots"])?.parse().map_err(|e| format!("config does not parse: {e}"))?;
    set(section(&mut doc)?, "timeslots", value(timeslots));
    Ok(doc.to_string())
}

/// An error of the config in one line: `line 12: duplicate key ...` for the several lines of a
/// TOML error, anything else as it is
fn brief(error: &str) -> String {
    let line = error.split("at line ").nth(1).and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next()).filter(|n| !n.is_empty());
    let what = error.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or(error);
    match line {
        Some(line) => format!("line {line}: {what}"),
        None => what.strip_prefix("config does not parse: ").unwrap_or(what).to_string(),
    }
}

/// Switches the gateway on or off (`{"enabled": bool}`): saved in the config and applied to the
/// running station as "Save and apply" does. `Ok(false)` when the station has to restart for it,
/// which only happens when the config holds other changes that wait for a restart.
pub fn switch(config: &SharedConfig, config_path: &str, body: &str) -> Result<bool, (u16, String)> {
    let json: serde_json::Value = serde_json::from_str(body.trim()).map_err(|e| (400, format!("Invalid JSON: {e}")))?;
    let enabled = json.get("enabled").and_then(|v| v.as_bool()).ok_or((400, "\"enabled\" is missing".to_string()))?;
    let original = std::fs::read_to_string(config_path).map_err(|e| (500, format!("Could not read the configuration: {e}")))?;
    let changed = with_enabled(&original, enabled).map_err(|e| (409, brief(&e)))?;
    write_and_apply(config, config_path, &changed, &format!("switched {}", if enabled { "on" } else { "off" }))
}

/// Sets the most timeslots of a packet data channel (`{"timeslots": 1 to 3}`), saved and applied like
/// [`switch`]
pub fn set_timeslots(config: &SharedConfig, config_path: &str, body: &str) -> Result<bool, (u16, String)> {
    let json: serde_json::Value = serde_json::from_str(body.trim()).map_err(|e| (400, format!("Invalid JSON: {e}")))?;
    let timeslots = json.get("timeslots").and_then(|v| v.as_i64()).filter(|n| (1..=3).contains(n)).ok_or((400, "\"timeslots\" has to be 1 to 3".to_string()))?;
    let original = std::fs::read_to_string(config_path).map_err(|e| (500, format!("Could not read the configuration: {e}")))?;
    let changed = with_timeslots(&original, timeslots).map_err(|e| (409, brief(&e)))?;
    write_and_apply(config, config_path, &changed, &format!("set to {timeslots} timeslot(s)"))
}

/// Writes the changed config and applies it to the running station. `what` is for the log.
fn write_and_apply(config: &SharedConfig, config_path: &str, changed: &str, what: &str) -> Result<bool, (u16, String)> {
    // A config with an error in it is not made worse: the station would start from its fallback.
    // The page shows where the error is (status 409).
    tetra_config::bluestation::parsing::from_toml_str(changed)
        .map_err(|e| e.to_string())
        .and_then(|new| new.validate().map_err(|e| e.to_string()))
        .map_err(|e| (409, brief(&e)))?;
    let _ = std::fs::copy(config_path, format!("{config_path}.wap.bak"));
    super::server::atomic_write(config_path, changed).map_err(|e| {
        tracing::warn!("Dashboard: could not save the WAP gateway: {e}");
        (500, "Could not write the configuration. No changes applied.".to_string())
    })?;
    let report = super::server::reload_saved_config(config_path, &Some(config.clone()));
    let applied = report.get("applied").and_then(|v| v.as_bool()) == Some(true);
    if applied {
        tracing::info!("Dashboard: WAP gateway {what}");
    } else {
        tracing::info!("Dashboard: WAP gateway {what}, the station has to restart for it: {report}");
    }
    Ok(applied)
}

/// Saves the setting and applies it to every cell. The error comes with its HTTP status.
pub fn save(config: &SharedConfig, config_path: &str, body: &str) -> Result<(), (u16, String)> {
    let json = serde_json::from_str(body.trim()).map_err(|e| (400, format!("Invalid JSON: {e}")))?;
    let page = requested(&json, &config.effective_wap_page()).map_err(|e| (400, e))?;
    let not_saved = |e: String| {
        tracing::warn!("Dashboard: could not save the WAP page: {e}");
        (500, "Could not write the configuration. No changes applied.".to_string())
    };
    let original = std::fs::read_to_string(config_path).map_err(|e| not_saved(e.to_string()))?;
    let changed = with_page(&original, &page).map_err(not_saved)?;
    let _ = std::fs::copy(config_path, format!("{config_path}.wap.bak"));
    super::server::atomic_write(config_path, &changed).map_err(|e| not_saved(e.to_string()))?;

    config.state_write().wap_page_override = Some(page.clone());
    for (_, cell) in crate::net_site::extra_cells() {
        cell.state_write().wap_page_override = Some(page.clone());
    }
    let shown = if page.brew { "the pages of the Brew server" } else { page.active_url().unwrap_or("the status page") };
    let typed = if page.open { ", radios may open web addresses that are typed in" } else { "" };
    tracing::info!("Dashboard: WAP page set to {shown}{typed}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn page(custom: bool, url: &str) -> CfgWapPage {
        CfgWapPage {
            brew: false,
            custom,
            url: url.to_string(),
            open: false,
        }
    }

    #[test]
    fn only_web_addresses_are_taken() {
        let ask = |custom: bool, url: &str| requested(&json!({ "custom": custom, "url": url }), &CfgWapPage::default());
        assert_eq!(ask(true, " https://example.org/wap "), Ok(page(true, "https://example.org/wap")));
        assert_eq!(ask(true, "example.org"), Ok(page(true, "http://example.org")));
        assert_eq!(ask(true, "http://192.168.1.10:8080/"), Ok(page(true, "http://192.168.1.10:8080/")));
        assert_eq!(ask(false, ""), Ok(page(false, "")));
        for url in ["", "file:///etc/passwd", "ftp://example.org/", "http://", "http://user:secret@example.org/", "http://a b/"] {
            assert!(ask(true, url).is_err(), "{url}");
        }
        assert!(ask(true, &format!("http://example.org/{}", "a".repeat(300))).is_err());
        assert!(requested(&json!({ "url": "http://example.org/" }), &CfgWapPage::default()).is_err());
    }

    #[test]
    fn web_addresses_from_the_radio_are_a_setting_of_their_own() {
        let off = CfgWapPage::default();
        let on = CfgWapPage { open: true, ..off.clone() };
        let ask = |json: serde_json::Value, current: &CfgWapPage| requested(&json, current).unwrap().open;
        assert!(ask(json!({ "custom": false, "url": "", "open": true }), &off));
        assert!(!ask(json!({ "custom": false, "url": "", "open": false }), &on));
        // Saving the page leaves it as it is
        assert!(ask(json!({ "custom": true, "url": "example.org" }), &on));
        assert!(!ask(json!({ "custom": true, "url": "example.org" }), &off));

        let config = "[cell_info]\nmcc = 232\n\n[cell_info.wap_ip]\nenabled = true\n";
        let saved = with_page(config, &on).unwrap();
        assert!(saved.contains("custom_url = \"\"\nopen_web = true\n"), "{saved}");
        assert!(tetra_config::bluestation::parsing::from_toml_str(&with_page(EXAMPLE, &on).unwrap()).unwrap().cell.wap_page.open);
        // A config from before the setting gets no line for it while it is off, afterwards it keeps the line
        assert!(!with_page(config, &off).unwrap().contains("open_web"));
        assert!(with_page(&saved, &off).unwrap().contains("open_web = false\n"));
    }

    #[test]
    fn pages_of_the_brew_server_go_before_the_web_page() {
        let page = requested(&json!({ "brew": true, "custom": true, "url": "https://example.org/" }), &CfgWapPage::default()).unwrap();
        assert_eq!((page.brew, page.custom, page.url.as_str(), page.active_url()), (true, false, "https://example.org/", None));
        let config = with_page("[cell_info]\nmcc = 232\n\n[cell_info.wap_ip]\nenabled = true\n", &page).unwrap();
        assert!(config.contains("enabled = true\nbrew_page = true\ncustom_page = false\ncustom_url = \"https://example.org/\"\n"), "{config}");
        let off = requested(&json!({ "brew": false, "custom": true, "url": "https://example.org/" }), &CfgWapPage::default()).unwrap();
        assert!(with_page(&config, &off).unwrap().contains("brew_page = false\ncustom_page = true\ncustom_url = \"https://example.org/\"\n"));
    }

    #[test]
    fn the_rest_of_the_config_stays_as_it_is() {
        let config = "# mine\n[cell_info]\nmcc = 232 # Austria\n\n[cell_info.wap_ip]\nenabled = true # on\ncustom_page = false # off\n\n[brew]\nport = 1\n";
        let changed = with_page(config, &page(true, "https://example.org/")).unwrap();
        assert_eq!(
            changed,
            "# mine\n[cell_info]\nmcc = 232 # Austria\n\n[cell_info.wap_ip]\nenabled = true # on\ncustom_page = true # off\ncustom_url = \"https://example.org/\"\n\n[brew]\nport = 1\n"
        );
        let back = with_page(&changed, &page(false, "https://example.org/")).unwrap();
        assert!(back.contains("custom_page = false # off\ncustom_url = \"https://example.org/\"\n"));
        // Without the section the gateway is off, and stays off
        let added = with_page("[cell_info]\nmcc = 232\n", &page(true, "http://example.org/")).unwrap();
        assert!(added.contains("[cell_info.wap_ip]\ncustom_page = true\n") && !added.contains("enabled"));
        assert!(with_page("[cell_info", &page(false, "")).is_err());
    }

    const EXAMPLE: &str = include_str!("../../../../example_config/config.toml");

    /// The lines of `new` that `old` does not have at the same place
    fn changed_lines<'a>(old: &str, new: &'a str) -> Vec<&'a str> {
        assert_eq!(old.lines().count(), new.lines().count(), "no line more or less");
        old.lines().zip(new.lines()).filter(|(a, b)| a != b).map(|(_, b)| b).collect()
    }

    #[test]
    fn a_new_section_is_the_one_the_config_documents() {
        let brew = CfgWapPage {
            brew: true,
            custom: false,
            url: String::new(),
            open: false,
        };
        let saved = with_page(EXAMPLE, &brew).unwrap();
        // The documented block became the section, its own lines the settings
        let changed = changed_lines(EXAMPLE, &saved);
        assert_eq!(changed.len(), 4, "{changed:?}");
        assert_eq!(changed[0], "[cell_info.wap_ip]");
        assert!(changed[1].starts_with("brew_page                 = true ") && changed[1].contains("# show the WAP pages"), "{}", changed[1]);
        assert!(changed[2].starts_with("custom_page               = false ") && changed[3].starts_with("custom_url                = \"\""), "{changed:?}");
        let config = tetra_config::bluestation::parsing::from_toml_str(&saved).unwrap();
        assert!(config.cell.wap_page.brew && !config.cell.wap_enabled(), "saving the page does not switch the gateway on");

        // Then the switch: the documented line again, no second one
        let on = with_enabled(&saved, true).unwrap();
        let changed = changed_lines(&saved, &on);
        assert_eq!(changed.len(), 1, "{changed:?}");
        assert!(changed[0].starts_with("enabled                   = true ") && changed[0].contains("# master switch"), "{}", changed[0]);
        assert!(tetra_config::bluestation::parsing::from_toml_str(&on).unwrap().cell.wap_enabled());
        let off = with_enabled(&on, false).unwrap();
        assert!(changed_lines(&on, &off)[0].starts_with("enabled                   = false "));
        assert_eq!(off.matches("[cell_info.wap_ip]").count(), EXAMPLE.matches("[cell_info.wap_ip]").count(), "still one section");

        // Whoever follows the comments of the config afterwards still has a config that reads:
        // a documented setting of [cell_info] stays one of [cell_info] ...
        let by_hand = on.replace("# hangtime_secs = 5", "hangtime_secs = 7");
        assert_ne!(by_hand, on);
        let config = tetra_config::bluestation::parsing::from_toml_str(&by_hand).expect("a setting of [cell_info] typed in by hand");
        assert!(config.cell.hangtime_secs == 7 && config.cell.wap_enabled());
        // ... and the documented lines of the section are settings of the section
        let by_hand = on.replace("# port                      = 9200", "port                      = 9201");
        assert_ne!(by_hand, on);
        assert_eq!(tetra_config::bluestation::parsing::from_toml_str(&by_hand).unwrap().cell.wap_ip.unwrap().port, 9201);
    }

    #[test]
    fn a_config_that_does_not_document_the_section_gets_it_at_the_end() {
        let config = "[cell_info]\nmcc = 232\n# hangtime_secs = 5\n\n[brew]\nport = 1\n# tls = true\n";
        let on = with_enabled(config, true).unwrap();
        assert_eq!(on, format!("{config}\n[cell_info.wap_ip]\nenabled = true\n"));
        assert_eq!(with_enabled(&on, false).unwrap(), format!("{config}\n[cell_info.wap_ip]\nenabled = false\n"));
        // A documented section that cannot be used as it is: real settings follow it
        let odd = "[cell_info]\nmcc = 232\n# [cell_info.wap_ip]\n# enabled = true\nmnc = 1\n";
        assert_eq!(with_enabled(odd, true).unwrap(), format!("{odd}\n[cell_info.wap_ip]\nenabled = true\n"));
        assert_eq!(with_enabled("", true).unwrap(), "[cell_info.wap_ip]\nenabled = true\n");
        // A short documented block, with a comment behind the setting
        let short = "[cell_info]\nmcc = 232\n# [cell_info.wap_ip]\n# enabled = false # switch\n";
        assert_eq!(with_enabled(short, true).unwrap(), "[cell_info]\nmcc = 232\n[cell_info.wap_ip]\nenabled = true # switch\n");
        // A config with an error in it is left alone
        assert!(with_enabled("[cell_info.wap_ip]\nenabled = true\n\n[cell_info.wap_ip]\nbrew_page = true\n", true).is_err());
    }

    const RUNNING: &str = "config_version = \"0.6\"\nstack_mode = \"Bs\"\n\n[phy_io]\nbackend = \"None\"\n\n[net_info]\nmcc = 901\nmnc = 9999\n\n\
        [cell_info]\nmain_carrier = 1521\nfreq_band = 4\nfreq_offset = 0\nduplex_spacing = 4\nreverse_operation = false\nlocation_area = 1\n# hangtime_secs = 5\n";

    #[test]
    fn the_switch_is_saved_and_works_at_once() {
        let dir = std::env::temp_dir().join(format!("wap-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let path = path.to_str().unwrap();
        std::fs::write(path, RUNNING).unwrap();
        let shared = SharedConfig::from_parts(tetra_config::bluestation::parsing::from_toml_str(RUNNING).unwrap(), None);
        let gateway = |shared: &SharedConfig| crate::packet_data::status_json(shared)["cells"][0]["enabled"].clone();
        assert_eq!(gateway(&shared), json!(false));

        assert_eq!(switch(&shared, path, r#"{"enabled": true}"#), Ok(true), "on without a restart");
        assert!(shared.config().cell.wap_enabled());
        assert_eq!(gateway(&shared), json!(true), "what the page shows");
        assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{RUNNING}\n[cell_info.wap_ip]\nenabled = true\n"));
        assert_eq!(std::fs::read_to_string(format!("{path}.wap.bak")).unwrap(), RUNNING, "the config before it is kept");

        assert_eq!(switch(&shared, path, r#"{"enabled": false}"#), Ok(true));
        assert!(!shared.config().cell.wap_enabled());
        assert_eq!(gateway(&shared), json!(false));

        // The page it shows is saved with the same section
        save(&shared, path, r#"{"brew": true, "custom": false, "url": ""}"#).unwrap();
        assert_eq!(switch(&shared, path, r#"{"enabled": true}"#), Ok(true));
        assert!(shared.config().cell.wap_enabled() && shared.effective_wap_page().brew);
        assert_eq!(std::fs::read_to_string(path).unwrap().matches("[cell_info.wap_ip]").count(), 1);

        // A config that the station could not read is not written over, and the page says why
        let broken = format!("{}\n[cell_info.wap_ip]\nenabled = true\n", std::fs::read_to_string(path).unwrap());
        std::fs::write(path, &broken).unwrap();
        let (status, why) = switch(&shared, path, r#"{"enabled": false}"#).unwrap_err();
        assert!(status == 409 && why.starts_with("line ") && why.ends_with("duplicate key `wap_ip` in table `cell_info`") && !why.contains('\n'), "{status} {why}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), broken);
        assert!(shared.config().cell.wap_enabled(), "nothing switched");
        assert_eq!(switch(&shared, path, "{}").unwrap_err().0, 400);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_timeslots_are_saved_and_work_at_once() {
        let dir = std::env::temp_dir().join(format!("wap-timeslots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let path = path.to_str().unwrap();
        let config = format!("{RUNNING}\n[cell_info.wap_ip]\nenabled = true # on\nport = 9201\n");
        std::fs::write(path, &config).unwrap();
        let shared = SharedConfig::from_parts(tetra_config::bluestation::parsing::from_toml_str(&config).unwrap(), None);
        let shown = |shared: &SharedConfig| crate::packet_data::status_json(shared)["max_timeslots"].clone();
        assert_eq!(shown(&shared), json!(1));

        assert_eq!(set_timeslots(&shared, path, r#"{"timeslots": 1}"#), Ok(true));
        assert_eq!(std::fs::read_to_string(path).unwrap(), config, "the default is not written, older versions start with it");

        assert_eq!(set_timeslots(&shared, path, r#"{"timeslots": 3}"#), Ok(true), "without a restart");
        assert_eq!(shown(&shared), json!(3));
        let running = shared.config().cell.wap_ip.unwrap();
        assert!(running.enabled && running.port == 9201 && running.timeslots == 3);
        assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{config}timeslots = 3\n"));
        assert_eq!(set_timeslots(&shared, path, r#"{"timeslots": 1}"#), Ok(true));
        assert_eq!(shown(&shared), json!(1));

        let before = std::fs::read_to_string(path).unwrap();
        for bad in [r#"{"timeslots": 0}"#, r#"{"timeslots": 4}"#, r#"{"timeslots": "2"}"#, "{}", "x"] {
            assert_eq!(set_timeslots(&shared, path, bad).unwrap_err().0, 400, "{bad}");
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_timeslots_go_into_the_line_the_config_documents() {
        let new = with_timeslots(EXAMPLE, 2).unwrap();
        let changed: Vec<&str> = new.lines().zip(EXAMPLE.lines()).filter(|(new, old)| new != old).map(|(new, _)| new).collect();
        assert_eq!(new.lines().count(), EXAMPLE.lines().count());
        assert!(changed.len() == 2 && changed[0] == SECTION && changed[1].starts_with("timeslots                 = 2 "), "{changed:?}");
        assert!(!tetra_config::bluestation::parsing::from_toml_str(&new).unwrap().cell.wap_enabled(), "does not switch it on");
    }
}
