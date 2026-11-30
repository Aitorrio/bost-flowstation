use tetra_config::bluestation::SharedConfig;

/// Returns true if the Brew component is active
/// This cell is part of a linked multi-cell station (see `StackConfig::is_site_linked`).
#[inline]
pub fn is_site_linked(config: &SharedConfig) -> bool {
    config.config().is_site_linked()
}

#[inline]
pub fn is_active(config: &SharedConfig) -> bool {
    config.config().brew.is_some()
}

/// Returns true if the SDS over Brew feature is enabled
#[inline]
pub fn feature_sds_enabled(config: &SharedConfig) -> bool {
    config.config().brew.as_ref().map_or(false, |brew| brew.feature_sds_enabled)
}

/// Brew extension a server offers (`X-Brew-Extensions`) when it passes an SDS addressed to a
/// talkgroup on to every other station that has members of it. It has no message of its own: the
/// SDS travels as the usual `SHORT_TRANSFER` + `SDS_TRANSFER`. Only towards such a server does a
/// station also send the network a group SDS that it delivered to its own members; any other
/// server keeps getting what it always got.
pub const BREW_EXT_GROUP_SDS: &str = "group-sds";

/// True when a group SDS from a local radio also goes to the network although the group has
/// members here: SDS over Brew is on, the group is routed to Brew, and the server offered
/// [`BREW_EXT_GROUP_SDS`] on this connection.
pub fn group_sds_to_network(config: &SharedConfig, gssi: u32) -> bool {
    feature_sds_enabled(config)
        && is_brew_gssi_routable(config, gssi)
        && config.state_read().brew_server_extensions.iter().any(|e| e == BREW_EXT_GROUP_SDS)
}

/// Destination ISSI for sniff-forwarding UL LIP to Brew, when that feature is enabled.
/// `None` when Brew is off, the toggle is off, or the ISSI is unset/invalid.
#[inline]
pub fn lip_forward_issi(config: &SharedConfig) -> Option<u32> {
    // Keep `config()` in the same expression so the RwLock guard outlives the brew borrow.
    config.config().brew.as_ref().and_then(|brew| {
        if !brew.feature_lip_forward {
            return None;
        }
        let issi = brew.lip_forward_issi?;
        (1..=0xFF_FFFF).contains(&issi).then_some(issi)
    })
}

/// Returns true if the configured Brew server is TetraPack (core.tetrapack.online)
fn is_tetrapack(config: &SharedConfig) -> bool {
    if let Some(brew_config) = &config.config().brew {
        brew_config.host == "core.tetrapack.online"
    } else {
        false
    }
}

fn is_pbx_gateway_issi(config: &SharedConfig, issi: u32) -> bool {
    config
        .config()
        .brew
        .as_ref()
        .and_then(|brew| brew.pbx_gateway_issis.as_ref())
        .is_some_and(|allowed| allowed.contains(&issi))
}

/// Determine if a given GSSI should be routed over Brew, or is restricted to local handling
pub fn is_brew_gssi_routable(config: &SharedConfig, ssi: u32) -> bool {
    let Some(brew_config) = &config.config().brew else {
        // Brew not configured, so no routing to Brew
        return false;
    };
    if config.config().cell.local_ssi_ranges.contains(ssi) {
        // Range overridden as local
        return false;
    }

    // Check if whitelist is present and if so, check
    if let Some(whitelist) = &brew_config.whitelisted_ssis {
        if whitelist.contains(&ssi) {
            // Range explicitly whitelisted for routing to Brew
            return true;
        } else {
            // Not in whitelist - block routing to Brew
            return false;
        }
    }

    // No whitelist present, default to allow
    true
}

/// Determine whether a Brew-originated INBOUND call/SDS for a given GSSI may be admitted locally.
///
/// This is deliberately weaker than [`is_brew_gssi_routable`]. That predicate governs OUTBOUND
/// forwarding of *local* traffic to Brew and therefore honours `whitelisted_ssis` — which is
/// documented as "allow only calls for selected SSIs to be **forwarded through Brew**", i.e. an
/// outbound concept. Applying the whitelist to inbound admission wrongly blocks a bridging/foreign
/// GSSI that is absent from the whitelist (FH-FEAT-032 R3): a network call legitimately arriving
/// from an authenticated Brew connection must still reach the local MS camped on that group.
///
/// The `local_ssi_ranges` override is still honoured — those ranges are documented as local-only
/// ("Incoming brew traffic on these ranges will also be rejected"), so inbound traffic to them stays
/// rejected.
#[inline]
pub fn is_brew_inbound_allowed(config: &SharedConfig, ssi: u32) -> bool {
    is_active(config) && !config.config().cell.local_ssi_ranges.contains(ssi)
}

