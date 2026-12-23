//! The page of the operator's choice for the browser of a radio. The radio only ever talks to the WAP
//! gateway of the station. This loads the page over the internet connection of the station, and hands it
//! out in parts under paths of its own, together with the pages it links to on the same web site.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::Read;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use reqwest::Url;
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, CONTENT_TYPE};

use super::web_page::{Document, decode_text, escape};
use crate::packet_data;

/// Shorter than the READY timer of the station, so that the radio is still on the packet data channel
/// when its answer is there
const LOAD_TIMEOUT: Duration = Duration::from_secs(6);
/// What is read of a web page
const MAX_OCTETS: u64 = 512 * 1024;
const MAX_LOADS: usize = 4;
const MAX_REDIRECTS: usize = 5;
/// For the next part of a page and for repeated requests
const KEEP: Duration = Duration::from_secs(120);
const KEEP_FAILURE: Duration = Duration::from_secs(5);
const MAX_DOCUMENTS: usize = 20;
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
            LoadError::Busy => write!(f, "Too many requests"),
        }
    }
}

/// A part of a web page
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    url: Url,
    page: usize,
}

pub enum Answer {
    Page(Vec<u8>),
    /// Ask [`WebGateway::page`] for it later
    Loading(Target),
}

type Loaded = Result<Document, LoadError>;

struct Kept {
    since: Instant,
    document: Loaded,
}

#[derive(Default)]
pub struct WebGateway {
    documents: BTreeMap<Url, Kept>,
    loading: BTreeMap<Url, Receiver<Loaded>>,
    links: Links,
}

/// Short paths for the addresses of web pages. They follow from the address alone, so they stay valid
/// when the station has been restarted and has seen the link again.
#[derive(Default)]
struct Links {
    by_key: BTreeMap<u32, Url>,
    order: VecDeque<u32>,
}

impl Links {
    fn path(&mut self, url: &Url) -> String {
        // FNV-1a
        let key = url.as_str().bytes().fold(0x811c_9dc5u32, |hash, b| (hash ^ b as u32).wrapping_mul(0x0100_0193));
        if self.by_key.insert(key, url.clone()).is_none() {
            self.order.push_back(key);
            if self.order.len() > MAX_LINKS
                && let Some(oldest) = self.order.pop_front()
            {
                self.by_key.remove(&oldest);
            }
        }
        format!("/u/{key:x}")
    }

    /// `/u/<key>` or `/u/<key>/<page>`
    fn find(&self, path: &str) -> Option<(Url, usize)> {
        let (key, page) = path.strip_prefix("/u/")?.split_once('/').map_or((path.strip_prefix("/u/")?, 0), |(key, page)| {
            (key, page.parse().unwrap_or(0))
        });
        let url = self.by_key.get(&u32::from_str_radix(key, 16).ok()?)?;
        Some((url.clone(), page))
    }
}

/// The path of a request, which may come with the address of the gateway in front
fn path_only(uri: &str) -> &str {
    match uri.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
        None => uri,
    }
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

impl WebGateway {
    /// Answers the request for `uri` of a radio, with `start` as the operator's page and at most `max`
    /// octets
    pub fn request(&mut self, start: &Url, uri: &str, max: usize) -> Answer {
        self.collect();
        let (url, page) = self
            .links
            .find(path_only(uri))
            .filter(|(url, _)| same_site(start, url))
            .unwrap_or_else(|| (start.clone(), 0));
        let target = Target { url, page };
        if let Some(page) = self.page(start, &target, max) {
            return Answer::Page(page);
        }
        if !self.loading.contains_key(&target.url) {
            if self.loading.len() >= MAX_LOADS {
                return Answer::Page(self.failure(&target.url, &LoadError::Busy));
            }
            let (tx, rx) = channel();
            let (start, url) = (start.clone(), target.url.clone());
            let spawned = std::thread::Builder::new().name("wap-page".into()).spawn(move || {
                let _ = tx.send(load(&start, &url));
            });
            if spawned.is_err() {
                return Answer::Page(self.failure(&target.url, &LoadError::Busy));
            }
            self.loading.insert(target.url.clone(), rx);
        }
        Answer::Loading(target)
    }

