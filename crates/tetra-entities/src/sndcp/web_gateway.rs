//! The page of the operator's choice, or the pages of the Brew server, for the browser of a radio. The
//! radio only ever talks to the WAP gateway of the station. This loads the page over the internet
//! connection of the station, and hands it out in parts under paths of its own, together with the pages
//! it links to on the same web site.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, ClientBuilder, RequestBuilder, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, LOCATION, WWW_AUTHENTICATE};
use reqwest::{Certificate, StatusCode, Url};
use tetra_config::bluestation::{CfgBrew, SecretField};

use super::wap_ip::{Markup, WSP_CT_GIF, WSP_CT_JPEG, WSP_CT_PNG, WSP_CT_WBMP, WSP_CT_XHTML, WSP_LIVE_OCTETS};
use super::web_page::{Document, STYLED_FRAME_OCTETS, decode_text, escape};
use super::wml;
use crate::network::transports::websocket::{build_digest_response, parse_digest_challenge};
use crate::packet_data;

/// Shorter than the READY timer of the station, so that the radio is still on the packet data channel
/// when its answer is there
const LOAD_TIMEOUT: Duration = Duration::from_secs(6);
/// The pages of the Brew server, on the address of its login
const BREW_PATH: &str = "/brew/wap";
const ISSI_HEADER: &str = "X-Brew-Issi";
/// Tells the Brew server how many octets of a page the station can pass on to this radio in one
/// answer: style sheet and content, with 11 octets for the address of each link and picture
const ROOM_HEADER: &str = "X-Brew-Wap-Room";
/// Tells the Brew server how many octets a picture for this radio may have: more than one small packet
/// where the browser takes larger answers. The server cuts its maps and pictures to it.
const PICTURE_HEADER: &str = "X-Brew-Wap-Picture";
/// With this the Brew server marks a page that it has built for the browser of a radio and that fits
/// the room: its markup is passed on
const PAGE_HEADER: &str = "X-Brew-Wap-Page";
const PAGE_READY: &str = "ready";
/// With it the Brew server names the markup that all pages go to the radios as, whatever their browsers
/// ask for: `wml` or `xhtml`
const MARKUP_HEADER: &str = "X-Brew-Wap-Markup";
/// What a page of XHTML has around its content
const XHTML_FRAME_OCTETS: usize = "<html><body></body></html>".len();
/// What is read of a web page
const MAX_OCTETS: u64 = 512 * 1024;
const MAX_LOADS: usize = 8;
const MAX_REDIRECTS: usize = 5;
/// For the next part of a page and for repeated requests
const KEEP: Duration = Duration::from_secs(120);
/// Pages of the Brew server, which show what is going on right now
const KEEP_BREW: Duration = Duration::from_secs(30);
const KEEP_FAILURE: Duration = Duration::from_secs(5);
const MAX_DOCUMENTS: usize = 60;
const MAX_LINKS: usize = 4000;
/// Of a page, for the frame and the links at its end
const FRAME_OCTETS: usize = 140;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    Timeout,
    NoConnection,
    Status(u16),
    /// The site sends the station on to this host
    OtherSite(String),
    NotText,
    /// A picture that does not fit into one answer
    PictureTooLarge,
    /// The Brew server has no WAP pages, or they are switched off
    NoPages,
    /// The address belongs to a private network
    Private,
    Busy,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Timeout => write!(f, "Timeout"),
            LoadError::NoConnection => write!(f, "No connection"),
            LoadError::Status(status) => write!(f, "HTTP {status}"),
            LoadError::OtherSite(host) => write!(f, "Redirect to {host}"),
            LoadError::NotText => write!(f, "Not a text page"),
            LoadError::PictureTooLarge => write!(f, "Picture too large"),
            LoadError::NoPages => write!(f, "No WAP pages on the Brew server"),
            LoadError::Private => write!(f, "Address not allowed"),
            LoadError::Busy => write!(f, "Too many requests"),
        }
    }
}

/// The login of the station at its Brew server, and the radio that asks
#[derive(Debug, Clone)]
struct Login {
    username: String,
    password: SecretField,
    issi: u32,
}

/// Where the pages for a radio come from
#[derive(Debug, Clone)]
pub struct Source {
    start: Url,
    login: Option<Login>,
    /// An address that was typed in on the radio, and what it leads to
    typed: bool,
    /// The radios may open any web site of the internet, so a link may lead to another one
    open: bool,
}

impl Source {
    /// The operator's page
    pub fn web(start: Url) -> Source {
        Source {
            start,
            login: None,
            typed: false,
            open: false,
        }
    }

    /// A page whose address was typed in on the radio. Its links lead to any web site of the internet,
    /// never into the network of the station.
    pub fn typed(start: Url) -> Source {
        Source {
            start,
            login: None,
            typed: true,
            open: true,
        }
    }

    /// With the switch for web addresses on, a link of a web page may lead to another web site of the
    /// internet, and so may a redirect. Never into the network of the station.
    pub fn open_web(mut self, is_open: bool) -> Source {
        self.open = is_open || self.typed;
        self
    }

    /// The pages of the Brew server for the radio `issi`. `None` without a login there.
    pub fn brew(brew: &CfgBrew, issi: u32) -> Option<Source> {
        let scheme = if brew.tls { "https" } else { "http" };
        // An IPv6 address needs brackets
        let host = if brew.host.contains(':') { format!("[{}]", brew.host) } else { brew.host.clone() };
        Some(Source {
            start: Url::parse(&format!("{scheme}://{host}:{}{BREW_PATH}", brew.port)).ok()?,
            login: Some(Login {
                username: brew.username.clone()?,
                password: brew.password.clone()?,
                issi,
            }),
            typed: false,
            open: false,
        })
    }

    /// Whether `url` is one of the pages of the Brew server. Only these get to see its login.
    fn is_brew_page(&self, url: &Url) -> bool {
        let below = url.path().strip_prefix(BREW_PATH).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        self.login.is_some() && below && url.origin() == self.start.origin()
    }
}

/// A part of a web page
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    key: Key,
    /// First page of the web site it belongs to
    site: Url,
    page: usize,
}

/// What a loaded page is kept under: the pages of the Brew server differ from radio to radio, the
/// answer to a form that is sent with POST differs with what it sends
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    url: Url,
    issi: Option<u32>,
    sent: Option<Vec<u8>>,
}

/// What the radio gets
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// WSP short integer
    pub content_type: u8,
    pub body: Vec<u8>,
    /// The browser of the radio must not keep it
    pub is_live: bool,
}

impl Reply {
    fn page(markup: String) -> Reply {
        Reply {
            content_type: WSP_CT_XHTML,
            body: markup.into_bytes(),
            is_live: true,
        }
    }

    /// A page of text, links, forms and line breaks, as the browser takes it. For WML `content` has
    /// every dollar sign twice.
    fn framed(content: &str, markup: Markup) -> Reply {
        if markup == Markup::Xhtml {
            return Reply::page(format!("<html><body>{content}</body></html>"));
        }
        let (content_type, body) = wml::encode(&wml::deck(content), markup);
        Reply { content_type, body, is_live: true }
    }
}

/// What an answer for a radio may have, in octets of its body
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// The text of a page with its links and forms
    pub text: usize,
    /// A page that the Brew server has built for the radio
    pub built: usize,
    pub picture: usize,
}

pub enum Answer {
    Page(Reply),
    /// Ask [`WebGateway::page`] for it later
    Loading(Target),
}

enum Content {
    Document(Document),
    /// Passed on as it is
    Picture(Reply),
}

type Loaded = Result<Content, LoadError>;

struct Kept {
    since: Instant,
    content: Loaded,
    /// A radio has got it
    is_shown: bool,
}

#[derive(Default)]
pub struct WebGateway {
    documents: BTreeMap<Key, Kept>,
    loading: BTreeMap<Key, Receiver<Loaded>>,
    links: Links,
    /// What the Brew server has named with its last page, see [`MARKUP_HEADER`]
    forced: Option<Markup>,
    /// Tests load their pages from this machine
    #[cfg(test)]
    trusts_this_machine: bool,
}

/// Short paths for the addresses of web pages. They follow from the address alone, so they stay valid
/// when the station has been restarted and has seen the link again.
#[derive(Default)]
struct Links {
    by_key: BTreeMap<u32, Link>,
    order: VecDeque<u32>,
}

struct Link {
    url: Url,
    /// First page of the web site it belongs to
    site: Url,
    /// The page set for the station when the link was shown, or the address typed in on the radio
    start: Url,
    /// It was shown on a page whose address was typed in on the radio
    typed: bool,
    /// The answer to a form: what the form has sent with POST
    sent: Option<Vec<u8>>,
}

impl Links {
    fn path(&mut self, url: &Url, site: &Url, source: &Source) -> String {
        self.path_of_answer(url, site, source, None)
    }

    /// The path of the page that `url` answers with to what a form has `sent`
    fn path_of_answer(&mut self, url: &Url, site: &Url, source: &Source, sent: Option<&[u8]>) -> String {
        // FNV-1a. The first octet keeps the paths apart from those of earlier versions: a browser may
        // still have pages of theirs.
        let octets = std::iter::once(2).chain(url.as_str().bytes()).chain(sent.into_iter().flatten().copied());
        let key = octets.fold(0x811c_9dc5u32, |hash, b| (hash ^ b as u32).wrapping_mul(0x0100_0193));
        let link = Link {
            url: url.clone(),
            site: site.clone(),
            start: source.start.clone(),
            typed: source.typed,
            sent: sent.map(<[u8]>::to_vec),
        };
        if self.by_key.insert(key, link).is_none() {
            self.order.push_back(key);
            if self.order.len() > MAX_LINKS
                && let Some(oldest) = self.order.pop_front()
            {
                self.by_key.remove(&oldest);
            }
        }
        format!("/u/{key:x}")
    }

    /// `/u/<key>` or `/u/<key>/<page>`, and behind a question mark what the form sends that leads there
    fn find<'a>(&'a self, path: &'a str) -> Option<(&'a Link, usize, Option<&'a str>)> {
        let (path, sent) = path.split_once('?').map_or((path, None), |(path, sent)| (path, Some(sent)));
        let (key, page) = path.strip_prefix("/u/")?.split_once('/').map_or((path.strip_prefix("/u/")?, 0), |(key, page)| {
            (key, page.parse().unwrap_or(0))
        });
        let link = self.by_key.get(&u32::from_str_radix(key, 16).ok()?)?;
        Some((link, page, sent))
    }
}

