// WTP (class 2) + WSP transaction layer for the SNDCP WAP data path.
//
// Sits on top of `ip` (the IPv4/UDP transport). A terminal's WAP browser (Openwave UP.Browser on
// Motorola/Dimetra, etc.) sends a UDP datagram to the BS WAP port carrying either a WTP Invoke
// wrapping a WSP PDU (Connect / GET / Resume), a WTP control PDU (ACK / ABORT — no response), or a
// plain-text "GET /…". The BS classifies the request, renders a reply, and returns a WTP Result
// wrapping the WSP reply in a UDP datagram with source/destination swapped and IP id = req_id + 1.
//
// All layouts and constants follow the WAP port spec (Docs/wap-port-spec.md §2.7-2.11, §3); the
// §7.4 capture vectors are frozen as tests. This is a clean-room reimplementation from that spec.

use super::ip;

// ---- WTP (spec §2.7-2.8, §3) ------------------------------------------------------------------

const WTP_CON_FLAG: u8 = 0x80;
const WTP_RID_FLAG: u8 = 0x01;
const WTP_PDU_INVOKE: u8 = 1;
const WTP_PDU_RESULT: u8 = 2;
const WTP_PDU_ACK: u8 = 3;
const WTP_PDU_ABORT: u8 = 4;
const WTP_PDU_SEGMENTED_RESULT: u8 = 6;
const WTP_PDU_NACK: u8 = 7;
/// Group trailer and transmission trailer: the last packet of a packet group, the last packet of the
/// message (WAP-224-WTP 8.2.2, table 12). Both set in a message that is not segmented stand for
/// "segmentation and re-assembly not supported".
const WTP_GTR_FLAG: u8 = 0x04;
const WTP_TTR_FLAG: u8 = 0x02;
/// Packet Sequence Number TPI (WAP-224-WTP 8.4.5, table 25)
const WTP_TPI_PSN: u8 = 0x03;
/// Abort type PROVIDER and its reasons that tell that the peer takes no segmented message
/// (WAP-224-WTP 8.3.4.1, tables 18 and 19)
const WTP_ABORT_PROVIDER: u8 = 0x00;
const WTP_ABORT_PROTOERR: u8 = 0x01;
const WTP_ABORT_NOTIMPLEMENTEDSAR: u8 = 0x04;
const WTP_ABORT_MESSAGETOOLARGE: u8 = 0x09;
/// More packets than this no segmented message has: the packet sequence number has 8 bits and must
/// not wrap (WAP-224-WTP 7.14.2)
const WTP_PACKETS_MAX: usize = 256;
/// The most data of a packet group that a receiver takes without having said so (WAP-224-WTP 8.4.4,
/// table 30, option Maximum Group)
pub const WTP_GROUP_OCTETS_DEFAULT: usize = 1405;
/// Abort type USER: the abort comes from the WTP user, here WSP (WAP-224-WTP 8.3.4.1, table 18)
const WTP_ABORT_USER: u8 = 0x01;
/// Result PDU, last-packet trailer, RID clear: `(2 << 3) | 0x02`.
const WTP_RESULT_LAST_PACKET: u8 = 0x12;
const WTP_TID_RESPONSE_FLAG: u16 = 0x8000;
const WTP_TID_VALUE_MASK: u16 = 0x7fff;

// ---- WSP (spec §2.9-2.11, §3) -----------------------------------------------------------------

const WSP_PDU_CONNECT: u8 = 0x01;
const WSP_PDU_CONNECT_REPLY: u8 = 0x02;
const WSP_PDU_REPLY: u8 = 0x04;
const WSP_PDU_DISCONNECT: u8 = 0x05;
const WSP_PDU_RESUME: u8 = 0x09;
const WSP_PDU_GET: u8 = 0x40; // Get method family 0x40..=0x5f
const WSP_PDU_POST: u8 = 0x60; // WAP-230-WSP table 34
/// More than this no form of a page for a radio sends
const POST_MAX_OCTETS: usize = 4096;
const WSP_STATUS_OK: u8 = 0x20;
/// Content-type short-integers (never a textual MIME string).
pub const WSP_CT_WML: u8 = 0x88; // 0x80 | 0x08, text/vnd.wap.wml
pub const WSP_CT_WMLC: u8 = 0x94; // 0x80 | 0x14, application/vnd.wap.wmlc (WAP-230-WSP appendix B.1.1)
pub const WSP_CT_XHTML: u8 = 0xC5; // 0x80 | 0x45
pub const WSP_CT_GIF: u8 = 0x9D; // 0x80 | 0x1D
pub const WSP_CT_JPEG: u8 = 0x9E; // 0x80 | 0x1E
pub const WSP_CT_PNG: u8 = 0xA0; // 0x80 | 0x20
pub const WSP_CT_WBMP: u8 = 0xA1; // 0x80 | 0x21
const WSP_CAP_CLIENT_SDU: u8 = 0x80;
const WSP_CAP_SERVER_SDU: u8 = 0x81;
/// `Cache-Control: no-cache` (WAP-230-WSP 8.4.2.15). The field name has the number of encoding
/// version 1.1 (table 39): the station names no encoding version, which stands for 1.2 or lower
/// (8.4.2.70), and such a number may go to every browser (8.4.1.1).
const WSP_NO_CACHE: [u8; 2] = [0x88, 0x80]; // 0x80 | 0x08, No-cache = <Octet 128>
/// What [`wsp_live_reply`] takes of the answer on top of [`wsp_reply`]
pub const WSP_LIVE_OCTETS: usize = WSP_NO_CACHE.len();
/// Hardcoded server session id in a Connect-Reply.
pub const WSP_SERVER_SESSION_ID: u8 = 0x01;
/// Abort reason DISCONNECT: the session has been disconnected (WAP-230-WSP table 35)
pub const WSP_ABORT_DISCONNECT: u8 = 0xE1;
/// Abort reason MRUEXCEEDED: the SDU was larger than the peer takes (WAP-230-WSP table 35)
const WSP_ABORT_MRUEXCEEDED: u8 = 0xE6;
/// The "545 cap": what fits into an N-PDU of 576 octets. The Server-SDU is clamped to this in the
/// Connect-Reply, and the Client-SDU of an MS whose link takes no more.
pub const WSP_CONNECT_REPLY_SDU_MAX: u32 = 545;
/// The Client-SDU for an MS whose link takes it: the default of WSP (WAP-230-WSP 8.3.3)
pub const WSP_CLIENT_SDU_LARGE: u32 = 1400;
/// The Client-SDU for a browser that takes its answers in segments: what the station sends at most
/// in one answer of several packets
pub const WSP_CLIENT_SDU_SEGMENTED: u32 = 8192;
/// Around a WSP SDU in an N-PDU: IPv4 header, UDP header and WTP Result header
pub const WSP_SDU_FRAME_OCTETS: usize = 20 + 8 + 3;
/// In front of the body of a page in a WSP SDU: PDU type, status, headers length and content type
pub const WSP_REPLY_OCTETS: usize = 4;

