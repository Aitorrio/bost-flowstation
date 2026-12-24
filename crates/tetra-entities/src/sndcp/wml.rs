//! WML for the browsers of WAP 1, which take no XHTML: the deck around a page, as text and in its
//! binary form.
//!
//! A WAP 1 browser gets a deck as WBXML (`application/vnd.wap.wmlc`), which a WAP gateway makes of the
//! WML text; the station is that gateway. The format is WAP-192-WBXML clause 5, the tokens are those of
//! WAP-191-WML clause 14.3 (tables 4 to 6). Only what the station itself writes is understood here: a
//! card with paragraphs of text, line breaks, links, pictures, and the fields of a form with the task
//! that sends them.
//!
//! A deck is always written as WML text: a dollar sign of the text stands twice, a single one starts
//! the reference to a variable (clause 10.3).

use super::wap_ip::{Markup, WSP_CT_WML, WSP_CT_WMLC};
use super::web_page::{decode_entities, variable};

/// Prologue of a deck as text (WAP-191-WML clause 11.1: XML declaration and document type)
const PROLOGUE: &str = "<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\" \"http://www.wapforum.org/DTD/wml_1.1.xml\">";
const DECK_START: &str = "<wml><card><p>";
const DECK_END: &str = "</p></card></wml>";
/// What a deck as text has around the content of its paragraph
pub const TEXT_FRAME_OCTETS: usize = PROLOGUE.len() + DECK_START.len() + DECK_END.len();

/// WBXML 1.1 (WAP-192-WBXML clause 5.4), public identifier of WML 1.1 (table 5), UTF-8 (clause 5.6,
/// MIBenum 106), no string table. The tokens below are read in the tables of WML 1.3; WML 1.1 has
/// them too, but its text was not at hand: unverified.
const HEADER: [u8; 4] = [0x01, 0x04, 0x6A, 0x00];
/// Global tokens (WAP-192-WBXML clause 7.1)
const END: u8 = 0x01;
const STR_I: u8 = 0x03;
/// WAP-191-WML table 4: the value of a variable, URL-escaped, URL-unescaped, or as it is. The name
/// follows inline.
const EXT_I_0: u8 = 0x40;
const EXT_I_1: u8 = 0x41;
const EXT_I_2: u8 = 0x42;
/// Bits of a tag token (clause 5.8.2): attributes follow, content follows
const HAS_ATTRIBUTES: u8 = 0x80;
const HAS_CONTENT: u8 = 0x40;
/// WAP-191-WML table 5
const TAGS: [(&str, u8); 12] = [
    ("a", 0x1C),
    ("p", 0x20),
    ("postfield", 0x21),
    ("anchor", 0x22),
    ("br", 0x26),
    ("card", 0x27),
    ("go", 0x2B),
    ("img", 0x2E),
    ("input", 0x2F),
    ("option", 0x35),
    ("select", 0x37),
    ("wml", 0x3F),
];
/// WAP-191-WML table 6, the attribute starts without a value prefix
const ATTRIBUTES: [(&str, u8); 9] = [
    ("alt", 0x0C),
    ("maxlength", 0x1A),
    ("name", 0x21),
    ("src", 0x32),
    ("title", 0x36),
    ("type", 0x37),
    ("href", 0x4A),
    ("value", 0x4D),
    ("id", 0x55),
];
/// The same table, the attribute starts that stand for the attribute with its whole value
const VALUED: [(&str, &str, u8); 4] = [("method", "get", 0x1B), ("method", "post", 0x1C), ("multiple", "true", 0x20), ("type", "password", 0x3B)];

/// A deck with one card around `content`: text, `<br/>`, links, pictures and forms. A dollar sign in
/// its text has to be written twice by whoever makes the content (WAP-191-WML clause 10.3.3).
pub fn deck(content: &str) -> String {
    format!("{DECK_START}{content}{DECK_END}")
}

/// The deck as `text/vnd.wap.wml`
pub fn text(deck: &str) -> Vec<u8> {
    format!("{PROLOGUE}{deck}").into_bytes()
}

