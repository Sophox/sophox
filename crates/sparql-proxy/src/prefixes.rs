//! Adds `PREFIX` declarations for the well-known prefixes a query uses but doesn't declare.
//!
//! Blazegraph read these from a server-side `prefixes.conf`. QLever has no such setting, so the proxy does it.

use std::borrow::Cow;
use std::collections::HashSet;

/// The prefixes every Sophox query may use without declaring them.
pub const PREFIXES: &[(&str, &str)] = &[
    // OpenStreetMap data
    ("osmroot", "https://www.openstreetmap.org"),
    ("osmnode", "https://www.openstreetmap.org/node/"),
    ("osmway", "https://www.openstreetmap.org/way/"),
    ("osmrel", "https://www.openstreetmap.org/relation/"),
    ("osmgeom", "https://www.openstreetmap.org/geom/"),
    ("osmm", "https://www.openstreetmap.org/meta/"),
    ("osmt", "https://wiki.openstreetmap.org/wiki/Key:"),
    // The OSM wiki's own Wikibase (data items)
    ("osmd", "http://wiki.openstreetmap.org/entity/"),
    ("osmdt", "http://wiki.openstreetmap.org/prop/direct/"),
    ("osmds", "http://wiki.openstreetmap.org/entity/statement/"),
    ("osmp", "http://wiki.openstreetmap.org/prop/"),
    ("osmdref", "http://wiki.openstreetmap.org/reference/"),
    ("osmdv", "http://wiki.openstreetmap.org/value/"),
    ("osmps", "http://wiki.openstreetmap.org/prop/statement/"),
    (
        "osmpsv",
        "http://wiki.openstreetmap.org/prop/statement/value/",
    ),
    (
        "osmpsn",
        "http://wiki.openstreetmap.org/prop/statement/value-normalized/",
    ),
    ("osmpq", "http://wiki.openstreetmap.org/prop/qualifier/"),
    (
        "osmpqv",
        "http://wiki.openstreetmap.org/prop/qualifier/value/",
    ),
    (
        "osmpqn",
        "http://wiki.openstreetmap.org/prop/qualifier/value-normalized/",
    ),
    ("osmpr", "http://wiki.openstreetmap.org/prop/reference/"),
    (
        "osmprv",
        "http://wiki.openstreetmap.org/prop/reference/value/",
    ),
    (
        "osmprn",
        "http://wiki.openstreetmap.org/prop/reference/value-normalized/",
    ),
    ("osmdno", "http://wiki.openstreetmap.org/prop/novalue/"),
    (
        "osmdata",
        "http://wiki.openstreetmap.org/wiki/Special:EntityData/",
    ),
    // Wikidata, for federated queries
    ("wd", "http://www.wikidata.org/entity/"),
    ("wdt", "http://www.wikidata.org/prop/direct/"),
    ("wds", "http://www.wikidata.org/entity/statement/"),
    ("p", "http://www.wikidata.org/prop/"),
    ("wdref", "http://www.wikidata.org/reference/"),
    ("wdv", "http://www.wikidata.org/value/"),
    ("ps", "http://www.wikidata.org/prop/statement/"),
    ("psv", "http://www.wikidata.org/prop/statement/value/"),
    (
        "psn",
        "http://www.wikidata.org/prop/statement/value-normalized/",
    ),
    ("pq", "http://www.wikidata.org/prop/qualifier/"),
    ("pqv", "http://www.wikidata.org/prop/qualifier/value/"),
    (
        "pqn",
        "http://www.wikidata.org/prop/qualifier/value-normalized/",
    ),
    ("pr", "http://www.wikidata.org/prop/reference/"),
    ("prv", "http://www.wikidata.org/prop/reference/value/"),
    (
        "prn",
        "http://www.wikidata.org/prop/reference/value-normalized/",
    ),
    ("wdno", "http://www.wikidata.org/prop/novalue/"),
    ("wdata", "http://www.wikidata.org/wiki/Special:EntityData/"),
    ("wikibase", "http://wikiba.se/ontology#"),
    ("bd", "http://www.bigdata.com/rdf#"),
    // Standard vocabularies
    ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
    ("rdfs", "http://www.w3.org/2000/01/rdf-schema#"),
    ("xsd", "http://www.w3.org/2001/XMLSchema#"),
    ("owl", "http://www.w3.org/2002/07/owl#"),
    ("skos", "http://www.w3.org/2004/02/skos/core#"),
    ("prov", "http://www.w3.org/ns/prov#"),
    ("schema", "http://schema.org/"),
    // GeoSPARQL and QLever extensions
    ("geo", "http://www.opengis.net/ont/geosparql#"),
    ("geof", "http://www.opengis.net/def/function/geosparql/"),
    ("uom", "http://www.opengis.net/def/uom/OGC/1.0/"),
    ("qlss", "https://qlever.cs.uni-freiburg.de/spatialSearch/"),
    ("ql", "http://qlever.cs.uni-freiburg.de/builtin-functions/"),
];

