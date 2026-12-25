//! WAP browser: WTP and WSP over UDP, the way the captures in `sndcp::wap_ip` show it

use std::collections::BTreeMap;
use tetra_core::TdmaTime;
use tetra_entities::sndcp::ip;

const GATEWAY: [u8; 4] = [10, 0, 0, 1];
const PORT: u16 = 9200;
/// A request without an answer is repeated after about 10 seconds, and given up after some repeats
const RETRY_INTERVAL: i32 = 706;
const MAX_REPEATS: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Connect,
    Resume,
    Get,
    Done,
}

/// What a browser does with an answer that comes in several packets (WAP-224-WTP 7.14)
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Segments {
    /// Puts it together and acknowledges every packet group, as its Invoke says (table 12)
    Takes,
    /// Says so in its Invoke, but drops what is not a whole answer and goes on asking
    Ignores,
    /// Says so in its Invoke, but aborts such an answer: segmentation is not implemented (table 19).
    /// The user reads an error and tries again.
    Aborts,
    /// Says in its Invoke that it takes none (both trailer flags)
    Refuses,
}

pub struct Browser {
    step: Step,
    /// The address the station has given the radio with its PDP context
    pub address: [u8; 4],
    /// WTP transaction
    tid: u16,
    ip_id: u16,
    /// When the request was last sent
    asked: Option<TdmaTime>,
    repeats: u32,
    /// WTP Acks and Aborts to send
    acks: Vec<Vec<u8>>,
    pub segments: Segments,
    /// The packets of the answer that is coming in, by packet sequence number
    packets: BTreeMap<u8, Vec<u8>>,
    /// How many answers it has put together from more than one packet
    pub assembled: u32,
    /// How many packets have come more than once
    pub repeated_packets: u32,
    /// The Ack of the packet with this number, of the answer in several packets with this number, gets
    /// lost on its way to the station. Both count from 0.
    pub loses_ack_of: Option<(u32, u8)>,
    /// How often it has aborted an answer in several packets
    pub aborts: u32,
    /// How many packets of such answers it has dropped
    pub dropped_packets: u32,
    /// The packet with this number arrives damaged the first time: the browser asks for it again
    /// with a Negative Ack (WAP-224-WTP table 22)
    pub nacks_once: Option<u8>,
    /// After this many timeslots without an answer it repeats its request
    pub retry_interval: i32,
    /// A packet of the answer has come since it last looked: the answer is on its way, so it does
    /// not ask again yet
    has_news: bool,
    pages_wanted: usize,
    /// What it asks the gateway for
    pub path: String,
    pub pages: Vec<Vec<u8>>,
    /// WSP content type of each page
    pub content_types: Vec<u8>,
    /// Whether it may show each page again without asking the gateway for it
    pub kept: Vec<bool>,
    /// The largest WSP SDU the gateway has said it sends in this session
    pub client_sdu: usize,
    /// How often the user has read "Server not responding" and has tried again
    pub failures: u32,
    /// How often the gateway has told it that its session is gone, and it has connected again
    pub reconnects: u32,
    /// The headers of its session: the Accept headers that name what it shows
    pub accept: Vec<u8>,
    /// What the form of the page sends with the next request, as a WSP Post
    pub sent: Option<Vec<u8>>,
}

impl Browser {
    pub fn new(pages_wanted: usize) -> Self {
        Browser {
            step: if pages_wanted > 0 { Step::Connect } else { Step::Done },
            address: [0; 4],
            tid: 0x13cc,
            ip_id: 1,
            asked: None,
            repeats: 0,
            acks: Vec::new(),
            segments: Segments::Takes,
            packets: BTreeMap::new(),
            assembled: 0,
            repeated_packets: 0,
            loses_ack_of: None,
            aborts: 0,
            dropped_packets: 0,
            nacks_once: None,
            retry_interval: RETRY_INTERVAL,
            has_news: false,
            pages_wanted,
            path: "/status.xhtml".to_string(),
            pages: Vec::new(),
            content_types: Vec::new(),
            kept: Vec::new(),
            client_sdu: 1400,
            failures: 0,
            reconnects: 0,
            accept: Vec::new(),
            sent: None,
        }
    }

