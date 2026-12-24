//! Turns a web page (HTML, XHTML or WML) into what the browser of a radio can show: its text, its links
//! and small pictures, cut into pages of a few hundred octets. No I/O, [`super::web_gateway`] loads the pages.

use reqwest::Url;

use super::wap_ip::Markup;

/// Elements whose content is not text to read
const SKIPPED: [&str; 13] = [
    "script", "style", "template", "svg", "math", "select", "textarea", "iframe", "object", "video", "audio", "canvas", "datalist",
];
/// Elements that begin and end a line
const BLOCKS: [&str; 34] = [
    "address", "article", "aside", "blockquote", "body", "card", "dd", "div", "dl", "dt", "fieldset", "figcaption", "figure", "footer", "form",
    "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "main", "nav", "ol", "p", "pre", "section", "table", "tbody", "tr", "ul", "br",
];
/// Longest link text and longest word, in characters
const LINK_TEXT_MAX: usize = 60;
const WORD_MAX: usize = 60;
/// A `<main>` element with less text than this is not taken for the content of the page
const MAIN_MIN_CHARS: usize = 40;
/// More pages than this nobody opens on a radio
const MAX_PAGES: usize = 99;
/// Of a page that is built for a radio: the elements that are passed on, and their attributes. A link
/// and a picture get their address from the gateway.
const KEPT: [&str; 18] = [
    "a", "b", "big", "br", "div", "em", "hr", "i", "img", "p", "small", "span", "strong", "table", "td", "th", "tr", "u",
];
const KEPT_EMPTY: [&str; 3] = ["br", "hr", "img"];
const KEPT_ATTRIBUTES: [&str; 12] = [
    "accesskey", "align", "alt", "bgcolor", "border", "cellpadding", "cellspacing", "class", "colspan", "height", "style", "width",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// Words with single spaces between them, and at either end where the page has one
    Text(String),
    Link {
        text: String,
        target: Url,
    },
    Image {
        alt: String,
        source: Url,
    },
    Break,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    pub pieces: Vec<Piece>,
    /// For a page that is built for the browser of a radio: its own markup
    pub styled: Option<Styled>,
    /// What the Brew server wants its pages to go to the radios as
    pub markup: Option<Markup>,
}

/// The markup of a page that is built for the browser of a radio, with its colours and its layout. Only
/// what a radio can take is left of it, see [`KEPT`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Styled {
    /// Style sheet of the page
    pub style: String,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// As it goes to the radio
    Markup(String),
    /// Start tag of a link, without its address and its end: `<a accesskey="1"`
    Link { start: String, target: Url },
    LinkEnd,
    /// The same of a picture
    Image { start: String, source: Url },
}