fn lookup(prefix: &str) -> Option<&'static str> {
    PREFIXES
        .iter()
        .find(|(p, _)| *p == prefix)
        .map(|(_, iri)| *iri)
}

/// Returns the query with `PREFIX` lines prepended for every known prefix it uses without declaring.
/// Unknown prefixes are left alone, so QLever reports them as usual.
#[must_use]
pub fn add_missing_prefixes(query: &str) -> Cow<'_, str> {
    let usage = scan(query);
    let mut missing: Vec<_> = usage
        .used
        .iter()
        .filter(|p| !usage.declared.contains(*p))
        .filter_map(|p| lookup(p).map(|iri| (*p, iri)))
        .collect();
    if missing.is_empty() {
        return Cow::Borrowed(query);
    }
    // Keep the output stable regardless of the order of use.
    missing.sort_unstable();
    let mut out = String::with_capacity(query.len() + missing.len() * 48);
    for (prefix, iri) in missing {
        out.push_str("PREFIX ");
        out.push_str(prefix);
        out.push_str(": <");
        out.push_str(iri);
        out.push_str(">\n");
    }
    out.push_str(query);
    Cow::Owned(out)
}

#[derive(Default, Debug)]
struct Usage<'q> {
    declared: HashSet<&'q str>,
    used: HashSet<&'q str>,
}

/// A small SPARQL lexer: just enough to find prefixed names outside comments, strings and IRIs.
fn scan(query: &str) -> Usage<'_> {
    let bytes = query.as_bytes();
    let mut usage = Usage::default();
    // Set after the `PREFIX` keyword, so the next prefixed name is recorded as a declaration.
    let mut declaring = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'#' => i = skip_until_eol(bytes, i),
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'<' => i = skip_iri(bytes, i),
            // Variables, and language tags such as @en
            b'?' | b'$' | b'@' => i = skip_name(bytes, i + 1),
            _ if is_name_start(b) || b == b':' => {
                let start = i;
                let end = skip_name(bytes, i);
                if end < bytes.len() && bytes[end] == b':' {
                    let prefix = &query[start..end];
                    // `_:` starts a blank node label, not a prefixed name.
                    if prefix != "_" {
                        if declaring {
                            usage.declared.insert(prefix);
                        } else {
                            usage.used.insert(prefix);
                        }
                    }
                    declaring = false;
                    // Skip the local part, which may contain colons and escapes.
                    i = skip_local(bytes, end + 1);
                } else {
                    declaring = query[start..end].eq_ignore_ascii_case("PREFIX");
                    i = end.max(start + 1);
                }
            }
            _ => i += 1,
        }
    }
    usage
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') || b >= 0x80
}

/// Skips a name; a trailing `.` ends a triple and is not part of the name.
fn skip_name(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_name_char(bytes[i]) {
        i += 1;
    }
    while i > 0 && bytes[i - 1] == b'.' {
        i -= 1;
    }
    i
}

/// Skips the local part of a prefixed name, which may also contain `:`, `%xx` and `\` escapes.
fn skip_local(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b':' | b'%' => i += 1,
            b if is_name_char(b) => i += 1,
            _ => break,
        }
    }
    let end = i.min(bytes.len());
    let mut j = end;
    while j > 0 && bytes[j - 1] == b'.' {
        j -= 1;
    }
    j
}

