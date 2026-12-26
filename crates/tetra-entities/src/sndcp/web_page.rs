//! Turns a web page (HTML, XHTML or WML) into what the browser of a radio can show: its text, its links,
//! its forms and small pictures, cut into pages of a few hundred octets. No I/O, [`super::web_gateway`]
//! loads the pages.

use reqwest::Url;

use super::wap_ip::Markup;

/// Elements whose content is not text to read
const SKIPPED: [&str; 11] = ["script", "style", "template", "svg", "math", "iframe", "object", "video", "audio", "canvas", "datalist"];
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
/// Of a form: the longest text of a field, of a button and of an entry of a list, and the entries of a list
const VALUE_MAX: usize = 100;
const LABEL_MAX: usize = 30;
const OPTIONS_MAX: usize = 30;
/// A field of WML that no task of its page has taken yet
const NO_FORM: usize = usize::MAX;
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
    /// A field of the form `form` of [`Document::forms`], to fill in
    Field {
        form: usize,
        field: Field,
    },
    /// The button that sends the form, with the name and the value it sends itself
    Submit {
        form: usize,
        label: String,
        pair: Option<(String, String)>,
    },
    Break,
}

/// Where the fields of a form go
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub action: Url,
    pub is_post: bool,
    /// Names and values that are sent along as they are
    pub hidden: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    Text {
        name: String,
        value: String,
        max: Option<u32>,
        is_password: bool,
    },
    /// A list to choose from: value and text of each entry
    Select {
        name: String,
        options: Vec<(String, String)>,
        chosen: Option<usize>,
        is_multiple: bool,
    },
    /// A check box, or one of the radio buttons of the same name
    Check {
        name: String,
        value: String,
        is_checked: bool,
        is_radio: bool,
    },
}

impl Field {
    fn name(&self) -> &str {
        match self {
            Field::Text { name, .. } | Field::Select { name, .. } | Field::Check { name, .. } => name,
        }
    }

    fn rename(&mut self, to: &str) {
        match self {
            Field::Text { name, .. } | Field::Select { name, .. } | Field::Check { name, .. } => *name = to.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    pub pieces: Vec<Piece>,
    /// The forms that the fields and buttons among the pieces belong to
    pub forms: Vec<Form>,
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
    /// WML: the link sends this form
    submit: Option<usize>,
}

/// WML: a `go` element, which leads to a page and may send fields to it
struct Task {
    href: String,
    is_post: bool,
    /// Names and values of its `postfield` elements
    fields: Vec<(String, String)>,
    /// Names and values of its `setvar` elements: the variables it sets before it leads on
    vars: Vec<(String, String)>,
}

struct Builder<'a> {
    base: &'a Url,
    pieces: Vec<Piece>,
    link: Option<OpenLink>,
    forms: Vec<Form>,
    /// XHTML: the form that is open, and whether it has a button yet
    form: Option<usize>,
    has_submit: bool,
    /// WML: the cards of the deck that lead on by themselves, see [`relay_cards`], and how many cards
    /// have begun
    relays: Vec<(String, String)>,
    cards: usize,
    is_wml: bool,
    /// WML: the task that is open, and the label of the `do` element around it
    task: Option<Task>,
    do_label: Option<String>,
    /// WML: form, name of the field in the request, variable that holds its value
    bindings: Vec<(usize, String, String)>,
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
            submit: None,
        });
    }

    /// XHTML: the end of the form that is open. One without a button gets one.
    fn end_form(&mut self) {
        if let Some(form) = self.form.take()
            && !self.has_submit
        {
            self.pieces.push(Piece::Submit {
                form,
                label: "OK".to_string(),
                pair: None,
            });
        }
    }

    /// WML: the end of the task that is open. With fields to send, or with a variable in its address,
    /// it is a form (WAP-191-WML clause 9.5.1), else a link.
    fn end_task(&mut self) {
        let Some(mut task) = self.task.take() else { return };
        let label = self.do_label.clone();
        if !task.is_post && task.fields.is_empty() {
            task.href = self.onward(&task.href, &task.vars);
        }
        let is_form = task.is_post || !task.fields.is_empty() || has_variable(&task.href);
        if !is_form {
            let target = self.resolve(&without_variables(&task.href));
            match (&mut self.link, target, label) {
                (Some(link), target, _) => link.target = link.target.take().or(target),
                (None, Some(target), Some(label)) => {
                    self.text(" ");
                    self.pieces.push(Piece::Link { text: label, target });
                    self.text(" ");
                }
                _ => {}
            }
            return;
        }
        let (path, query) = task.href.split_once('?').unwrap_or((&task.href, ""));
        let Some(mut action) = self.resolve(&without_variables(path)) else { return };
        action.set_query(None);
        // What the address has behind its question mark is sent like the fields
        let query = query.split('&').filter(|pair| !pair.is_empty()).map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = if reference(value).is_some() { value.to_string() } else { percent_decoded(value) };
            (percent_decoded(name), value)
        });
        let form = self.forms.len();
        let mut hidden = Vec::new();
        for (name, value) in query.chain(task.fields) {
            match reference(&value) {
                Some(variable) => self.bindings.push((form, name, variable.to_string())),
                None => hidden.push((name, without_variables(&value))),
            }
        }
        self.forms.push(Form {
            action,
            is_post: task.is_post,
            hidden,
        });
        match &mut self.link {
            Some(link) => link.submit = Some(form),
            None => {
                self.text(" ");
                self.pieces.push(Piece::Submit {
                    form,
                    label: label.unwrap_or_else(|| "OK".to_string()),
                    pair: None,
                });
                self.text(" ");
            }
        }
    }

    /// WML: gives every field to the first task that sends its variable, under the name the task
    /// sends it as. A field that no task sends is left out.
    fn bind(&mut self) {
        for (form, name, variable) in std::mem::take(&mut self.bindings) {
            let free = self.pieces.iter_mut().find_map(|piece| match piece {
                Piece::Field { form: of, field } if *of == NO_FORM && field.name() == variable => Some((of, field)),
                _ => None,
            });
            match free {
                Some((of, field)) => {
                    *of = form;
                    field.rename(&name);
                }
                // Set somewhere else, or not at all
                None => self.forms[form].hidden.push((name, String::new())),
            }
        }
        self.pieces.retain(|piece| !matches!(piece, Piece::Field { form, .. } if *form == NO_FORM));
    }

    /// The form a field of the page belongs to: the open one of XHTML, in WML the task that sends it
    fn form_of_field(&self) -> Option<usize> {
        if self.is_wml { Some(NO_FORM) } else { self.form }
    }

    fn field(&mut self, field: Field) {
        if let Some(form) = self.form_of_field().filter(|_| self.link.is_none() && !field.name().is_empty()) {
            self.pieces.push(Piece::Field { form, field });
        }
    }

    /// WML: the address a task with the address `href` ends at. One that leads to a card of its own
    /// deck which leads on by itself ends where that card leads, with the variables in that address
    /// that the task sets: the task takes the address, then sets its variables, then the card is
    /// entered and its own task runs (WAP-191-WML clause 12.5.1). Every other address is left as it is.
    fn onward(&self, href: &str, vars: &[(String, String)]) -> String {
        let relay = href.trim().strip_prefix('#').and_then(|id| self.relays.iter().find(|(card, _)| card == id));
        relay.map_or_else(|| href.to_string(), |(_, onward)| substituted(onward, vars))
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
        self.end_task();
        let Some(link) = self.link.take() else { return };
        let text = if link.text.trim().is_empty() { &link.alt } else { &link.text };
        let trimmed = text.trim();
        if let Some(form) = link.submit {
            let label = if trimmed.is_empty() { "OK".to_string() } else { shorten(trimmed, LABEL_MAX) };
            self.text(" ");
            self.pieces.push(Piece::Submit { form, label, pair: None });
            self.text(" ");
            return;
        }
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

/// The variable that `value` is nothing but a reference to: `$name`, `$(name)` or `$(name:escape)`
/// (WAP-191-WML clause 10.3.1)
fn reference(value: &str) -> Option<&str> {
    let (name, after) = variable(value.trim().strip_prefix('$')?)?;
    after.is_empty().then_some(name)
}

/// The name of the variable at the start of `text`, which follows a dollar sign, and what follows it
pub(super) fn variable(text: &str) -> Option<(&str, &str)> {
    fn name_of(text: &str) -> Option<(&str, &str)> {
        let end = text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len());
        let starts = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        starts.then(|| text.split_at(end))
    }
    match text.strip_prefix('(') {
        Some(inner) => {
            let (inner, after) = inner.split_once(')')?;
            let (name, conversion) = inner.split_once(':').unwrap_or((inner, ""));
            let (name, rest) = name_of(name)?;
            let known = ["", "e", "escape", "n", "noesc", "u", "unesc"].contains(&conversion.to_ascii_lowercase().as_str());
            (rest.is_empty() && known).then_some((name, after))
        }
        None => name_of(text),
    }
}

