use std::fmt::{Debug, Display, Write as _};
use std::ops::{Deref, DerefMut};
use std::sync::LazyLock;

use osmflow::{Member, MemberType, Timestamp};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;

use crate::utils::{Element, ElementInfo};

/// Total length of the maximum "valid" local name is 60 (58 + first + last char).
/// Local name may contain letters, numbers anywhere, and -:_ symbols anywhere except first and last position.
pub static RE_SIMPLE_LOCAL_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-zA-Z_]([-:0-9a-zA-Z_]{0,58}[0-9a-zA-Z_])?$").unwrap());
pub static RE_WIKIDATA_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Q[1-9][0-9]{0,18}$").unwrap());
/// Several Q-ids separated by `;`, with no spaces, as the Python importer accepts them.
pub static RE_WIKIDATA_MULTI_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Q[1-9][0-9]{0,18}(;Q[1-9][0-9]{0,18})+$").unwrap());
pub static RE_WIKIPEDIA_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([-a-z]+):(.+)$").unwrap());

/// The characters of a Wikipedia title that are percent-encoded: all but those Python's
/// `urllib.parse.quote(title, safe=';@$!*(),/~:#')` leaves alone. That is letters, digits, `_.-~`, and the safe list.
/// The `#` is safe because it is used for anchoring.
pub const WIKI_TITLE_ENC_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~')
    .remove(b';')
    .remove(b'@')
    .remove(b'$')
    .remove(b'!')
    .remove(b'*')
    .remove(b'(')
    .remove(b')')
    .remove(b',')
    .remove(b'/')
    .remove(b':')
    .remove(b'#');

#[repr(transparent)]
pub struct StringBuf {
    pub buf: String,
}

impl Deref for StringBuf {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

impl DerefMut for StringBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buf
    }
}

impl Debug for StringBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() && self.buf.contains('\n') {
            // Print as a raw string with real newlines and quotes. Pretend like it is using the indoc! macro.
            f.write_str(r#"indoc! {r#""#)?;
            f.write_char('\n')?;
            let mut is_newline = true;
            let mut iter = self.buf.escape_debug().peekable();
            while let Some(ch) = iter.next() {
                if Some(ch) == Some('\\') {
                    let Some(next) = iter.peek() else { continue };
                    if *next == '\'' || *next == '"' {
                        continue;
                    } else if *next == 'n' {
                        iter.next();
                        f.write_char('\n')?;
                        is_newline = true;
                        continue;
                    }
                }
                if is_newline {
                    f.write_str("    ")?;
                    is_newline = false;
                }
                f.write_char(ch)?;
            }
            f.write_str(r#""}#""#)
        } else {
            Debug::fmt(&self.buf, f)
        }
    }
}

impl Display for StringBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.buf, f)
    }
}

impl Default for StringBuf {
    fn default() -> Self {
        Self {
            buf: String::with_capacity(256),
        }
    }
}

impl StringBuf {
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn add_value(&mut self, predicate: impl Display, value: impl XsdValue) {
        writeln!(self, r#"{predicate} {value};"#).unwrap();
    }

    /// Adds a statement for each tag, as the Python importer's `tagToStr` does.
    pub fn add_tags<'t>(&mut self, tags: impl Iterator<Item = (&'t str, &'t str)>) {
        for (key, val) in tags {
            if key == "created_by" {
                continue;
            }
            if !RE_SIMPLE_LOCAL_NAME.is_match(key) {
                // Record any unusual tag name in a "osmm:badkey" statement
                self.add_value("osmm:badkey", XsdStr(key));
                continue;
            }

            let prop = XsdRaw("osmt", key);
            if key.contains("wikidata") {
                if RE_WIKIDATA_VALUE.is_match(val) {
                    self.add_value(prop, XsdRaw("wd", val));
                    continue;
                } else if RE_WIKIDATA_MULTI_VALUE.is_match(val) {
                    let vals = || val.split(';').map(|v| XsdRaw("wd", v));
                    self.add_value(prop, XsdIter(vals));
                    continue;
                }
            } else if key.contains("wikipedia")
                && let Some(v) = RE_WIKIPEDIA_VALUE.captures(val)
            {
                let lang = v.get(1).unwrap().as_str();
                let title = v.get(2).unwrap().as_str().replace(' ', "_");
                let title = utf8_percent_encode(&title, WIKI_TITLE_ENC_SET);
                self.add_value(prop, XsdWikipedia { lang, title });
                continue;
            }
            self.add_value(prop, XsdStr(val));
        }
    }

