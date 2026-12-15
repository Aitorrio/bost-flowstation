//! Alert message formatting.
//!
//! Every alert is a compact, professional HTML message (Telegram `parse_mode=HTML`): a bold
//! titled header with an at-a-glance emoji, a couple of detail lines, then a footer that names
//! the station and stamps the local time. Dynamic fields are HTML-escaped.

use tetra_config::bluestation::SharedConfig;

use super::server_notice::{Stage as NoticeStage, View as NoticeView};

/// Cached, human-readable identity of this station, shown in every alert footer.
#[derive(Debug, Clone)]
pub struct StationInfo {
    /// e.g. "FlowStation · MCC 901 / MNC 9999 · LA 1 · CC 3"
    pub label: String,
}

impl StationInfo {
    /// Build the label once from immutable config (network + cell identity + optional name).
    pub fn from_config(cfg: &SharedConfig) -> Self {
        let c = cfg.config();
        let name = c.service_name.clone().unwrap_or_else(|| "FlowStation".to_string());
        // Bound the (operator-controlled) name so the footer can't blow past Telegram's limit.
        let name = truncate_chars(&name, STATION_LABEL_MAX_CHARS);
        let label = format!(
            "{} · MCC {} / MNC {} · LA {} · CC {}",
            name, c.net.mcc, c.net.mnc, c.cell.location_area, c.cell.colour_code
        );
        StationInfo { label }
    }
}

/// Minimal HTML escaping for Telegram's HTML parse mode (only &, <, > are special).
pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Truncate to at most `max` characters, always on a char boundary. Unlike `String::truncate`
/// (which panics if the byte index is mid-character), this is safe for arbitrary UTF-8 — log
/// lines and decoded SDS/LIP text can contain multibyte characters and emoji.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// Telegram rejects messages longer than 4096 characters; stay safely under it.
const TELEGRAM_MAX_CHARS: usize = 4000;
/// Cap on the station label length (mostly bounds an over-long configured service_name).
const STATION_LABEL_MAX_CHARS: usize = 80;

/// Assemble a framed alert: emoji + bold title, detail lines, then the station/time footer.
fn frame(emoji: &str, title: &str, lines: &[String], station: &StationInfo) -> String {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut out = format!("{emoji} <b>{}</b>\n", escape_html(title));
    for l in lines {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&format!("🛰 <i>{}</i>\n", escape_html(&station.label)));
    out.push_str(&format!("🕒 {now}"));
    // Defensive backstop: every dynamic field is already individually bounded, so this only ever
    // trims a pathological input. Trimming on a char boundary keeps the payload valid UTF-8.
    if out.chars().count() > TELEGRAM_MAX_CHARS {
        out = truncate_chars(&out, TELEGRAM_MAX_CHARS);
    }
    out
}

/// A radio raised an emergency (emergency status PDU — pre-coded status Emergency).
pub fn emergency(station: &StationInfo, source_issi: u32, dest_ssi: u32) -> String {
    frame(
        "🆘",
        "EMERGENCY",
        &[
            format!("From ISSI: <code>{source_issi}</code>"),
            format!("To: <code>{dest_ssi}</code>"),
        ],
        station,
    )
}

/// A radio attached to the cell.
pub fn connect(station: &StationInfo, issi: u32) -> String {
    frame("🟢", "Radio connected", &[format!("ISSI: <code>{issi}</code>")], station)
}

/// A radio detached / deregistered.
pub fn disconnect(station: &StationInfo, issi: u32) -> String {
    frame("🔴", "Radio disconnected", &[format!("ISSI: <code>{issi}</code>")], station)
}

/// A radio was dropped for not answering the periodic registration (T351).
pub fn t351_drop(station: &StationInfo, issi: u32) -> String {
    frame(
        "📴",
        "Radio dropped (no T351 response)",
        &[
            format!("ISSI: <code>{issi}</code>"),
            "Reason: did not answer the periodic re-registration request.".to_string(),
        ],
        station,
    )
}