/// Whether `text` of WML refers to a variable: a dollar sign that is not written twice
fn has_variable(text: &str) -> bool {
    text.replace("$$", "").contains('$')
}

/// An address of WML with the variables that `vars` sets replaced by their values. A reference to
/// any other variable stays, and so does one whose value refers to a variable itself. The value is
/// escaped unless the reference says `noesc` or `unesc`, as in every address (WAP-191-WML clause
/// 10.3.1, table 3). The result is WML again: a dollar sign of a value is written twice.
fn substituted(href: &str, vars: &[(String, String)]) -> String {
    let mut out = String::with_capacity(href.len());
    let mut rest = href;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let from = &rest[at..];
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push_str("$$");
            rest = after;
            continue;
        }
        let Some((name, after)) = variable(rest) else {
            out.push('$');
            continue;
        };
        let reference = &from[..from.len() - after.len()];
        rest = after;
        // The last element that sets a variable is the one that counts
        let value = vars.iter().rev().find(|(set, _)| set == name).map(|(_, value)| value).filter(|value| !has_variable(value));
        let Some(value) = value else {
            out.push_str(reference);
            continue;
        };
        let value = value.replace("$$", "$");
        let conversion = reference.split_once(':').map_or("", |(_, conversion)| conversion.trim_end_matches(')'));
        let value = match conversion.to_ascii_lowercase().as_str() {
            "n" | "noesc" => value,
            "u" | "unesc" => unescaped(&value),
            _ => escaped(&value),
        };
        out.push_str(&value.replace('$', "$$"));
    }
    out + rest
}

/// `text` with every octet escaped that is not among the unreserved characters of an address
/// (RFC 2396 clause 2.3), which is the `escape` conversion of WML
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for octet in text.bytes() {
        if octet.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&octet) {
            out.push(octet as char);
        } else {
            out.push_str(&format!("%{octet:02X}"));
        }
    }
    out
}

/// `text` with its escaped octets as they are, which is the `unesc` conversion of WML
fn unescaped(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3).and_then(|hex| std::str::from_utf8(hex).ok()).and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(octet)) => {
                out.push(octet);
                at += 2;
            }
            (octet, _) => out.push(octet),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// WML: the cards of a deck that lead on by themselves, each with its name and the address it leads
/// to. A browser that enters such a card runs the `go` of its `onenterforward` event at once, or
/// starts its timer and runs the `go` of its `ontimer` event when that has run out (WAP-191-WML
/// clauses 9.10, 11.5.1 and 11.7, clause 12.5.1 steps 8 and 9). A task that sends something is not
/// taken, and a timer whose value is not a positive number does not run.
fn relay_cards(wml: &str) -> Vec<(String, String)> {
    struct Card {
        id: String,
        on_enter: Option<String>,
        on_timer: Option<String>,
        has_timer: bool,
    }
    fn close(card: Option<Card>, out: &mut Vec<(String, String)>) {
        let Some(card) = card else { return };
        let onward = card.on_enter.or(card.on_timer.filter(|_| card.has_timer));
        if let Some(onward) = onward.filter(|_| !card.id.is_empty()) {
            out.push((card.id, onward));
        }
    }
    let mut out = Vec::new();
    let mut card: Option<Card> = None;
    // The event of the `onevent` element that is open
    let mut event = String::new();
    let mut rest = wml;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        if let Some(cdata) = rest.strip_prefix("<![CDATA[") {
            rest = cdata.find("]]>").map_or("", |end| &cdata[end + 3..]);
            continue;
        }
        if !rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/') {
            rest = &rest[1..];
            continue;
        }
        let (tag, after) = Tag::read(rest);
        rest = after;
        match (tag.name.as_str(), tag.closing) {
            ("card", is_end) => {
                close(card.take(), &mut out);
                event.clear();
                if !is_end {
                    card = Some(Card {
                        id: tag.attribute("id").unwrap_or_default(),
                        on_enter: tag.attribute("onenterforward"),
                        on_timer: tag.attribute("ontimer"),
                        has_timer: false,
                    });
                }
            }
            ("onevent", is_end) => {
                event = match is_end || tag.empty {
                    true => String::new(),
                    false => tag.attribute("type").unwrap_or_default().trim().to_ascii_lowercase(),
                };
            }
            ("timer", false) => {
                if let Some(card) = &mut card {
                    card.has_timer = tag.attribute("value").and_then(|value| value.trim().parse::<u32>().ok()).is_some_and(|value| value > 0);
                }
            }
            ("go", false) if !event.is_empty() => {
                let sends = tag.attribute("method").is_some_and(|method| method.eq_ignore_ascii_case("post"))
                    || !(tag.empty || rest.trim_start().get(..4).is_some_and(|next| next.eq_ignore_ascii_case("</go")));
                if let (Some(card), Some(href), false) = (&mut card, tag.attribute("href"), sends) {
                    match event.as_str() {
                        "onenterforward" => _ = card.on_enter.get_or_insert(href),
                        "ontimer" => _ = card.on_timer.get_or_insert(href),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    close(card, &mut out);
    out
}

/// Text of WML as it reads with no variable set: the references are gone, `$$` is a dollar sign
/// (WAP-191-WML clauses 10.3.1 and 10.3.3)
fn without_variables(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
        } else if let Some((_, after)) = variable(rest) {
            rest = after;
        }
    }
    out + rest
}

/// A name or a value out of the query of an address
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3).and_then(|hex| std::str::from_utf8(hex).ok()).and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(octet)) => {
                out.push(octet);
                at += 2;
            }
            (b'+', _) => out.push(b' '),
            (octet, _) => out.push(octet),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The text of a piece of markup, without its tags