    /// Adds the statement that the object has a geometry, to the object's own statements, before they are finished.
    pub fn add_has_geometry(&mut self, element: Element, id: i64) {
        self.add_value("geo:hasGeometry", XsdGeometryIri(element, id));
    }

    /// Adds the statement of the geometry node after the object's finished statements: a subject on its own line, and
    /// the WKT, which is written straight into the buffer. It has no newline or quote. Returns the length of the WKT.
    pub fn add_geometry_node(
        &mut self,
        element: Element,
        id: i64,
        geometry: &geo::Geometry<f64>,
    ) -> usize {
        write!(self, "{}\ngeo:asWKT \"", XsdGeometryIri(element, id)).unwrap();
        let start = self.buf.len();
        crate::wkt::write_geometry(&mut self.buf, geometry);
        let len = self.buf.len() - start;
        self.buf.push_str("\"^^geo:wktLiteral.\n");
        len
    }

    /// Adds `osmm:type` and the metadata, as the Python importer's `finalize_object` does, and ends the statement.
    pub fn finalize(mut self, element: Element, info: &ElementInfo) -> StringBuf {
        self.add_value("osmm:type", XsdElement(element));
        self.add_value("osmm:version", XsdInteger(info.version));
        self.add_value("osmm:user", XsdStr(info.user));
        self.add_value("osmm:timestamp", XsdDateTime(info.milli_timestamp));
        self.add_value("osmm:changeset", XsdInteger(info.changeset));
        self.end_statement()
    }

    /// Ends the object's statements: the last `;` becomes a `.`. Nothing is added to an empty buffer.
    pub fn end_statement(mut self) -> StringBuf {
        if !self.is_empty() {
            self.pop(); // remove trailing "\n"
            self.pop(); // remove trailing ";"
            self.push_str(".\n");
        }
        self
    }
}

pub trait XsdValue: Display {}

/// Formats a float as Python's `str(float)` does: the shortest text that reads back as the same number, with at least
/// one decimal (`1.0`, not `1`), and an exponent (`1e-05`, `1e+16`) for values below 1e-4 or from 1e16 up.
pub fn py_float(v: f64) -> String {
    if !v.is_finite() {
        return if v.is_nan() {
            "nan".into()
        } else if v < 0.0 {
            "-inf".into()
        } else {
            "inf".into()
        };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    // `{:e}` gives the shortest round-trip digits as `d.ddde-N`
    let sci = format!("{:e}", v.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    // position of the decimal point relative to the start of `digits`
    let decpt = exp + 1;
    let sign = if v < 0.0 { "-" } else { "" };
    let n = digits.len() as i32;
    if !(-3..=16).contains(&decpt) {
        let mut out = format!("{sign}{}", &digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let e = decpt - 1;
        write!(out, "e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs()).unwrap();
        out
    } else if decpt <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-decpt) as usize))
    } else if decpt >= n {
        format!("{sign}{digits}{}.0", "0".repeat((decpt - n) as usize))
    } else {
        let (int, frac) = digits.split_at(decpt as usize);
        format!("{sign}{int}.{frac}")
    }
}