/// A radio beaconed its position over LIP/APRS. `text` is the best-effort decoded body (often
/// empty for binary LIP payloads).
pub fn lip_beacon(station: &StationInfo, source_issi: u32, dest_issi: u32, text: &str) -> String {
    let mut lines = vec![
        format!("From ISSI: <code>{source_issi}</code>"),
        format!("To: <code>{dest_issi}</code>"),
    ];
    let trimmed = text.trim();
    if trimmed.is_empty() {
        lines.push("Position: binary LIP payload (undecoded).".to_string());
    } else {
        let body = truncate_chars(trimmed, 200);
        lines.push(format!("Position: {}", escape_html(&body)));
    }
    frame("📍", "LIP/APRS position beacon", &lines, station)
}

/// The words of the server update / restart message in one dashboard language.
struct NoticeText {
    run: &'static str,
    rst: &'static str,
    done: &'static str,
    rdone: &'static str,
    fail: &'static str,
    roll: &'static str,
    over: &'static str,
    l_build: &'static str,
    l_rst: &'static str,
    l_kept: &'static str,
    l_old: &'static str,
    l_over: &'static str,
    version: &'static str,
    started: &'static str,
    finished: &'static str,
    down_since: &'static str,
    downtime: &'static str,
}

/// `lang` is `dashboard.language`; an unknown or unset one is English.
fn notice_text(lang: &str) -> &'static NoticeText {
    match lang {
        "de" => &NoticeText { run: "Brew-Server-Update läuft", rst: "Brew-Server wird neu gestartet", done: "Brew-Server-Update abgeschlossen", rdone: "Brew-Server-Neustart abgeschlossen", fail: "Brew-Server-Update fehlgeschlagen", roll: "Brew-Server-Update zurückgerollt", over: "Brew-Server ist nicht zurückgekommen", l_build: "Die neue Version wird gebaut, der Server bleibt online.", l_rst: "Der Server startet jetzt neu.", l_kept: "Der Server läuft mit der alten Version weiter.", l_old: "Die neue Version ist nicht gestartet, die alte läuft wieder.", l_over: "Neustart angekündigt, seit 10 Minuten keine Verbindung. Station läuft im Fallback-Modus (lokal).", version: "Version", started: "Beginn", finished: "Ende", down_since: "Verbindung weg seit", downtime: "Ausfallzeit" },
        "es" => &NoticeText { run: "Actualización del servidor Brew en curso", rst: "El servidor Brew se está reiniciando", done: "Actualización del servidor Brew terminada", rdone: "Reinicio del servidor Brew terminado", fail: "La actualización del servidor Brew ha fallado", roll: "Actualización del servidor Brew revertida", over: "El servidor Brew no ha vuelto", l_build: "Se está compilando la nueva versión, el servidor sigue en línea.", l_rst: "El servidor se reinicia ahora.", l_kept: "El servidor sigue funcionando con la versión anterior.", l_old: "La nueva versión no arrancó, vuelve a funcionar la anterior.", l_over: "Reinicio anunciado, sin conexión desde hace 10 minutos. La estación funciona en modo de reserva (local).", version: "Versión", started: "Inicio", finished: "Fin", down_since: "Sin conexión desde", downtime: "Tiempo sin servicio" },
        "fr" => &NoticeText { run: "Mise à jour du serveur Brew en cours", rst: "Le serveur Brew redémarre", done: "Mise à jour du serveur Brew terminée", rdone: "Redémarrage du serveur Brew terminé", fail: "Échec de la mise à jour du serveur Brew", roll: "Mise à jour du serveur Brew annulée", over: "Le serveur Brew n’est pas revenu", l_build: "La nouvelle version est en cours de compilation, le serveur reste en ligne.", l_rst: "Le serveur redémarre maintenant.", l_kept: "Le serveur continue avec l’ancienne version.", l_old: "La nouvelle version n’a pas démarré, l’ancienne fonctionne à nouveau.", l_over: "Redémarrage annoncé, aucune connexion depuis 10 minutes. La station fonctionne en mode de secours (local).", version: "Version", started: "Début", finished: "Fin", down_since: "Connexion perdue depuis", downtime: "Durée de l’interruption" },
        "pt" => &NoticeText { run: "Atualização do servidor Brew em curso", rst: "O servidor Brew está a reiniciar", done: "Atualização do servidor Brew concluída", rdone: "Reinício do servidor Brew concluído", fail: "A atualização do servidor Brew falhou", roll: "Atualização do servidor Brew revertida", over: "O servidor Brew não voltou", l_build: "A nova versão está a ser compilada, o servidor continua online.", l_rst: "O servidor reinicia agora.", l_kept: "O servidor continua com a versão anterior.", l_old: "A nova versão não arrancou, a anterior está de novo a funcionar.", l_over: "Reinício anunciado, sem ligação há 10 minutos. A estação funciona em modo de recurso (local).", version: "Versão", started: "Início", finished: "Fim", down_since: "Sem ligação desde", downtime: "Tempo de interrupção" },
        "ro" => &NoticeText { run: "Actualizarea serverului Brew este în curs", rst: "Serverul Brew repornește", done: "Actualizarea serverului Brew s-a încheiat", rdone: "Repornirea serverului Brew s-a încheiat", fail: "Actualizarea serverului Brew a eșuat", roll: "Actualizarea serverului Brew a fost anulată", over: "Serverul Brew nu a revenit", l_build: "Noua versiune se compilează, serverul rămâne online.", l_rst: "Serverul repornește acum.", l_kept: "Serverul rulează în continuare cu versiunea veche.", l_old: "Noua versiune nu a pornit, cea veche rulează din nou.", l_over: "Repornire anunțată, fără conexiune de 10 minute. Stația funcționează în mod de rezervă (local).", version: "Versiune", started: "Început", finished: "Sfârșit", down_since: "Fără conexiune din", downtime: "Durata întreruperii" },
        "hu" => &NoticeText { run: "A Brew szerver frissítése folyamatban", rst: "A Brew szerver újraindul", done: "A Brew szerver frissítése befejeződött", rdone: "A Brew szerver újraindítása befejeződött", fail: "A Brew szerver frissítése nem sikerült", roll: "A Brew szerver frissítése visszavonva", over: "A Brew szerver nem tért vissza", l_build: "Az új verzió fordítása folyik, a szerver elérhető marad.", l_rst: "A szerver most újraindul.", l_kept: "A szerver a régi verzióval fut tovább.", l_old: "Az új verzió nem indult el, ismét a régi fut.", l_over: "Bejelentett újraindítás, 10 perce nincs kapcsolat. Az állomás tartalék (helyi) módban működik.", version: "Verzió", started: "Kezdet", finished: "Vége", down_since: "Kapcsolat megszakadt", downtime: "Kiesés időtartama" },
        "zh" => &NoticeText { run: "Brew 服务器正在更新", rst: "Brew 服务器正在重启", done: "Brew 服务器更新完成", rdone: "Brew 服务器重启完成", fail: "Brew 服务器更新失败", roll: "Brew 服务器更新已回滚", over: "Brew 服务器尚未恢复", l_build: "正在构建新版本，服务器保持在线。", l_rst: "服务器现在重启。", l_kept: "服务器继续运行旧版本。", l_old: "新版本未能启动，已恢复旧版本。", l_over: "已通知重启，10 分钟内无连接。基站以回退模式（本地）运行。", version: "版本", started: "开始", finished: "结束", down_since: "断开时间", downtime: "中断时长" },
        _ => &NoticeText { run: "Brew server update is running", rst: "Brew server is restarting", done: "Brew server update finished", rdone: "Brew server restart finished", fail: "Brew server update failed", roll: "Brew server update rolled back", over: "Brew server has not come back", l_build: "The new version is being built, the server stays online.", l_rst: "The server is restarting now.", l_kept: "The server kept running on the old version.", l_old: "The new version did not start, the old one is running again.", l_over: "Restart announced, no connection for 10 minutes. Station running in fallback mode (local).", version: "Version", started: "Started", finished: "Finished", down_since: "Connection lost", downtime: "Downtime" },
    }
}