impl Styled {
    /// `base` is the address of the page, for its relative links
    pub fn parse(html: &str, base: &Url) -> Styled {
        let mut styled = Styled::default();
        let mut open: Vec<String> = Vec::new();
        let mut markup = String::new();
        let mut rest = html;
        fn flush(markup: &mut String, parts: &mut Vec<Part>) {
            if !markup.is_empty() {
                parts.push(Part::Markup(std::mem::take(markup)));
            }
        }
        fn text(markup: &mut String, text: &str) {
            // Runs of white space are one space, as a browser shows them
            let mut words = decode_entities(text);
            if words.contains(|c: char| c.is_whitespace() && c != ' ') || words.contains("  ") {
                let (starts, ends) = (words.starts_with(char::is_whitespace), words.ends_with(char::is_whitespace));
                let joined = words.split_whitespace().collect::<Vec<_>>().join(" ");
                words = format!("{}{joined}{}", if starts { " " } else { "" }, if ends && !joined.is_empty() { " " } else { "" });
            }
            markup.push_str(&escape(&words));
        }
        while !rest.is_empty() {
            let Some(at) = rest.find('<') else {
                text(&mut markup, rest);
                break;
            };
            text(&mut markup, &rest[..at]);
            rest = &rest[at..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
                continue;
            }
            if !rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
                markup.push_str("&lt;");
                rest = &rest[1..];
                continue;
            }
            let (tag, after) = Tag::read(rest);
            rest = after;
            let name = tag.name.as_str();
            if tag.closing {
                // Whatever is still open inside it ends with it
                if let Some(at) = open.iter().rposition(|o| o == name) {
                    for ended in open.drain(at..).rev() {
                        if ended == "a" {
                            flush(&mut markup, &mut styled.parts);
                            styled.parts.push(Part::LinkEnd);
                        } else {
                            markup.push_str(&format!("</{ended}>"));
                        }
                    }
                }
                continue;
            }
            if name == "style" && !tag.empty {
                let end = rest.to_ascii_lowercase().find("</style").unwrap_or(rest.len());
                styled.style.extend(rest[..end].chars().filter(|c| matches!(c, ' '..='~') && !matches!(c, '<' | '&')));
                rest = skip_element(rest, name);
                continue;
            }
            if name == "title" || (SKIPPED.contains(&name) && !tag.empty) {
                rest = skip_element(rest, name);
                continue;
            }
            if !KEPT.contains(&name) {
                continue;
            }
            let mut start = format!("<{name}");
            for attribute in KEPT_ATTRIBUTES {
                if let Some(value) = tag.attribute(attribute) {
                    start.push_str(&format!(" {attribute}=\"{}\"", escape(&value).replace('"', "&quot;")));
                }
            }
            match name {
                "a" => {
                    // A link inside a link is none
                    if let Some(at) = open.iter().rposition(|o| o == "a") {
                        for ended in open.drain(at..).rev() {
                            if ended == "a" {
                                flush(&mut markup, &mut styled.parts);
                                styled.parts.push(Part::LinkEnd);
                            } else {
                                markup.push_str(&format!("</{ended}>"));
                            }
                        }
                    }
                    if let Some(target) = tag.attribute("href").and_then(|href| base.join(href.trim()).ok()) {
                        flush(&mut markup, &mut styled.parts);
                        styled.parts.push(Part::Link { start, target });
                        open.push(name.to_string());
                    }
                }
                "img" => {
                    if tag.attribute("alt").is_none() {
                        start.push_str(" alt=\"\"");
                    }
                    if let Some(source) = tag.attribute("src").and_then(|src| base.join(src.trim()).ok()) {
                        flush(&mut markup, &mut styled.parts);
                        styled.parts.push(Part::Image { start, source });
                    }
                }
                _ if KEPT_EMPTY.contains(&name) => markup.push_str(&format!("{start}/>")),
                _ if tag.empty => markup.push_str(&format!("{start}></{name}>")),
                _ => {
                    markup.push_str(&format!("{start}>"));
                    open.push(name.to_string());
                }
            }
        }
        for ended in open.drain(..).rev() {
            if ended == "a" {
                flush(&mut markup, &mut styled.parts);
                styled.parts.push(Part::LinkEnd);
            } else {
                markup.push_str(&format!("</{ended}>"));
            }
        }
        flush(&mut markup, &mut styled.parts);
        styled
    }

    /// The whole page. `path_of` gives the path of a link or of a picture (`true`) at the gateway, or
    /// `None` for one that the radio must not get: of a link its text remains.
    pub fn markup(&self, mut path_of: impl FnMut(&Url, bool) -> Option<String>) -> String {
        let mut out = String::from("<html>");
        if !self.style.is_empty() {
            out.push_str(&format!("{STYLE_START}{}{STYLE_END}", self.style));
        }
        out.push_str("<body>");
        let mut links = Vec::new();
        for part in &self.parts {
            match part {
                Part::Markup(markup) => out.push_str(markup),
                Part::Link { start, target } => {
                    let path = path_of(target, false);
                    if let Some(path) = &path {
                        out.push_str(&format!("{start} href=\"{path}\">"));
                    }
                    links.push(path.is_some());
                }
                Part::LinkEnd => {
                    if links.pop() == Some(true) {
                        out.push_str("</a>");
                    }
                }
                Part::Image { start, source } => {
                    if let Some(path) = path_of(source, true) {
                        out.push_str(&format!("{start} src=\"{path}\"/>"));
                    }
                }
            }
        }
        out.push_str("</body></html>");
        out
    }
}

const STYLE_START: &str = "<head><style type=\"text/css\">";
const STYLE_END: &str = "</style></head>";
/// What [`Styled::markup`] puts around the style sheet and the content of a page
pub const STYLED_FRAME_OCTETS: usize = "<html>".len() + STYLE_START.len() + STYLE_END.len() + "<body></body></html>".len();