/// The deck as `application/vnd.wap.wmlc`, or `None` if it has anything the station does not write
/// itself. Text and attribute values go in as inline strings, which are plain characters to the
/// browser (WAP-192-WBXML clause 5.8.4.1), and every reference to a variable as its token
/// (WAP-191-WML clause 14.2.1).
pub fn compile(deck: &str) -> Option<Vec<u8>> {
    let mut out = HEADER.to_vec();
    let mut open = 0usize;
    let mut rest = deck;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("</") {
            let (name, after) = after.split_once('>')?;
            token(&TAGS, name)?;
            open = open.checked_sub(1)?;
            out.push(END);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('<') {
            let (tag, after) = after.split_once('>')?;
            let (tag, has_content) = tag.strip_suffix('/').map_or((tag, true), |tag| (tag, false));
            let (name, mut attributes) = tag.split_once(' ').unwrap_or((tag, ""));
            attributes = attributes.trim();
            let flags = if attributes.is_empty() { 0 } else { HAS_ATTRIBUTES } | if has_content { HAS_CONTENT } else { 0 };
            out.push(token(&TAGS, name)? | flags);
            while !attributes.is_empty() {
                let (name, after) = attributes.split_once("=\"")?;
                let (value, after) = after.split_once('"')?;
                match VALUED.iter().find(|(known, whole, _)| *known == name && *whole == value) {
                    Some((.., token)) => out.push(*token),
                    None => {
                        out.push(token(&ATTRIBUTES, name)?);
                        strings(&mut out, value)?;
                    }
                }
                attributes = after.trim_start();
            }
            if flags & HAS_ATTRIBUTES != 0 {
                out.push(END);
            }
            open += usize::from(has_content);
            rest = after;
        } else {
            let (characters, after) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
            strings(&mut out, characters)?;
            rest = after;
        }
    }
    (open == 0).then_some(out)
}

/// WSP content type and body of the deck for a browser of WAP 1: in its binary form, unless the browser
/// takes WML as text only
pub fn encode(deck: &str, markup: Markup) -> (u8, Vec<u8>) {
    match compile(deck).filter(|_| markup != Markup::Wml) {
        Some(compiled) => (WSP_CT_WMLC, compiled),
        None => (WSP_CT_WML, text(deck)),
    }
}

fn token(table: &[(&str, u8)], name: &str) -> Option<u8> {
    table.iter().find(|(known, _)| *known == name).map(|(_, token)| *token)
}