    /// Takes over what has been loaded meanwhile
    pub fn collect(&mut self) {
        let documents = &mut self.documents;
        self.loading.retain(|url, rx| {
            let document = match rx.try_recv() {
                Ok(document) => document,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Err(LoadError::NoConnection),
            };
            match &document {
                Ok(_) => tracing::info!("WAP: loaded {url}"),
                Err(e) => tracing::info!("WAP: {url} not available: {e}"),
            }
            packet_data::on_web_page(document.as_ref().err().map(ToString::to_string));
            documents.insert(
                url.clone(),
                Kept {
                    since: Instant::now(),
                    document,
                },
            );
            false
        });
        documents.retain(|_, kept| kept.since.elapsed() < if kept.document.is_ok() { KEEP } else { KEEP_FAILURE });
        while documents.len() > MAX_DOCUMENTS {
            let Some(oldest) = documents.iter().min_by_key(|(_, kept)| kept.since).map(|(url, _)| url.clone()) else {
                break;
            };
            documents.remove(&oldest);
        }
    }

    /// `None` as long as it is being loaded
    pub fn page(&mut self, start: &Url, target: &Target, max: usize) -> Option<Vec<u8>> {
        let document = match &self.documents.get(&target.url)?.document {
            Ok(document) => document,
            Err(e) => {
                let e = e.clone();
                return Some(self.failure(&target.url, &e));
            }
        };
        let links = &mut self.links;
        let pages = document.paginate(max.saturating_sub(FRAME_OCTETS), |url| same_site(start, url).then(|| links.path(url)));
        let index = target.page.min(pages.len() - 1);
        let own = links.path(&target.url);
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
        if target.url != *start || index > 0 {
            nav.push("<a href=\"/\">Home</a>".to_string());
        }
        let text = if pages[index].is_empty() { "(empty page)" } else { &pages[index] };
        let line = if nav.is_empty() { "" } else { "<br/>" };
        Some(format!("<html><body>{text}{line}{}</body></html>", nav.join(" ")).into_bytes())
    }

    fn failure(&mut self, url: &Url, error: &LoadError) -> Vec<u8> {
        let retry = self.links.path(url);
        let error: String = escape(&error.to_string()).chars().take(100).collect();
        format!(
            "<html><body>Page not available<br/>{error}<br/><a href=\"{retry}\">Retry</a> <a href=\"/status.wml?s=1\">Station</a></body></html>"
        )
        .into_bytes()
    }
}

fn load(start: &Url, url: &Url) -> Loaded {
    let site = start.clone();
    let redirects = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS || !same_site(&site, attempt.url()) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    let client = Client::builder()
        .timeout(LOAD_TIMEOUT)
        .redirect(redirects)
        .user_agent("FlowStation-WAP")
        .build()
        .map_err(|_| LoadError::NoConnection)?;
    let failed = |e: reqwest::Error| if e.is_timeout() { LoadError::Timeout } else { LoadError::NoConnection };
    let response = client
        .get(url.clone())
        .header(ACCEPT, "text/vnd.wap.wml, application/vnd.wap.xhtml+xml, application/xhtml+xml, text/html, text/plain")
        .send()
        .map_err(failed)?;
    read(response)
}

fn read(response: Response) -> Loaded {
    let status = response.status();
    let base = response.url().clone();
    let header = |name| response.headers().get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    if status.is_redirection() {
        let to = base.join(&header(reqwest::header::LOCATION)).ok();
        return Err(to.and_then(|to| to.host_str().map(str::to_string)).map_or(LoadError::Status(status.as_u16()), LoadError::OtherSite));
    }
    if !status.is_success() {
        return Err(LoadError::Status(status.as_u16()));
    }
    let content_type = header(CONTENT_TYPE).to_ascii_lowercase();
    let plain = content_type.starts_with("text/plain");
    if !plain && !content_type.is_empty() && !["html", "wml", "xml"].iter().any(|kind| content_type.contains(kind)) {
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
    let text = decode_text(&octets);
    Ok(if plain { Document::from_plain_text(&text) } else { Document::parse(&text, &base) })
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
                let head = String::from_utf8(head).unwrap();
                let (header, body) = reply(head.split(' ').nth(1).unwrap_or("/"));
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
        let page = match web.request(start, uri, MAX) {
            Answer::Page(page) => page,
            Answer::Loading(target) => loop {
                std::thread::sleep(Duration::from_millis(2));
                web.collect();
                if let Some(page) = web.page(start, &target, MAX) {
                    break page;
                }
            },
        };
        assert!(page.len() <= MAX, "{} octets", page.len());
        String::from_utf8(page).unwrap()
    }

    /// The path behind the link with this text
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
            "/picture" => ("200 OK\r\nContent-Type: image/png".to_string(), vec![1, 2, 3]),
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
        }
        let nobody = Url::parse("http://127.0.0.1:1/").unwrap();
        let page = get(&mut web, &nobody, "/");
        assert!(page.contains("No connection") && page.contains("/status.wml"), "{page}");
        // Links of a page that was set before are not served any more
        assert!(get(&mut web, &nobody, &link(&menu, "moved")).contains("No connection"));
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