struct OpenLink {
    target: Option<Url>,
    text: String,
    /// Description of an image, for a link that has nothing else
    alt: String,
}

struct Builder<'a> {
    base: &'a Url,
    pieces: Vec<Piece>,
    link: Option<OpenLink>,
}

impl Builder<'_> {
    fn text(&mut self, text: &str) {
        let run = match (&mut self.link, self.pieces.last_mut()) {
            (Some(link), _) => &mut link.text,
            (None, Some(Piece::Text(run))) => run,
            _ => {
                self.pieces.push(Piece::Text(String::new()));
                let Some(Piece::Text(run)) = self.pieces.last_mut() else { return };
                run
            }
        };
        for c in text.chars() {
            if !c.is_whitespace() {
                run.push(c);
            } else if !run.ends_with(' ') {
                run.push(' ');
            }
        }
    }

    fn line_break(&mut self) {
        if self.link.is_some() {
            self.text(" ");
        } else if !matches!(self.pieces.last(), None | Some(Piece::Break)) {
            self.pieces.push(Piece::Break);
        }
    }

    fn open_link(&mut self, href: Option<&str>) {
        self.close_link();
        let target = href.and_then(|href| self.resolve(href));
        self.link = Some(OpenLink {
            target,
            text: String::new(),
            alt: String::new(),
        });
    }

    /// Where a link goes, if that is another web page
    fn resolve(&self, href: &str) -> Option<Url> {
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let mut target = self.base.join(href).ok()?;
        target.set_fragment(None);
        matches!(target.scheme(), "http" | "https").then_some(target)
    }

    fn close_link(&mut self) {
        let Some(link) = self.link.take() else { return };
        let text = if link.text.trim().is_empty() { &link.alt } else { &link.text };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        match link.target {
            Some(target) => {
                if text.starts_with(' ') {
                    self.text(" ");
                }
                self.pieces.push(Piece::Link {
                    text: shorten(trimmed, LINK_TEXT_MAX),
                    target,
                });
                if text.ends_with(' ') {
                    self.text(" ");
                }
            }
            None => self.text(&text.clone()),
        }
    }
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut short: String = text.chars().take(max - 3).collect();
    short.truncate(short.trim_end().len());
    short + "..."
}

impl Document {
    /// `base` is the address of the page, for its relative links
    pub fn parse(html: &str, base: &Url) -> Document {
        let mut b = Builder {
            base,
            pieces: Vec::new(),
            link: None,
        };
        let (mut main_start, mut main_end) = (None, None);
        let mut rest = html;
        while !rest.is_empty() {
            let Some(at) = rest.find('<') else {
                b.text(&decode_entities(rest));
                break;
            };
            b.text(&decode_entities(&rest[..at]));
            rest = &rest[at..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
                continue;
            }
            if let Some(cdata) = rest.strip_prefix("<![CDATA[") {
                let end = cdata.find("]]>").unwrap_or(cdata.len());
                b.text(&cdata[..end]);
                rest = cdata.get(end + 3..).unwrap_or("");
                continue;
            }
            if !rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
                b.text("<");
                rest = &rest[1..];
                continue;
            }
            let (tag, after) = Tag::read(rest);
            rest = after;
            let name = tag.name.as_str();
            if tag.closing {
                match name {
                    "a" | "anchor" => b.close_link(),
                    "main" => {
                        b.line_break();
                        main_end = main_end.or(Some(b.pieces.len()));
                    }
                    "td" | "th" => b.text(" "),
                    _ if name == "li" || BLOCKS.contains(&name) => b.line_break(),
                    _ => {}
                }
                continue;
            }
            match name {
                "title" => rest = skip_element(rest, "title"),
                "a" => b.open_link(tag.attribute("href").as_deref()),
                "anchor" => b.open_link(None),
                // WML: the target of the <anchor> it is in
                "go" => {
                    let target = tag.attribute("href").and_then(|href| b.resolve(&href));
                    if let Some(link) = &mut b.link {
                        link.target = link.target.take().or(target);
                    }
                }
                "img" => {
                    let alt = tag.attribute("alt").unwrap_or_default();
                    let source = tag.attribute("src").and_then(|src| b.resolve(&src));
                    match (&mut b.link, source) {
                        (Some(link), _) => link.alt = alt,
                        (None, Some(source)) => b.pieces.push(Piece::Image { alt: alt.trim().to_string(), source }),
                        (None, None) => {}
                    }
                }
                "li" => {
                    b.line_break();
                    b.text("- ");
                }
                _ if SKIPPED.contains(&name) && !tag.empty => rest = skip_element(rest, name),
                _ if BLOCKS.contains(&name) => {
                    b.line_break();
                    if name == "main" {
                        main_start = main_start.or(Some(b.pieces.len()));
                    }
                }
                _ => {}
            }
        }
        b.close_link();