/// The path of a request, which may come with the address of the gateway in front
fn path_only(uri: &str) -> &str {
    match uri.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
        None => uri,
    }
}

/// Longest address that a radio may ask for
const TYPED_MAX: usize = 300;

/// The address of a web page that was typed in on the radio: a request for a host that is not the
/// gateway `gateway` itself. The URI of a Get (WAP-230-WSP clause 8.2.3.1) is the whole address in what
/// the browser of an MTP6650 sends. What comes without `http://` or `https://` in front is a path of
/// the station's own pages.
pub fn typed_address(uri: &str, gateway: Ipv4Addr) -> Option<Url> {
    let uri = uri.trim();
    if uri.len() > TYPED_MAX || uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    if !uri.contains("://") {
        return None;
    }
    let url = Url::parse(uri).ok()?;
    let host = url.host_str()?.trim_matches(['[', ']']);
    let is_gateway = host.parse::<IpAddr>().is_ok_and(|ip| ip == IpAddr::V4(gateway));
    let is_plain = url.username().is_empty() && url.password().is_none();
    (matches!(url.scheme(), "http" | "https") && !is_gateway && is_plain).then_some(url)
}

/// The status page of the station itself, which stays available next to the operator's page
pub fn is_status_page(uri: &str) -> bool {
    path_only(uri).starts_with("/status.")
}

/// Whether `url` belongs to the web site of `start`: the same host or one below it, on the same port.
/// Everything else stays out of reach of the radios, above all the network the station is in.
fn same_site(start: &Url, url: &Url) -> bool {
    let (Some(site), Some(host)) = (start.host_str(), url.host_str()) else {
        return false;
    };
    let site = site.strip_prefix("www.").unwrap_or(site);
    let below = host.strip_suffix(site).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    matches!(url.scheme(), "http" | "https") && below && start.port() == url.port()
}

/// Whether `ip` is an address of the internet, not of a private network or this machine
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            let shared = a == 100 && b & 0xC0 == 64;
            let special = a == 0 || a >= 240 || (a == 192 && b == 0 && c == 0) || (a == 198 && b & 0xFE == 18);
            let private = ip.is_private() || ip.is_loopback() || ip.is_link_local();
            !(shared || special || private || ip.is_multicast() || ip.is_documentation())
        }
        IpAddr::V6(ip) => match ip.segments() {
            // An IPv4 address behind NAT64 or 6to4
            [0x64, 0xFF9B, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => {
                is_public(Ipv4Addr::from((high as u32) << 16 | low as u32).into())
            }
            [0x2001, second, ..] => second >= 0x200 && second != 0x0DB8,
            [first, ..] => first & 0xE000 == 0x2000,
        },
    }
}

impl WebGateway {
    /// The markup for a browser that has asked for `asked` in its Accept headers. What the Brew server
    /// names goes first; a browser that names none gets XHTML. WML goes out in its binary form, unless
    /// the browser takes it as text only.
    pub fn markup(&self, asked: Option<Markup>) -> Markup {
        match self.forced {
            Some(Markup::Xhtml) => Markup::Xhtml,
            Some(_) if asked == Some(Markup::Wml) => Markup::Wml,
            Some(_) => Markup::Wmlc,
            None => asked.unwrap_or_default(),
        }
    }

    /// Answers the request for `uri` of a radio with what `room` has. `sent`: what a form sends to the
    /// page with POST. `asked`: the markup its browser has asked for.
    pub fn request(&mut self, source: &Source, uri: &str, sent: Option<&[u8]>, room: Room, asked: Option<Markup>) -> Answer {
        self.collect();
        let start = &source.start;
        let (url, site, page, sent) = self
            .links
            .find(path_only(uri))
            .filter(|(link, ..)| link.start == *start && link.typed == source.typed && (source.is_brew_page(&link.url) || same_site(&link.site, &link.url)))
            .map_or_else(
                || (start.clone(), start.clone(), 0, None),
                |(link, page, query)| {
                    // What a form sends with GET takes the place of the query of its address, as a
                    // browser does it
                    let mut url = link.url.clone();
                    if let Some(query) = query {
                        url.set_query(Some(query).filter(|query| !query.is_empty()));
                    }
                    // A further part of the answer to a form belongs to what the form has sent
                    (url, link.site.clone(), page, sent.map(<[u8]>::to_vec).or_else(|| link.sent.clone()))
                },
            );
        let login = source.login.as_ref().filter(|_| source.is_brew_page(&url)).cloned();
        let issi = login.as_ref().map(|login| login.issi);
        let target = Target {
            key: Key { url, issi, sent },
            site,
            page,
        };
        if let Some(page) = self.page(source, &target, room, asked) {
            return Answer::Page(page);
        }
        let markup = self.markup(asked);
        if !self.loading.contains_key(&target.key) {
            if self.loading.len() >= MAX_LOADS {
                return Answer::Page(self.failure(source, &target, &LoadError::Busy, markup));
            }
            let (tx, rx) = channel();
            let (site, url, sent) = (target.site.clone(), target.key.url.clone(), target.key.sent.clone());
            // The operator of the station has chosen the address of the web page. A link comes from
            // whoever writes the pages of the Brew server, a typed address from whoever holds the radio.
            let (is_linked, any_site) = (source.login.is_some() || source.typed, source.open);
            let is_allowed = self.allowed();
            // A browser of WAP 1 takes none of what the server builds for a radio, and no pictures
            let picture = if markup == Markup::Xhtml { room.picture } else { 0 };
            let room = if markup == Markup::Xhtml { room.built.saturating_sub(WSP_LIVE_OCTETS + STYLED_FRAME_OCTETS) } else { 0 };
            let spawned = std::thread::Builder::new().name("wap-page".into()).spawn(move || {
                let sent = sent.as_deref();
                let _ = tx.send(match login {
                    Some(login) => load_brew_page(&url, sent, &login, room, picture),
                    None if is_linked => load_linked(&site, url, sent, any_site, is_allowed),
                    None => load(&site, &url, sent),
                });
            });
            if spawned.is_err() {
                return Answer::Page(self.failure(source, &target, &LoadError::Busy, markup));
            }
            self.loading.insert(target.key.clone(), rx);
        }
        Answer::Loading(target)
    }

    /// Which addresses a link or a typed address may lead to
    fn allowed(&self) -> fn(IpAddr) -> bool {
        #[cfg(test)]
        if self.trusts_this_machine {
            return |_| true;
        }
        is_public
    }

    /// The address that was typed in on the radio, if `uri` asks for a page that it has led to
    pub fn typed_start(&self, uri: &str) -> Option<Url> {
        self.links.find(path_only(uri)).filter(|(link, ..)| link.typed).map(|(link, ..)| link.start.clone())
    }

    /// Takes over what has been loaded meanwhile
    pub fn collect(&mut self) {
        let (documents, forced) = (&mut self.documents, &mut self.forced);
        let mut opened = Vec::new();
        self.loading.retain(|key, rx| {
            let content = match rx.try_recv() {
                Ok(content) => content,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Err(LoadError::NoConnection),
            };
            match &content {
                Ok(_) => tracing::info!("WAP: loaded {}", key.url),
                Err(e) => tracing::info!("WAP: {} not available: {e}", key.url),
            }
            if let (Ok(Content::Document(document)), Some(issi)) = (&content, key.issi) {
                opened.push(issi);
                if *forced != document.markup {
                    tracing::info!("WAP: the Brew server asks for pages as {:?}", document.markup);
                }
                *forced = document.markup;
            }
            packet_data::on_web_page(content.as_ref().err().map(ToString::to_string));
            documents.insert(
                key.clone(),
                Kept {
                    since: Instant::now(),
                    content,
                    is_shown: false,
                },
            );
            false
        });
        // A page of the Brew server is kept for its further parts and for repeated requests. Once the
        // radio has gone on to another one it is loaded again: what was done there may have changed it.
        documents.retain(|key, kept| {
            let is_left = kept.is_shown && key.issi.is_some_and(|issi| opened.contains(&issi));
            !(is_left && matches!(kept.content, Ok(Content::Document(_))))
        });
        documents.retain(|key, kept| {
            kept.since.elapsed()
                < match (&kept.content, key.issi) {
                    (Err(_), _) => KEEP_FAILURE,
                    (Ok(_), Some(_)) => KEEP_BREW,
                    (Ok(_), None) => KEEP,
                }
        });
        while documents.len() > MAX_DOCUMENTS {
            let Some(oldest) = documents.iter().min_by_key(|(_, kept)| kept.since).map(|(key, _)| key.clone()) else {
                break;
            };
            documents.remove(&oldest);
        }
    }

    /// What is kept of the Brew server for the radio `issi` is loaded again when it is asked for: its
    /// pictures were cut for a browser that takes larger answers than this one has turned out to
    pub fn forget(&mut self, issi: u32) {
        self.documents.retain(|key, _| key.issi != Some(issi));
    }