    /// A browser of WAP 1: it shows WML, which it gets in its binary form, and says so with
    /// Accept: application/vnd.wap.wmlc (WAP-230-WSP appendix B.1.1)
    pub fn of_wap_1(&mut self) {
        self.accept = vec![0x80, 0x94];
    }

    /// It has a session from before, as after a restart of the station, and goes on with it
    pub fn keep_session(&mut self) {
        if self.step == Step::Connect {
            self.step = Step::Get;
        }
    }

    /// The same, but it resumes the session first, as a radio does under a new PDP context
    pub fn resume_session(&mut self) {
        if self.step == Step::Connect {
            self.step = Step::Resume;
        }
    }

    pub fn is_done(&self) -> bool {
        self.step == Step::Done && self.acks.is_empty()
    }

    /// The user opens more pages
    pub fn open(&mut self, pages: usize) {
        self.pages_wanted += pages;
        self.next(Step::Get);
    }

    fn next(&mut self, step: Step) {
        self.step = step;
        self.tid = self.tid.wrapping_add(1) & 0x7fff;
        self.asked = None;
        self.repeats = 0;
        self.packets.clear();
    }

    fn datagram(&mut self, payload: &[u8]) -> Vec<u8> {
        self.ip_id = self.ip_id.wrapping_add(1);
        ip::build_ipv4_udp(self.address, GATEWAY, 49152, PORT, self.ip_id, 32, payload)
    }

    /// The next datagram to send
    pub fn poll(&mut self, now: TdmaTime) -> Option<Vec<u8>> {
        if !self.acks.is_empty() {
            let ack = self.acks.remove(0);
            return Some(self.datagram(&ack));
        }
        if std::mem::take(&mut self.has_news) && self.asked.is_some() {
            self.asked = Some(now);
        }
        if self.step == Step::Done || self.asked.is_some_and(|asked| now.diff(asked) < self.retry_interval) {
            return None;
        }
        if self.repeats == MAX_REPEATS {
            self.failures += 1;
            self.next(Step::Connect);
        }
        // WTP Invoke, class 2, with the retransmission bit from the second time on. The radio in the
        // field log sets the transmission trailer only; with the group trailer too it stands for a
        // WTP without segmentation (WAP-224-WTP table 12).
        let [high, low] = self.tid.to_be_bytes();
        let trailers = if self.segments == Segments::Refuses { 0x0e } else { 0x0a };
        let mut payload = vec![trailers | self.asked.is_some() as u8, high, low, 0x12];
        self.repeats += self.asked.is_some() as u32;
        self.asked = Some(now);
        match self.step {
            // WSP Connect: version 1.0, capabilities Client-SDU and Server-SDU of 327 680 octets, as the
            // radio in the field log names them
            Step::Connect => {
                payload.extend([0x01, 0x10, 0x0a, self.accept.len() as u8, 0x04, 0x80, 0x94, 0x80, 0x00, 0x04, 0x81, 0x94, 0x80, 0x00]);
                payload.extend(&self.accept);
            }
            // WSP Resume of session 1 without capabilities, as the radio in the field log sends it
            Step::Resume => payload.extend([0x09, 0x01, 0x00]),
            _ => match &self.sent {
                // WSP Post (WAP-230-WSP 8.2.3.2) with the content type application/x-www-form-urlencoded
                Some(sent) => {
                    payload.extend([0x60, self.path.len() as u8, 0x01]);
                    payload.extend(self.path.as_bytes());
                    payload.push(0x92);
                    payload.extend(sent);
                }
                None => {
                    payload.extend([0x40, self.path.len() as u8]);
                    payload.extend(self.path.as_bytes());
                }
            },
        }
        Some(self.datagram(&payload))
    }