        let mut pieces = b.pieces;
        // Menus, header and footer of a large page would come before and after its content
        if let Some(start) = main_start {
            let main = &pieces[start..main_end.unwrap_or(pieces.len()).max(start)];
            let chars: usize = main.iter().map(|piece| piece.text().chars().count()).sum();
            if chars >= MAIN_MIN_CHARS {
                pieces = main.to_vec();
            }
        }
        Document {
            pieces: tidy(pieces),
            styled: None,
            markup: None,
        }
    }

    /// A page that is built for the browser of a radio: with its own markup, and as [`Document::parse`]
    /// for a radio that it does not fit
    pub fn parse_styled(html: &str, base: &Url) -> Document {
        Document {
            styled: Some(Styled::parse(html, base)),
            ..Document::parse(html, base)
        }
    }

    pub fn from_plain_text(text: &str) -> Document {
        let pieces = text
            .lines()
            .flat_map(|line| [Piece::Text(line.split_whitespace().collect::<Vec<_>>().join(" ")), Piece::Break])
            .collect();
        Document {
            pieces: tidy(pieces),
            styled: None,
            markup: None,
        }
    }

    /// The document in parts of at most `max` octets of markup. `path_of` gives the path under which
    /// the radio gets the target of a link or a picture (`true`), or `None` where it is not offered.
    pub fn paginate(&self, max: usize, path_of: impl FnMut(&Url, bool) -> Option<String>) -> Vec<String> {
        self.paginate_as(max, false, path_of)
    }

    /// As [`Document::paginate`]. `is_wml_text`: for a deck of WML as text, where a dollar sign has to
    /// be written twice (WAP-191-WML clause 10.3.3).
    pub fn paginate_as(&self, max: usize, is_wml_text: bool, mut path_of: impl FnMut(&Url, bool) -> Option<String>) -> Vec<String> {
        const BR: &str = "<br/>";
        let escape = |text: &str| if is_wml_text { escape(text).replace('$', "$$") } else { escape(text) };
        let mut pages = vec![String::new()];
        let mut add = |markup: &str| {
            let page = pages.last_mut().expect("there is always one");
            if page.len() + markup.len() <= max {
                if !(page.is_empty() && (markup == BR || markup == " ")) {
                    page.push_str(markup);
                }
                return;
            }
            page.truncate(page.trim_end().trim_end_matches(BR).len());
            pages.push(if markup == BR || markup == " " { String::new() } else { markup.trim_start().to_string() });
        };
        for piece in &self.pieces {
            match piece {
                Piece::Break => add(BR),
                Piece::Text(text) => {
                    for word in text.split_inclusive(' ') {
                        let chars: Vec<char> = word.chars().collect();
                        for part in chars.chunks(WORD_MAX) {
                            add(&escape(&part.iter().collect::<String>()));
                        }
                    }
                }
                Piece::Link { text, target } => match path_of(target, false) {
                    Some(path) => add(&format!("<a href=\"{path}\">{}</a>", escape(text))),
                    None => add(&escape(text)),
                },
                Piece::Image { alt, source } => {
                    if let Some(path) = path_of(source, true) {
                        add(&format!("<img src=\"{path}\" alt=\"{}\"/>", escape(&shorten(alt, LINK_TEXT_MAX))));
                    }
                }
            }
        }
        pages.truncate(MAX_PAGES);
        pages
    }
}