// ---- uintvar codec (spec §2.11) ---------------------------------------------------------------

/// Encode a big-endian base-128 uintvar: non-final octets have bit 7 set; minimal length, except
/// 0 encodes as a single `0x00`.
pub fn encode_uintvar(value: u32) -> Vec<u8> {
    if value == 0 {
        return vec![0x00];
    }
    let mut groups = Vec::new();
    let mut v = value;
    while v > 0 {
        groups.push((v & 0x7f) as u8);
        v >>= 7;
    }
    groups.reverse();
    let n = groups.len();
    groups
        .iter()
        .enumerate()
        .map(|(i, g)| if i + 1 < n { g | 0x80 } else { *g })
        .collect()
}

/// Decode a uintvar; returns `(value, octets_consumed)`. At most 5 octets. `None` if it runs off the
/// end or exceeds 5 octets without a terminator.
pub fn decode_uintvar(buf: &[u8]) -> Option<(u32, usize)> {
    let mut value: u32 = 0;
    for (i, &b) in buf.iter().enumerate() {
        if i >= 5 {
            return None;
        }
        value = (value << 7) | (b & 0x7f) as u32;
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

// ---- What the browser takes -------------------------------------------------------------------

/// The markup a page goes to a browser in
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Markup {
    /// XHTML Mobile Profile, the pages of WAP 2
    #[default]
    Xhtml,
    /// WML in its binary form, as the browsers of WAP 1 get it from a gateway
    Wmlc,
    /// WML as text
    Wml,
}

/// The markup a browser asks for in the Accept headers of `headers` (WAP-230-WSP clauses 8.4.1 and
/// 8.4.2.7): XHTML if it takes that, else WML in its binary form, else WML as text. `None` if it names
/// none of them.
pub fn accepted_markup(headers: &[u8]) -> Option<Markup> {
    const ACCEPT: u8 = 0x80; // Well-known field name 0x00, on the default header code page
    let (mut xhtml, mut wmlc, mut wml) = (false, false, false);
    let mut page = 1;
    let mut rest = headers;
    while let Some((&first, after)) = rest.split_first() {
        let (is_accept, value) = match first {
            // Shift sequences (clause 8.4.2.6): the fields that follow are of another header code page
            127 => {
                let (&identity, after) = after.split_first()?;
                (page, rest) = (identity, after);
                continue;
            }
            1..=31 => {
                (page, rest) = (first, after);
                continue;
            }
            0x80.. => (page == 1 && first == ACCEPT, after),
            // A field name as text, ended by a zero
            _ => {
                let end = rest.iter().position(|&octet| octet == 0)?;
                (rest[..end].eq_ignore_ascii_case(b"accept"), &rest[end + 1..])
            }
        };
        // Clause 8.4.1.2: the first octet of a value tells its length
        let (&start, data) = value.split_first()?;
        let (media, after) = match start {
            0..=31 => {
                let (length, used) = if start == 31 { decode_uintvar(data)? } else { (u32::from(start), 0) };
                let data = data.get(used..)?;
                let (general, after) = (data.get(..length as usize)?, &data[length as usize..]);
                // Accept-general-form: the media range first, then its parameters
                let media = match general.first() {
                    Some(&code) if code >= 0x80 => Some(Media::Code(code & 0x7f)),
                    Some(32..=127) => Some(Media::Name(general.split(|&octet| octet == 0).next().unwrap_or_default())),
                    _ => None,
                };
                (media, after)
            }
            32..=127 => {
                let end = value.iter().position(|&octet| octet == 0)?;
                (Some(Media::Name(&value[..end])), &value[end + 1..])
            }
            0x80.. => (Some(Media::Code(start & 0x7f)), data),
        };
        rest = after;
        if !is_accept {
            continue;
        }
        match media {
            // application/vnd.wap.xhtml+xml, the type the station sends its XHTML pages as
            Some(Media::Code(0x45)) => xhtml = true,
            Some(Media::Code(0x14)) => wmlc = true,
            Some(Media::Code(0x08)) => wml = true,
            Some(Media::Name(name)) => match name.to_ascii_lowercase().as_slice() {
                b"application/vnd.wap.xhtml+xml" | b"application/xhtml+xml" => xhtml = true,
                b"application/vnd.wap.wmlc" => wmlc = true,
                b"text/vnd.wap.wml" => wml = true,
                _ => {}
            },
            _ => {}
        }
    }
    if xhtml {
        Some(Markup::Xhtml)
    } else if wmlc {
        Some(Markup::Wmlc)
    } else {
        wml.then_some(Markup::Wml)
    }
}

/// A media type in an Accept header: its number in the content type assignments, or its name
enum Media<'a> {
    Code(u8),
    Name(&'a [u8]),
}

// ---- Request classification -------------------------------------------------------------------

/// A classified WAP request (output of [`classify`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WapRequest {
    /// WTP Invoke wrapping WSP Connect. `retransmission` = WTP RID bit. `markup`: what the browser
    /// asks for in the headers of the session, see [`accepted_markup`].
    /// `segments`: its WTP takes messages in segments (WAP-224-WTP 8.2.2: not both trailer flags
    /// are set in the Invoke).
    WtpWspConnect {
        tid: u16,
        retransmission: bool,
        client_sdu: u32,
        server_sdu: u32,
        markup: Option<Markup>,
        segments: bool,
    },
    /// WTP Invoke wrapping WSP GET of `path`, or WSP Post of what a form sends to it (`sent`).
    /// `markup`: what the browser asks for in the headers of this request.
    WtpWspGet {
        tid: u16,
        retransmission: bool,
        path: String,
        markup: Option<Markup>,
        sent: Option<Vec<u8>>,
    },
    /// WTP Invoke wrapping WSP Resume of the session `session_id` (WAP-230-WSP 8.2.5.2).
    WtpWspResume {
        tid: u16,
        retransmission: bool,
        session_id: Option<u32>,
    },
    /// WTP Invoke wrapping WSP Disconnect (WAP-230-WSP 8.2.2.4): the browser ends the session
    /// `session_id`. No datagram is returned.
    WtpWspDisconnect { session_id: Option<u32> },
    /// WTP Ack of the transaction `tid` (WAP-224-WTP 8.3.3): no datagram is returned. `psn`: the
    /// packet of a segmented message that it acknowledges (Packet Sequence Number TPI, 8.4.5).
    WtpAck { tid: u16, psn: Option<u8> },
    /// WTP Negative Ack (WAP-224-WTP 8.3.7): the packets of the last group that are `missing`, none
    /// for the whole group.
    WtpNack { tid: u16, missing: Vec<u8> },
    /// WTP Abort of the transaction `tid` (WAP-224-WTP 8.3.4): no datagram is returned.
    /// `refuses_segments`: the reason tells that the browser takes no message of that size or in
    /// segments.
    WtpAbort { tid: u16, refuses_segments: bool },
    /// Plain-text `GET /path` carried directly in UDP (raw-UDP path, no WTP/WSP).
    TextGet { path: String },
    /// Unrecognised / unsupported payload of the given length.
    Unsupported { len: usize },
}

/// Advance past any WTP TPIs that follow the Invoke header when the CON flag is set (spec §2.7).
/// Returns the offset at which the WSP PDU begins.
fn skip_tpis(buf: &[u8], off: usize, con: bool) -> usize {
    tpis(buf, off, con).1
}

/// The WTP TPIs that follow a PDU header at `off` when its CON flag is set, as identity and data
/// (WAP-224-WTP 8.4.1, tables 23 and 24), and the offset behind them
fn tpis(buf: &[u8], mut off: usize, con: bool) -> (Vec<(u8, &[u8])>, usize) {
    let mut found = Vec::new();
    if !con {
        return (found, off);
    }
    while off < buf.len() {
        let h = buf[off];
        let long = h & 0x04 != 0;
        let (data, next) = if long {
            (off + 2, off + 2 + buf.get(off + 1).copied().unwrap_or(0) as usize)
        } else {
            (off + 1, off + 1 + (h & 0x03) as usize)
        };
        found.push(((h >> 3) & 0x0f, buf.get(data..next.min(buf.len())).unwrap_or_default()));
        off = next;
        if h & 0x80 == 0 {
            break; // continuation clear: last TPI
        }
    }
    (found, off)
}

/// Extract Client-SDU (0x80) and Server-SDU (0x81) from a WSP Connect capabilities blob.
fn parse_connect_sdus(caps: &[u8]) -> (u32, u32) {
    let (mut client, mut server) = (0u32, 0u32);
    let mut off = 0;
    while off < caps.len() {
        let Some((len, used)) = decode_uintvar(&caps[off..]) else {
            break;
        };
        let len = len as usize;
        let field = off + used;
        if len == 0 || field >= caps.len() || field + len > caps.len() {
            break;
        }
        let id = caps[field];
        let param = &caps[field + 1..field + len];
        if id == WSP_CAP_CLIENT_SDU {
            if let Some((v, _)) = decode_uintvar(param) {
                client = v;
            }
        } else if id == WSP_CAP_SERVER_SDU {
            if let Some((v, _)) = decode_uintvar(param) {
                server = v;
            }
        }
        off = field + len;
    }
    (client, server)
}

/// The octets of the content type that the headers of a Post begin with (WAP-230-WSP clause 8.4.2.24):
/// a well-known media type in one octet, a text string, or the general form behind its length
fn content_type_len(headers: &[u8]) -> usize {
    let len = match headers.first() {
        None => 0,
        Some(&short @ 0..=30) => 1 + short as usize,
        Some(31) => decode_uintvar(&headers[1..]).map_or(headers.len(), |(len, used)| 1 + used + len as usize),
        Some(0x80..) => 1,
        Some(_) => headers.iter().position(|&octet| octet == 0).map_or(headers.len(), |end| end + 1),
    };
    len.min(headers.len())
}

/// Classify the WAP request carried in a UDP payload. `<3` byte non-WTP payloads and anything that
/// is neither a recognised WTP PDU nor a text GET become [`WapRequest::Unsupported`].
pub fn classify(payload: &[u8]) -> WapRequest {
    if payload.is_empty() {
        return WapRequest::Unsupported { len: 0 };
    }
    let pdu_type = (payload[0] >> 3) & 0x0f;

    // WTP control PDUs first: Ack, Negative Ack and Abort get no response.
    if matches!(pdu_type, WTP_PDU_ACK | WTP_PDU_NACK | WTP_PDU_ABORT) {
        if payload.len() < 3 {
            return WapRequest::Unsupported { len: payload.len() };
        }
        let tid = u16::from_be_bytes([payload[1], payload[2]]) & WTP_TID_VALUE_MASK;
        return match pdu_type {
            WTP_PDU_ACK => {
                // The packet sequence number of a message of at most 256 packets has one octet
                let (tpis, _) = tpis(payload, 3, payload[0] & WTP_CON_FLAG != 0);
                let psn = tpis.iter().find(|(identity, _)| *identity == WTP_TPI_PSN).and_then(|(_, data)| data.last().copied());
                WapRequest::WtpAck { tid, psn }
            }
            WTP_PDU_NACK => {
                // [header][TID][number of missing packets][their sequence numbers]
                let number = payload.get(3).copied().unwrap_or(0) as usize;
                let missing = payload.get(4..).unwrap_or_default();
                WapRequest::WtpNack {
                    tid,
                    missing: missing[..number.min(missing.len())].to_vec(),
                }
            }
            _ => {
                let by_provider = payload[0] & 0x07 == WTP_ABORT_PROVIDER;
                let reason = payload.get(3).copied().unwrap_or(0);
                let refuses_segments = if by_provider {
                    matches!(reason, WTP_ABORT_PROTOERR | WTP_ABORT_NOTIMPLEMENTEDSAR | WTP_ABORT_MESSAGETOOLARGE)
                } else {
                    reason == WSP_ABORT_MRUEXCEEDED
                };
                WapRequest::WtpAbort { tid, refuses_segments }
            }
        };
    }

    if pdu_type == WTP_PDU_INVOKE && payload.len() >= 4 {
        let con = payload[0] & WTP_CON_FLAG != 0;
        let retransmission = payload[0] & WTP_RID_FLAG != 0;
        let segments = payload[0] & (WTP_GTR_FLAG | WTP_TTR_FLAG) != WTP_GTR_FLAG | WTP_TTR_FLAG;
        let tid = u16::from_be_bytes([payload[1], payload[2]]) & WTP_TID_VALUE_MASK;
        // payload[3] = Invoke header (TCL=2, canonical 0x12); WSP follows (after any TPIs).
        let wsp_off = skip_tpis(payload, 4, con);
        if wsp_off < payload.len() {
            let wsp = &payload[wsp_off..];
            match wsp[0] {
                WSP_PDU_CONNECT if wsp.len() >= 2 => {
                    // [0x01][version][CapLen uintvar][HeadersLen uintvar][Caps][Headers]
                    let mut o = 2;
                    let (cap_len, u1) = decode_uintvar(&wsp[o..]).unwrap_or((0, 0));
                    o += u1;
                    let (hdr_len, u2) = decode_uintvar(&wsp[o..]).unwrap_or((0, 0));
                    o += u2;
                    let cap_end = (o + cap_len as usize).min(wsp.len());
                    let (client_sdu, server_sdu) = parse_connect_sdus(&wsp[o..cap_end]);
                    let hdr_end = (cap_end + hdr_len as usize).min(wsp.len());
                    return WapRequest::WtpWspConnect {
                        tid,
                        retransmission,
                        client_sdu,
                        server_sdu,
                        markup: accepted_markup(&wsp[cap_end..hdr_end]),
                        segments,
                    };
                }
                // [0x09][SessionId uintvar][CapLen uintvar][Caps][Headers]
                WSP_PDU_RESUME => {
                    return WapRequest::WtpWspResume {
                        tid,
                        retransmission,
                        session_id: decode_uintvar(&wsp[1..]).map(|(id, _)| id),
                    };
                }
                // [0x05][ServerSessionId uintvar]
                WSP_PDU_DISCONNECT => {
                    return WapRequest::WtpWspDisconnect {
                        session_id: decode_uintvar(&wsp[1..]).map(|(id, _)| id),
                    };
                }
                m if (WSP_PDU_GET..=0x5f).contains(&m) => {
                    // [method][uintvar URILen][URI][headers]
                    let uri = decode_uintvar(&wsp[1..]).map(|(len, used)| {
                        let start = (1 + used).min(wsp.len());
                        wsp[start..].split_at((len as usize).min(wsp.len() - start))
                    });
                    let (uri, headers) = uri.unwrap_or_default();
                    return WapRequest::WtpWspGet {
                        tid,
                        retransmission,
                        path: String::from_utf8_lossy(uri).into_owned(),
                        markup: accepted_markup(headers),
                        sent: None,
                    };
                }
                // [0x60][UriLen uintvar][HeadersLen uintvar][Uri][ContentType][Headers][Data]
                // (WAP-230-WSP clause 8.2.3.2). The data reach to the end of the SDU.
                WSP_PDU_POST => {
                    let (uri_len, u1) = decode_uintvar(&wsp[1..]).unwrap_or((0, 0));
                    let (headers_len, u2) = decode_uintvar(&wsp[(1 + u1).min(wsp.len())..]).unwrap_or((0, 0));
                    let start = (1 + u1 + u2).min(wsp.len());
                    let uri_end = start.saturating_add(uri_len as usize).min(wsp.len());
                    let headers_end = uri_end.saturating_add(headers_len as usize).min(wsp.len());
                    let headers = &wsp[uri_end..headers_end];
                    let data = &wsp[headers_end..];
                    return WapRequest::WtpWspGet {
                        tid,
                        retransmission,
                        path: String::from_utf8_lossy(&wsp[start..uri_end]).into_owned(),
                        markup: accepted_markup(&headers[content_type_len(headers)..]),
                        sent: Some(data[..data.len().min(POST_MAX_OCTETS)].to_vec()),
                    };
                }
                _ => return WapRequest::Unsupported { len: payload.len() },
            }
        }
        return WapRequest::Unsupported { len: payload.len() };
    }

    // Not WTP: a plain-text "GET /path …" (raw-UDP path), else unsupported.
    if payload.len() >= 4 && &payload[..4] == b"GET " {
        let rest = &payload[4..];
        let end = rest
            .iter()
            .position(|&b| b == b' ' || b == b'\r' || b == b'\n')
            .unwrap_or(rest.len());
        return WapRequest::TextGet {
            path: String::from_utf8_lossy(&rest[..end]).into_owned(),
        };
    }

    WapRequest::Unsupported { len: payload.len() }
}

// ---- Response builders ------------------------------------------------------------------------

/// Wrap a WSP PDU in a WTP Result: `[0x12, respTID_be16, wsp…]` where respTID = (reqTID & 0x7fff) |
/// 0x8000 and the RID bit is always clear.
pub fn wtp_result(req_tid: u16, wsp: &[u8]) -> Vec<u8> {
    let resp_tid = (req_tid & WTP_TID_VALUE_MASK) | WTP_TID_RESPONSE_FLAG;
    let mut out = Vec::with_capacity(3 + wsp.len());
    out.push(WTP_RESULT_LAST_PACKET);
    out.extend_from_slice(&resp_tid.to_be_bytes());
    out.extend_from_slice(wsp);
    out
}

/// The packets of a WTP result that does not fit into one of them, each with at most `packet_max`
/// octets of `wsp` (WAP-224-WTP 7.14.2): a Result PDU, which is packet 0, and Segmented Result PDUs
/// with their packet sequence numbers (8.3.6, table 21). Every packet is a packet group of its own
/// (7.14.3) and asks for its acknowledgement with the group trailer; the last one has the
/// transmission trailer. `None` for a message of more packets than the sequence number counts.
pub fn wtp_result_packets(req_tid: u16, wsp: &[u8], packet_max: usize) -> Option<Vec<Vec<u8>>> {
    let resp_tid = ((req_tid & WTP_TID_VALUE_MASK) | WTP_TID_RESPONSE_FLAG).to_be_bytes();
    let chunks: Vec<&[u8]> = wsp.chunks(packet_max.clamp(1, WTP_GROUP_OCTETS_DEFAULT)).collect();
    if chunks.len() > WTP_PACKETS_MAX {
        return None;
    }
    let last = chunks.len().saturating_sub(1);
    let packets = chunks.iter().enumerate().map(|(psn, chunk)| {
        let trailer = if psn == last { WTP_TTR_FLAG } else { WTP_GTR_FLAG };
        let mut out = Vec::with_capacity(4 + chunk.len());
        if psn == 0 {
            out.push((WTP_PDU_RESULT << 3) | trailer);
            out.extend_from_slice(&resp_tid);
        } else {
            out.push((WTP_PDU_SEGMENTED_RESULT << 3) | trailer);
            out.extend_from_slice(&resp_tid);
            out.push(psn as u8);
        }
        out.extend_from_slice(chunk);
        out
    });
    Some(packets.collect())
}

/// A packet of [`wtp_result_packets`] as it is sent again: with the re-transmission indicator
/// (WAP-224-WTP 8.2.6)
pub fn wtp_retransmitted(packet: &[u8]) -> Vec<u8> {
    let mut out = packet.to_vec();
    if let Some(header) = out.first_mut() {
        *header |= WTP_RID_FLAG;
    }
    out
}

/// A WTP Abort of the WTP user (WAP-224-WTP 8.3.4, table 17): `[0x21, respTID_be16, reason]`, with
/// the TID as in a Result.
pub fn wtp_abort(req_tid: u16, reason: u8) -> Vec<u8> {
    let resp_tid = (req_tid & WTP_TID_VALUE_MASK) | WTP_TID_RESPONSE_FLAG;
    let mut out = vec![(WTP_PDU_ABORT << 3) | WTP_ABORT_USER];
    out.extend_from_slice(&resp_tid.to_be_bytes());
    out.push(reason);
    out
}

/// Encode one Connect-Reply capability: `[uintvar(1+len(val)), id, uintvar(val)]`.
fn connect_reply_cap(id: u8, value: u32) -> Vec<u8> {
    let val = encode_uintvar(value);
    let mut cap = encode_uintvar((1 + val.len()) as u32);
    cap.push(id);
    cap.extend_from_slice(&val);
    cap
}

/// The largest SDU the station sends to a browser that takes `offered` octets, of the `max` its link
/// carries. An offer of 0 stands for no limit (WAP-230-WSP 8.3.2.1).
pub fn agreed_client_sdu(offered: u32, max: u32) -> u32 {
    if offered == 0 { max } else { offered.min(max) }
}

/// Build the WSP Connect-Reply PDU: `[0x02, 0x01, uintvar(caps_len), 0x00, <caps>]`. Server session
/// id hardcoded 0x01, HeadersLength 0x00; only Client-/Server-SDU echoed: the Client-SDU as
/// [`agreed_client_sdu`] with `client_max`, the Server-SDU clamped to 545.
pub fn wsp_connect_reply(client_sdu: u32, server_sdu: u32, client_max: u32) -> Vec<u8> {
    let mut caps = connect_reply_cap(WSP_CAP_CLIENT_SDU, agreed_client_sdu(client_sdu, client_max));
    caps.extend_from_slice(&connect_reply_cap(
        WSP_CAP_SERVER_SDU,
        server_sdu.min(WSP_CONNECT_REPLY_SDU_MAX),
    ));
    let mut out = vec![WSP_PDU_CONNECT_REPLY, WSP_SERVER_SESSION_ID];
    out.extend_from_slice(&encode_uintvar(caps.len() as u32));
    out.push(0x00); // HeadersLength
    out.extend_from_slice(&caps);
    out
}

/// Build a WSP Reply (GET success): `[0x04, 0x20, 0x01, content_type, body…]`.
pub fn wsp_reply(content_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&[WSP_PDU_REPLY, WSP_STATUS_OK, 0x01, content_type]);
    out.extend_from_slice(body);
    out
}