/// Admit network-originated group calls into CMCE when either Brew backhaul or LST Dispatch
/// is the operator of the Brew entity slot.
///
/// - Brew active: same rules as [`is_brew_inbound_allowed`] (foreign GSSI only).
/// - LST enabled without Brew: allow any GSSI (including local ranges) — LST is cell-local.
/// - Neither: reject.
#[inline]
pub fn is_network_group_inbound_allowed(config: &SharedConfig, ssi: u32) -> bool {
    // Linked multi-cell: a sibling cell's call arrives the same way; the site switch applies
    // `network_group_inbound_allowed_from_network` to calls that really come from the network.
    if is_site_linked(config) {
        return true;
    }
    network_group_inbound_allowed_from_network(config, ssi)
}

/// [`is_network_group_inbound_allowed`] for a call that comes from Brew / LST itself.
pub fn network_group_inbound_allowed_from_network(config: &SharedConfig, ssi: u32) -> bool {
    if is_active(config) {
        return is_brew_inbound_allowed(config, ssi);
    }
    config
        .config()
        .lst_dispatch
        .as_ref()
        .is_some_and(|l| l.enabled)
}

/// True when LST Dispatch occupies the Brew entity slot (no real Brew config).
#[inline]
pub fn is_lst_dispatch_active(config: &SharedConfig) -> bool {
    !is_active(config)
        && config
            .config()
            .lst_dispatch
            .as_ref()
            .is_some_and(|l| l.enabled)
}

/// Configured dispatcher ISSI when LST Dispatch is enabled.
#[inline]
pub fn lst_operator_issi(config: &SharedConfig) -> Option<u32> {
    config
        .config()
        .lst_dispatch
        .as_ref()
        .filter(|l| l.enabled)
        .map(|l| l.operator_issi)
}

/// True when `issi` is the LST dispatcher identity (radio → console private call target).
#[inline]
pub fn is_lst_operator_issi(config: &SharedConfig, issi: u32) -> bool {
    lst_operator_issi(config).is_some_and(|op| op == issi)
}

/// Determine whether Brew-originated external subscriber state may be mirrored into CMCE.
///
/// Subscriber events for a local-only SSI are looped-back state, not external listeners.
/// Filtering them at the Brew boundary avoids needless CMCE queue traffic and prevents local
/// subscribers from being represented a second time as network subscribers.
#[inline]
pub fn is_brew_external_subscriber_allowed(config: &SharedConfig, issi: u32) -> bool {
    is_active(config) && !config.config().cell.local_ssi_ranges.contains(issi)
}

/// Determine if a given ISSI should be sent to the Brew server.
/// On TetraPack, subscriber ISSIs must be 7 digits (1_000_000..=9_999_999).
/// Special service ISSIs (e.g. 600 echo, short numbers) are always forwarded to Brew —
/// TetraPack Core handles them internally; blocking them here causes "Service Denied".
pub fn is_brew_issi_routable(config: &SharedConfig, issi: u32) -> bool {
    if config.config().brew.is_none() {
        return false;
    }
    if is_tetrapack(config) {
        // 7-digit subscriber ISSIs are always routable.
        // Short ISSIs (< 1_000_000) are service numbers handled by TetraPack Core —
        // let them through so the core can respond (echo test 600, etc.)
        (issi >= 1_000_000 && issi <= 9_999_999) || issi < 1_000_000 || is_pbx_gateway_issi(config, issi)
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::{SharedConfig, parsing::from_toml_str};

    fn shared_config(extra_cell: &str) -> SharedConfig {
        let toml = format!(
            r#"
config_version = "0.6"
stack_mode = "Bs"

[phy_io]
backend = "None"

[net_info]
mcc = 901
mnc = 9999

[cell_info]
main_carrier = 1584
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1
{}

[brew]
host = "example.invalid"
port = 443
tls = true
username = 0
password = ""
"#,
            extra_cell
        );
        SharedConfig::from_parts(from_toml_str(&toml).expect("test config parses"), None)
    }

    #[test]
    fn external_subscriber_state_respects_local_ssi_ranges() {
        let cfg = shared_config("local_ssi_ranges = [[999, 999], [9998, 9999]]");

        assert!(!is_brew_external_subscriber_allowed(&cfg, 999));
        assert!(!is_brew_external_subscriber_allowed(&cfg, 9999));
        assert!(is_brew_external_subscriber_allowed(&cfg, 2632585));
    }

    #[test]
    fn lip_forward_issi_requires_toggle_and_valid_issi() {
        let cfg = shared_config("");
        // Default brew from shared_config has no LIP forward.
        assert_eq!(lip_forward_issi(&cfg), None);

        let toml = r#"
config_version = "0.6"
stack_mode = "Bs"
[phy_io]
backend = "None"
[net_info]
mcc = 901
mnc = 9999
[cell_info]
main_carrier = 1584
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1
[brew]
host = "example.invalid"
port = 443
tls = true
username = 0
password = ""
feature_lip_forward = true
lip_forward_issi = 2144485
"#;
        let cfg = SharedConfig::from_parts(from_toml_str(toml).expect("parse"), None);
        assert_eq!(lip_forward_issi(&cfg), Some(2144485));
    }
}