impl Piece {
    fn text(&self) -> &str {
        match self {
            Piece::Text(text) | Piece::Link { text, .. } => text,
            Piece::Image { .. } | Piece::Break => "",
        }
    }
}

/// Drops empty lines and the spaces at the ends of a line
fn tidy(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let end_line = |out: &mut Vec<Piece>| {
        if let Some(Piece::Text(text)) = out.last_mut() {
            text.truncate(text.trim_end().len());
            // A list item without content
            if text.is_empty() || (text == "-" && !matches!(out.iter().rev().nth(1), Some(Piece::Text(_) | Piece::Link { .. } | Piece::Image { .. }))) {
                out.pop();
            }
        }
    };
    for piece in pieces {
        let at_start = matches!(out.last(), None | Some(Piece::Break));
        match piece {
            Piece::Text(text) => {
                let text = if at_start { text.trim_start().to_string() } else { text };
                if !text.is_empty() {
                    out.push(Piece::Text(text));
                }
            }
            Piece::Break => {
                end_line(&mut out);
                if !matches!(out.last(), None | Some(Piece::Break)) {
                    out.push(Piece::Break);
                }
            }
            other => out.push(other),
        }
    }
    end_line(&mut out);
    while out.last() == Some(&Piece::Break) {
        out.pop();
    }
    out
}

struct Tag<'a> {
    /// In lower case
    name: String,
    closing: bool,
    /// Ends with `/>`
    empty: bool,
    attributes: &'a str,
}

impl<'a> Tag<'a> {
    /// Reads the tag at the start of `text`, and gives what follows it
    fn read(text: &'a str) -> (Tag<'a>, &'a str) {
        let inner = &text[1..];
        let mut quote = None;
        let end = inner
            .char_indices()
            .find(|&(_, c)| match quote {
                Some(q) => {
                    if c == q {
                        quote = None;
                    }
                    false
                }
                None => {
                    if matches!(c, '"' | '\'') {
                        quote = Some(c);
                    }
                    c == '>'
                }
            })
            .map(|(i, _)| i)
            // A quote that is never closed
            .or_else(|| inner.find('>'));
        let (inner, after) = end.map_or((inner, ""), |end| (&inner[..end], &inner[end + 1..]));
        let (closing, inner) = inner.strip_prefix('/').map_or((false, inner), |inner| (true, inner));
        let name_end = inner.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(inner.len());
        let tag = Tag {
            name: inner[..name_end].to_ascii_lowercase(),
            closing,
            empty: inner.ends_with('/'),
            attributes: &inner[name_end..],
        };
        (tag, after)
    }

    fn attribute(&self, wanted: &str) -> Option<String> {
        let mut rest = self.attributes;
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
            if rest.is_empty() {
                return None;
            }
            let name_end = rest
                .char_indices()
                .skip(1)
                .find(|&(_, c)| c.is_whitespace() || matches!(c, '=' | '/'))
                .map_or(rest.len(), |(i, _)| i);
            let name = &rest[..name_end];
            rest = rest[name.len()..].trim_start();
            let mut value = "";
            if let Some(after) = rest.strip_prefix('=') {
                let after = after.trim_start();
                let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''));
                (value, rest) = match quote {
                    Some(quote) => after[1..].split_once(quote).unwrap_or((&after[1..], "")),
                    None => after.split_at(after.find(char::is_whitespace).unwrap_or(after.len())),
                };
            }
            if name.eq_ignore_ascii_case(wanted) {
                return Some(decode_entities(value));
            }
        }
    }
}

/// What follows the end tag of the element `name`
fn skip_element<'a>(text: &'a str, name: &str) -> &'a str {
    let mut rest = text;
    while let Some(at) = rest.find("</") {
        rest = &rest[at + 2..];
        if rest.get(..name.len()).is_some_and(|n| n.eq_ignore_ascii_case(name)) {
            return rest.find('>').map_or("", |end| &rest[end + 1..]);
        }
    }
    ""
}