/// A WKT point literal, as the Python importer's `formatPoint` writes it.
pub struct XsdPoint {
    pub lat: f64,
    pub lon: f64,
}
impl XsdValue for XsdPoint {}
impl Display for XsdPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            r#""Point({lon} {lat})"^^geo:wktLiteral"#,
            lon = py_float(self.lon),
            lat = py_float(self.lat),
        )
    }
}

/// The IRI of the geometry node of a way or relation, as a full IRI, since the `/` of `osmgeom:way/123` would have to
/// be escaped in a prefixed name.
pub struct XsdGeometryIri(pub Element, pub i64);
impl XsdValue for XsdGeometryIri {}
impl Display for XsdGeometryIri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.0 {
            Element::Node => "node",
            Element::Way => "way",
            Element::Relation => "relation",
        };
        write!(f, "<https://www.openstreetmap.org/geom/{kind}/{}>", self.1)
    }
}

pub struct XsdWikipedia<'a, T: Display> {
    lang: &'a str,
    title: T,
}

impl<T: Display> XsdValue for XsdWikipedia<'_, T> {}
impl<T: Display> Display for XsdWikipedia<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "<https://{lang}.wikipedia.org/wiki/{title}>",
            lang = self.lang,
            title = self.title,
        )
    }
}

pub struct XsdInteger(pub i64);
impl XsdValue for XsdInteger {}
impl Display for XsdInteger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, r#""{}"^^xsd:integer"#, self.0)
    }
}

pub struct XsdBoolean(pub bool);
impl XsdValue for XsdBoolean {}
impl Display for XsdBoolean {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = if self.0 { "true" } else { "false" };
        write!(f, r#""{value}"^^xsd:boolean"#)
    }
}

/// `"2014-01-01T00:00:00Z"^^xsd:dateTime`: whole seconds, as Python's `"{0:%Y-%m-%dT%H:%M:%S}Z"` writes them; the
/// milliseconds of the timestamp are dropped.
pub struct XsdDateTime(pub i64);
impl XsdValue for XsdDateTime {}
impl Display for XsdDateTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secs = Timestamp::from_secs(self.0.div_euclid(1000));
        write!(f, r#""{secs}"^^xsd:dateTime"#)
    }
}

/// A string literal, escaped as Python's `json.dumps(value, ensure_ascii=False)` does: `"` and `\`, the short escapes
/// `\n \r \t \b \f`, and `\u00xx` for the other control characters below U+0020. Everything else, including non-ASCII
/// text and U+007F, is written as is.
pub struct XsdStr<'a>(pub &'a str);
impl XsdValue for XsdStr<'_> {}
impl Display for XsdStr<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_char('"')?;
        let mut plain_from = 0;
        for (i, ch) in self.0.char_indices() {
            let escape = match ch {
                '"' => "\\\"",
                '\\' => "\\\\",
                '\n' => "\\n",
                '\r' => "\\r",
                '\t' => "\\t",
                '\u{8}' => "\\b",
                '\u{c}' => "\\f",
                c if (c as u32) < 0x20 => {
                    f.write_str(&self.0[plain_from..i])?;
                    write!(f, "\\u{:04x}", c as u32)?;
                    plain_from = i + 1;
                    continue;
                }
                _ => continue,
            };
            f.write_str(&self.0[plain_from..i])?;
            f.write_str(escape)?;
            plain_from = i + ch.len_utf8();
        }
        f.write_str(&self.0[plain_from..])?;
        f.write_char('"')
    }
}

pub struct XsdRaw<'a>(&'a str, pub &'a str);
impl XsdValue for XsdRaw<'_> {}
impl Display for XsdRaw<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.0, self.1)
    }
}

pub struct XsdElement(pub Element);
impl XsdValue for XsdElement {}
impl Display for XsdElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self.0 {
            Element::Node => 'n',
            Element::Way => 'w',
            Element::Relation => 'r',
        };
        write!(f, r#""{value}""#)
    }
}