    /// An IP datagram from the station
    pub fn receive(&mut self, datagram: &[u8]) {
        let packet = ip::parse_ipv4(datagram).expect("a valid IPv4 packet");
        assert_eq!((packet.src, packet.dst), (GATEWAY, self.address));
        let udp = ip::parse_udp(packet.payload).expect("a valid UDP datagram");
        assert_eq!((udp.src_port, udp.dst_port), (PORT, 49152));
        // WTP Abort of the user with the reason DISCONNECT of WSP (WAP-224-WTP table 17, WAP-230-WSP
        // table 35): the session is gone (client state tables), so the browser connects again. An
        // Abort is not acknowledged.
        if let [0x21, high, low, 0xE1] = udp.payload {
            let tid = u16::from_be_bytes([*high, *low]);
            assert_ne!(tid & 0x8000, 0, "the responder sets the top bit");
            if tid & 0x7fff == self.tid && matches!(self.step, Step::Get | Step::Resume) {
                self.reconnects += 1;
                self.next(Step::Connect);
            }
            return;
        }
        // Result PDU (WAP-224-WTP table 15) or Segmented Result PDU with its packet sequence number
        // (table 21), without TPIs
        let (header, high, low, psn, data) = match udp.payload {
            [header @ 0x10..=0x17, high, low, data @ ..] => (*header, *high, *low, 0, data),
            [header @ 0x30..=0x37, high, low, psn, data @ ..] => (*header, *high, *low, *psn, data),
            _ => panic!("no WTP Result: {:02x?}", udp.payload),
        };
        let (is_group_end, is_end, is_repeated) = (header & 0x04 != 0, header & 0x02 != 0, header & 0x01 != 0);
        let tid = u16::from_be_bytes([high, low]);
        assert_ne!(tid & 0x8000, 0, "the responder sets the top bit");
        let [high, low] = (tid & 0x7fff).to_be_bytes();
        if header == 0x12 {
            // The whole answer in one packet
            self.acks.push(vec![0x18, high, low]);
            if tid & 0x7fff == self.tid {
                self.take(data);
            }
            return;
        }
        assert!(self.segments != Segments::Refuses, "an answer in segments for a browser that takes none");
        assert!(is_end || is_group_end, "every packet is a packet group of its own");
        assert!(data.len() <= 1405, "a packet group of {} octets", data.len());
        // Ack with the Packet Sequence Number TPI (WAP-224-WTP tables 16 and 32)
        let ack = vec![0x98, high, low, 0x19, psn];
        if tid & 0x7fff != self.tid {
            // The last packet of an answer that it has: its Ack has got lost
            self.repeated_packets += 1;
            self.acks.push(ack);
            return;
        }
        match self.segments {
            Segments::Ignores => {
                self.dropped_packets += 1;
                return;
            }
            Segments::Aborts => {
                // Abort of the provider, NOTIMPLEMENTEDSAR (tables 17 to 19)
                self.acks.push(vec![0x20, high, low, 0x04]);
                self.aborts += 1;
                let step = self.step;
                self.next(step);
                return;
            }
            _ => {}
        }
        self.has_news = true;
        if self.nacks_once == Some(psn) {
            self.nacks_once = None;
            self.acks.push(vec![0x38, high, low, 0x01, psn]);
            return;
        }
        if self.packets.insert(psn, data.to_vec()).is_some() {
            assert!(is_repeated, "packet {psn} twice without the re-transmission indicator");
            self.repeated_packets += 1;
        } else {
            // The one that it has asked for again comes with the indicator and is new to it all the same
            self.repeated_packets += u32::from(is_repeated);
        }
        // Stop and wait (7.14.3): the packets come in their order
        assert!((0..=psn).all(|psn| self.packets.contains_key(&psn)), "packet {psn} before the ones in front of it");
        if self.loses_ack_of == Some((self.assembled, psn)) {
            self.loses_ack_of = None;
        } else {
            self.acks.push(ack);
        }
        if is_end {
            let wsp: Vec<u8> = std::mem::take(&mut self.packets).into_values().flatten().collect();
            self.assembled += 1;
            self.take(&wsp);
        }
    }