pub(super) fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let decoded = rest.char_indices().take(10).find(|&(_, c)| c == ';').and_then(|(end, _)| {
            let c = decode_entity(&rest[..end])?;
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" | "thinsp" => ' ',
        "shy" => '\u{ad}',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "aacute" => 'á',
        "eacute" => 'é',
        "iacute" => 'í',
        "oacute" => 'ó',
        "uacute" => 'ú',
        "Eacute" => 'É',
        "agrave" => 'à',
        "egrave" => 'è',
        "igrave" => 'ì',
        "ograve" => 'ò',
        "ugrave" => 'ù',
        "acirc" => 'â',
        "ecirc" => 'ê',
        "icirc" => 'î',
        "ocirc" => 'ô',
        "ucirc" => 'û',
        "atilde" => 'ã',
        "otilde" => 'õ',
        "ntilde" => 'ñ',
        "Ntilde" => 'Ñ',
        "ccedil" => 'ç',
        "aring" => 'å',
        "oslash" => 'ø',
        "aelig" => 'æ',
        "iexcl" => '¡',
        "iquest" => '¿',
        "copy" => '©',
        "reg" => '®',
        "deg" => '°',
        "plusmn" => '±',
        "micro" => 'µ',
        "sect" => '§',
        "middot" => '·',
        "frac12" => '½',
        "times" => '×',
        "laquo" => '«',
        "raquo" => '»',
        "ndash" | "mdash" | "minus" => '-',
        "hellip" => '…',
        "bull" => '•',
        "euro" => '€',
        "lsquo" | "rsquo" | "sbquo" => '\'',
        "ldquo" | "rdquo" | "bdquo" => '"',
        _ => return None,
    })
}

/// Text as markup in ASCII, so that it does not matter which character set the browser assumes
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            ' '..='~' => out.push(c),
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' => out.push(' '),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            '\u{2018}'..='\u{201b}' => out.push('\''),
            '\u{201c}'..='\u{201f}' => out.push_str("&quot;"),
            '…' => out.push_str("..."),
            '•' => out.push('*'),
            '€' => out.push_str("EUR"),
            '\u{ad}' => {}
            '\u{a1}'..='\u{ff}' => out.push_str(&format!("&#{};", c as u32)),
            _ if c.is_alphanumeric() && (c as u32) <= 0xffff => out.push_str(&format!("&#{};", c as u32)),
            // Symbols, pictures and control characters
            _ => {}
        }
    }
    out
}