fn notice_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match (s / 3600, s % 3600 / 60, s % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, m, _) => format!("{h} h {m} min"),
    }
}

/// A planned update or restart of the Brew server (extension `server-notice`): posted once and
/// edited as the run goes on, in the station's dashboard language.
pub fn server_notice(station: &StationInfo, v: &NoticeView, lang: &str) -> String {
    let t = notice_text(lang);
    let (emoji, title) = match (v.stage, v.update) {
        (NoticeStage::Running, _) | (NoticeStage::Restarting, true) => ("🔄", t.run),
        (NoticeStage::Restarting, false) => ("🔄", t.rst),
        (NoticeStage::Finished, true) => ("✅", t.done),
        (NoticeStage::Finished, false) => ("✅", t.rdone),
        (NoticeStage::Failed, _) => ("⚠️", t.fail),
        (NoticeStage::RolledBack, _) => ("⚠️", t.roll),
        (NoticeStage::Overdue, _) => ("🔴", t.over),
    };
    let mut lines = Vec::new();
    if v.update && !v.to.is_empty() && v.from != v.to {
        let from = escape_html(&truncate_chars(&v.from, 40));
        let to = escape_html(&truncate_chars(&v.to, 40));
        lines.push(if from.is_empty() { format!("{}: <code>{to}</code>", t.version) } else { format!("{}: <code>{from}</code> → <code>{to}</code>", t.version) });
    }
    match v.stage {
        NoticeStage::Running => lines.push(t.l_build.to_string()),
        NoticeStage::Restarting => lines.push(t.l_rst.to_string()),
        NoticeStage::Failed => lines.push(t.l_kept.to_string()),
        NoticeStage::RolledBack => lines.push(t.l_old.to_string()),
        NoticeStage::Overdue => lines.push(t.l_over.to_string()),
        NoticeStage::Finished => {}
    }
    let clock = "%Y-%m-%d %H:%M:%S";
    lines.push(format!("{}: {}", t.started, v.started.format(clock)));
    if let Some(end) = v.finished {
        lines.push(format!("{}: {}", t.finished, end.format(clock)));
    }
    match (v.downtime, v.down_since) {
        (Some(d), _) => lines.push(format!("{}: <b>{}</b>", t.downtime, notice_duration(d))),
        (None, Some(since)) => lines.push(format!("{}: {}", t.down_since, since.format(clock))),
        (None, None) => {}
    }
    frame(emoji, title, &lines, station)
}