    /// The WSP PDU of an answer
    fn take(&mut self, wsp: &[u8]) {
        match (self.step, wsp) {
            (Step::Connect, [0x02, _session, caps_len, _headers_len, rest @ ..]) => {
                // Capabilities (WAP-230-WSP 8.3.2): length, identifier, value; 0x80 is the Client-SDU
                let mut caps = &rest[..usize::from(*caps_len)];
                while let [len, id, more @ ..] = caps {
                    let (value, after) = more.split_at(usize::from(*len) - 1);
                    if *id == 0x80 {
                        self.client_sdu = value.iter().fold(0, |sdu, octet| sdu << 7 | usize::from(octet & 0x7f));
                    }
                    caps = after;
                }
                self.next(Step::Get);
            }
            // Reply PDU without headers and body: the session is resumed
            (Step::Resume, [0x04, 0x20, 0x00]) => self.next(Step::Get),
            (Step::Get, [0x04, 0x20, headers_len, rest @ ..]) => {
                // A larger one a browser refuses (MRUEXCEEDED, WAP-230-WSP 7.1.5)
                assert!(wsp.len() <= self.client_sdu, "an SDU of {} octets, {} are agreed", wsp.len(), self.client_sdu);
                // Reply PDU (WAP-230-WSP 8.2.3.3): the content type and the headers count as the headers
                let (headers, page) = rest.split_at(usize::from(*headers_len));
                let [content_type, headers @ ..] = headers else {
                    panic!("no content type in {wsp:02x?}");
                };
                // Cache-Control: no-cache with the numbers of encoding version 1.1, the only header it knows
                let no_cache = match headers {
                    [] => false,
                    [0x88, 0x80] => true,
                    _ => panic!("unknown headers {headers:02x?}"),
                };
                self.pages.push(page.to_vec());
                self.content_types.push(*content_type);
                self.kept.push(!no_cache);
                self.sent = None;
                let more = self.pages.len() < self.pages_wanted;
                self.next(if more { Step::Get } else { Step::Done });
            }
            (Step::Done, _) => {}
            _ => panic!("unexpected WSP PDU {wsp:02x?}"),
        }
    }
}

/// What a browser of WAP 1 reads in a deck of WBXML (WAP-192-WBXML clause 5, with the tokens of
/// WAP-191-WML clause 14.3): the text of its card, with a new line for a line break, and the targets of
/// its links. It knows the elements `wml`, `card`, `p`, `br`, `a` and `img`.
pub fn read_deck(deck: &[u8]) -> (String, Vec<String>) {
    fn string(body: &[u8], at: &mut usize) -> String {
        assert_eq!(body[*at], 0x03, "an inline string at {at}: {body:02x?}");
        let end = *at + 1 + body[*at + 1..].iter().position(|&octet| octet == 0).expect("the end of the string");
        let text = String::from_utf8(body[*at + 1..end].to_vec()).expect("UTF-8, as the deck says");
        *at = end + 1;
        text
    }
    // WBXML 1.1, WML 1.1, UTF-8, an empty string table
    let [0x01, 0x04, 0x6A, 0x00, body @ ..] = deck else {
        panic!("no deck of WML: {deck:02x?}");
    };
    assert!(body.starts_with(&[0x7F, 0x67, 0x60]), "wml, card and p with content: {body:02x?}");
    let (mut text, mut links, mut open, mut at) = (String::new(), Vec::new(), Vec::new(), 0);
    while at < body.len() {
        match body[at] {
            0x01 => {
                open.pop().expect("an element to end");
                at += 1;
            }
            0x03 => text.push_str(&string(body, &mut at)),
            token => {
                let tag = token & 0x3F;
                assert!([0x1C, 0x20, 0x26, 0x27, 0x2E, 0x3F].contains(&tag), "unknown element {token:02x} in {body:02x?}");
                at += 1;
                if token & 0x80 != 0 {
                    while body[at] != 0x01 {
                        let attribute = body[at];
                        at += 1;
                        let value = string(body, &mut at);
                        match attribute {
                            0x4A => links.push(value),
                            0x0C | 0x32 | 0x36 | 0x55 => {}
                            _ => panic!("unknown attribute {attribute:02x} in {body:02x?}"),
                        }
                    }
                    at += 1;
                }
                if tag == 0x26 {
                    text.push('\n');
                }
                if token & 0x40 != 0 {
                    open.push(tag);
                }
            }
        }
    }
    assert!(open.is_empty(), "elements left open: {open:02x?}");
    (text, links)
}
