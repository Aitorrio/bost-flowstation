//! What the WAP gateway shows, as set on the page "WAP/Packet data": saved in the config and used from
//! the next request on, without a restart.

use tetra_config::bluestation::{CfgWapPage, SharedConfig};
use toml_edit::{DocumentMut, Item, Table, value};

const URL_MAX: usize = 300;

/// The setting that `{"brew": bool, "custom": bool, "url": string}` asks for
fn requested(json: &serde_json::Value) -> Result<CfgWapPage, String> {
    let brew = json.get("brew").and_then(|v| v.as_bool()).unwrap_or(false);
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
    Ok(CfgWapPage { brew, custom: custom && !brew, url })
}

/// The config text with the setting in `[cell_info.wap_ip]`, everything else as it was
fn with_page(config: &str, page: &CfgWapPage) -> Result<String, String> {
    let mut doc: DocumentMut = config.parse().map_err(|e| format!("config does not parse: {e}"))?;
    let implicit = || {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    };
    let cell = doc.entry("cell_info").or_insert_with(implicit);
    let cell = cell.as_table_like_mut().ok_or("[cell_info] is not a table")?;
    let wap = cell.entry("wap_ip").or_insert_with(|| Item::Table(Table::new()));
    let wap = wap.as_table_like_mut().ok_or("[cell_info.wap_ip] is not a table")?;
    for (key, new) in [("brew_page", value(page.brew)), ("custom_page", value(page.custom)), ("custom_url", value(&page.url))] {
        match wap.get_mut(key) {
            // Keeps the comment behind it
            Some(Item::Value(old)) => {
                let decor = old.decor().clone();
                *old = new.into_value().expect("it is one");
                *old.decor_mut() = decor;
            }
            // Versions before this key do not start with it
            _ if key == "brew_page" && !page.brew => {}
            _ => {
                wap.insert(key, new);
            }
        }
    }
    Ok(doc.to_string())
}

/// Saves the setting and applies it to every cell. The error comes with its HTTP status.
pub fn save(config: &SharedConfig, config_path: &str, body: &str) -> Result<(), (u16, String)> {
    let json = serde_json::from_str(body.trim()).map_err(|e| (400, format!("Invalid JSON: {e}")))?;
    let page = requested(&json).map_err(|e| (400, e))?;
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
    tracing::info!("Dashboard: WAP page set to {shown}");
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
        }
    }

    #[test]
    fn only_web_addresses_are_taken() {
        let ask = |custom: bool, url: &str| requested(&json!({ "custom": custom, "url": url }));
        assert_eq!(ask(true, " https://example.org/wap "), Ok(page(true, "https://example.org/wap")));
        assert_eq!(ask(true, "example.org"), Ok(page(true, "http://example.org")));
        assert_eq!(ask(true, "http://192.168.1.10:8080/"), Ok(page(true, "http://192.168.1.10:8080/")));
        assert_eq!(ask(false, ""), Ok(page(false, "")));
        for url in ["", "file:///etc/passwd", "ftp://example.org/", "http://", "http://user:secret@example.org/", "http://a b/"] {
            assert!(ask(true, url).is_err(), "{url}");
        }
        assert!(ask(true, &format!("http://example.org/{}", "a".repeat(300))).is_err());
        assert!(requested(&json!({ "url": "http://example.org/" })).is_err());
    }

    #[test]
    fn pages_of_the_brew_server_go_before_the_web_page() {
        let page = requested(&json!({ "brew": true, "custom": true, "url": "https://example.org/" })).unwrap();
        assert_eq!((page.brew, page.custom, page.url.as_str(), page.active_url()), (true, false, "https://example.org/", None));
        let config = with_page("[cell_info]\nmcc = 232\n\n[cell_info.wap_ip]\nenabled = true\n", &page).unwrap();
        assert!(config.contains("enabled = true\nbrew_page = true\ncustom_page = false\ncustom_url = \"https://example.org/\"\n"), "{config}");
        let off = requested(&json!({ "brew": false, "custom": true, "url": "https://example.org/" })).unwrap();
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
}