pub struct XsdRelMember<'a>(pub &'a Member<'a>);
impl XsdValue for XsdRelMember<'_> {}
impl Display for XsdRelMember<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prefix = match self.0.kind {
            MemberType::Node => "osmnode:",
            MemberType::Way => "osmway:",
            MemberType::Relation => "osmrel:",
        };
        write!(f, "{prefix}{}", self.0.id)
    }
}

pub struct XsdIter<F>(F);
impl<F: Fn() -> I, I: Iterator<Item = V>, V: Display> XsdValue for XsdIter<F> {}
impl<F: Fn() -> I, I: Iterator<Item = V>, V: Display> Display for XsdIter<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut iter = self.0();
        if let Some(first) = iter.next() {
            write!(f, "{first}")?;
            for item in iter {
                write!(f, ",{item}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(tags: &[(&str, &str)]) -> String {
        let mut buf = StringBuf::default();
        buf.add_tags(tags.iter().copied());
        buf.buf
    }

    #[test]
    fn python_float_repr() {
        let cases = [
            (1.0, "1.0"),
            (-1.0, "-1.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.4, "1.4"),
            (0.1, "0.1"),
            (-122.2909963, "-122.2909963"),
            (13.0549411, "13.0549411"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1e-7, "1e-07"),
            (-1.5e-7, "-1.5e-07"),
            (123.0, "123.0"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (180.0, "180.0"),
            (1.0000001, "1.0000001"),
        ];
        for (v, expected) in cases {
            assert_eq!(py_float(v), expected, "{v:e}");
        }
    }

    #[test]
    fn point_literal() {
        let p = XsdPoint { lat: 1.0, lon: 1.4 };
        assert_eq!(p.to_string(), r#""Point(1.4 1.0)"^^geo:wktLiteral"#);
        let p = XsdPoint {
            lat: -0.0000001,
            lon: 179.9999999,
        };
        assert_eq!(
            p.to_string(),
            r#""Point(179.9999999 -1e-07)"^^geo:wktLiteral"#
        );
    }

    #[test]
    fn date_time_is_whole_utc_seconds() {
        // Python: '"{0:%Y-%m-%dT%H:%M:%S}Z"^^xsd:dateTime'
        let fmt = |ms| XsdDateTime(ms).to_string();
        assert_eq!(
            fmt(1_388_534_400_000),
            r#""2014-01-01T00:00:00Z"^^xsd:dateTime"#
        );
        // milliseconds are dropped, not rounded
        assert_eq!(
            fmt(1_388_534_400_999),
            r#""2014-01-01T00:00:00Z"^^xsd:dateTime"#
        );
        assert_eq!(
            fmt(1_388_534_399_999),
            r#""2013-12-31T23:59:59Z"^^xsd:dateTime"#
        );
        assert_eq!(fmt(0), r#""1970-01-01T00:00:00Z"^^xsd:dateTime"#);
        assert_eq!(
            fmt(1_709_210_096_000),
            r#""2024-02-29T12:34:56Z"^^xsd:dateTime"#
        );
    }

    #[test]
    fn string_escaping_follows_json_dumps_without_ascii_escapes() {
        let esc = |s| XsdStr(s).to_string();
        assert_eq!(esc("plain"), r#""plain""#);
        assert_eq!(esc(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(esc("a\nb\rc\td\u{8}e\u{c}f"), r#""a\nb\rc\td\be\ff""#);
        assert_eq!(esc("\u{1}x\u{1f}"), r#""\u0001x\u001f""#);
        // not escaped by json.dumps(ensure_ascii=False)
        assert_eq!(esc("é日本 \u{7f}'/"), "\"é日本 \u{7f}'/\"");
        assert_eq!(esc(""), r#""""#);
    }

    #[test]
    fn created_by_is_skipped_and_bad_keys_are_recorded() {
        assert_eq!(tags(&[("created_by", "JOSM")]), "");
        assert_eq!(
            tags(&[("a b", "1"), ("ok:key", "2"), ("-bad", "3"), ("", "4")]),
            "osmm:badkey \"a b\";\nosmt:ok:key \"2\";\nosmm:badkey \"-bad\";\nosmm:badkey \"\";\n"
        );
        // a name of 60 characters is the longest
        let long = "a".repeat(60);
        assert_eq!(tags(&[(&long, "v")]), format!("osmt:{long} \"v\";\n"));
        let too_long = "a".repeat(61);
        assert_eq!(
            tags(&[(&too_long, "v")]),
            format!("osmm:badkey \"{too_long}\";\n")
        );
    }

    #[test]
    fn wikidata() {
        assert_eq!(tags(&[("wikidata", "Q42")]), "osmt:wikidata wd:Q42;\n");
        assert_eq!(
            tags(&[("brand:wikidata", "Q1;Q22;Q333")]),
            "osmt:brand:wikidata wd:Q1,wd:Q22,wd:Q333;\n"
        );
        // 19 digits at most, and no leading zero
        assert_eq!(
            tags(&[("wikidata", "Q1234567890123456789")]),
            "osmt:wikidata wd:Q1234567890123456789;\n"
        );
        for bad in [
            "Q0",
            "Q01",
            "q42",
            "Q",
            "42",
            "Q12345678901234567890",
            "Q1;",
            "Q1;;Q2",
            "Q1; Q2",
            "Q1 ;Q2",
            " Q1",
            "Q1;x",
        ] {
            assert_eq!(
                tags(&[("wikidata", bad)]),
                format!("osmt:wikidata \"{bad}\";\n"),
                "{bad}"
            );
        }
        // any key that has `wikidata` in it, but the value must match
        assert_eq!(tags(&[("xwikidatax", "Q5")]), "osmt:xwikidatax wd:Q5;\n");
        assert_eq!(tags(&[("name", "Q5")]), "osmt:name \"Q5\";\n");
    }

    #[test]
    fn wikipedia() {
        assert_eq!(
            tags(&[("wikipedia", "en:Some (restaurant)")]),
            "osmt:wikipedia <https://en.wikipedia.org/wiki/Some_(restaurant)>;\n"
        );
        // Python: quote(title.replace(' ', '_'), safe=';@$!*(),/~:#')
        assert_eq!(
            tags(&[("wikipedia", "zh-min-nan:A b/c;d@e$f!g*h,i~j:k#l_m.n-o")]),
            "osmt:wikipedia <https://zh-min-nan.wikipedia.org/wiki/A_b/c;d@e$f!g*h,i~j:k#l_m.n-o>;\n"
        );
        assert_eq!(
            tags(&[("wikipedia", "de:Köln & \"Bonn\" 100% <x>?a=b+c[1]{2}|'\\^`")]),
            "osmt:wikipedia <https://de.wikipedia.org/wiki/K%C3%B6ln_%26_%22Bonn%22_100%25_%3Cx%3E%3Fa%3Db%2Bc%5B1%5D%7B2%7D%7C%27%5C%5E%60>;\n"
        );
        assert_eq!(
            tags(&[("subject:wikipedia", "fr:\u{1F600}")]),
            "osmt:subject:wikipedia <https://fr.wikipedia.org/wiki/%F0%9F%98%80>;\n"
        );
        // no language: not an article reference, so a plain string
        for bad in ["Some page", "EN:Foo", "en:", ":Foo", "en_us:Foo"] {
            assert_eq!(
                tags(&[("wikipedia", bad)]),
                format!("osmt:wikipedia \"{bad}\";\n"),
                "{bad}"
            );
        }
        // `wikidata` wins when a key has both words, and a wikidata value is no article
        assert_eq!(
            tags(&[("wikipedia:wikidata", "en:Foo")]),
            "osmt:wikipedia:wikidata \"en:Foo\";\n"
        );
    }
}