/// The same for a page that the browser must ask for again each time it is opened, instead of showing
/// the one it has kept: `[0x04, 0x20, 0x03, content_type, cache_control, no_cache, body…]`.
pub fn wsp_live_reply(content_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + body.len());
    out.extend_from_slice(&[WSP_PDU_REPLY, WSP_STATUS_OK, 0x03, content_type]);
    out.extend_from_slice(&WSP_NO_CACHE);
    out.extend_from_slice(body);
    out
}

/// Build a WSP Resume-OK reply: exactly `[0x04, 0x20, 0x00]`.
pub fn wsp_resume_ok() -> Vec<u8> {
    vec![WSP_PDU_REPLY, WSP_STATUS_OK, 0x00]
}

/// The BS WAP endpoint (address/port/ttl the responses originate from).
#[derive(Debug, Clone, Copy)]
pub struct WapEndpoint {
    pub address: [u8; 4],
    pub port: u16,
    pub response_ttl: u8,
}

/// Build the downlink IPv4/UDP datagram for a WAP response: source/destination and ports swapped
/// relative to the request, IP id = request_id + 1 (wrapping), ttl from the endpoint, UDP checksum
/// 0 (spec §5.1).
pub fn build_response_datagram(
    endpoint: &WapEndpoint,
    request: &ip::Ipv4<'_>,
    request_src_port: u16,
    request_ip_id: u16,
    udp_payload: &[u8],
) -> Vec<u8> {
    ip::build_ipv4_udp(
        endpoint.address,
        request.src,
        endpoint.port,
        request_src_port,
        request_ip_id.wrapping_add(1),
        endpoint.response_ttl,
        udp_payload,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // §2.11 / §7.4: 2-octet uintvar 0x82 0x64 = 356; 545 encodes to [0x84, 0x21].
    #[test]
    fn uintvar_codec() {
        assert_eq!(decode_uintvar(&[0x82, 0x64]), Some((356, 2)));
        assert_eq!(encode_uintvar(545), vec![0x84, 0x21]);
        assert_eq!(encode_uintvar(0), vec![0x00]);
        assert_eq!(decode_uintvar(&encode_uintvar(327680)).unwrap().0, 327680);
    }

    /// Build a synthetic WSP Connect mirroring the MXP600 capture (§7.4): WTP Invoke header
    /// `0x0b 13cc 12` (CON=0, Invoke, RID=1, TID 0x13cc, TCL=2), WSP Connect with Client-/Server-SDU
    /// = 327680.
    fn mxp600_connect() -> Vec<u8> {
        let sdu = encode_uintvar(327680);
        let cap = |id: u8| {
            let mut c = encode_uintvar((1 + sdu.len()) as u32);
            c.push(id);
            c.extend_from_slice(&sdu);
            c
        };
        let mut caps = cap(WSP_CAP_CLIENT_SDU);
        caps.extend_from_slice(&cap(WSP_CAP_SERVER_SDU));
        let mut wsp = vec![WSP_PDU_CONNECT, 0x10]; // Connect, version 0x10
        wsp.extend_from_slice(&encode_uintvar(caps.len() as u32)); // CapLen
        wsp.push(0x00); // HeadersLen 0
        wsp.extend_from_slice(&caps);
        let mut pkt = vec![0x0b, 0x13, 0xcc, 0x12]; // WTP Invoke header
        pkt.extend_from_slice(&wsp);
        pkt
    }

    #[test]
    fn classify_mxp600_connect() {
        assert_eq!(
            classify(&mxp600_connect()),
            WapRequest::WtpWspConnect {
                tid: 0x13cc,
                retransmission: true,
                client_sdu: 327680,
                server_sdu: 327680,
                markup: None,
                segments: true,
            }
        );
    }

    // §7.4 ConnectReply: WTP Result (TID 0x13cc -> 0x93cc) wrapping the WSP Connect-Reply with both
    // SDUs clamped 327680 -> 545.
    #[test]
    fn connect_reply_vector() {
        let wsp = wsp_connect_reply(327680, 327680, WSP_CONNECT_REPLY_SDU_MAX);
        let out = wtp_result(0x13cc, &wsp);
        let want = hex("12 93 cc 02 01 08 00 03 80 84 21 03 81 84 21");
        assert_eq!(out, want);
    }

    // An MS whose link carries more gets a Client-SDU of 1 400 octets (0x8a78); what it may send stays 545
    #[test]
    fn connect_reply_names_a_larger_client_sdu() {
        let wsp = wsp_connect_reply(327680, 327680, WSP_CLIENT_SDU_LARGE);
        assert_eq!(wsp, hex("02 01 08 00 03 80 8a 78 03 81 84 21"));
        // Never more than the browser takes; 0 stands for no limit
        assert_eq!(agreed_client_sdu(800, WSP_CLIENT_SDU_LARGE), 800);
        assert_eq!(agreed_client_sdu(0, WSP_CLIENT_SDU_LARGE), 1400);
        assert_eq!(agreed_client_sdu(327680, WSP_CONNECT_REPLY_SDU_MAX), 545);
    }

    // §7.4 WSP GET response prefix (TID 0x1234, XHTML content-type 0xC5).
    #[test]
    fn get_reply_prefix() {
        let wsp = wsp_reply(WSP_CT_XHTML, b"<html/>");
        let out = wtp_result(0x1234, &wsp);
        assert_eq!(&out[..7], &hex("12 92 34 04 20 01 c5")[..]);
        assert_eq!(&out[7..], b"<html/>");
    }

    #[test]
    fn live_reply_tells_the_browser_not_to_keep_it() {
        assert_eq!(wsp_live_reply(WSP_CT_XHTML, b"<html/>"), [&hex("04 20 03 c5 88 80")[..], b"<html/>"].concat());
    }

    // §7.4 WSP Resume (TID 0x13f5) -> [0x12, 0x93, 0xf5, 0x04, 0x20, 0x00].
    #[test]
    fn resume_ok_vector() {
        assert_eq!(wtp_result(0x13f5, &wsp_resume_ok()), hex("12 93 f5 04 20 00"));
    }

    /// The Resume of a Motorola MTP6650 (field log 2026-12-24): session 1, no capabilities.
    #[test]
    fn classify_wsp_resume() {
        assert_eq!(
            classify(&hex("0a 1c 8a 12 09 01 00")),
            WapRequest::WtpWspResume {
                tid: 0x1c8a,
                retransmission: false,
                session_id: Some(1),
            }
        );
        assert_eq!(
            classify(&hex("0b 1c 8a 12 09 82 2c 00")),
            WapRequest::WtpWspResume {
                tid: 0x1c8a,
                retransmission: true,
                session_id: Some(300),
            }
        );
    }

    #[test]
    fn classify_wsp_disconnect() {
        assert_eq!(classify(&hex("0a 1c 8b 00 05 01")), WapRequest::WtpWspDisconnect { session_id: Some(1) });
    }

    /// A browser of WAP 2 as the Motorola MTP6650 names its formats (field log 2026-12-23, shortened):
    /// a header as text first, the binary WML types as numbers, the XHTML types as text, one of them in
    /// the general form with a parameter. Then a field of another header code page, which is no Accept.
    #[test]
    fn browser_of_wap_2_asks_for_xhtml() {
        let mut headers = b"Encoding-version\x001.3\x00".to_vec();
        headers.extend(hex("80 94 80 95 80 83 80 9d 80 a0"));
        headers.extend(b"\x80application/vnd.wap.xhtml+xml\x00");
        let general = b"application/xhtml+xml\x00profile\x00\"http://www.wapforum.org/xhtml\"\x00";
        headers.extend([&[0x80, 31, general.len() as u8][..], general].concat());
        headers.extend(hex("83 02 83 99"));
        assert_eq!(accepted_markup(&headers), Some(Markup::Xhtml));
        // Without the XHTML types it is a browser of WAP 1
        assert_eq!(accepted_markup(&headers[..headers.len() - general.len() - 3 - 31 - 4]), Some(Markup::Wmlc));
    }

    #[test]
    fn browser_of_wap_1_asks_for_wml() {
        // WAP-230-WSP appendix B.1.1: Accept: application/vnd.wap.wmlc
        assert_eq!(accepted_markup(&hex("80 94")), Some(Markup::Wmlc));
        assert_eq!(accepted_markup(&hex("80 94 80 88 80 a1")), Some(Markup::Wmlc));
        assert_eq!(accepted_markup(&hex("80 88")), Some(Markup::Wml));
        assert_eq!(accepted_markup(b"Accept\x00text/vnd.wap.wml\x00"), Some(Markup::Wml));
        // The general form with a quality: length 3, the type, Q-value
        assert_eq!(accepted_markup(&hex("80 03 94 80 05")), Some(Markup::Wmlc));
    }

    #[test]
    fn browser_that_names_no_markup() {
        assert_eq!(accepted_markup(&[]), None);
        assert_eq!(accepted_markup(&hex("80 9d 80 a0 83 99")), None);
        // On another header code page 0x80 is not Accept: short cut shift, and shift with its delimiter
        assert_eq!(accepted_markup(&hex("10 80 94")), None);
        assert_eq!(accepted_markup(&hex("7f 10 80 94")), None);
        // Cut off in the middle of a value
        assert_eq!(accepted_markup(&hex("80 1f")), None);
        assert_eq!(accepted_markup(b"\x80text/vnd.wap"), None);
    }

    #[test]
    fn requests_carry_what_the_browser_asks_for() {
        // WSP Connect with two octets of headers behind the capabilities, WSP Get with headers behind the URI
        let connect = classify(&hex("0a 13 cc 12 01 10 05 02 04 80 94 80 00 80 94"));
        assert!(matches!(connect, WapRequest::WtpWspConnect { client_sdu: 327680, markup: Some(Markup::Wmlc), .. }), "{connect:?}");
        let get = classify(&hex("0a 13 cd 12 40 01 2f 80 88"));
        assert_eq!(
            get,
            WapRequest::WtpWspGet {
                tid: 0x13cd,
                retransmission: false,
                path: "/".to_string(),
                markup: Some(Markup::Wml),
                sent: None,
            }
        );
    }

    /// WSP Post (WAP-230-WSP clause 8.2.3.2): the lengths of the URI and of content type plus headers,
    /// the URI, the content type (0x92: application/x-www-form-urlencoded, table 40), headers, data
    #[test]
    fn post_of_a_form_is_read() {
        let post = classify(&hex("0a 13 ce 12  60 04 03  2f 75 2f 31  92 80 94  71 3d 61 2b 62"));
        assert_eq!(
            post,
            WapRequest::WtpWspGet {
                tid: 0x13ce,
                retransmission: false,
                path: "/u/1".to_string(),
                markup: Some(Markup::Wmlc),
                sent: Some(b"q=a+b".to_vec()),
            }
        );
        // The content type in its general form, with a character set, and as text; no data
        let general = classify(&hex("0a 13 cf 12  60 01 06  2f  03 92 81 ea 80 88"));
        assert!(matches!(&general, WapRequest::WtpWspGet { markup: Some(Markup::Wml), sent: Some(sent), .. } if sent.is_empty()), "{general:?}");
        let text = classify(&hex("0a 13 cf 12  60 01 05  2f  61 2f 62 00 2a  78"));
        assert!(matches!(&text, WapRequest::WtpWspGet { path, markup: None, sent: Some(sent), .. } if path == "/" && sent == b"x"), "{text:?}");
        // Lengths that reach behind the end do no harm
        for broken in ["0a 13 cf 12 60", "0a 13 cf 12 60 7f 7f 2f", "0a 13 cf 12 60 01 7f 2f 1f", "0a 13 cf 12 60 01 02 2f 1e 01"] {
            assert!(matches!(classify(&hex(broken)), WapRequest::WtpWspGet { sent: Some(_), .. }), "{broken}");
        }
        assert_eq!(content_type_len(&hex("92 80 94")), 1);
        assert_eq!(content_type_len(&hex("03 92 81 ea 80")), 4);
        assert_eq!(content_type_len(&hex("1f 02 92 81 80")), 4);
        assert_eq!(content_type_len(&hex("61 2f 62 00 80")), 4);
        assert_eq!(content_type_len(&[]), 0);
    }

    /// WAP-224-WTP table 17: Abort (PDU type 4) of the user (abort type 1), the TID with the
    /// direction bit, then the reason: here DISCONNECT of WSP.
    #[test]
    fn abort_vector() {
        assert_eq!(wtp_abort(0x1c8a, WSP_ABORT_DISCONNECT), hex("21 9c 8a e1"));
        assert_eq!(
            classify(&wtp_abort(0x1c8a, WSP_ABORT_DISCONNECT)),
            WapRequest::WtpAbort {
                tid: 0x1c8a,
                refuses_segments: false
            }
        );
    }

    // §7.4 control PDUs -> no datagram.
    #[test]
    fn control_pdus_no_response() {
        assert_eq!(classify(&hex("18 13 cc")), WapRequest::WtpAck { tid: 0x13cc, psn: None });
        assert_eq!(
            classify(&hex("20 13 cc 01")),
            WapRequest::WtpAbort {
                tid: 0x13cc,
                refuses_segments: true
            }
        );
    }

    fn wsp_of(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    // WAP-224-WTP 7.14.2, 7.14.3 and tables 15 and 21: packet 0 is a Result PDU, the others are
    // Segmented Result PDUs with their number, every packet ends its group, the last one the message
    #[test]
    fn large_result_goes_out_in_packets() {
        let wsp = wsp_of(3000);
        let packets = wtp_result_packets(0x13cd, &wsp, 1399).unwrap();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0][..3], hex("14 93 cd"), "Result, group trailer");
        assert_eq!(packets[1][..4], hex("34 93 cd 01"), "Segmented Result 1, group trailer");
        assert_eq!(packets[2][..4], hex("32 93 cd 02"), "Segmented Result 2, transmission trailer");
        assert_eq!([packets[0].len(), packets[1].len(), packets[2].len()], [3 + 1399, 4 + 1399, 4 + 202]);
        let joined: Vec<u8> = [&packets[0][3..], &packets[1][4..], &packets[2][4..]].concat();
        assert_eq!(joined, wsp);
        // The re-transmission indicator is the only difference of a packet that is sent again
        assert_eq!(wtp_retransmitted(&packets[1])[..4], hex("35 93 cd 01"));
        assert_eq!(wtp_retransmitted(&packets[1])[4..], packets[1][4..]);
    }

    // Table 30: a receiver that has not said otherwise takes 1405 octets in a packet group
    #[test]
    fn packet_group_keeps_to_the_default_of_the_receiver() {
        let packets = wtp_result_packets(1, &wsp_of(3000), 5000).unwrap();
        assert_eq!(packets[0].len(), 3 + WTP_GROUP_OCTETS_DEFAULT);
    }

    // 7.14.2: the packet sequence number must not wrap
    #[test]
    fn result_of_too_many_packets_is_not_built() {
        assert_eq!(wtp_result_packets(1, &wsp_of(256 * 10), 10).map(|packets| packets.len()), Some(256));
        assert_eq!(wtp_result_packets(1, &wsp_of(256 * 10 + 1), 10), None);
    }

    // Table 12: an Invoke with both trailer flags comes from a WTP without segmentation
    #[test]
    fn connect_tells_whether_the_browser_takes_segments() {
        let takes = |header: &str| match classify(&hex(&format!("{header} 13 cc 12 01 10 00 00"))) {
            WapRequest::WtpWspConnect { segments, .. } => segments,
            other => panic!("{other:?}"),
        };
        assert!(takes("0a"), "transmission trailer only");
        assert!(!takes("0e"), "both trailers");
    }

    // Tables 16, 25 and 32: the Ack of a packet group names its last packet in a PSN TPI
    #[test]
    fn ack_names_the_packet_it_acknowledges() {
        assert_eq!(classify(&hex("98 13 cd 19 02")), WapRequest::WtpAck { tid: 0x13cd, psn: Some(2) });
        // Behind another TPI, here an Option TPI with the maximum group
        assert_eq!(
            classify(&hex("98 13 cd 93 04 05 7d 19 00")),
            WapRequest::WtpAck { tid: 0x13cd, psn: Some(0) }
        );
    }

    // Table 22
    #[test]
    fn nack_names_the_missing_packets() {
        assert_eq!(
            classify(&hex("38 13 cd 02 04 06")),
            WapRequest::WtpNack {
                tid: 0x13cd,
                missing: vec![4, 6]
            }
        );
        assert_eq!(
            classify(&hex("38 13 cd 00")),
            WapRequest::WtpNack {
                tid: 0x13cd,
                missing: vec![]
            }
        );
    }

    // Tables 18 and 19, WAP-230-WSP table 35
    #[test]
    fn abort_tells_whether_the_browser_refuses_segments() {
        let refuses = |abort: &str| match classify(&hex(abort)) {
            WapRequest::WtpAbort { refuses_segments, .. } => refuses_segments,
            other => panic!("{other:?}"),
        };
        assert!(refuses("20 13 cd 04"), "provider: SAR not implemented");
        assert!(refuses("20 13 cd 09"), "provider: message too large");
        assert!(refuses("21 13 cd e6"), "user: MRU exceeded");
        assert!(!refuses("21 13 cd e4"), "user: the browser has given up the request");
        assert!(!refuses("20 13 cd 08"), "provider: no response");
    }

    // §7.4 `[0x01,0x40,0x00]` (type nibble 0) -> text path -> Unsupported{3}.
    #[test]
    fn unsupported_three_bytes() {
        assert_eq!(classify(&hex("01 40 00")), WapRequest::Unsupported { len: 3 });
    }

    #[test]
    fn classify_wsp_get() {
        // WTP Invoke (CON=0, RID=0, TID 0x1234, TCL=2) + WSP GET "/status.xhtml".
        let path = b"/status.xhtml";
        let mut wsp = vec![WSP_PDU_GET];
        wsp.extend_from_slice(&encode_uintvar(path.len() as u32));
        wsp.extend_from_slice(path);
        let mut pkt = vec![0x08, 0x12, 0x34, 0x12];
        pkt.extend_from_slice(&wsp);
        assert_eq!(
            classify(&pkt),
            WapRequest::WtpWspGet {
                tid: 0x1234,
                retransmission: false,
                path: "/status.xhtml".to_string(),
                markup: None,
                sent: None,
            }
        );
    }

    #[test]
    fn classify_text_get() {
        assert_eq!(
            classify(b"GET /status.xhtml HTTP/1.0\r\n"),
            WapRequest::TextGet {
                path: "/status.xhtml".to_string()
            }
        );
    }

    // §7.4 endpoint swap: request id 0x2222 -> response id 0x2223; IPs/ports swapped; ttl 32.
    #[test]
    fn endpoint_swap() {
        let endpoint = WapEndpoint {
            address: [10, 0, 0, 1],
            port: 9200,
            response_ttl: 32,
        };
        let req = ip::build_ipv4_udp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 9200, 0x2222, 32, b"x");
        let parsed = ip::parse_ipv4(&req).unwrap();
        let udp = ip::parse_udp(parsed.payload).unwrap();
        let resp = build_response_datagram(&endpoint, &parsed, udp.src_port, parsed.id, b"y");
        let rip = ip::parse_ipv4(&resp).unwrap();
        assert_eq!(rip.src, [10, 0, 0, 1]);
        assert_eq!(rip.dst, [10, 0, 0, 226]);
        assert_eq!(rip.id, 0x2223);
        assert_eq!(rip.ttl, 32);
        let rudp = ip::parse_udp(rip.payload).unwrap();
        assert_eq!(rudp.src_port, 9200);
        assert_eq!(rudp.dst_port, 49152);
    }
}