/// The Brew/TetraPack backhaul connected or disconnected.
pub fn backhaul(station: &StationInfo, connected: bool, server_version: u8) -> String {
    if connected {
        frame(
            "🛰️",
            "Brew backhaul connected",
            &[format!("Server version: v{server_version}")],
            station,
        )
    } else {
        frame(
            "🛰️",
            "Brew backhaul disconnected",
            &["Station running in fallback mode (local).".to_string()],
            station,
        )
    }
}

/// One or more WARN/ERROR log lines, coalesced into a single message. `extra` is how many lines
/// were dropped beyond the ones shown.
pub fn critical_logs(station: &StationInfo, lines: &[(String, String)], extra: usize) -> String {
    let title = if lines.iter().any(|(lvl, _)| lvl == "ERROR") {
        "Station error"
    } else {
        "Station warning"
    };
    let mut body: Vec<String> = lines
        .iter()
        .map(|(lvl, msg)| {
            let icon = if lvl == "ERROR" { "⛔" } else { "⚠️" };
            let m = truncate_chars(msg.trim(), 220);
            format!("{icon} {}", escape_html(&m))
        })
        .collect();
    if extra > 0 {
        body.push(format!("… and {extra} more message(s)."));
    }
    frame("🚨", title, &body, station)
}

/// The "send test alert" button payload.
pub fn test_message(station: &StationInfo) -> String {
    frame(
        "✅",
        "Telegram alert test",
        &["FlowStation alerts are configured correctly. You'll receive notifications here.".to_string()],
        station,
    )
}

/// A DAPNET message forwarded by the DAPNET worker.
pub fn dapnet(station: &StationInfo, prefix: &str, callsign: &str, text: &str) -> String {
    let prefix = truncate_chars(prefix.trim(), 32);
    let callsign = truncate_chars(callsign.trim(), 64);
    let text = truncate_chars(text.trim(), 900);
    frame(
        "📟",
        if prefix.is_empty() { "DAPNET" } else { &prefix },
        &[
            format!("Callsign/recipient: <code>{}</code>", escape_html(&callsign)),
            format!("Message: {}", escape_html(&text)),
        ],
        station,
    )
}

