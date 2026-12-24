//! WML for the browsers of WAP 1, which take no XHTML: the deck around a page, as text and in its
//! binary form.
//!
//! A WAP 1 browser gets a deck as WBXML (`application/vnd.wap.wmlc`), which a WAP gateway makes of the
//! WML text; the station is that gateway. The format is WAP-192-WBXML clause 5, the tokens are those of
//! WAP-191-WML clause 14.3 (tables 5 and 6). Only what the station itself writes is understood here: a
//! card with paragraphs of text, line breaks, links and pictures.

use super::wap_ip::{Markup, WSP_CT_WML, WSP_CT_WMLC};
use super::web_page::decode_entities;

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
/// Bits of a tag token (clause 5.8.2): attributes follow, content follows
const HAS_ATTRIBUTES: u8 = 0x80;
const HAS_CONTENT: u8 = 0x40;
/// WAP-191-WML table 5
const TAGS: [(&str, u8); 6] = [("a", 0x1C), ("p", 0x20), ("br", 0x26), ("card", 0x27), ("img", 0x2E), ("wml", 0x3F)];
/// WAP-191-WML table 6, the attribute starts without a value prefix
const ATTRIBUTES: [(&str, u8); 5] = [("alt", 0x0C), ("src", 0x32), ("title", 0x36), ("href", 0x4A), ("id", 0x55)];

/// A deck with one card around `content`: text, `<br/>`, links and pictures
pub fn deck(content: &str) -> String {
    format!("{DECK_START}{content}{DECK_END}")
}

/// The deck as `text/vnd.wap.wml`. A dollar sign in its text has to be written twice by whoever makes
/// the content (WAP-191-WML clause 10.3.3): a single one starts a variable.
pub fn text(deck: &str) -> Vec<u8> {
    format!("{PROLOGUE}{deck}").into_bytes()
}

/// The deck as `application/vnd.wap.wmlc`, or `None` if it has anything the station does not write
/// itself. Text and attribute values go in as inline strings, which are plain characters to the
/// browser (WAP-192-WBXML clause 5.8.4.1), so a dollar sign stands once.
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
                out.push(token(&ATTRIBUTES, name)?);
                string(&mut out, value);
                attributes = after.trim_start();
            }
            if flags & HAS_ATTRIBUTES != 0 {
                out.push(END);
            }
            open += usize::from(has_content);
            rest = after;
        } else {
            let (characters, after) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
            string(&mut out, characters);
            rest = after;
        }
    }
    (open == 0).then_some(out)
}

/// WSP content type and body of the deck for a browser of WAP 1: in its binary form, unless the browser
/// takes WML as text only. `deck` has every dollar sign once.
pub fn encode(deck: &str, markup: Markup) -> (u8, Vec<u8>) {
    match compile(deck).filter(|_| markup != Markup::Wml) {
        Some(compiled) => (WSP_CT_WMLC, compiled),
        None => (WSP_CT_WML, text(&deck.replace('$', "$$"))),
    }
}

fn token(table: &[(&str, u8)], name: &str) -> Option<u8> {
    table.iter().find(|(known, _)| *known == name).map(|(_, token)| *token)
}

/// An inline string: the characters in UTF-8, ended by a zero
fn string(out: &mut Vec<u8>, markup: &str) {
    out.push(STR_I);
    out.extend(decode_entities(markup).bytes().filter(|&octet| octet != 0));
    out.push(0);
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
        let compiled = compile(&deck("5 &lt; 6 &amp; Gr&#252;&#223;e $")).unwrap();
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
        let deck = deck("5 $ <a href=\"/u/1\">Go</a>");
        assert_eq!(encode(&deck, Markup::Wmlc), (WSP_CT_WMLC, compile(&deck).unwrap()));
        // As text a dollar sign is written twice (WAP-191-WML clause 10.3.3)
        let (content_type, body) = encode(&deck, Markup::Wml);
        assert_eq!(content_type, WSP_CT_WML);
        assert!(String::from_utf8(body).unwrap().ends_with("<wml><card><p>5 $$ <a href=\"/u/1\">Go</a></p></card></wml>"));
    }

    #[test]
    fn text_has_its_prologue() {
        let text = String::from_utf8(text(&deck("Hi"))).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\""), "{text}");
        assert!(text.ends_with("<wml><card><p>Hi</p></card></wml>"), "{text}");
        assert_eq!(text.len(), TEXT_FRAME_OCTETS + 2);
    }
}