fn skip_until_eol(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_string(bytes: &[u8], i: usize) -> usize {
    let quote = bytes[i];
    let long = bytes.len() >= i + 3 && bytes[i + 1] == quote && bytes[i + 2] == quote;
    let mut j = if long { i + 3 } else { i + 1 };
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b if b == quote => {
                if !long {
                    return j + 1;
                }
                if bytes.len() >= j + 3 && bytes[j + 1] == quote && bytes[j + 2] == quote {
                    return j + 3;
                }
                j += 1;
            }
            // A short string cannot span lines; stop so a stray quote doesn't hide the rest of the query.
            b'\n' | b'\r' if !long => return j,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// Skips `<iri>`. A `<` that doesn't start an IRI (whitespace before the closing `>`) is the less-than operator.
fn skip_iri(bytes: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'>' => return j + 1,
            b' ' | b'\t' | b'\n' | b'\r' | b'<' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`' => {
                return i + 1;
            }
            _ => j += 1,
        }
    }
    i + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn added(query: &str) -> Vec<&str> {
        let out = add_missing_prefixes(query);
        let out: &'static str = Box::leak(out.into_owned().into_boxed_str());
        out.lines()
            .take_while(|l| l.starts_with("PREFIX "))
            .map(|l| l["PREFIX ".len()..].split(':').next().unwrap())
            .collect()
    }

    #[test]
    fn leaves_complete_queries_untouched() {
        let q =
            "PREFIX osmt: <https://wiki.openstreetmap.org/wiki/Key:>\nSELECT * { ?s osmt:name ?o }";
        assert!(matches!(add_missing_prefixes(q), Cow::Borrowed(_)));
        let q = "SELECT * { ?s <http://example.org/p> ?o }";
        assert!(matches!(add_missing_prefixes(q), Cow::Borrowed(_)));
    }

    #[test]
    fn adds_used_prefixes_sorted() {
        let q = "SELECT ?n WHERE { ?s osmt:amenity 'cafe'; osmm:loc ?loc; osmt:name ?n . }";
        assert_eq!(added(q), ["osmm", "osmt"]);
        assert!(add_missing_prefixes(q).ends_with(q));
    }

    #[test]
    fn declared_prefix_wins_even_with_another_iri() {
        let q = "prefix osmt: <http://example.org/>\nSELECT * { ?s osmt:x ?o ; rdfs:label ?l }";
        assert_eq!(added(q), ["rdfs"]);
    }

    #[test]
    fn ignores_comments_strings_iris_and_variables() {
        let q = r#"#defaultView:Map{"hide":["?loc"]}
# osmt:name in a comment
SELECT ?wd:x WHERE {
  ?s <https://example.org/a:b> "osmm:loc" ; ?p 'xsd:int' .
  BIND("""long
  geo:wktLiteral""" AS ?x)
  ?s ?p "x"@en-us .
}"#;
        assert_eq!(added(q), Vec::<&str>::new());
    }

    #[test]
    fn handles_datatypes_lang_tags_and_less_than() {
        let q = "SELECT * { ?s osmm:loc ?l . FILTER(?v < 3 && ?l != \"Point(1 2)\"^^geo:wktLiteral) BIND(1<2 AS ?b) }";
        assert_eq!(added(q), ["geo", "osmm"]);
        let q = "SELECT * { ?s wdt:P31 ?o . FILTER(?a <?b) ?o schema:name ?n }";
        assert_eq!(added(q), ["schema", "wdt"]);
    }

    #[test]
    fn local_parts_with_colons_dots_and_escapes() {
        let q = "SELECT * { osmroot:\\/task\\/1 ?p ?o . osmway:123 osmt:addr:street ?x. ?x osmt:name.en ?y . }";
        assert_eq!(added(q), ["osmroot", "osmt", "osmway"]);
    }

    #[test]
    fn blank_nodes_and_unknown_prefixes_are_left_alone() {
        let q = "SELECT * { _:b osmm:type ?t . ?s foo:bar ?o . [] :x ?y }";
        assert_eq!(added(q), ["osmm"]);
    }

    #[test]
    fn functions_and_services() {
        let q = "SELECT * { SERVICE <https://query.wikidata.org/sparql> { ?i wdt:P31 wd:Q5 } \
                 ?a osmm:loc ?g . FILTER(geof:distance(?g, ?h) <= 1) }";
        assert_eq!(added(q), ["geof", "osmm", "wd", "wdt"]);
    }

    #[test]
    fn unterminated_string_does_not_hide_the_rest() {
        let q = "SELECT * { ?s osmt:name \"it's\n ?s osmm:type 'n' }";
        assert_eq!(added(q), ["osmm", "osmt"]);
    }

    #[test]
    fn every_prefix_is_unique() {
        let mut seen = HashSet::new();
        for (p, _) in PREFIXES {
            assert!(seen.insert(p), "duplicate prefix {p}");
        }
    }
}