/// "System IP info": the host's addresses, after a start (`changed` false) or when one of them
/// changed (`changed` true). Missing values read "n/a" (e.g. no WAN lookup answered, no Wi-Fi).
pub fn system_ip(station: &StationInfo, info: &crate::system_ip::SystemIpInfo, changed: bool) -> String {
    let host = truncate_chars(info.hostname.trim(), 64);
    let host = if host.is_empty() { "FlowStation".to_string() } else { host };
    let (emoji, title) = if changed {
        ("🔄", format!("{host}: network changed"))
    } else {
        ("🌐", format!("{host} is online"))
    };
    let code = |v: &Option<String>| match v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => format!("<code>{}</code>", escape_html(&truncate_chars(v, 64))),
        None => "n/a".to_string(),
    };
    let lan = match info.iface.as_deref().filter(|i| !i.is_empty()) {
        Some(i) if info.lan_ip.is_some() => format!("{} ({})", code(&info.lan_ip), escape_html(&truncate_chars(i, 32))),
        _ => code(&info.lan_ip),
    };
    let mut lines = vec![format!("🏠 LAN: {lan}"), format!("🌍 WAN: {}", code(&info.wan_ip))];
    if info.ssid.is_some() {
        lines.push(format!("📶 Wi-Fi: {}", code(&info.ssid)));
    }
    frame(emoji, &title, &lines, station)
}