    /// `None` as long as it is being loaded
    pub fn page(&mut self, source: &Source, target: &Target, room: Room, asked: Option<Markup>) -> Option<Reply> {
        let (max, large) = (room.text, room.built);
        let markup = self.markup(asked);
        let kept = self.documents.get_mut(&target.key)?;
        kept.is_shown = true;
        let document = match &kept.content {
            Ok(Content::Document(document)) => document,
            Ok(Content::Picture(picture)) if picture.body.len() <= room.picture => return Some(picture.clone()),
            Ok(Content::Picture(_)) => return Some(self.failure(source, target, &LoadError::PictureTooLarge, markup)),
            Err(e) => {
                let e = e.clone();
                return Some(self.failure(source, target, &e, markup));
            }
        };
        let links = &mut self.links;
        let (start, site) = (&source.start, &target.site);
        let (is_typed, is_open) = (source.typed, source.open);
        let is_brew_page = target.key.issi.is_some();
        // Every page tells the browser not to keep it, which comes out of the same answer. A browser
        // that keeps one shows it again without asking, for days, and its links lead nowhere once the
        // gateway has forgotten them.
        let max = max - WSP_LIVE_OCTETS;
        let mut path_of = |url: &Url, is_picture: bool| {
            if is_picture && markup != Markup::Xhtml {
                // A browser of WAP 1 takes none of the picture formats of the pages
                None
            } else if source.is_brew_page(url) {
                is_brew_page.then(|| links.path(url, start, source))
            } else if is_picture {
                // Those of web sites are too large
                None
            } else if is_brew_page || is_typed {
                // A web site of its own
                matches!(url.scheme(), "http" | "https").then(|| links.path(url, url, source))
            } else if same_site(site, url) {
                Some(links.path(url, site, source))
            } else {
                // With the switch for web addresses on, a link to another web site is followed like an
                // address that was typed in: the switch decides at the time the radio asks for it
                let is_web = matches!(url.scheme(), "http" | "https");
                (is_open && is_web).then(|| links.path(url, url, &Source::typed(url.clone())))
            }
        };
        // A page that the Brew server has built for the radio goes out with its own markup, if it fits.
        // The server has the ways on in it, and it comes in one part.
        if let Some(styled) = document.styled.as_ref().filter(|_| is_brew_page && target.page == 0 && markup == Markup::Xhtml) {
            let markup = styled.markup(&mut path_of);
            if markup.len() <= large.saturating_sub(WSP_LIVE_OCTETS) {
                return Some(Reply::page(markup));
            }
            tracing::info!("WAP: {} is built for {} octets too many, sending its text", target.key.url, markup.len() + WSP_LIVE_OCTETS - large);
        }
        // A deck of WML as text has more around it than a page of XHTML. In its binary form it is never
        // larger than the page of XHTML with the same content.
        let frame = FRAME_OCTETS + if markup == Markup::Wml { wml::TEXT_FRAME_OCTETS - XHTML_FRAME_OCTETS } else { 0 };
        let pages = document.paginate_as(max.saturating_sub(frame), markup != Markup::Xhtml, path_of);
        let index = target.page.min(pages.len() - 1);
        let own = links.path_of_answer(&target.key.url, site, source, target.key.sent.as_deref());
        let mut nav = Vec::new();
        if index > 0 {
            nav.push(format!("<a href=\"{own}/{}\">&lt;&lt;</a>", index - 1));
        }
        if pages.len() > 1 {
            nav.push(format!("{}/{}", index + 1, pages.len()));
        }
        if index + 1 < pages.len() {
            nav.push(format!("<a href=\"{own}/{}\">&gt;&gt;</a>", index + 1));
        }
        // The pages of the Brew server end with a link to its menu
        let has_menu = is_brew_page && index + 1 == pages.len();
        // From a typed address it is the way back to the pages of the station
        if (target.key.url != *start || index > 0 || is_typed) && !has_menu {
            nav.push("<a href=\"/\">Home</a>".to_string());
        }
        let text = if pages[index].is_empty() { "(empty page)" } else { &pages[index] };
        let line = if nav.is_empty() { "" } else { "<br/>" };
        Some(Reply::framed(&format!("{text}{line}{}", nav.join(" ")), markup))
    }

    fn failure(&mut self, source: &Source, target: &Target, error: &LoadError, markup: Markup) -> Reply {
        let retry = self.links.path_of_answer(&target.key.url, &target.site, source, target.key.sent.as_deref());
        let error: String = escape(&error.to_string()).replace('$', "").chars().take(100).collect();
        // From a page behind the first one that is the way back; the first one itself is the one to try again
        let home = if target.key.url == source.start && !source.typed { "" } else { "<a href=\"/\">Home</a> " };
        let content = format!("Page not available<br/>{error}<br/><a href=\"{retry}\">Retry</a> {home}<a href=\"/status.wml?s=1\">Station</a>");
        Reply::framed(&content, markup)
    }
}

fn load(start: &Url, url: &Url, sent: Option<&[u8]>) -> Loaded {
    let site = start.clone();
    let redirects = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS || !same_site(&site, attempt.url()) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    let client = build(client(redirects))?;
    let response = ask(&client, url, sent).send().map_err(failed)?;
    read(response, false)
}

fn client(redirects: reqwest::redirect::Policy) -> ClientBuilder {
    Client::builder().timeout(LOAD_TIMEOUT).redirect(redirects).user_agent("FlowStation-WAP")
}

fn build(builder: ClientBuilder) -> Result<Client, LoadError> {
    builder.build().map_err(|_| LoadError::NoConnection)
}

fn get(client: &Client, url: &Url) -> RequestBuilder {
    ask(client, url, None)
}

/// A request for `url`: with GET, or with POST and what a form has `sent`
fn ask(client: &Client, url: &Url, sent: Option<&[u8]>) -> RequestBuilder {
    let request = match sent {
        Some(sent) => client.post(url.clone()).header(CONTENT_TYPE, "application/x-www-form-urlencoded").header(CACHE_CONTROL, "no-cache").body(sent.to_vec()),
        None => client.get(url.clone()),
    };
    request.header(ACCEPT, "text/vnd.wap.wml, application/vnd.wap.xhtml+xml, application/xhtml+xml, text/html, text/plain, image/png, image/gif, image/jpeg, image/vnd.wap.wbmp")
}

fn failed(e: reqwest::Error) -> LoadError {
    if e.is_timeout() { LoadError::Timeout } else { LoadError::NoConnection }
}

/// A page of the Brew server, with the HTTP digest login of the station as at the Brew login
fn load_brew_page(url: &Url, sent: Option<&[u8]>, login: &Login, room: usize, picture: usize) -> Loaded {
    // Trusts the same certificates as the Brew connection
    let mut builder = client(reqwest::redirect::Policy::none());
    if url.scheme() == "https" {
        for certificate in rustls_native_certs::load_native_certs().unwrap_or_default() {
            if let Ok(certificate) = Certificate::from_der(&certificate) {
                builder = builder.add_root_certificate(certificate);
            }
        }
    }
    let client = build(builder)?;
    let challenge = get(&client, url).send().map_err(failed)?;
    match challenge.status() {
        StatusCode::UNAUTHORIZED => {}
        StatusCode::NOT_FOUND => return Err(LoadError::NoPages),
        _ => return read(challenge, false),
    }
    let params = challenge.headers().get(WWW_AUTHENTICATE).and_then(|value| value.to_str().ok());
    let params = params.filter(|value| value.starts_with("Digest ")).map(parse_digest_challenge).ok_or(LoadError::Status(401))?;
    let param = |key: &str| params.get(key).map_or("", String::as_str);
    let path = url.query().map_or_else(|| url.path().to_string(), |query| format!("{}?{query}", url.path()));
    let authorization = build_digest_response(
        &login.username,
        login.password.as_ref(),
        param("realm"),
        param("nonce"),
        param("qop"),
        &path,
        if sent.is_some() { "POST" } else { "GET" },
        params.get("opaque").map(String::as_str),
    );
    let request = ask(&client, url, sent).header(AUTHORIZATION, authorization).header(ISSI_HEADER, login.issi).header(ROOM_HEADER, room);
    let request = if picture > 0 { request.header(PICTURE_HEADER, picture) } else { request };
    let response = request.send().map_err(failed)?;
    // Its refusals are pages for the radio too
    read(response, true)
}

/// A page of a web site that the Brew server links to, or whose address was typed in on the radio.
/// Its addresses are checked, so that none leads into the network of the station. `any_site`: it
/// may send the browser on to another web site.
fn load_linked(site: &Url, mut url: Url, mut sent: Option<&[u8]>, any_site: bool, is_allowed: fn(IpAddr) -> bool) -> Loaded {
    for _ in 0..=MAX_REDIRECTS {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_string();
        let port = url.port_or_known_default().unwrap_or(80);
        let addresses: Vec<SocketAddr> = (host.as_str(), port).to_socket_addrs().map_err(|_| LoadError::NoConnection)?.collect();
        if addresses.is_empty() || !addresses.iter().all(|address| is_allowed(address.ip())) {
            return Err(LoadError::Private);
        }
        let client = build(client(reqwest::redirect::Policy::none()).no_proxy().resolve_to_addrs(&host, &addresses))?;
        let response = ask(&client, &url, sent).send().map_err(failed)?;
        let to = response.headers().get(LOCATION).and_then(|to| to.to_str().ok()).and_then(|to| url.join(to).ok());
        let may_follow = |to: &Url| if any_site { matches!(to.scheme(), "http" | "https") } else { same_site(site, to) };
        match to.filter(|to| response.status().is_redirection() && may_follow(to)) {
            Some(to) => {
                url = to;
                // Only these two keep the method and what was sent (RFC 9110 clauses 15.4.8 and 15.4.9)
                sent = sent.filter(|_| matches!(response.status().as_u16(), 307 | 308));
            }
            None => return read(response, false),
        }
    }
    Err(LoadError::OtherSite(url.host_str().unwrap_or_default().to_string()))
}