/// The text of a page that declares UTF-8, or another character set, or none
pub fn decode_text(bytes: &[u8]) -> String {
    /// Windows-1252 from 0x80 on, which is also what pages in ISO 8859-1 mean
    const HIGH: [char; 32] = [
        '€', ' ', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', ' ', 'Ž', ' ', ' ', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›',
        'œ', ' ', 'ž', 'Ÿ',
    ];
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        // Cut in the middle of a character
        Err(e) if e.error_len().is_none() => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
        Err(_) => bytes
            .iter()
            .map(|&b| if (0x80..0xa0).contains(&b) { HIGH[b as usize - 0x80] } else { b as char })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.org/news/index.html").unwrap()
    }

    /// The document as one line, links as `[text](address)`
    fn flat(html: &str) -> String {
        let pieces = Document::parse(html, &base()).pieces;
        pieces
            .iter()
            .map(|piece| match piece {
                Piece::Text(text) => text.clone(),
                Piece::Link { text, target } => format!("[{text}]({target})"),
                Piece::Image { alt, source } => format!("{{{alt}}}({source})"),
                Piece::Break => "|".to_string(),
            })
            .collect()
    }

    #[test]
    fn text_and_links_remain() {
        let html = "<!DOCTYPE html><html><head><title>News</title><style>p{color:red}</style>\
                    <script>if(a<b){document.write('<p>no</p>')}</script></head><body><!-- <p>no</p> -->\
                    <h1>Wetter\n  heute</h1><p>So<b>nn</b>ig, <i>25</i> Grad.</p><p></p><div><div>Wind</div></div>\
                    <ul><li><a href=\"a.html\">Wien</a></li><li><a href='/b?x=1&amp;y=2#top'>Graz</a> neu</li><li></li></ul>\
                    <img src=x alt=no><a href=big.html><img src=y alt=\"Karte\"></a></body></html>";
        assert_eq!(
            flat(html),
            "Wetter heute|Sonnig, 25 Grad.|Wind|- [Wien](https://example.org/news/a.html)|\
             - [Graz](https://example.org/b?x=1&y=2) neu|{no}(https://example.org/news/x)[Karte](https://example.org/news/big.html)"
        );
    }

    #[test]
    fn links_that_lead_to_no_page_are_text() {
        assert_eq!(
            flat("<a href=\"#x\">a</a> <a href=\"javascript:go()\">b</a> <a href='mailto:x@example.org'>c</a> <a>d</a>"),
            "a b c d"
        );
    }

    #[test]
    fn wml_is_understood() {
        let wml = "<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\" \"x\"><wml><card id=\"a\" title=\"T\">\
                   <p>Hallo<br/>Welt</p><p><anchor>Weiter<go href=\"2.wml\"/></anchor></p></card></wml>";
        assert_eq!(flat(wml), "Hallo|Welt|[Weiter](https://example.org/news/2.wml)");
    }

    #[test]
    fn main_content_is_preferred() {
        let long = "This is what the reader has come for, and nothing else.";
        assert_eq!(flat(&format!("<nav><a href=/x>Menu</a></nav><main><p>{long}</p></main><footer>Imprint</footer>")), long);
        // Not when there is nothing in it
        assert_eq!(flat("<p>Text</p><main></main>"), "Text");
    }

    #[test]
    fn broken_pages_do_no_harm() {
        for html in [
            "<", "<a", "<a href", "<a href=", "<a href=\"", "</", "</a", "<!--", "<![CDATA[", "&", "&#", "&#x110000;", "&#0;", "<script>", "<p ä=ö>",
            "<a ä>x</a>", "<a href=ä>x</a>", "1 < 2 & 3 > 2", "<ä>", "<a href='x>y</a>", "<title>", "</main>", "<main>",
        ] {
            let document = Document::parse(html, &base());
            assert_eq!(document.paginate(100, |_, _| None).len(), 1, "{html}");
        }
        assert_eq!(flat("1 < 2 &amp; 3 &lt; 4 &unknown; &auml;&#8364;&#x41;"), "1 < 2 & 3 < 4 &unknown; ä€A");
    }

    /// The page as the radio gets it, with the gateway paths `/u/<last part of the address>`
    fn styled(html: &str) -> String {
        Styled::parse(html, &base()).markup(|url, _| Some(format!("/u/{}", url.path().rsplit('/').next().unwrap())))
    }

    #[test]
    fn page_built_for_a_radio_keeps_its_look() {
        let page = styled(
            "<!DOCTYPE html><html><head><meta charset=utf-8><title>Menu</title>\
             <style>.t{background-color:#249;color:#fff}\n.r{border-bottom:1px solid #ccd}</style></head><body>\
             <div class=\"t\"><img src=\"_icon/menu.png\" alt=\"\"/> Brew-Server</div>\
             <div class=\"r\"><b class=\"k\">1</b> <a accesskey=\"1\" href=\"stations\">Funkger&#228;te</a> <span class=\"n\">3</span></div>\
             <table width=\"100%\" cellspacing=\"0\"><tr><td align=\"right\" style=\"color:#667\">a &amp; b</td></tr></table>\
             Gr\u{f6}\u{df}e<br><hr></body></html>",
        );
        assert_eq!(
            page,
            "<html><head><style type=\"text/css\">.t{background-color:#249;color:#fff}.r{border-bottom:1px solid #ccd}</style></head><body>\
             <div class=\"t\"><img alt=\"\" src=\"/u/menu.png\"/> Brew-Server</div>\
             <div class=\"r\"><b class=\"k\">1</b> <a accesskey=\"1\" href=\"/u/stations\">Funkger&#228;te</a> <span class=\"n\">3</span></div>\
             <table cellspacing=\"0\" width=\"100%\"><tr><td align=\"right\" style=\"color:#667\">a &amp; b</td></tr></table>\
             Gr&#246;&#223;e<br/><hr/></body></html>"
        );
    }

    #[test]
    fn page_built_for_a_radio_has_nothing_a_radio_cannot_take() {
        // Scripts, forms, event handlers and addresses of its own stay out; what is open is closed
        let page = styled(
            "<body onload=\"x()\"><script>alert(1)</script><form action=/x><input name=q>Search</form>\
             <div class=\"r\" onclick=\"x()\" id=\"one\"><b>bold <i>both</div> after</i></b>\
             <a href=\"one\">one <a href=\"two\">two</a> end</a> <a>none</a> <a href=\"http://[x\">bad</a>\
             <img alt=\"no source\"><img src=\"p.png\" width=\"16\" onerror=\"x()\"><span style=\"a:&quot;b&quot;\">q</span> 1 < 2\
             <p>open",
        );
        assert_eq!(
            page,
            "<html><body>Search<div class=\"r\"><b>bold <i>both</i></b></div> after\
             <a href=\"/u/one\">one </a><a href=\"/u/two\">two</a> end none bad\
             <img width=\"16\" alt=\"\" src=\"/u/p.png\"/><span style=\"a:&quot;b&quot;\">q</span> 1 &lt; 2<p>open</p></body></html>"
        );
        // A style sheet cannot end the page, and is plain ASCII
        let page = styled("<style>.a{color:red}</style><style>b{}\u{e4}&lt;</body><p>x</style>text");
        assert_eq!(page, "<html><head><style type=\"text/css\">.a{color:red}b{}lt;/body>p>x</style></head><body>text</body></html>");
    }

    #[test]
    fn page_built_for_a_radio_has_the_size_its_server_counts() {
        // The Brew server counts the style sheet, the content as it is here and 11 octets for each address
        let (style, content) = (".t{color:#fff}", "<div class=\"t\">Men&#252;</div><a accesskey=\"1\" href=\"ADDRESS\">Eins</a><br/><img alt=\"\" src=\"ADDRESS\"/>");
        let html = format!("<html><head><style>{style}</style></head><body>{}</body></html>", content.replace("ADDRESS", "/brew/wap/stations/12"));
        let page = Styled::parse(&html, &base()).markup(|_, _| Some("/u/12345678".to_string()));
        assert_eq!(page.len(), style.len() + content.replace("ADDRESS", "/u/12345678").len() + STYLED_FRAME_OCTETS);
        // What a link cannot have is left out, with nothing else gone
        let page = Styled::parse(&html, &base()).markup(|_, is_picture| is_picture.then(|| "/u/1".to_string()));
        assert!(page.ends_with("<body><div class=\"t\">Men&#252;</div>Eins<br/><img alt=\"\" src=\"/u/1\"/></body></html>"), "{page}");
    }

    #[test]
    fn markup_is_ascii() {
        let escaped = escape("Größe <5> & „gut“ – 3 € … Čačak 😀\u{200b}");
        assert_eq!(escaped, "Gr&#246;&#223;e &lt;5&gt; &amp; &quot;gut&quot; - 3 EUR ... &#268;a&#269;ak ");
        assert_eq!(decode_text("Größe".as_bytes()), "Größe");
        assert_eq!(decode_text(b"Gr\xf6\xdfe \x80"), "Größe €");
        assert_eq!(decode_text(&"Größe".as_bytes()[..3]), "Gr");
    }

    #[test]
    fn pages_are_complete_and_within_the_limit() {
        let words: Vec<String> = (0..300).map(|i| format!("wört{i}")).collect();
        let html: String = words
            .chunks(7)
            .map(|chunk| format!("<p>{} <a href=\"/{}\">{}</a></p>", chunk[1..].join(" "), chunk[0], chunk[0]))
            .collect();
        let document = Document::parse(&html, &base());
        let pages = document.paginate(200, |url, _| Some(url.path().to_string()));
        assert!(pages.len() > 10);
        for page in &pages {
            assert!(page.len() <= 200 && !page.is_empty() && page.is_ascii());
            assert_eq!(page.matches("<a ").count(), page.matches("</a>").count());
            assert!(!page.starts_with("<br/>") && !page.ends_with("<br/>"));
        }
        for word in &words {
            let word = escape(word);
            let holds = |page: &&String| page.split(|c: char| c == ' ' || c == '<' || c == '>').any(|w| w == word);
            assert_eq!(pages.iter().filter(holds).count(), 1, "{word}");
        }
        // A word that fills more than one page
        let long = Document::from_plain_text(&"ö".repeat(200));
        assert_eq!(long.paginate(200, |_, _| None).concat(), "&#246;".repeat(200).replace(' ', ""));
    }
}