/// Station health changed level. Lists the domains that are not Ok, plus the last action taken.
pub fn health(station: &StationInfo, snap: &crate::health::HealthSnapshot) -> String {
    use crate::health::HealthLevel;
    let (emoji, title) = match snap.overall {
        HealthLevel::Ok => ("🟢", "Station healthy"),
        HealthLevel::Degraded => ("🟠", "Station degraded"),
        HealthLevel::Critical => ("🔴", "Station CRITICAL"),
    };
    let mut lines: Vec<String> = snap
        .domains
        .iter()
        .filter(|d| !matches!(d.level, HealthLevel::Ok))
        .map(|d| {
            format!(
                "⚠️ <b>{}</b> ({}): {}",
                escape_html(d.domain.as_str()),
                d.level.as_str(),
                escape_html(&truncate_chars(&d.detail, 120))
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("All domains nominal again.".to_string());
    }
    if let Some(action) = &snap.last_action {
        lines.push(format!("🔧 {}", escape_html(&truncate_chars(action, 160))));
    }
    frame(emoji, title, &lines, station)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station() -> StationInfo {
        StationInfo {
            label: "FlowStation · MCC 901 / MNC 9999 · LA 1 · CC 3".to_string(),
        }
    }

    #[test]
    fn connect_has_title_issi_and_footer() {
        let m = connect(&station(), 2260571);
        assert!(m.contains("<b>Radio connected</b>"));
        assert!(m.contains("<code>2260571</code>"));
        assert!(m.contains("MCC 901"));
        assert!(m.starts_with("🟢"));
    }

    #[test]
    fn html_is_escaped_in_dynamic_fields() {
        // A log message with HTML-special chars must not break the markup.
        let m = critical_logs(&station(), &[("ERROR".to_string(), "panic in <Foo> & bar".to_string())], 0);
        assert!(m.contains("panic in &lt;Foo&gt; &amp; bar"));
        assert!(!m.contains("<Foo>"));
    }

    #[test]
    fn critical_logs_picks_error_title_and_counts_extra() {
        let lines = vec![("WARN".to_string(), "w1".to_string()), ("ERROR".to_string(), "e1".to_string())];
        let m = critical_logs(&station(), &lines, 3);
        assert!(m.contains("<b>Station error</b>"));
        assert!(m.contains("and 3 more"));
    }

    #[test]
    fn lip_handles_empty_and_textual_payload() {
        let empty = lip_beacon(&station(), 1, 2, "");
        assert!(empty.contains("binary"));
        let textual = lip_beacon(&station(), 1, 2, "4426.12N 02606.55E");
        assert!(textual.contains("4426.12N"));
    }

    #[test]
    fn dapnet_message_contains_prefix_callsign_and_text() {
        let m = dapnet(&station(), "DAPNET", "DL1ABC", "Test <msg>");
        assert!(m.contains("<b>DAPNET</b>"));
        assert!(m.contains("<code>DL1ABC</code>"));
        assert!(m.contains("Test &lt;msg&gt;"));
    }

    #[test]
    fn system_ip_lists_host_lan_wan_and_wifi() {
        let info = crate::system_ip::SystemIpInfo {
            hostname: "flowstationpi".to_string(),
            lan_ip: Some("192.168.1.20".to_string()),
            iface: Some("wlan0".to_string()),
            wan_ip: Some("203.0.113.7".to_string()),
            ssid: Some("Home <5G>".to_string()),
        };
        let m = system_ip(&station(), &info, false);
        assert!(m.starts_with("🌐 <b>flowstationpi is online</b>"));
        assert!(m.contains("LAN: <code>192.168.1.20</code> (wlan0)"));
        assert!(m.contains("WAN: <code>203.0.113.7</code>"));
        assert!(m.contains("Wi-Fi: <code>Home &lt;5G&gt;</code>"));
        assert!(m.contains("MCC 901"));
        let changed = system_ip(&station(), &info, true);
        assert!(changed.starts_with("🔄 <b>flowstationpi: network changed</b>"));
    }

    #[test]
    fn system_ip_without_wan_or_wifi() {
        let info = crate::system_ip::SystemIpInfo {
            hostname: "bs1".to_string(),
            lan_ip: Some("10.0.0.5".to_string()),
            iface: Some("eth0".to_string()),
            wan_ip: None,
            ssid: None,
        };
        let m = system_ip(&station(), &info, false);
        assert!(m.contains("WAN: n/a"));
        assert!(!m.contains("Wi-Fi"));
    }

    #[test]
    fn truncate_never_panics_on_multibyte_boundary() {
        // The byte that would be cut lands mid-character — String::truncate would panic here.
        let s = "ab日".repeat(200); // 3-byte chars; byte 220 is mid-character
        let t = truncate_chars(&s, 220);
        assert_eq!(t.chars().count(), 220);
        // And the alert builders that truncate must not panic on a long multibyte payload/log.
        let _ = lip_beacon(&station(), 1, 2, &"😀".repeat(500));
        let _ = critical_logs(&station(), &[("ERROR".to_string(), "ăîâ".repeat(500))], 0);
    }

    #[test]
    fn message_stays_under_telegram_limit_even_with_huge_inputs() {
        let big = StationInfo { label: "X".repeat(10_000) };
        let m = critical_logs(&big, &[("ERROR".to_string(), "e".repeat(10_000))], 0);
        assert!(m.chars().count() <= TELEGRAM_MAX_CHARS);
    }
    fn notice_view(stage: NoticeStage, update: bool) -> NoticeView {
        use chrono::TimeZone;
        let at = |s: i64| chrono::Local.timestamp_opt(1_797_171_700 + s, 0).unwrap();
        let over = !matches!(stage, NoticeStage::Running | NoticeStage::Restarting);
        NoticeView {
            update,
            stage,
            from: "2.0.4".to_string(),
            to: "2.0.5".to_string(),
            started: at(0),
            finished: over.then(|| at(190)),
            down_since: over.then(|| at(180)),
            downtime: over.then(|| std::time::Duration::from_secs(72)),
        }
    }

    #[test]
    fn server_notice_says_each_stage_in_the_stations_language() {
        let s = station();
        let m = server_notice(&s, &notice_view(NoticeStage::Running, true), "en");
        assert!(m.starts_with("🔄 <b>Brew server update is running</b>"), "{m}");
        assert!(m.contains("Version: <code>2.0.4</code> → <code>2.0.5</code>") && m.contains("Started: "));
        assert!(!m.contains("Finished") && !m.contains("Downtime"));

        let m = server_notice(&s, &notice_view(NoticeStage::Finished, true), "es");
        assert!(m.starts_with("✅ <b>Actualización del servidor Brew terminada</b>"), "{m}");
        assert!(m.contains("Inicio: ") && m.contains("Fin: ") && m.contains("Tiempo sin servicio: <b>1 min 12 s</b>"), "{m}");

        // A restart names no versions; an unknown or unset language is English.
        let m = server_notice(&s, &notice_view(NoticeStage::Finished, false), "");
        assert!(m.contains("<b>Brew server restart finished</b>") && !m.contains("2.0.5"), "{m}");
        assert!(server_notice(&s, &notice_view(NoticeStage::Restarting, false), "xx").contains("Brew server is restarting"));

        for lang in ["en", "de", "es", "fr", "pt", "ro", "hu", "zh"] {
            let t = notice_text(lang);
            assert!(lang == "en" || t.run != notice_text("en").run, "{lang} has its own words");
            for stage in [NoticeStage::Running, NoticeStage::Restarting, NoticeStage::Finished, NoticeStage::Failed, NoticeStage::RolledBack, NoticeStage::Overdue] {
                let m = server_notice(&s, &notice_view(stage, true), lang);
                assert!(m.contains("MCC 901") && m.chars().count() < 600, "{lang} {stage:?}: {m}");
            }
        }
    }

}