/// Text or the value of an attribute: inline strings (the characters in UTF-8, ended by a zero) and the
/// tokens of the variables it refers to. `None` for a dollar sign that is neither written twice nor
/// starts a reference. The character references of XML are read first (WAP-191-WML clause 10.3.2).
fn strings(out: &mut Vec<u8>, markup: &str) -> Option<()> {
    fn string(out: &mut Vec<u8>, characters: &mut String) {
        out.push(STR_I);
        out.extend(characters.bytes().filter(|&octet| octet != 0));
        out.push(0);
        characters.clear();
    }
    let decoded = decode_entities(markup);
    let mut characters = String::new();
    let mut has_token = false;
    let mut rest = decoded.as_str();
    while let Some(at) = rest.find('$') {
        characters.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            characters.push('$');
            rest = after;
            continue;
        }
        let (name, after) = variable(rest)?;
        // `$(name:escape)`: what stands between the name and the bracket names the conversion
        let conversion = rest.strip_prefix('(').and_then(|inner| inner[name.len()..].strip_prefix(':')).and_then(|c| c.chars().next());
        if !characters.is_empty() {
            string(out, &mut characters);
        }
        out.push(match conversion.map(|c| c.to_ascii_lowercase()) {
            Some('e') => EXT_I_0,
            Some('u') => EXT_I_1,
            _ => EXT_I_2,
        });
        out.extend(name.bytes());
        out.push(0);
        has_token = true;
        rest = after;
    }
    characters.push_str(rest);
    if !characters.is_empty() || !has_token {
        string(out, &mut characters);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        text.split_whitespace().map(|octet| u8::from_str_radix(octet, 16).unwrap()).collect()
    }

    /// Token by token as in the example of WAP-191-WML clause 14.4: version, public identifier,
    /// character set and string table, then `wml` and `card` with content (7F, 67), `p` (60), an inline
    /// string (03 ... 00), `br` (26), `a` with attributes and content (DC), `href` (4A), END (01).
    #[test]
    fn deck_is_tokenised() {
        let deck = deck("Hi<br/><a href=\"/u/1\">Go</a>");
        assert_eq!(deck, "<wml><card><p>Hi<br/><a href=\"/u/1\">Go</a></p></card></wml>");
        let expected = "01 04 6a 00  7f 67 60  03 48 69 00  26  dc 4a 03 2f 75 2f 31 00 01  03 47 6f 00  01  01 01 01";
        assert_eq!(compile(&deck), Some(hex(expected)));
    }

    #[test]
    fn pictures_and_several_paragraphs_are_tokenised() {
        // `img` has attributes and no content (AE), `alt` is 0C and `src` 32
        let deck = "<wml><card><p><img src=\"/u/2\" alt=\"Map\"/></p><p>x</p></card></wml>";
        let expected = "01 04 6a 00  7f 67  60  ae 32 03 2f 75 2f 32 00 0c 03 4d 61 70 00 01  01  60 03 78 00 01  01 01";
        assert_eq!(compile(deck), Some(hex(expected)));
    }

    #[test]
    fn characters_go_in_as_they_are_meant() {
        // Character references become the characters, in UTF-8
        let compiled = compile(&deck("5 &lt; 6 &amp; Gr&#252;&#223;e $$")).unwrap();
        let text = "5 < 6 & Grüße $".as_bytes();
        assert_eq!(compiled[7..8 + text.len() + 1], [&[STR_I][..], text, &[0]].concat());
    }

    #[test]
    fn what_the_station_does_not_write_is_not_tokenised() {
        assert_eq!(compile("<wml><card><p><table></table></p></card></wml>"), None);
        assert_eq!(compile("<wml><card><p><a onpick=\"x\">y</a></p></card></wml>"), None);
        assert_eq!(compile("<wml><card><p>open"), None);
        assert_eq!(compile("</wml>"), None);
    }

    #[test]
    fn deck_goes_out_as_the_browser_takes_it() {
        // A dollar sign of the text is written twice (WAP-191-WML clause 10.3.3)
        let deck = deck("5 $$ <a href=\"/u/1\">Go</a>");
        let compiled = compile(&deck).unwrap();
        assert_eq!(encode(&deck, Markup::Wmlc), (WSP_CT_WMLC, compiled.clone()));
        // In the binary form it stands once
        assert_eq!(compiled[7..13], [STR_I, b'5', b' ', b'$', b' ', 0]);
        let (content_type, body) = encode(&deck, Markup::Wml);
        assert_eq!(content_type, WSP_CT_WML);
        assert!(String::from_utf8(body).unwrap().ends_with("<wml><card><p>5 $$ <a href=\"/u/1\">Go</a></p></card></wml>"));
    }

    /// A form as the station writes it: `input` with attributes and no content (AF), `name` (21),
    /// `type="password"` (3B), `anchor` and `go` with content, `go` with attributes (EB), `method="post"`
    /// (1C), `postfield` (A1), and the variable as it is (42, WAP-191-WML table 4).
    #[test]
    fn form_is_tokenised() {
        let deck = deck("<input name=\"f0\" type=\"password\"/><anchor>Go<go href=\"/u/1\" method=\"post\"><postfield name=\"q\" value=\"$(f0:noesc)\"/></go></anchor>");
        let expected = "01 04 6a 00  7f 67 60 \
                        af 21 03 66 30 00 3b 01 \
                        62 03 47 6f 00 \
                        eb 4a 03 2f 75 2f 31 00 1c 01 \
                        a1 21 03 71 00 4d 42 66 30 00 01 \
                        01 01  01 01 01";
        assert_eq!(compile(&deck), Some(hex(expected)));
    }

    #[test]
    fn lists_and_variables_are_tokenised() {
        // `select` C0 | 37 with `name`, `value` and `multiple="true"` (20), `option` C0 | 35
        let deck = deck("<select name=\"f1\" value=\"a\" multiple=\"true\"><option value=\"a\">A</option></select>");
        let expected = "01 04 6a 00  7f 67 60  f7 21 03 66 31 00 4d 03 61 00 20 01  f5 4d 03 61 00 01 03 41 00 01  01  01 01 01";
        assert_eq!(compile(&deck), Some(hex(expected)));
        // Escaped (40), unescaped (41) and as it is (42), with the text around them
        let mut out = Vec::new();
        strings(&mut out, "a$(x:escape)b$(y:unesc)$z $$").unwrap();
        assert_eq!(out, hex("03 61 00  40 78 00  03 62 00  41 79 00  42 7a 00  03 20 24 00"));
        // An empty value is an empty string, a lone dollar sign is an error
        let mut out = Vec::new();
        strings(&mut out, "").unwrap();
        assert_eq!(out, [STR_I, 0]);
        assert_eq!(strings(&mut out, "5 $ 6"), None);
        assert_eq!(strings(&mut out, "$(x:shout)"), None);
    }

    #[test]
    fn text_has_its_prologue() {
        let text = String::from_utf8(text(&deck("Hi"))).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\""), "{text}");
        assert!(text.ends_with("<wml><card><p>Hi</p></card></wml>"), "{text}");
        assert_eq!(text.len(), TEXT_FRAME_OCTETS + 2);
    }
}