fn text_of(markup: &str) -> String {
    let mut out = String::new();
    let mut rest = markup;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = rest[at..].find('>').map_or("", |end| &rest[at + end + 1..]);
        out.push(' ');
    }
    out.push_str(rest);
    decode_entities(&out).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The entries of a `select` element: value, text, whether it is chosen, and for WML the address its
/// choice leads to
fn options(inner: &str) -> Vec<(String, String, bool, Option<String>)> {
    let mut out = Vec::new();
    let mut rest = inner;
    while let Some(at) = rest.find('<') {
        let (tag, after) = Tag::read(&rest[at..]);
        rest = after;
        if tag.name != "option" || tag.closing {
            continue;
        }
        let text = text_of(&rest[..rest.find('<').unwrap_or(rest.len())]);
        let value = tag.attribute("value").unwrap_or_else(|| text.clone());
        out.push((value, shorten(&text, LABEL_MAX), tag.attribute("selected").is_some(), tag.attribute("onpick")));
        if out.len() == OPTIONS_MAX {
            break;
        }
    }
    out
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
        // In WML a dollar sign in the text starts a variable
        let is_wml = html.as_bytes().windows(4).any(|tag| tag.eq_ignore_ascii_case(b"<wml"));
        let mut b = Builder {
            base,
            pieces: Vec::new(),
            link: None,
            forms: Vec::new(),
            form: None,
            has_submit: false,
            relays: if is_wml { relay_cards(html) } else { Vec::new() },
            cards: 0,
            is_wml,
            task: None,
            do_label: None,
            bindings: Vec::new(),
        };
        let words = |text: &str| if is_wml { without_variables(&decode_entities(text)) } else { decode_entities(text) };
        let (mut main_start, mut main_end) = (None, None);
        let mut rest = html;
        while !rest.is_empty() {
            let Some(at) = rest.find('<') else {
                b.text(&words(rest));
                break;
            };
            b.text(&words(&rest[..at]));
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
                    "go" => b.end_task(),
                    "do" => {
                        b.end_task();
                        b.do_label = None;
                    }
                    "form" => {
                        b.end_form();
                        b.line_break();
                    }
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
                "a" => match tag.attribute("href").map(|href| b.onward(&href, &[])) {
                    // WML: a link that sends what the fields hold
                    Some(href) if is_wml && has_variable(&href) => {
                        b.open_link(None);
                        b.task = Some(Task {
                            href,
                            is_post: false,
                            fields: Vec::new(),
                            vars: Vec::new(),
                        });
                        b.end_task();
                    }
                    href => b.open_link(href.as_deref()),
                },
                "anchor" => b.open_link(None),
                // WML: what its key does, named by its label
                "do" => {
                    let label = tag.attribute("label").or_else(|| tag.attribute("type")).unwrap_or_default();
                    let label = label.trim();
                    b.do_label = Some(if label.is_empty() { "OK".to_string() } else { shorten(label, LABEL_MAX) });
                }
                // WML: where the <anchor> or the <do> it is in leads to
                "go" => {
                    b.end_task();
                    b.task = Some(Task {
                        href: tag.attribute("href").unwrap_or_default(),
                        is_post: tag.attribute("method").is_some_and(|method| method.eq_ignore_ascii_case("post")),
                        fields: Vec::new(),
                        vars: Vec::new(),
                    });
                    if tag.empty {
                        b.end_task();
                    }
                }
                // WML: a variable that the task sets before it leads on (WAP-191-WML clause 10.3.4)
                "setvar" => {
                    if let (Some(task), Some(name)) = (&mut b.task, tag.attribute("name")) {
                        task.vars.push((name, tag.attribute("value").unwrap_or_default()));
                    }
                }
                // WML: the task of an event is run by the browser, it is nothing to press (WAP-191-WML
                // clause 9.10)
                "onevent" if is_wml && !tag.empty => rest = skip_element(rest, name),
                // WML: a card that only leads on to where a variable says is one that no browser rests
                // on. The first card is the one a browser opens the deck with.
                "card" if is_wml => {
                    b.line_break();
                    b.cards += 1;
                    let id = tag.attribute("id").unwrap_or_default();
                    if b.cards > 1 && !tag.empty && b.relays.iter().any(|(card, onward)| *card == id && has_variable(onward)) {
                        rest = skip_element(rest, name);
                    }
                }
                "postfield" => {
                    if let (Some(task), Some(name)) = (&mut b.task, tag.attribute("name")) {
                        task.fields.push((name, tag.attribute("value").unwrap_or_default()));
                    }
                }
                "form" if !is_wml => {
                    b.end_form();
                    b.line_break();
                    let action = tag.attribute("action").unwrap_or_default();
                    let action = if action.trim().is_empty() { b.resolve(base.as_str()) } else { b.resolve(&action) };
                    if let Some(action) = action {
                        b.form = Some(b.forms.len());
                        b.has_submit = false;
                        b.forms.push(Form {
                            action,
                            is_post: tag.attribute("method").is_some_and(|method| method.eq_ignore_ascii_case("post")),
                            hidden: Vec::new(),
                        });
                    }
                }
                "input" => {
                    let name = tag.attribute("name").unwrap_or_default();
                    let value = tag.attribute("value").map(|value| if is_wml { without_variables(&value) } else { value });
                    let kind = tag.attribute("type").unwrap_or_default().to_ascii_lowercase();
                    match (kind.as_str(), b.form.filter(|_| !is_wml)) {
                        ("hidden", Some(form)) => b.forms[form].hidden.push((name, value.unwrap_or_default())),
                        ("submit" | "image", Some(form)) => {
                            let label = value.clone().or_else(|| tag.attribute("alt")).unwrap_or_default();
                            let label = if label.trim().is_empty() { "OK".to_string() } else { shorten(label.trim(), LABEL_MAX) };
                            let pair = value.filter(|_| !name.is_empty() && kind == "submit").map(|value| (name, value));
                            b.pieces.push(Piece::Submit { form, label, pair });
                            b.has_submit = true;
                        }
                        ("hidden" | "submit" | "image" | "reset" | "button" | "file", _) => {}
                        ("checkbox" | "radio", _) => b.field(Field::Check {
                            name,
                            value: value.unwrap_or_else(|| "on".to_string()),
                            is_checked: tag.attribute("checked").is_some(),
                            is_radio: kind == "radio",
                        }),
                        _ => b.field(Field::Text {
                            name,
                            value: shorten(&value.unwrap_or_default(), VALUE_MAX),
                            max: tag.attribute("maxlength").and_then(|max| max.trim().parse().ok()),
                            is_password: kind == "password",
                        }),
                    }
                }
                "textarea" if !tag.empty => {
                    let end = rest.to_ascii_lowercase().find("</textarea").unwrap_or(rest.len());
                    b.field(Field::Text {
                        name: tag.attribute("name").unwrap_or_default(),
                        value: shorten(&decode_entities(&rest[..end]).split_whitespace().collect::<Vec<_>>().join(" "), VALUE_MAX),
                        max: tag.attribute("maxlength").and_then(|max| max.trim().parse().ok()),
                        is_password: false,
                    });
                    rest = skip_element(rest, name);
                }
                "button" if !tag.empty => {
                    let end = rest.to_ascii_lowercase().find("</button").unwrap_or(rest.len());
                    let label = text_of(&rest[..end]);
                    let is_submit = tag.attribute("type").is_none_or(|kind| kind.eq_ignore_ascii_case("submit"));
                    if let Some(form) = b.form.filter(|_| is_submit && !is_wml) {
                        let pair = tag.attribute("name").filter(|name| !name.is_empty()).zip(tag.attribute("value"));
                        let label = if label.is_empty() { "OK".to_string() } else { shorten(&label, LABEL_MAX) };
                        b.pieces.push(Piece::Submit { form, label, pair });
                        b.has_submit = true;
                    }
                    rest = skip_element(rest, name);
                }
                "select" if !tag.empty => {
                    let end = rest.to_ascii_lowercase().find("</select").unwrap_or(rest.len());
                    let entries = options(&rest[..end]);
                    rest = skip_element(rest, name);
                    // WML: an entry whose choice leads to a page is a link
                    for (_, text, _, onpick) in &entries {
                        if let Some(target) = onpick.as_ref().filter(|_| is_wml).and_then(|onpick| b.resolve(onpick)) {
                            b.line_break();
                            b.pieces.push(Piece::Link { text: text.clone(), target });
                            b.line_break();
                        }
                    }
                    let chosen = if is_wml {
                        let by_value = tag.attribute("value").and_then(|value| entries.iter().position(|entry| entry.0 == value));
                        let by_index = tag.attribute("ivalue").and_then(|index| index.trim().parse::<usize>().ok()).and_then(|index| index.checked_sub(1));
                        by_value.or(by_index.filter(|index| *index < entries.len()))
                    } else {
                        entries.iter().position(|entry| entry.2)
                    };
                    if !entries.is_empty() {
                        b.field(Field::Select {
                            name: tag.attribute("name").unwrap_or_default(),
                            options: entries.into_iter().map(|(value, text, ..)| (value, text)).collect(),
                            chosen,
                            is_multiple: tag.attribute("multiple").is_some_and(|multiple| !multiple.eq_ignore_ascii_case("false")),
                        });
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
        b.end_form();
        b.bind();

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
            forms: b.forms,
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
            forms: Vec::new(),
            styled: None,
            markup: None,
        }
    }

    /// The document in parts of at most `max` octets of markup. `path_of` gives the path under which
    /// the radio gets the target of a link or a picture (`true`), or `None` where it is not offered.
    pub fn paginate(&self, max: usize, path_of: impl FnMut(&Url, bool) -> Option<String>) -> Vec<String> {
        self.paginate_as(max, false, path_of)
    }

    /// As [`Document::paginate`]. `is_wml`: for a deck of WML, where a dollar sign has to be written
    /// twice (WAP-191-WML clause 10.3.3) and a form is made of `input`, `select` and a task that sends
    /// their variables (clauses 9.5.1 and 11.6).
    pub fn paginate_as(&self, max: usize, is_wml: bool, mut path_of: impl FnMut(&Url, bool) -> Option<String>) -> Vec<String> {
        const BR: &str = "<br/>";
        let escape = |text: &str| if is_wml { escape(text).replace('$', "$$") } else { escape(text) };
        let quoted = |text: &str| escape(text).replace('"', "&quot;");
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
        // A form stays in one part, from its first field to its last button. One that reaches into
        // another one, or has no button, is left out.
        let mut spans: Vec<Option<(usize, usize, bool)>> = vec![None; self.forms.len()];
        for (at, piece) in self.pieces.iter().enumerate() {
            let (form, is_button) = match piece {
                Piece::Field { form, .. } => (*form, false),
                Piece::Submit { form, .. } => (*form, true),
                _ => continue,
            };
            if let Some(span) = spans.get_mut(form) {
                *span = Some(span.map_or((at, at, is_button), |(first, _, has_button)| (first, at, has_button || is_button)));
            }
        }
        let mut starts: Vec<(usize, usize, usize)> = spans.iter().enumerate().filter_map(|(form, span)| span.filter(|span| span.2).map(|(first, last, _)| (first, last, form))).collect();
        starts.sort();
        let mut taken = 0;
        starts.retain(|&(first, last, _)| {
            let is_free = first >= taken;
            if is_free {
                taken = last + 1;
            }
            is_free
        });
        let mut at = 0;
        while at < self.pieces.len() {
            if let Some(&(first, last, form)) = starts.iter().find(|span| span.0 == at) {
                let markup = path_of(&self.forms[form].action, false).map(|path| {
                    let content: String = (first..=last).map(|at| self.inline(at, form, is_wml, &path, &mut path_of, &escape, &quoted)).collect();
                    if is_wml {
                        return content;
                    }
                    let method = if self.forms[form].is_post { "post" } else { "get" };
                    let hidden: String = self.forms[form].hidden.iter().map(|(name, value)| format!("<input type=\"hidden\" name=\"{}\" value=\"{}\"/>", quoted(name), quoted(value))).collect();
                    format!("<form action=\"{path}\" method=\"{method}\">{hidden}{content}</form>")
                });
                if let Some(markup) = markup.filter(|markup| markup.len() <= max) {
                    add(&markup);
                    at = last + 1;
                    continue;
                }
                // Too large for one part, or it leads where the radio must not go: its text remains
                starts.retain(|span| span.0 != at);
            }
            match &self.pieces[at] {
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
                Piece::Field { .. } | Piece::Submit { .. } => {}
            }
            at += 1;
        }
        pages.truncate(MAX_PAGES);
        // What is left out may leave a line break at the end
        for page in &mut pages {
            while page.ends_with(BR) || page.ends_with(' ') {
                page.truncate(page.trim_end().trim_end_matches(BR).len());
            }
        }
        pages
    }

    /// The piece `at` as markup inside the form `form`, which is sent to `path`
    #[allow(clippy::too_many_arguments)]
    fn inline(
        &self,
        at: usize,
        form: usize,
        is_wml: bool,
        path: &str,
        path_of: &mut impl FnMut(&Url, bool) -> Option<String>,
        escape: &impl Fn(&str) -> String,
        quoted: &impl Fn(&str) -> String,
    ) -> String {
        // WML: the variable that holds what the field `at` is set to. Radio buttons of one name are one list.
        let variable = |at: usize| {
            let first = match &self.pieces[at] {
                Piece::Field { form: of, field: Field::Check { name, is_radio: true, .. } } => self.pieces.iter().position(
                    |piece| matches!(piece, Piece::Field { form: other, field: Field::Check { name: n, is_radio: true, .. } } if other == of && n == name),
                ),
                _ => None,
            };
            format!("f{}", first.unwrap_or(at))
        };
        match &self.pieces[at] {
            Piece::Break => "<br/>".to_string(),
            Piece::Text(text) => escape(text),
            Piece::Link { text, target } => match path_of(target, false) {
                Some(path) => format!("<a href=\"{path}\">{}</a>", escape(text)),
                None => escape(text),
            },
            Piece::Image { alt, source } => path_of(source, true).map_or_else(String::new, |path| format!("<img src=\"{path}\" alt=\"{}\"/>", escape(&shorten(alt, LINK_TEXT_MAX)))),
            Piece::Field { form: of, .. } | Piece::Submit { form: of, .. } if *of != form => String::new(),
            Piece::Field { field: Field::Text { name, value, max, is_password }, .. } => {
                let name = if is_wml { variable(at) } else { quoted(name) };
                let kind = match (is_password, is_wml) {
                    (true, _) => " type=\"password\"",
                    (false, true) => "",
                    (false, false) => " type=\"text\"",
                };
                let value = if value.is_empty() && is_wml { String::new() } else { format!(" value=\"{}\"", quoted(value)) };
                let max = max.map_or_else(String::new, |max| format!(" maxlength=\"{max}\""));
                format!("<input{kind} name=\"{name}\"{value}{max}/>")
            }
            Piece::Field { field: Field::Select { name, options, chosen, is_multiple }, .. } => {
                let entry = |(index, (value, text)): (usize, &(String, String))| {
                    let selected = if !is_wml && *chosen == Some(index) { " selected=\"selected\"" } else { "" };
                    format!("<option value=\"{}\"{selected}>{}</option>", quoted(value), escape(text))
                };
                let entries: String = options.iter().enumerate().map(entry).collect();
                let start = match (is_wml, chosen.and_then(|chosen| options.get(chosen))) {
                    (true, Some((value, _))) => format!("<select name=\"{}\" value=\"{}\"", variable(at), quoted(value)),
                    (true, None) => format!("<select name=\"{}\"", variable(at)),
                    (false, _) => format!("<select name=\"{}\"", quoted(name)),
                };
                let multiple = match (is_multiple, is_wml) {
                    (false, _) => "",
                    (true, true) => " multiple=\"true\"",
                    (true, false) => " multiple=\"multiple\"",
                };
                format!("{start}{multiple}>{entries}</select>")
            }
            Piece::Field { field: Field::Check { name, value, is_checked, is_radio }, .. } if !is_wml => {
                let kind = if *is_radio { "radio" } else { "checkbox" };
                let checked = if *is_checked { " checked=\"checked\"" } else { "" };
                format!("<input type=\"{kind}\" name=\"{}\" value=\"{}\"{checked}/>", quoted(name), quoted(value))
            }
            // WML has lists only: a check box is a list with one entry, radio buttons are one list
            Piece::Field { field: Field::Check { value, is_checked, is_radio: false, .. }, .. } => {
                let set = if *is_checked { format!(" value=\"{}\"", quoted(value)) } else { String::new() };
                format!("<select name=\"{}\" multiple=\"true\"{set}><option value=\"{}\">{}</option></select>", variable(at), quoted(value), escape(value))
            }
            Piece::Field { field: Field::Check { name, .. }, .. } => {
                if variable(at) != format!("f{at}") {
                    return String::new();
                }
                let buttons = self.pieces.iter().filter_map(|piece| match piece {
                    Piece::Field { form: of, field: Field::Check { name: n, value, is_checked, is_radio: true } } if *of == form && n == name => Some((value, *is_checked)),
                    _ => None,
                });
                let set = buttons.clone().find(|button| button.1).map_or_else(String::new, |(value, _)| format!(" value=\"{}\"", quoted(value)));
                let entries: String = buttons.map(|(value, _)| format!("<option value=\"{}\">{}</option>", quoted(value), escape(value))).collect();
                format!("<select name=\"f{at}\"{set}>{entries}</select>")
            }
            Piece::Submit { label, pair, .. } if !is_wml => match pair {
                // The button shows its value. One that sends another value than it shows sends it hidden.
                Some((name, value)) if value == label => format!("<input type=\"submit\" name=\"{}\" value=\"{}\"/>", quoted(name), quoted(label)),
                Some((name, value)) => format!("<input type=\"hidden\" name=\"{}\" value=\"{}\"/><input type=\"submit\" value=\"{}\"/>", quoted(name), quoted(value), quoted(label)),
                None => format!("<input type=\"submit\" value=\"{}\"/>", quoted(label)),
            },
            Piece::Submit { label, pair, .. } => {
                // The task sends what the form has: its fixed values, what its fields are set to, and the button
                let fixed = self.forms[form].hidden.iter().chain(pair).map(|(name, value)| format!("<postfield name=\"{}\" value=\"{}\"/>", quoted(name), quoted(value)));
                let mut seen = Vec::new();
                let fields = self.pieces.iter().enumerate().filter_map(|(at, piece)| match piece {
                    Piece::Field { form: of, field } if *of == form => {
                        let variable = variable(at);
                        (!seen.contains(&variable)).then(|| {
                            seen.push(variable.clone());
                            format!("<postfield name=\"{}\" value=\"$({variable}:noesc)\"/>", quoted(field.name()))
                        })
                    }
                    _ => None,
                });
                let sent: String = fixed.chain(fields).collect();
                let method = if self.forms[form].is_post { " method=\"post\"" } else { "" };
                format!("<anchor>{}<go href=\"{path}\"{method}>{sent}</go></anchor>", escape(label))
            }
        }
    }
}

impl Piece {
    fn text(&self) -> &str {
        match self {
            Piece::Text(text) | Piece::Link { text, .. } => text,
            Piece::Image { .. } | Piece::Field { .. } | Piece::Submit { .. } | Piece::Break => "",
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

    /// The document as one line, links as `[text](address)`, fields as `<form:name=value>` and the
    /// buttons as `<form!label>`
    fn flat(html: &str) -> String {
        let pieces = Document::parse(html, &base()).pieces;
        pieces
            .iter()
            .map(|piece| match piece {
                Piece::Text(text) => text.clone(),
                Piece::Link { text, target } => format!("[{text}]({target})"),
                Piece::Image { alt, source } => format!("{{{alt}}}({source})"),
                Piece::Field { form, field: Field::Text { name, value, .. } } => format!("<{form}:{name}={value}>"),
                Piece::Field { form, field: Field::Select { name, options, chosen, .. } } => {
                    let entries: Vec<String> = options.iter().map(|(value, text)| format!("{value}/{text}")).collect();
                    format!("<{form}:{name}={}{}>", entries.join(","), chosen.map_or_else(String::new, |chosen| format!("@{chosen}")))
                }
                Piece::Field { form, field: Field::Check { name, value, is_checked, .. } } => format!("<{form}:{name}?{value}{}>", if *is_checked { "*" } else { "" }),
                Piece::Submit { form, label, .. } => format!("<{form}!{label}>"),
                Piece::Break => "|".to_string(),
            })
            .collect()
    }

    /// Every link and every form leads to `/u/` and the last part of its address
    fn parts(html: &str, max: usize, is_wml: bool) -> Vec<String> {
        Document::parse(html, &base()).paginate_as(max, is_wml, |url, _| Some(format!("/u/{}", url.path().rsplit('/').next().unwrap())))
    }

    const SEARCH: &str = "<!DOCTYPE html PUBLIC \"-//WAPFORUM//DTD XHTML Mobile 1.2//EN\" \"http://www.openmobilealliance.org/tech/DTD/xhtml-mobile12.dtd\">\
        <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>Search</title></head><body><h2>Search</h2><p>\
        <form method=\"get\" action=\"http://search.example/find\"><label for=\"q\">Words:</label><br/>\
        <input type=\"text\" id=\"q\" name=\"q\" size=\"20\" maxlength=\"100\" /><br/><br/><input type=\"submit\" value=\"Go &amp; find\" />\
        </form></p><hr /><p><small>Made by hand</small></p></body></html>";

    #[test]
    fn form_of_a_page_goes_to_the_radio() {
        let document = Document::parse(SEARCH, &base());
        assert_eq!(flat(SEARCH), "Search|Words:|<0:q=>|<0!Go & find>|Made by hand");
        let form = Form {
            action: Url::parse("http://search.example/find").unwrap(),
            is_post: false,
            hidden: Vec::new(),
        };
        assert_eq!(document.forms, [form]);
        // The field and the button stand in the form, which leads to the gateway
        let form = "<form action=\"/u/find\" method=\"get\"><input type=\"text\" name=\"q\" value=\"\" maxlength=\"100\"/><br/><input type=\"submit\" value=\"Go &amp; find\"/></form>";
        assert_eq!(parts(SEARCH, 400, false), [format!("Search<br/>Words:<br/>{form}<br/>Made by hand")]);
    }

    #[test]
    fn form_goes_to_a_browser_of_wap_1_as_a_task() {
        // The field sets a variable, the link sends it under the name of the field (WAP-191-WML clauses
        // 9.5.1 and 11.6.3)
        let task = "<input name=\"f4\" maxlength=\"100\"/><br/><anchor>Go &amp; find<go href=\"/u/find\"><postfield name=\"q\" value=\"$(f4:noesc)\"/></go></anchor>";
        let deck = parts(SEARCH, 400, true);
        assert_eq!(deck, [format!("Search<br/>Words:<br/>{task}<br/>Made by hand")]);
        assert!(super::super::wml::compile(&super::super::wml::deck(&deck[0])).is_some());
    }

    #[test]
    fn every_kind_of_field_is_kept() {
        let html = "<form action=\"/send?old=1\" method=\"POST\"><input type=hidden name=id value=\"7 &amp; 8\"><input name=who value=Anna>\
                    <input type=password name=key><input type=checkbox name=news value=yes checked> News\
                    <input type=radio name=size value=S> S <input type=radio name=size value=L checked> L\
                    <select name=town><option value=w>Wien<option selected>Graz</select><textarea name=note> Hi\nthere </textarea>\
                    <input type=file name=f><input type=reset><button name=go value=1>Send <b>it</b></button></form>after";
        assert_eq!(flat(html), "<0:who=Anna><0:key=><0:news?yes*> News<0:size?S> S <0:size?L*> L<0:town=w/Wien,Graz/Graz@1><0:note=Hi there><0!Send it>|after");
        let document = Document::parse(html, &base());
        assert_eq!(document.forms[0].action.as_str(), "https://example.org/send?old=1");
        assert!(document.forms[0].is_post);
        assert_eq!(document.forms[0].hidden, [("id".to_string(), "7 & 8".to_string())]);
        let page = &parts(html, 2000, false)[0];
        let expected = "<form action=\"/u/send\" method=\"post\"><input type=\"hidden\" name=\"id\" value=\"7 &amp; 8\"/>\
                        <input type=\"text\" name=\"who\" value=\"Anna\"/><input type=\"password\" name=\"key\" value=\"\"/>\
                        <input type=\"checkbox\" name=\"news\" value=\"yes\" checked=\"checked\"/> News\
                        <input type=\"radio\" name=\"size\" value=\"S\"/> S <input type=\"radio\" name=\"size\" value=\"L\" checked=\"checked\"/> L\
                        <select name=\"town\"><option value=\"w\">Wien</option><option value=\"Graz\" selected=\"selected\">Graz</option></select>\
                        <input type=\"text\" name=\"note\" value=\"Hi there\"/>\
                        <input type=\"hidden\" name=\"go\" value=\"1\"/><input type=\"submit\" value=\"Send it\"/></form><br/>after";
        assert_eq!(page, expected);
        // WML: a check box is a list with one entry, the radio buttons of one name are one list
        let deck = &parts(html, 2000, true)[0];
        let expected = "<input name=\"f0\" value=\"Anna\"/><input type=\"password\" name=\"f1\"/>\
                        <select name=\"f2\" multiple=\"true\" value=\"yes\"><option value=\"yes\">yes</option></select> News\
                        <select name=\"f4\" value=\"L\"><option value=\"S\">S</option><option value=\"L\">L</option></select> S  L\
                        <select name=\"f8\" value=\"Graz\"><option value=\"w\">Wien</option><option value=\"Graz\">Graz</option></select>\
                        <input name=\"f9\" value=\"Hi there\"/>\
                        <anchor>Send it<go href=\"/u/send\" method=\"post\"><postfield name=\"id\" value=\"7 &amp; 8\"/><postfield name=\"go\" value=\"1\"/>\
                        <postfield name=\"who\" value=\"$(f0:noesc)\"/><postfield name=\"key\" value=\"$(f1:noesc)\"/>\
                        <postfield name=\"news\" value=\"$(f2:noesc)\"/><postfield name=\"size\" value=\"$(f4:noesc)\"/>\
                        <postfield name=\"town\" value=\"$(f8:noesc)\"/><postfield name=\"note\" value=\"$(f9:noesc)\"/></go></anchor><br/>after";
        assert_eq!(deck, expected);
        assert!(super::super::wml::compile(&super::super::wml::deck(deck)).is_some());
    }

    #[test]
    fn forms_of_wml_are_understood() {
        // A field, and three ways to send it: a link with a task and its fields, a key, and a link
        // with the variable in its address
        let wml = "<wml><card id=\"s\" title=\"Search\"><do type=\"accept\" label=\"Find\"><go href=\"find.wml?q=$(words:escape)&amp;lang=de%20AT\"/></do>\
                   <p>Cost: 5 $$, for $(nobody) <input name=\"words\" value=\"tetra\" maxlength=\"30\"/>\
                   <select name=\"where\" value=\"b\"><option value=\"a\">Here</option><option value=\"b\">There</option></select>\
                   <anchor>Post<go method=\"post\" href=\"/post.wml\"><postfield name=\"w\" value=\"$where\"/><postfield name=\"k\" value=\"x$(words)\"/>\
                   <postfield name=\"other\" value=\"$(elsewhere)\"/></go></anchor> <a href=\"plain.wml\">Plain</a>\
                   <do type=\"prev\"><prev/></do><do type=\"options\" label=\"Home\"><go href=\"/home.wml\"/></do>\
                   <select><option onpick=\"/a.wml\">Menu A</option></select><input name=\"unused\"/></p></card></wml>";
        assert_eq!(flat(wml), "<0!Find>|Cost: 5 $, for <0:q=tetra><1:w=a/Here,b/There@1> <1!Post> [Plain](https://example.org/news/plain.wml) [Home](https://example.org/home.wml)|[Menu A](https://example.org/a.wml)");
        let document = Document::parse(wml, &base());
        let pairs = |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Vec<_>>();
        assert_eq!(document.forms.len(), 2);
        assert_eq!((document.forms[0].action.as_str(), document.forms[0].is_post), ("https://example.org/news/find.wml", false));
        assert_eq!(document.forms[0].hidden, pairs(&[("lang", "de AT")]));
        assert_eq!((document.forms[1].action.as_str(), document.forms[1].is_post), ("https://example.org/post.wml", true));
        // A value made of more than the variable is sent without it; a variable that no field sets is empty
        assert_eq!(document.forms[1].hidden, pairs(&[("k", "x"), ("other", "")]));
        // For a browser of XHTML the first form reaches from its button to its field
        let page = &parts(wml, 2000, false)[0];
        assert!(page.starts_with("<form action=\"/u/find.wml\" method=\"get\"><input type=\"hidden\" name=\"lang\" value=\"de AT\"/><input type=\"submit\" value=\"Find\"/><br/>Cost: 5 $, for <input type=\"text\" name=\"q\" value=\"tetra\" maxlength=\"30\"/></form><form action=\"/u/post.wml\" method=\"post\"><input type=\"hidden\" name=\"k\" value=\"x\"/><input type=\"hidden\" name=\"other\" value=\"\"/><select name=\"w\"><option value=\"a\">Here</option><option value=\"b\" selected=\"selected\">There</option></select> <input type=\"submit\" value=\"Post\"/></form> <a href=\"/u/plain.wml\">Plain</a>"), "{page}");
        // For a browser of WML the dollar sign is written twice again
        let deck = &parts(wml, 2000, true)[0];
        assert!(deck.starts_with("<anchor>Find<go href=\"/u/find.wml\"><postfield name=\"lang\" value=\"de AT\"/><postfield name=\"q\" value=\"$(f3:noesc)\"/></go></anchor><br/>Cost: 5 $$, for <input name=\"f3\" value=\"tetra\" maxlength=\"30\"/>"), "{deck}");
        assert!(super::super::wml::compile(&super::super::wml::deck(deck)).is_some());
    }

    #[test]
    fn form_that_cannot_go_out_leaves_its_text() {
        // Too large for one part
        let html = "<form action=/a>Name <input name=n> <input type=submit value=Send></form>";
        assert_eq!(parts(html, 60, false), ["Name"]);
        assert_eq!(parts(html, 200, false), ["Name <form action=\"/u/a\" method=\"get\"><input type=\"text\" name=\"n\" value=\"\"/> <input type=\"submit\" value=\"Send\"/></form>"]);
        // It leads where the radio must not go
        let nowhere = Document::parse(html, &base()).paginate(200, |_, _| None);
        assert_eq!(nowhere, ["Name"]);
        // No address of the web, fields outside a form, a form in a form
        assert_eq!(flat("<form action=\"mailto:a@example.org\"><input name=a><input type=submit></form>x"), "x");
        assert_eq!(flat("<input name=a><select name=b><option>1</select><input type=submit value=Go>x"), "x");
        assert_eq!(flat("<form action=/a><input name=a><form action=/b><input name=b></form>x<input name=c></form>"), "<0:a=><0!OK>|<1:b=><1!OK>|x");
        // A form without an address is sent to its own page, one without a button gets one
        let own = Document::parse("<form><input name=a></form>", &base());
        assert_eq!(own.forms[0].action, base());
        assert_eq!(own.paginate(200, |_, _| Some("/u/1".to_string())), ["<form action=\"/u/1\" method=\"get\"><input type=\"text\" name=\"a\" value=\"\"/><input type=\"submit\" value=\"OK\"/></form>"]);
    }

    #[test]
    fn form_stays_in_one_part() {
        let words = "word ".repeat(30);
        let html = format!("{words}<form action=/a>Name <input name=n><br><input type=submit value=Send></form>{words}");
        let pages = parts(&html, 170, false);
        let form = "<form action=\"/u/a\" method=\"get\"><input type=\"text\" name=\"n\" value=\"\"/><br/><input type=\"submit\" value=\"Send\"/></form>";
        assert_eq!(pages.iter().filter(|page| page.contains(form)).count(), 1, "{pages:?}");
        assert!(pages.iter().all(|page| page.len() <= 170 && page.matches("<form").count() == page.matches("</form>").count()), "{pages:?}");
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

    /// The results of a search site for old phones: a hit sets a variable and leads to a card of the
    /// same deck, whose timer leads on to what the variable holds
    const RESULTS: &str = "<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\" \"http://www.wapforum.org/DTD/wml_1.1.xml\">\
        <wml><card id=\"results\" title=\"Search\"><p align=\"center\">Results for <b>radio</b></p>\
        <p><b>1) <anchor>First hit...<go href=\"#load\"><setvar name=\"to\" value=\"/read?a=https%3A%2F%2Fone.example%2F&amp;k=abc\"/></go></anchor></b>\
        <br/><small>one.example</small></p>\
        <p><b>2) <anchor>Second hit<go href=\"#load\"><setvar name=\"to\" value=\"/read?a=https%3A%2F%2Ftwo.example%2Fdb%2FX&amp;k=abc\"/></go></anchor></b>\
        <br/><small>two.example</small></p>\
        <p align=\"center\"><a href=\"/?q=radio&amp;p=2\">&gt;</a></p></card>\
        <card id=\"load\" title=\"Search\"><onevent type=\"onenterbackward\"><prev/></onevent>\
        <onevent type=\"ontimer\"><go href=\"$(to:noesc)\"/></onevent><timer value=\"1\"/><p align=\"center\">Loading...</p>\
        <p align=\"center\"><small><anchor>Still waiting?<go href=\"$(to:noesc)\"/></anchor></small></p></card></wml>";

    #[test]
    fn results_that_lead_through_a_card_of_their_deck_are_links() {
        assert_eq!(
            flat(RESULTS),
            "Results for radio|1) [First hit...](https://example.org/read?a=https%3A%2F%2Fone.example%2F&k=abc)|one.example|\
             2) [Second hit](https://example.org/read?a=https%3A%2F%2Ftwo.example%2Fdb%2FX&k=abc)|two.example|[>](https://example.org/?q=radio&p=2)"
        );
        // A radio gets them as links of the gateway, in both kinds of markup
        for is_wml in [false, true] {
            let page = parts(RESULTS, 2000, is_wml).join("");
            assert!(page.contains("href=\"/u/read\""), "{page}");
            assert!(!page.contains("Loading"), "{page}");
        }
    }

    #[test]
    fn card_that_leads_on_by_itself_is_followed_as_a_browser_would() {
        let deck = |first: &str, second: &str| format!("<wml><card id=\"a\"><p>{first}</p></card>{second}</wml>");
        // The event as an attribute of the card, which a go task into it runs at once
        let entered = "<card id=\"b\" onenterforward=\"$(to:noesc)\"><p>Never read</p></card>";
        let hit = "<anchor>Hit<go href=\"#b\"><setvar name=\"to\" value=\"/x?y=1\"/></go></anchor>";
        assert_eq!(flat(&deck(hit, entered)), "[Hit](https://example.org/x?y=1)");
        // A key of the radio does the same
        let key = "<do type=\"accept\" label=\"On\"><go href=\"#b\"><setvar name=\"to\" value=\"/x\"/></go></do>";
        assert_eq!(flat(&deck(key, entered)), "[On](https://example.org/x)");
        // The last element that sets the variable counts, and a dollar sign is written twice
        let twice = "<anchor>Hit<go href=\"#b\"><setvar name=\"to\" value=\"/1\"/><setvar name=\"to\" value=\"/2?p=$$\"/></go></anchor>";
        assert_eq!(flat(&deck(twice, entered)), "[Hit](https://example.org/2?p=$)");

        // In an address a value is escaped unless the reference says otherwise
        let word = "<anchor>Hit<go href=\"#b\"><setvar name=\"w\" value=\"a b/c\"/></go></anchor>";
        for (reference, address) in [("$w", "a%20b%2Fc"), ("$(w)", "a%20b%2Fc"), ("$(w:escape)", "a%20b%2Fc"), ("$(w:e)", "a%20b%2Fc"), ("$(w:N)", "a%20b/c")] {
            let card = format!("<card id=\"b\" onenterforward=\"/find/{reference}\"/>");
            assert_eq!(flat(&deck(word, &card)), format!("[Hit](https://example.org/find/{address})"), "{reference}");
        }
        let escaped = "<anchor>Hit<go href=\"#b\"><setvar name=\"w\" value=\"%2Fdeep%2Fpage\"/></go></anchor>";
        assert_eq!(flat(&deck(escaped, "<card id=\"b\" onenterforward=\"$(w:unesc)\"/>")), "[Hit](https://example.org/deep/page)");

        // A card that leads to a fixed address: a plain link to it leads there, and its text is read
        let fixed = "<card id=\"b\"><onevent type=\"onenterforward\"><go href=\"next.wml\"></go></onevent><p>Second</p></card>";
        assert_eq!(flat(&deck("<a href=\"#b\">On</a>", fixed)), "[On](https://example.org/news/next.wml)|Second");

        // A variable that a field of the page fills: the link sends that field
        let filled = "<input name=\"q\"/><anchor>Find<go href=\"#b\"/></anchor>";
        let form = Document::parse(&deck(filled, "<card id=\"b\" onenterforward=\"/find?q=$(q)\"/>"), &base());
        assert_eq!(form.forms.len(), 1);
        assert_eq!(form.forms[0].action.as_str(), "https://example.org/find");
        assert!(matches!(&form.pieces[0], Piece::Field { form: 0, field: Field::Text { name, .. } } if name == "q"), "{:?}", form.pieces);

        // What no browser would follow stays text
        let plain = "<anchor>Hit<go href=\"#b\"><setvar name=\"to\" value=\"/x\"/></go></anchor>";
        for (first, second, read) in [
            // The variable is set somewhere else
            ("<anchor>Hit<go href=\"#b\"/></anchor>", entered, "Hit"),
            ("<anchor>Hit<go href=\"#b\"><setvar name=\"other\" value=\"/x\"/></go></anchor>", entered, "Hit"),
            ("<anchor>Hit<go href=\"#b\"><setvar name=\"to\" value=\"$(elsewhere)\"/></go></anchor>", entered, "Hit"),
            // No such card, a card without a task, a timer that does not run, an event of the way back
            (plain, "<card id=\"c\" onenterforward=\"$(to:noesc)\"/>", "Hit"),
            (plain, "<card id=\"b\"><p>Second</p></card>", "Hit|Second"),
            (plain, "<card id=\"b\" ontimer=\"/y\"><timer value=\"0\"/><p>Second</p></card>", "Hit|Second"),
            (plain, "<card id=\"b\" ontimer=\"/y\"><p>Second</p></card>", "Hit|Second"),
            (plain, "<card id=\"b\" onenterbackward=\"/y\"><p>Second</p></card>", "Hit|Second"),
            // A task of the card that sends something
            (plain, "<card id=\"b\"><onevent type=\"onenterforward\"><go href=\"/y\"><postfield name=\"n\" value=\"1\"/></go></onevent><p>Second</p></card>", "Hit|Second"),
            (plain, "<card id=\"b\"><onevent type=\"onenterforward\"><go method=\"post\" href=\"/y\"/></onevent><p>Second</p></card>", "Hit|Second"),
        ] {
            assert_eq!(flat(&deck(first, second)), read, "{first} {second}");
        }
        // The card a browser opens the deck with is read whatever it leads to
        let first = "<wml><card id=\"a\" ontimer=\"$(to:noesc)\"><timer value=\"30\"/><p>Welcome</p></card><card id=\"b\"><p>Second</p></card></wml>";
        assert_eq!(flat(first), "Welcome|Second");
        // Nothing of this in a page that is not WML
        assert_eq!(flat("<a href=\"#b\">Down</a><div id=\"b\" onenterforward=\"/x\">Text</div>"), "Down|Text");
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