/// `keep_errors`: the text of an error response is a page too
fn read(response: Response, keep_errors: bool) -> Loaded {
    let status = response.status();
    let base = response.url().clone();
    let header = |name| response.headers().get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    if status.is_redirection() {
        let to = base.join(&header(LOCATION)).ok();
        let host = to.and_then(|to| to.host_str().map(str::to_string));
        return Err(host.map_or(LoadError::Status(status.as_u16()), LoadError::OtherSite));
    }
    let is_page = keep_errors && header(CONTENT_TYPE).starts_with("text/html");
    // Only the Brew server, behind the login of the station, has a say in the markup
    let page_header = response.headers().get(PAGE_HEADER).and_then(|value| value.to_str().ok()).unwrap_or_default();
    let is_ready = keep_errors && status.is_success() && page_header.eq_ignore_ascii_case(PAGE_READY);
    let markup_header = response.headers().get(MARKUP_HEADER).and_then(|value| value.to_str().ok()).unwrap_or_default();
    let markup = match markup_header.to_ascii_lowercase().as_str() {
        "wml" if keep_errors => Some(Markup::Wmlc),
        "xhtml" if keep_errors => Some(Markup::Xhtml),
        _ => None,
    };
    if !status.is_success() && !is_page {
        return Err(LoadError::Status(status.as_u16()));
    }
    let content_type = header(CONTENT_TYPE).to_ascii_lowercase();
    let picture = match content_type.split(';').next().unwrap_or_default().trim() {
        "image/gif" => Some(WSP_CT_GIF),
        "image/jpeg" => Some(WSP_CT_JPEG),
        "image/png" => Some(WSP_CT_PNG),
        "image/vnd.wap.wbmp" => Some(WSP_CT_WBMP),
        _ => None,
    };
    let plain = content_type.starts_with("text/plain");
    if picture.is_none() && !plain && !content_type.is_empty() && !["html", "wml", "xml"].iter().any(|kind| content_type.contains(kind)) {
        return Err(LoadError::NotText);
    }
    let started = Instant::now();
    let mut octets = Vec::new();
    response.take(MAX_OCTETS).read_to_end(&mut octets).map_err(|_| {
        if started.elapsed() > LOAD_TIMEOUT / 2 {
            LoadError::Timeout
        } else {
            LoadError::NoConnection
        }
    })?;
    if let Some(content_type) = picture {
        return Ok(Content::Picture(Reply {
            content_type,
            body: octets,
            is_live: false,
        }));
    }
    let text = decode_text(&octets);
    let document = if plain {
        Document::from_plain_text(&text)
    } else if is_ready {
        Document::parse_styled(&text, &base)
    } else {
        Document::parse(&text, &base)
    };
    Ok(Content::Document(Document { markup, ..document }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MAX: usize = 541;

    /// A web server that answers the path with `reply(path)`: status line and headers, then the body
    fn serve(reply: impl Fn(&str) -> (String, Vec<u8>) + Send + 'static) -> (Url, Arc<AtomicUsize>) {
        serve_heads(move |head| reply(head.split(' ').nth(1).unwrap_or("/")))
    }

    /// The same for a reply that depends on the whole head of the request
    fn serve_heads(reply: impl Fn(&str) -> (String, Vec<u8>) + Send + 'static) -> (Url, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                count.fetch_add(1, Ordering::SeqCst);
                let mut head = String::from_utf8(head).unwrap();
                // What a POST sends follows the head
                let length = head.to_ascii_lowercase().split("content-length:").nth(1).and_then(|rest| rest.lines().next()?.trim().parse().ok());
                let mut sent = vec![0; length.unwrap_or(0)];
                stream.read_exact(&mut sent).unwrap();
                head.push_str(&String::from_utf8_lossy(&sent));
                let (header, body) = reply(&head);
                let _ = write!(stream, "HTTP/1.1 {header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&body);
            }
        });
        (url, requests)
    }

    fn html(body: &str) -> (String, Vec<u8>) {
        ("200 OK\r\nContent-Type: text/html".to_string(), body.as_bytes().to_vec())
    }

    fn get(web: &mut WebGateway, start: &Url, uri: &str) -> String {
        get_from(web, &Source::web(start.clone()), uri)
    }

    fn get_from(web: &mut WebGateway, source: &Source, uri: &str) -> String {
        let reply = reply_from(web, source, uri);
        assert_eq!(reply.content_type, WSP_CT_XHTML);
        String::from_utf8(reply.body).unwrap()
    }

    fn reply_from(web: &mut WebGateway, source: &Source, uri: &str) -> Reply {
        large_reply_from(web, source, uri, MAX)
    }

    /// For a radio whose browser takes answers of `large` octets
    fn large_reply_from(web: &mut WebGateway, source: &Source, uri: &str, large: usize) -> Reply {
        reply_as(web, source, uri, large, None)
    }

    /// For a radio whose browser has asked for `asked`
    fn reply_as(web: &mut WebGateway, source: &Source, uri: &str, large: usize, asked: Option<Markup>) -> Reply {
        let room = Room {
            text: MAX,
            built: large,
            picture: MAX,
        };
        let reply = match web.request(source, uri, None, room, asked) {
            Answer::Page(reply) => reply,
            Answer::Loading(target) => loop {
                std::thread::sleep(Duration::from_millis(2));
                web.collect();
                if let Some(reply) = web.page(source, &target, room, asked) {
                    break reply;
                }
            },
        };
        let header = if reply.is_live { WSP_LIVE_OCTETS } else { 0 };
        assert!(reply.body.len() + header <= large, "{} octets", reply.body.len());
        reply
    }

    /// The path behind the link with this text
    fn reply_to_form(web: &mut WebGateway, source: &Source, uri: &str, sent: &[u8]) -> Reply {
        let room = Room {
            text: MAX,
            built: MAX,
            picture: MAX,
        };
        match web.request(source, uri, Some(sent), room, None) {
            Answer::Page(reply) => reply,
            Answer::Loading(target) => loop {
                std::thread::sleep(Duration::from_millis(2));
                web.collect();
                if let Some(reply) = web.page(source, &target, room, None) {
                    break reply;
                }
            },
        }
    }

    /// Where the form with this method in the page leads
    fn action(page: &str, method: &str) -> String {
        let end = page.find(&format!("\" method=\"{method}\">")).unwrap_or_else(|| panic!("no form with {method} in {page}"));
        page[..end].rsplit('"').next().unwrap().to_string()
    }

    /// A web site with a search form (GET) and a form for notes (POST). Its answers name what they got.
    fn site_with_forms() -> (Url, Arc<AtomicUsize>) {
        serve_heads(|head| {
            let (first, sent) = (head.lines().next().unwrap_or_default(), head.split("\r\n\r\n").nth(1).unwrap_or_default());
            let is_form = head.to_ascii_lowercase().contains("content-type: application/x-www-form-urlencoded");
            match first.split(' ').collect::<Vec<_>>()[..] {
                ["GET", "/", _] => html(
                    "<h1>Club</h1><form action=find><input type=hidden name=lang value=de>Search <input name=q maxlength=20><input type=submit value=Go></form>\
                     <form action=\"/note?old=1\" method=post>Note <input name=note><input type=submit value=Save></form>\
                     <form action=\"http://other.example/steal\"><input name=x><input type=submit value=Other></form>",
                ),
                ["GET", path, _] if path.starts_with("/find?") => html(&format!("<p>Found {}</p><p>{}</p>", &path[6..], "hit ".repeat(200))),
                ["POST", "/note?old=1", _] if is_form => html(&format!("<p>Noted {sent}</p><p>{}</p>", "line ".repeat(200))),
                ["POST", "/moved", _] => ("303 See Other\r\nLocation: /find?after=post".to_string(), Vec::new()),
                _ => ("404 Not Found".to_string(), Vec::new()),
            }
        })
    }

    #[test]
    fn form_is_sent_through_the_gateway() {
        let (start, requests) = site_with_forms();
        let mut web = WebGateway::default();
        let page = get(&mut web, &start, "/");
        // The forms of the web site lead to the gateway, the one to another site is left out
        assert_eq!(page.matches("<form ").count(), 2, "{page}");
        assert!(page.contains("Search <form action=\"/u/") && page.ends_with("<input type=\"submit\" value=\"Save\"/></form></body></html>"), "{page}");
        assert!(page.contains("<input type=\"hidden\" name=\"lang\" value=\"de\"/><input type=\"text\" name=\"q\" value=\"\" maxlength=\"20\"/><input type=\"submit\" value=\"Go\"/></form>"), "{page}");
        assert!(!page.contains("Other") && !page.contains("other.example"), "{page}");
        // What the browser sends with GET follows the path of the form, and goes on to the web site
        let found = get(&mut web, &start, &format!("{}?lang=de&q=two+words%21", action(&page, "get")));
        assert!(found.starts_with("<html><body>Found lang=de&amp;q=two+words%21<br/>hit hit "), "{found}");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // The further parts belong to the same answer
        let next = get(&mut web, &start, &link(&found, "&gt;&gt;"));
        assert!(next.starts_with("<html><body>hit hit ") && next.contains(">&lt;&lt;</a> 2/"), "{next}");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // Other words are another page
        let other = get(&mut web, &start, &format!("{}?q=else", action(&page, "get")));
        assert!(other.starts_with("<html><body>Found q=else<br/>"), "{other}");
        // With the address of the gateway in front, as a browser asks
        let full = get(&mut web, &start, &format!("http://10.0.0.1{}?q=full", action(&page, "get")));
        assert!(full.starts_with("<html><body>Found q=full<br/>"), "{full}");
    }

    #[test]
    fn form_is_sent_with_post() {
        let (start, requests) = site_with_forms();
        let (mut web, source) = (WebGateway::default(), Source::web(start.clone()));
        let page = get(&mut web, &start, "/");
        let path = action(&page, "post");
        let reply = reply_to_form(&mut web, &source, &path, b"note=bring+cake");
        let noted = String::from_utf8(reply.body).unwrap();
        // The browser must not show the answer to a form again without asking
        assert!(reply.is_live && noted.len() + WSP_LIVE_OCTETS <= MAX, "{noted}");
        assert!(noted.starts_with("<html><body>Noted note=bring+cake<br/>line line "), "{noted}");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // Its further parts come from the same answer, and nothing is sent a second time for them
        let next = get(&mut web, &start, &link(&noted, "&gt;&gt;"));
        assert!(next.starts_with("<html><body>line line ") && next.contains(">&lt;&lt;</a> 2/"), "{next}");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // Another note is another answer; the same one again is not sent twice within the time a page is kept
        let other = reply_to_form(&mut web, &source, &path, b"note=more");
        assert!(String::from_utf8_lossy(&other.body).starts_with("<html><body>Noted note=more<br/>"));
        reply_to_form(&mut web, &source, &path, b"note=more");
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        // Without anything sent the path leads to the page with GET, which this site does not have
        let plain = get(&mut web, &start, &path);
        assert!(plain.contains("Page not available<br/>HTTP 404"), "{plain}");
    }

    #[test]
    fn form_goes_to_a_browser_of_wap_1_too() {
        let (start, _) = site_with_forms();
        let (mut web, source) = (WebGateway::default(), Source::web(start.clone()));
        let page = get(&mut web, &start, "/");
        let deck = String::from_utf8(reply_as(&mut web, &source, "/", MAX, Some(Markup::Wml)).body).unwrap();
        let task = format!("<anchor>Go<go href=\"{}\"><postfield name=\"lang\" value=\"de\"/><postfield name=\"q\" value=\"$(f", action(&page, "get"));
        assert!(deck.contains("Search <input name=\"f") && deck.contains(&task), "{deck}");
        // As text a deck has more around it, so the second form is in the next part
        let next = String::from_utf8(reply_as(&mut web, &source, &link(&deck, "&gt;&gt;"), MAX, Some(Markup::Wml)).body).unwrap();
        assert!(next.contains(&format!("<go href=\"{}\" method=\"post\"><postfield name=\"note\" value=\"$(f", action(&page, "post"))), "{next}");
        // In its binary form the fields, the task and the variables are tokens (WAP-191-WML tables 4 to 6)
        let binary = reply_as(&mut web, &source, "/", MAX, Some(Markup::Wmlc));
        assert_eq!(binary.content_type, 0x94);
        let has = |octets: &[u8]| binary.body.windows(octets.len()).any(|window| window == octets);
        assert!(has(&[0xAF, 0x21, 0x03, b'f']) && has(&[0x62, 0x03, b'G', b'o', 0x00, 0xEB, 0x4A]) && has(&[0x4D, 0x42, b'f']) && has(&[0x1C, 0x01]), "{:02x?}", binary.body);
    }

    fn link(page: &str, text: &str) -> String {
        let end = page.find(&format!("\">{text}</a>")).unwrap_or_else(|| panic!("no link {text} in {page}"));
        page[..end].rsplit('"').next().unwrap().to_string()
    }

    #[test]
    fn links_of_the_page_lead_through_the_gateway() {
        let (start, requests) = serve(|path| match path {
            "/" => html("<p>Start</p><a href=/two>Two</a> <a href=\"http://other.example/\">Other</a>"),
            "/two" => html("<p>Second page</p>"),
            _ => ("404 Not Found".to_string(), Vec::new()),
        });
        let mut web = WebGateway::default();
        let page = get(&mut web, &start, "/");
        assert!(page.starts_with("<html><body>Start<br/><a href=\"/u/") && page.ends_with("</a> Other</body></html>"), "{page}");
        let two = link(&page, "Two");
        let page = get(&mut web, &start, &format!("http://10.0.0.1:9200{two}"));
        assert_eq!(page, "<html><body>Second page<br/><a href=\"/\">Home</a></body></html>");
        // From memory, and an address that is not known here leads to the start
        get(&mut web, &start, &two);
        assert!(get(&mut web, &start, "/u/12345678").contains("Start"));
        assert!(get(&mut web, &start, "/index.wml").contains("Start"));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn long_page_comes_in_parts() {
        let words: Vec<String> = (0..1500).map(|i| format!("word{i}")).collect();
        let body = format!("<p>{}</p>", words.join(" "));
        let (start, requests) = serve(move |_| html(&body));
        let mut web = WebGateway::default();
        let mut page = get(&mut web, &start, "/");
        let mut text = String::new();
        let mut parts = 1;
        loop {
            text += page.strip_prefix("<html><body>").unwrap().split("<br/>").next().unwrap();
            text.push(' ');
            if !page.contains("&gt;&gt;") {
                break;
            }
            let next = link(&page, "&gt;&gt;");
            page = get(&mut web, &start, &next);
            parts += 1;
        }
        assert_eq!(text.split_whitespace().collect::<Vec<_>>(), words);
        assert!(parts > 20 && page.contains(&format!("{parts}/{parts}")));
        assert!(get(&mut web, &start, &link(&page, "&lt;&lt;")).contains(&format!("{}/{parts}", parts - 1)));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_radio_is_told_what_went_wrong() {
        let (start, _) = serve(|path| match path {
            "/gone" => ("404 Not Found".to_string(), Vec::new()),
            "/moved" => ("302 Found\r\nLocation: /here".to_string(), Vec::new()),
            "/here" => html("Here"),
            "/away" => ("302 Found\r\nLocation: http://other.example/x".to_string(), Vec::new()),
            // The web interface of another device behind the same address
            "/port" => ("302 Found\r\nLocation: http://127.0.0.1:1/".to_string(), Vec::new()),
            "/picture" => ("200 OK\r\nContent-Type: application/pdf".to_string(), vec![1, 2, 3]),
            _ => html(
                "<a href=gone>gone</a><a href=moved>moved</a><a href=away>away</a><a href=port>port</a><a href=picture>picture</a>",
            ),
        });
        let mut web = WebGateway::default();
        let menu = get(&mut web, &start, "/");
        for (name, expected) in [
            ("gone", "HTTP 404"),
            ("moved", "Here"),
            ("away", "Redirect to other.example"),
            ("port", "Redirect to 127.0.0.1"),
            ("picture", "Not a text page"),
        ] {
            let page = get(&mut web, &start, &link(&menu, name));
            assert!(page.contains(expected), "{name}: {page}");
            // The way back to the first page, next to the one to try again
            assert!(name == "moved" || page.ends_with("\">Retry</a> <a href=\"/\">Home</a> <a href=\"/status.wml?s=1\">Station</a></body></html>"), "{name}: {page}");
        }
        let nobody = Url::parse("http://127.0.0.1:1/").unwrap();
        let page = get(&mut web, &nobody, "/");
        assert!(page.contains("No connection") && page.contains("/status.wml") && !page.contains("Home"), "the first page has no way back to itself: {page}");
        // Links of a page that was set before are not served any more
        assert!(get(&mut web, &nobody, &link(&menu, "moved")).contains("No connection"));
    }

    fn brew_config() -> CfgBrew {
        let mut brew = tetra_config::bluestation::sec_brew::apply_brew_patch(Default::default());
        (brew.port, brew.username, brew.password) = (3000, Some("100001".to_string()), Some("secret".to_string().into()));
        brew
    }

    fn brew_source(server: &Url, issi: u32) -> Source {
        let brew = CfgBrew {
            host: server.host_str().unwrap().to_string(),
            port: server.port().unwrap(),
            tls: false,
            ..brew_config()
        };
        Source::brew(&brew, issi).unwrap()
    }

    /// A Brew server that shows the asking radio its own ISSI. The page `closed` is not for 2320973.
    fn brew_server() -> (Url, Arc<AtomicUsize>) {
        serve_heads(|head| {
            let path = head.split(' ').nth(1).unwrap();
            let value = |name: &str| {
                let line = head.lines().find(|line| line.to_ascii_lowercase().starts_with(&format!("{name}: ")))?;
                Some(line[name.len() + 2..].to_string())
            };
            let Some(authorization) = value("authorization") else {
                assert_eq!(value("x-brew-issi"), None, "only together with the login");
                let challenge = "401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n1\", qop=\"auth\"";
                return (challenge.to_string(), Vec::new());
            };
            let params = parse_digest_challenge(&authorization);
            let md5 = |text: String| format!("{:x}", md5::compute(text));
            let expected = md5(format!(
                "{}:n1:{}:{}:auth:{}",
                md5("100001:brew:secret".to_string()),
                params["nc"],
                params["cnonce"],
                md5(format!("GET:{path}"))
            ));
            assert_eq!((params["response"].as_str(), params["uri"].as_str()), (expected.as_str(), path));
            let issi = value("x-brew-issi").unwrap();
            match path {
                "/brew/wap" => html(&format!(
                    "Radio {issi}<br><a href=/brew/wap/closed>closed</a><a href=/brew/session>session</a><a href=http://127.0.0.1:1/>router</a>\
                     <a href=/brew/wap/map>map</a><a href=/brew/wap/long>long</a><a href=/brew/wap/styled>styled</a>\
                     <a href=/brew/wap/wide>wide</a><a href=/brew/wap/search>search</a><a href=/brew/wap/sizes>sizes</a>"
                )),
                // It says how large a picture the station has named for the radio
                "/brew/wap/sizes" => html(&format!("Picture {}", value("x-brew-wap-picture").unwrap_or_else(|| "none".to_string()))),
                // An own page with a form that leads to another site
                "/brew/wap/search" => html("Search<form action=http://127.0.0.1:1/find><input name=q><input type=submit value=Go></form>"),
                // Built for the radio, and it says how much room the station has named
                "/brew/wap/styled" => (
                    "200 OK\r\nContent-Type: text/html\r\nX-Brew-Wap-Page: ready".to_string(),
                    format!(
                        "<html><head><style>.t{{color:#fff}}</style></head><body><div class=\"t\">Room {}</div>\
                         <a accesskey=\"1\" href=\"/brew/wap\">Menu</a> <a href=\"http://127.0.0.1:1/\">router</a>\
                         <img src=\"/brew/wap/map/2.wbmp\" alt=\"\"/>{}</body></html>",
                        value("x-brew-wap-room").unwrap(),
                        "<br/>line".repeat(60),
                    )
                    .into_bytes(),
                ),
                // Built for more room than there is
                "/brew/wap/wide" => (
                    "200 OK\r\nContent-Type: text/html\r\nX-Brew-Wap-Page: ready".to_string(),
                    format!("<div class=\"t\">Wide</div>{}<a href=\"/brew/wap\">Menu</a>", "<b>word</b> ".repeat(200)).into_bytes(),
                ),
                // Fills a part of the answer to the last octet
                "/brew/wap/long" => html(&format!("ab {}", "a ".repeat(600))),
                "/brew/wap/map" => html(
                    "Map<br><img src=/brew/wap/map/1.png alt=\"a &amp; b\"><img src=/brew/wap/map/2.wbmp><br>\
                     <img src=/brew/wap/map/big.gif><img src=http://127.0.0.1:1/x.png alt=other>",
                ),
                "/brew/wap/map/1.png" => ("200 OK\r\nContent-Type: image/png".to_string(), vec![0x89; MAX]),
                "/brew/wap/map/2.wbmp" => ("200 OK\r\nContent-Type: image/vnd.wap.wbmp".to_string(), vec![0, 0, 8, 1, 0xAA]),
                "/brew/wap/map/big.gif" => ("200 OK\r\nContent-Type: image/gif".to_string(), vec![0x47; MAX + 1]),
                "/brew/wap/closed" if issi == "2320973" => {
                    ("403 Forbidden\r\nContent-Type: text/html".to_string(), b"Not for this radio<br><a href=/brew/wap>Menu</a>".to_vec())
                }
                "/brew/wap/closed" => html("Positions<br><a href=/brew/wap>Menu</a>"),
                _ => panic!("the login went to {path}"),
            }
        })
    }

    #[test]
    fn brew_server_is_told_which_radio_asks() {
        let (server, requests) = brew_server();
        let mut web = WebGateway::default();
        let (one, two) = (brew_source(&server, 2320972), brew_source(&server, 2320973));
        let menu = get_from(&mut web, &one, "/");
        assert!(menu.contains("Radio 2320972") && !menu.contains("Home"), "{menu}");
        let closed = link(&menu, "closed");
        let page = get_from(&mut web, &one, &closed);
        assert!(page.starts_with("<html><body>Positions<br/><a href=\"/u/") && page.ends_with("\">Menu</a></body></html>"), "{page}");
        assert!(get_from(&mut web, &one, &link(&page, "Menu")).contains("Radio 2320972"));
        assert_eq!(requests.load(Ordering::SeqCst), 6, "the menu is loaded again");
        // The other radio follows the same links, and never gets what was loaded for the first one
        assert!(get_from(&mut web, &two, "/").contains("Radio 2320973"));
        let page = get_from(&mut web, &two, &closed);
        assert!(page.contains("Not for this radio") && !page.contains("Positions"), "{page}");
    }

    #[test]
    fn links_of_the_brew_server_get_no_login_and_stay_out_of_the_network() {
        let (server, requests) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        for name in ["session", "router"] {
            let page = get_from(&mut web, &source, &link(&menu, name));
            assert!(page.contains("Address not allowed"), "{name}: {page}");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // With another page set the links of the Brew server lead to its start
        let (start, _) = serve(|_| html("Start"));
        assert!(get(&mut web, &start, &link(&menu, "closed")).contains("Start"));
        for path in ["/brew/wap", "/brew/wap/a?b=1"] {
            assert!(source.is_brew_page(&server.join(path).unwrap()), "{path}");
        }
        for url in ["/brew/wapx", "/brew/", "/brew/wap/../session", "http://127.0.0.1:1/brew/wap", "https://127.0.0.1/brew/wap"] {
            assert!(!source.is_brew_page(&server.join(url).unwrap()), "{url}");
        }
    }

    #[test]
    fn form_on_a_page_of_the_brew_server_leads_to_another_site_without_the_login() {
        let (server, requests) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let page = get_from(&mut web, &source, &link(&menu, "search"));
        assert!(page.contains("<input type=\"text\" name=\"q\" value=\"\"/><input type=\"submit\" value=\"Go\"/></form>"), "{page}");
        let find = action(&page, "get");
        assert!(find.starts_with("/u/"), "{find}");
        // What is filled in goes to the site of the form: as a link does, without the login and not into the network
        let answer = get_from(&mut web, &source, &format!("{find}?q=tetra"));
        assert!(answer.contains("Address not allowed"), "{answer}");
        assert_eq!(requests.load(Ordering::SeqCst), 4, "menu and page, each with its challenge: nothing of the form went to the Brew server");
    }

    #[test]
    fn small_pictures_of_the_brew_server_are_passed_on() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let page = get_from(&mut web, &source, &link(&menu, "map"));
        let paths: Vec<&str> = page.split("<img src=\"").skip(1).map(|rest| rest.split('"').next().unwrap()).collect();
        assert_eq!(paths.len(), 3, "not the one of another server: {page}");
        assert!(page.contains(&format!("Map<br/><img src=\"{}\" alt=\"a &amp; b\"/><img", paths[0])), "{page}");
        let picture = reply_from(&mut web, &source, paths[0]);
        assert_eq!((picture.content_type, picture.body), (0xA0, vec![0x89; MAX]));
        let picture = reply_from(&mut web, &source, paths[1]);
        assert_eq!((picture.content_type, picture.body), (0xA1, vec![0, 0, 8, 1, 0xAA]));
        assert!(get_from(&mut web, &source, paths[2]).contains("Picture too large"));
    }

    #[test]
    fn larger_picture_is_passed_on_to_a_browser_that_takes_larger_answers() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let page = get_from(&mut web, &source, &link(&menu, "map"));
        let big = page.split("<img src=\"").nth(3).unwrap().split('"').next().unwrap().to_string();
        assert!(get_from(&mut web, &source, &big).contains("Picture too large"), "one answer of one packet");
        // The same picture for a browser that takes answers of several packets
        let room = Room {
            text: MAX,
            built: MAX,
            picture: MAX + 1,
        };
        let Answer::Page(picture) = web.request(&source, &big, None, room, None) else {
            panic!("the picture is kept");
        };
        assert_eq!((picture.content_type, picture.body), (WSP_CT_GIF, vec![0x47; MAX + 1]));
    }

    #[test]
    fn brew_server_is_told_how_large_a_picture_may_be() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let sizes = link(&get_from(&mut web, &source, "/"), "sizes");
        let ask = |web: &mut WebGateway, picture: usize, asked: Option<Markup>| {
            let room = Room {
                text: MAX,
                built: MAX,
                picture,
            };
            let reply = match web.request(&source, &sizes, None, room, asked) {
                Answer::Page(reply) => reply,
                Answer::Loading(target) => loop {
                    std::thread::sleep(Duration::from_millis(2));
                    web.collect();
                    if let Some(reply) = web.page(&source, &target, room, asked) {
                        break reply;
                    }
                },
            };
            String::from_utf8_lossy(&reply.body).to_string()
        };
        // A browser that takes answers of several packets
        assert!(ask(&mut web, 8188, None).contains("Picture 8188"));
        // The page is kept for a while. Once the browser has turned out to take one packet only, it
        // is loaded again, and the server hears of the smaller room.
        assert!(ask(&mut web, 1396, None).contains("Picture 8188"));
        web.forget(2320973);
        assert!(ask(&mut web, 1396, None).contains("Picture 8188"), "the pages of another radio");
        web.forget(2320972);
        assert!(ask(&mut web, 1396, None).contains("Picture 1396"));
        // A browser of WAP 1 gets no pictures, so none is named
        web.forget(2320972);
        let deck = ask(&mut web, 1396, Some(Markup::Wml));
        assert!(deck.contains("Picture none"), "{deck}");
    }

    #[test]
    fn page_of_the_brew_server_leaves_room_for_its_header() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let part = get_from(&mut web, &source, &link(&menu, "long"));
        let text = part.strip_prefix("<html><body>").unwrap().split("<br/>").next().unwrap();
        assert!(text.starts_with("ab a a") && part.contains("1/"), "{part}");
        assert_eq!(text.len() + FRAME_OCTETS + WSP_LIVE_OCTETS, MAX - 1, "one more word would not fit: {}", text.len());
    }

    #[test]
    fn page_built_by_the_brew_server_keeps_its_look() {
        const LARGE: usize = 1396;
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let reply = large_reply_from(&mut web, &source, &link(&menu, "styled"), LARGE);
        let page = String::from_utf8(reply.body).unwrap();
        // The station has named what is left of an answer for the style sheet and the content
        let room = LARGE - WSP_LIVE_OCTETS - STYLED_FRAME_OCTETS;
        let start = format!("<html><head><style type=\"text/css\">.t{{color:#fff}}</style></head><body><div class=\"t\">Room {room}</div><a accesskey=\"1\" href=\"/u/");
        assert!(page.starts_with(&start), "{page}");
        // Links and pictures have paths of the gateway, as on a page of text
        assert!(page.contains("\">Menu</a> <a href=\"/u/") && page.contains("\">router</a><img alt=\"\" src=\"/u/"), "{page}");
        assert!(page.ends_with("<br/>line</body></html>"), "{page}");
        assert!(page.len() > MAX && reply.is_live && !page.contains("Home"), "{} octets", page.len());
        assert!(get_from(&mut web, &source, &link(&page, "Menu")).contains("Radio 2320972"));
        // A radio that takes no more than the answers of old gets the text of the page, in parts
        let other = brew_source(&server, 2320973);
        let menu = get_from(&mut web, &other, "/");
        let page = get_from(&mut web, &other, &link(&menu, "styled"));
        let room = MAX - WSP_LIVE_OCTETS - STYLED_FRAME_OCTETS;
        assert!(page.starts_with(&format!("<html><body>Room {room}<br/><a href=\"/u/")) && page.contains("&gt;&gt;</a>"), "{page}");
        assert!(!page.contains("class") && !page.contains("style"), "{page}");
    }

    #[test]
    fn page_built_for_more_room_than_there_is_comes_as_text() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        let reply = large_reply_from(&mut web, &source, &link(&menu, "wide"), 1396);
        let page = String::from_utf8(reply.body).unwrap();
        assert!(page.starts_with("<html><body>Wide<br/>word word") && page.contains("&gt;&gt;</a>") && !page.contains("<b>"), "{page}");
        assert!(page.len() + WSP_LIVE_OCTETS <= MAX, "{} octets", page.len());
    }

    #[test]
    fn only_the_brew_server_sets_the_look_of_a_page() {
        let (start, _) = serve(|_| ("200 OK\r\nContent-Type: text/html\r\nX-Brew-Wap-Page: ready".to_string(), b"<div class=\"t\">Site</div>".to_vec()));
        let mut web = WebGateway::default();
        let reply = large_reply_from(&mut web, &Source::web(start), "/", 1396);
        assert_eq!(String::from_utf8(reply.body).unwrap(), "<html><body>Site</body></html>");
    }

    #[test]
    fn what_changed_on_the_brew_server_shows_at_once() {
        let german = std::sync::atomic::AtomicBool::new(false);
        let (server, requests) = serve_heads(move |head| {
            if !head.to_ascii_lowercase().contains("authorization: ") {
                return ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n1\", qop=\"auth\"".to_string(), Vec::new());
            }
            match head.split(' ').nth(1).unwrap() {
                "/brew/wap/_de" => german.store(true, Ordering::SeqCst),
                "/brew/wap/1.png" => return ("200 OK\r\nContent-Type: image/png".to_string(), vec![0x89; 9]),
                _ => {}
            }
            let word = if german.load(Ordering::SeqCst) { "Menue" } else { "Menu" };
            html(&format!("{word}<br><img src=/brew/wap/1.png><a href=/brew/wap/_de>Deutsch</a><br>{}", "word ".repeat(150)))
        });
        let mut web = WebGateway::default();
        let (one, two) = (brew_source(&server, 2320972), brew_source(&server, 2320973));
        let menu = reply_from(&mut web, &one, "/");
        assert!(menu.is_live, "the radio must not keep it");
        let menu = String::from_utf8(menu.body).unwrap();
        get_from(&mut web, &two, "/");
        // Pictures and further parts belong to the page
        let picture = menu.split("<img src=\"").nth(1).unwrap().split('"').next().unwrap();
        assert!(!reply_from(&mut web, &one, picture).is_live);
        assert_eq!(requests.load(Ordering::SeqCst), 6);
        get_from(&mut web, &one, &link(&menu, "&gt;&gt;"));
        assert!(get_from(&mut web, &one, "/").contains(">Menu<"));
        assert_eq!(requests.load(Ordering::SeqCst), 6, "all from memory");

        get_from(&mut web, &one, &link(&menu, "Deutsch"));
        assert!(get_from(&mut web, &one, "/").contains(">Menue<"), "not the menu from before");
        assert_eq!(requests.load(Ordering::SeqCst), 10);
        assert!(get_from(&mut web, &two, "/").contains(">Menu<"), "the page of the other radio is still kept");
        assert_eq!(requests.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn radio_keeps_no_page_of_a_web_site() {
        let (start, requests) = serve(|path| html(if path.contains("q=") { "<a href=/hit>Hit</a>" } else { "<form action=/find><input name=q><input type=submit></form>" }));
        let (mut web, source) = (WebGateway::default(), Source::web(start.clone()));
        let form = reply_from(&mut web, &source, "/");
        assert!(form.is_live);
        // The answer to a search too: the same search asks the station again
        let find = action(&String::from_utf8(form.body).unwrap(), "get");
        for _ in 0..2 {
            let hits = reply_from(&mut web, &source, &format!("{find}?q=Test"));
            assert!(hits.is_live && String::from_utf8(hits.body).unwrap().contains(">Hit</a>"));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2, "the station still has it for a moment");
    }

    #[test]
    fn pictures_of_web_sites_are_left_out() {
        let (start, requests) = serve(|_| html("Text<img src=/x.png alt=x> more"));
        let page = get(&mut WebGateway::default(), &start, "/");
        assert_eq!(page, "<html><body>Text more</body></html>");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// What is between the frame of a page of XHTML
    fn content(page: &str) -> &str {
        page.strip_prefix("<html><body>").and_then(|page| page.strip_suffix("</body></html>")).unwrap_or_else(|| panic!("no page: {page}"))
    }

    #[test]
    fn browser_of_wap_1_gets_its_pages_as_wml() {
        let (start, requests) = serve(|path| match path {
            "/" => html("<p>Start 5 $ gr&uuml;n</p><a href=/two>Two</a>"),
            "/two" => html(&"word ".repeat(300)),
            _ => ("404 Not Found".to_string(), Vec::new()),
        });
        let mut web = WebGateway::default();
        let source = Source::web(start.clone());
        let page = get(&mut web, &start, "/");
        let content = content(&page);
        assert!(content.starts_with("Start 5 $ gr&#252;n<br/><a href=\"/u/"), "{content}");
        // In its binary form the same content is a deck of one card. As WML text it has its dollar sign
        // twice, the binary form has it once.
        let reply = reply_as(&mut web, &source, "/", MAX, Some(Markup::Wmlc));
        assert_eq!((reply.content_type, &reply.body), (0x94, &wml::compile(&wml::deck(&content.replace('$', "$$"))).unwrap()));
        assert!(reply.body.windows(5).any(|octets| octets == b" 5 $ "), "{:02x?}", reply.body);
        assert!(reply.body.starts_with(&[0x01, 0x04, 0x6A, 0x00, 0x7F, 0x67, 0x60, 0x03]) && reply.body.len() < page.len(), "{:02x?}", reply.body);
        // As text it has its prologue, and the dollar sign twice
        let reply = reply_as(&mut web, &source, "/", MAX, Some(Markup::Wml));
        let deck = String::from_utf8(reply.body).unwrap();
        assert_eq!(reply.content_type, 0x88);
        assert!(deck.starts_with("<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\""), "{deck}");
        assert!(deck.ends_with(&format!("<wml><card><p>{}</p></card></wml>", content.replace('$', "$$"))), "{deck}");
        assert_eq!(requests.load(Ordering::SeqCst), 1, "the page is loaded once for all of them");

        // A long page: every part fits the answer. The binary form carries what a part of XHTML
        // carries, the text with its prologue less.
        let two = link(&page, "Two");
        let words = |part: &[u8]| String::from_utf8_lossy(part).matches("word").count();
        let xhtml = reply_as(&mut web, &source, &two, MAX, None);
        let binary = reply_as(&mut web, &source, &two, MAX, Some(Markup::Wmlc));
        assert_eq!(binary.content_type, 0x94);
        assert!(binary.body.len() <= xhtml.body.len() && words(&binary.body) == words(&xhtml.body), "{} octets", binary.body.len());
        let (mut uri, mut seen, mut parts) = (two, 0, 0);
        loop {
            let part = reply_as(&mut web, &source, &uri, MAX, Some(Markup::Wml));
            assert_eq!(part.content_type, 0x88);
            assert!(words(&part.body) < words(&xhtml.body), "{} octets", part.body.len());
            (seen, parts) = (seen + words(&part.body), parts + 1);
            let deck = String::from_utf8(part.body).unwrap();
            if !deck.contains("&gt;&gt;</a>") {
                assert!(deck.contains("<a href=\"/\">Home</a></p></card></wml>"), "{deck}");
                break;
            }
            uri = link(&deck, "&gt;&gt;");
        }
        assert_eq!((seen, parts > 3), (300, true), "{parts} parts");
    }

    #[test]
    fn browser_of_wap_1_is_told_what_went_wrong() {
        let (start, _) = serve(|_| ("404 Not Found".to_string(), Vec::new()));
        let reply = reply_as(&mut WebGateway::default(), &Source::web(start), "/", MAX, Some(Markup::Wmlc));
        assert_eq!(reply.content_type, 0x94);
        let text = String::from_utf8_lossy(&reply.body).to_string();
        assert!(text.contains("Page not available") && text.contains("Retry") && text.contains("/status.wml?s=1"), "{text}");
    }

    #[test]
    fn browser_of_wap_1_gets_no_pictures_and_no_built_page() {
        let (server, _) = brew_server();
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &source, "/");
        for name in ["map", "styled"] {
            let reply = reply_as(&mut web, &source, &link(&menu, name), 1396, Some(Markup::Wml));
            let deck = String::from_utf8(reply.body).unwrap();
            assert!(reply.is_live && reply.content_type == 0x88 && deck.len() + WSP_LIVE_OCTETS <= MAX, "{} octets", deck.len());
            assert!(!deck.contains("<img") && !deck.contains("style") && !deck.contains("class"), "{deck}");
            // The Brew server is told that there is no room for a page built for the radio
            assert!(name != "styled" || deck.contains("<wml><card><p>Room 0<br/><a href=\"/u/"), "{deck}");
        }
    }

    /// A Brew server whose operator has chosen the markup for all radios
    fn brew_server_with_markup(markup: &'static std::sync::Mutex<&'static str>) -> Url {
        let (server, _) = serve_heads(move |head| {
            if !head.to_ascii_lowercase().contains("authorization: ") {
                return ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n1\", qop=\"auth\"".to_string(), Vec::new());
            }
            let header = match *markup.lock().unwrap() {
                "" => "200 OK\r\nContent-Type: text/html".to_string(),
                markup => format!("200 OK\r\nContent-Type: text/html\r\nX-Brew-Wap-Markup: {markup}"),
            };
            match head.split(' ').nth(1).unwrap() {
                "/brew/wap" => (header, b"Menu<br><a href=/brew/wap/one>One</a><a href=http://127.0.0.1:1/>router</a>".to_vec()),
                _ => (header, b"One<br><a href=/brew/wap>Menu</a>".to_vec()),
            }
        });
        server
    }

    #[test]
    fn brew_server_names_the_markup_for_all_radios() {
        static MARKUP: std::sync::Mutex<&str> = std::sync::Mutex::new("wml");
        let server = brew_server_with_markup(&MARKUP);
        let mut web = WebGateway::default();
        let source = brew_source(&server, 2320972);
        assert_eq!(web.markup(None), Markup::Xhtml);
        assert_eq!(web.markup(Some(Markup::Wmlc)), Markup::Wmlc);
        // A browser that asks for XHTML, as that of the Motorola MTP6650 does, gets WML in its binary form
        let menu = reply_as(&mut web, &source, "/", 1396, Some(Markup::Xhtml));
        assert_eq!(menu.content_type, 0x94, "{:02x?}", menu.body);
        assert_eq!((web.markup(None), web.markup(Some(Markup::Xhtml)), web.markup(Some(Markup::Wml))), (Markup::Wmlc, Markup::Wmlc, Markup::Wml));
        // And so does the page that tells it what went wrong
        let text = String::from_utf8_lossy(&menu.body).to_string();
        let router = text.split("/u/").nth(2).unwrap().split('\0').next().unwrap();
        assert_eq!(reply_as(&mut web, &source, &format!("/u/{router}"), 1396, Some(Markup::Xhtml)).content_type, 0x94);

        // The other way round: XHTML for a browser that asks for WML
        *MARKUP.lock().unwrap() = "xhtml";
        let other = brew_source(&server, 2320973);
        let menu = reply_as(&mut web, &other, "/", 1396, Some(Markup::Wmlc));
        assert_eq!(menu.content_type, WSP_CT_XHTML);
        assert_eq!(web.markup(Some(Markup::Wmlc)), Markup::Xhtml);
        // Without the header every browser gets what it asks for again
        *MARKUP.lock().unwrap() = "";
        let page = String::from_utf8(menu.body).unwrap();
        assert_eq!(reply_as(&mut web, &other, &link(&page, "One"), 1396, Some(Markup::Wmlc)).content_type, 0x94);
        assert_eq!(web.markup(None), Markup::Xhtml);
    }

    #[test]
    fn only_the_brew_server_names_the_markup() {
        let (start, _) = serve(|_| ("200 OK\r\nContent-Type: text/html\r\nX-Brew-Wap-Markup: wml".to_string(), b"Site".to_vec()));
        let mut web = WebGateway::default();
        let reply = reply_as(&mut web, &Source::web(start), "/", MAX, None);
        assert_eq!((reply.content_type, web.markup(None)), (WSP_CT_XHTML, Markup::Xhtml));
    }

    #[test]
    fn brew_server_without_pages_is_named() {
        for (reply, expected) in [
            ("404 Not Found", "No WAP pages on the Brew server"),
            ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n1\", qop=\"auth\"", "HTTP 401"),
            ("401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"brew\"", "HTTP 401"),
        ] {
            let (server, _) = serve(move |_| (reply.to_string(), Vec::new()));
            let page = get_from(&mut WebGateway::default(), &brew_source(&server, 2320972), "/");
            assert!(page.contains(expected) && page.contains("/status.wml"), "{page}");
        }
        let anonymous = CfgBrew { username: None, ..brew_config() };
        assert!(Source::brew(&anonymous, 2320972).is_none());
        let secure = CfgBrew {
            host: "2001:db8::1".to_string(),
            tls: true,
            ..brew_config()
        };
        let source = Source::brew(&secure, 1).unwrap();
        assert_eq!(source.start.as_str(), "https://[2001:db8::1]:3000/brew/wap");
    }

    #[test]
    fn private_addresses_are_told_apart() {
        for ip in ["8.8.8.8", "192.0.1.1", "100.128.0.1", "2a01:4f8::1", "2001:4860:4860::8888", "64:ff9b::808:808"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1", "10.0.0.1", "172.16.0.1", "192.168.1.1", "169.254.1.1", "100.64.0.1", "0.0.0.0", "224.0.0.1", "255.255.255.255",
            "::1", "::", "fe80::1", "fd00::1", "ff02::1", "::ffff:192.168.1.1", "64:ff9b::c0a8:101", "2002:c0a8:101::1", "2001:db8::1", "2001::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// A gateway that takes pages from this machine, where the web servers of the tests are
    fn trusting() -> WebGateway {
        WebGateway {
            trusts_this_machine: true,
            ..WebGateway::default()
        }
    }

    #[test]
    fn typed_address_is_told_from_the_pages_of_the_station() {
        let typed = |uri: &str| typed_address(uri, Ipv4Addr::new(10, 0, 0, 1)).map(|url| url.to_string());
        for (uri, url) in [
            ("http://example.org/", "http://example.org/"),
            ("http://example.org", "http://example.org/"),
            ("https://example.org/a?b=1", "https://example.org/a?b=1"),
            ("http://example.org:8080/status.wml", "http://example.org:8080/status.wml"),
            ("http://192.168.1.1/u/1a2b", "http://192.168.1.1/u/1a2b"),
        ] {
            assert_eq!(typed(uri).as_deref(), Some(url), "{uri}");
        }
        let long = format!("http://example.org/{}", "a".repeat(300));
        for uri in [
            "/",
            "",
            "/u/1a2b/1",
            "/status.wml?s=1",
            "/a.b",
            "status.wml",
            "example.org",
            "example.org/news",
            "http://10.0.0.1:9200/",
            "http://10.0.0.1/u/1a2b",
            "10.0.0.1:9200/status.wml",
            "ftp://example.org/",
            "file:///etc/passwd",
            "http://user:secret@example.org/",
            "http://exa mple.org/",
            long.as_str(),
        ] {
            assert_eq!(typed(uri), None, "{uri}");
        }
    }

    #[test]
    fn typed_address_opens_the_page_and_its_links_lead_to_any_site() {
        let (other, _) = serve(|_| html("<p>Other site</p>"));
        let to_other = other.to_string();
        let (site, _) = serve(move |path| match path {
            "/" => html(&format!("<p>Typed</p><a href=\"{to_other}\">Other</a> <a href=/two>Two</a><img src=/a.png alt=pic>")),
            _ => html("<p>Second</p>"),
        });
        let mut web = trusting();
        let source = Source::typed(site.clone());
        let page = get_from(&mut web, &source, "/");
        assert!(page.contains("Typed") && page.contains("<a href=\"/\">Home</a>") && !page.contains("<img"), "{page}");
        // The station finds the typed address again from the path of a link
        let two = link(&page, "Two");
        assert_eq!(web.typed_start(&two), Some(site.clone()));
        assert_eq!(web.typed_start(&format!("http://10.0.0.1:9200{two}/1")), Some(site.clone()));
        assert_eq!((web.typed_start("/"), web.typed_start("/u/ffffffff")), (None, None));
        assert!(get_from(&mut web, &source, &two).contains("Second"));
        let other_page = get_from(&mut web, &source, &link(&page, "Other"));
        assert!(other_page.contains("Other site") && other_page.contains("<a href=\"/\">Home</a>"), "{other_page}");
        // The page of the operator has the same address: what the typed page links to stays out of
        // its reach, and its own links are not those of a typed page
        let operator = Source::web(site.clone());
        let again = get_from(&mut web, &operator, &link(&page, "Other"));
        assert!(again.contains("Typed") && !again.contains("Other site"), "{again}");
        assert!(!again.contains(">Other</a>"), "another site, so it is text: {again}");
        assert_eq!(web.typed_start(&link(&again, "Two")), None);
    }

    #[test]
    fn typed_address_does_not_lead_into_the_network_of_the_station() {
        let (site, requests) = serve(|_| html("Private"));
        let mut web = WebGateway::default();
        let page = get_from(&mut web, &Source::typed(site), "/");
        assert!(page.contains("Address not allowed") && page.contains("<a href=\"/\">Home</a>"), "{page}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn typed_address_follows_to_another_web_site() {
        let (target, _) = serve(|_| html("Arrived"));
        let to = target.to_string();
        let (site, _) = serve(move |_| (format!("302 Found\r\nLocation: {to}"), Vec::new()));
        let mut web = trusting();
        assert!(get_from(&mut web, &Source::typed(site.clone()), "/").contains("Arrived"));
        // A web site that the Brew server links to stays on its own site, as before
        let Err(error) = load_linked(&site, site.clone(), None, false, |_| true) else {
            panic!("not followed");
        };
        assert!(matches!(error, LoadError::OtherSite(_)), "{error}");
    }

    /// The results of a search lead to other web sites. With the switch for web addresses on a radio
    /// follows them, as it follows an address that was typed in.
    #[test]
    fn links_to_other_web_sites_follow_the_switch_for_web_addresses() {
        let (other, other_requests) = serve(|_| html("<p>Other site</p>"));
        let to_other = other.to_string();
        let (search, _) = serve(move |path| match path {
            "/" => html(&format!("<p>Results</p><a href=\"{to_other}\">Hit</a> <a href=/next>Next</a> <a href=\"ftp://files.example/\">Files</a>")),
            _ => html("<p>Next results</p>"),
        });
        let mut web = trusting();
        let (closed, open) = (Source::web(search.clone()), Source::web(search.clone()).open_web(true));
        // Switched off, a link to another web site is text
        let page = get_from(&mut web, &closed, "/");
        assert!(page.contains("Hit <a href=\"/u/") && !page.contains(">Hit</a>"), "{page}");
        assert_eq!(web.typed_start(&link(&page, "Next")), None);
        // Switched on it is a link, if it leads to a web site
        let page = get_from(&mut web, &open, "/");
        let hit = link(&page, "Hit");
        assert!(page.contains(">Next</a>") && !page.contains(">Files</a>"), "{page}");
        // The station follows it like an address that was typed in on the radio
        assert_eq!((web.typed_start(&hit), web.typed_start(&link(&page, "Next"))), (Some(other.clone()), None));
        let arrived = get_from(&mut web, &Source::typed(other.clone()), &hit);
        assert!(arrived.contains("Other site") && arrived.contains("<a href=\"/\">Home</a>"), "{arrived}");
        assert!(get_from(&mut web, &open, &link(&page, "Next")).contains("Next results"));
        // Switched off again the station does not take it as typed, and its path leads to the start
        let again = get_from(&mut web, &closed, &hit);
        assert!(again.contains("Results") && !again.contains("Other site"), "{again}");
        assert_eq!(other_requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn link_to_another_web_site_does_not_lead_into_the_network_of_the_station() {
        let (private, requests) = serve(|_| html("Private"));
        let to_private = private.to_string();
        let (site, _) = serve(move |_| html(&format!("<p>Start</p><a href=\"{to_private}\">Router</a>")));
        let mut web = WebGateway::default();
        let page = get_from(&mut web, &Source::web(site).open_web(true), "/");
        let answer = get_from(&mut web, &Source::typed(private), &link(&page, "Router"));
        assert!(answer.contains("Address not allowed") && answer.contains("<a href=\"/\">Home</a>"), "{answer}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    /// A Brew server whose menu links to the web site `to`
    fn brew_server_with_link(to: &Url) -> Url {
        let menu = format!("Menu<br><a href=\"{to}\">Web</a>").into_bytes();
        let (server, _) = serve_heads(move |head| {
            if !head.to_ascii_lowercase().contains("authorization: ") {
                return ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n1\", qop=\"auth\"".to_string(), Vec::new());
            }
            ("200 OK\r\nContent-Type: text/html".to_string(), menu.clone())
        });
        server
    }

    /// A web site that the Brew server links to stays on its own site. With the switch for web addresses
    /// on it may send the radio on to another one.
    #[test]
    fn web_site_sends_the_radio_on_to_another_one_with_the_switch_for_web_addresses() {
        let (target, _) = serve(|_| html("Arrived"));
        let to = target.to_string();
        let (site, _) = serve(move |_| (format!("302 Found\r\nLocation: {to}"), Vec::new()));
        let server = brew_server_with_link(&site);
        let mut web = trusting();
        let closed = brew_source(&server, 2320972);
        let menu = get_from(&mut web, &closed, "/");
        let page = get_from(&mut web, &closed, &link(&menu, "Web"));
        assert!(page.contains("Redirect to") && !page.contains("Arrived"), "{page}");
        let mut web = trusting();
        let open = brew_source(&server, 2320972).open_web(true);
        let menu = get_from(&mut web, &open, "/");
        let page = get_from(&mut web, &open, &link(&menu, "Web"));
        assert!(page.contains("Arrived"), "{page}");
    }

    #[test]
    fn only_the_site_itself_is_reachable() {
        let same = |start: &str, url: &str| same_site(&Url::parse(start).unwrap(), &Url::parse(url).unwrap());
        assert!(same("http://example.org/", "https://example.org/a"));
        assert!(same("http://example.org/", "https://www.example.org/"));
        assert!(same("https://www.example.org/", "https://news.example.org/"));
        assert!(!same("http://example.org/", "http://badexample.org/"));
        assert!(!same("http://example.org/", "http://192.168.1.1/"));
        assert!(!same("http://192.168.1.10/", "http://192.168.1.11/"));
        assert!(!same("http://192.168.1.10/", "http://192.168.1.10:8080/"));
        assert!(!same("http://news.example.org/", "http://example.org/"));
    }

    #[test]
    fn status_page_is_told_apart() {
        for uri in ["/status.wml", "/status.wml?s=1", "/status.xhtml", "http://10.0.0.1:9200/status.wml"] {
            assert!(is_status_page(uri), "{uri}");
        }
        for uri in ["/", "", "/u/1/2", "http://10.0.0.1:9200", "/x/status.wml"] {
            assert!(!is_status_page(uri), "{uri}");
        }
    }
}
