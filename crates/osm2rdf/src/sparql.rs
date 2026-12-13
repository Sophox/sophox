//! The SPARQL UPDATE request that brings a triple store up to date with one batch of changed OSM objects.
//!
//! An [`Update`] collects the objects whose statements are replaced, and writes them as one request: the old
//! statements are deleted, by subject, then the new ones inserted, and last the time of the latest change and a marker
//! of the batch are replaced. A store applies a request in one go, so the marker is there only if the rest is.
//!
//! The request is not atomic, however: one that fails midway, without a crash of the store, can leave part of itself in
//! the store's memory, which a later update publishes. Sending it again can then leave triples that it deleted, or
//! duplicates of those it inserted, as QLever keeps its inserts and deletes of triples that are already there or gone.
//! The marker is what keeps a batch that went through from being sent again.

use std::fmt::Write as _;

use osmflow_state::Applied;
use osmflow_state::osmflow::Timestamp;

use crate::rdf::{self, GEOMETRY_PREDICATES};
use crate::str_builder::XsdGeometryIri;
use crate::utils::Element;

/// The predicate of the marker, on `osmroot:`: `"<state id>:<revision>:<sequence>"` of the last batch the store has.
const MARKER: &str = "osmroot: osmm:applied";

/// The statements of an object, with the inserts that SPARQL cannot read as they are.
#[derive(Debug, Default)]
struct Computed {
    /// The statements to insert, with the variables for the values: `osmnode:1 osmt:name ?v0 .`
    templates: String,
    /// What makes the values: `BIND(CONCAT("a\\", "uAx") AS ?v0)`
    binds: String,
}

/// The objects of a SPARQL UPDATE request: whose statements to replace, and with what.
#[derive(Debug, Default)]
pub struct Update {
    /// Subjects that lose every statement.
    replaced: Vec<String>,
    /// Subjects that lose only the statements that depend on geometry.
    geometry_replaced: Vec<String>,
    /// The new statements, as Turtle.
    insert: String,
    /// Statements with a value that is inserted by an expression.
    computed: Computed,
    /// The statement of the time of the latest change, if it is replaced.
    modified: Option<String>,
    /// The value of the marker, if it is replaced.
    marker: Option<String>,
}

impl Update {
    /// Replaces the statements of an object with `text`, which is what [`render`](crate::render) makes of it, or removes
    /// them for a deleted object, or a node that has no tags. A way or relation has a geometry node as well, which is
    /// replaced with it.
    pub fn replace(&mut self, element: Element, id: i64, text: Option<&str>) {
        let subject = format!("{element}:{id}");
        self.insert(&subject, text.unwrap_or_default());
        self.replaced.push(subject);
        if element != Element::Node {
            self.replaced.push(XsdGeometryIri(element, id).to_string());
        }
    }

    /// Replaces only the statements of a way or relation that depend on geometry, with `text`: those of
    /// [`geometry_part`](rdf::geometry_part). The tags and members stay as they are. The text may be empty, if the
    /// object has no geometry now.
    pub fn replace_geometry(&mut self, element: Element, id: i64, text: &str) {
        let subject = format!("{element}:{id}");
        self.insert(&subject, text);
        self.geometry_replaced.push(subject);
        self.replaced.push(XsdGeometryIri(element, id).to_string());
    }

    /// Replaces the time of the latest change, `osmroot: schema:dateModified`, with `milli_timestamp`, unless it is
    /// too early to be a real time (see [`rdf::date_modified_trailer`]).
    pub fn replace_modified(&mut self, milli_timestamp: i64) {
        self.modified = rdf::date_modified_trailer(milli_timestamp);
    }

    /// Replaces the marker with the batch that this request is.
    pub fn replace_marker(&mut self, applied: Applied) {
        self.marker = Some(format!("\"{}\"", format_applied(applied)));
    }

    fn insert(&mut self, subject: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.contains("\\u") || text.contains("\\U") {
            self.computed
                .insert_escaped(subject, text, &mut self.insert);
        } else {
            writeln!(self.insert, "{subject}").unwrap();
            self.insert.push_str(text);
        }
    }

    /// The request: the prefixes, the deletes, the inserts, and the time and the marker, which a store runs in this
    /// order.
    pub fn to_sparql(&self) -> String {
        let mut operations = Vec::new();
        if !self.replaced.is_empty() {
            operations.push(format!(
                "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{ {} }} ?s ?p ?o }}",
                self.replaced.join(" ")
            ));
        }
        if !self.geometry_replaced.is_empty() {
            // The same lookup by subject as above, then a filter. Two VALUES clauses against `?s ?p ?o` made the pinned
            // QLever scan the whole planet index (a 12.4 GB allocation for 1,960 moved ways and relations).
            operations.push(format!(
                "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{ {} }} ?s ?p ?o FILTER(?p IN ({})) }}",
                self.geometry_replaced.join(" "),
                GEOMETRY_PREDICATES.join(", ")
            ));
        }
        if !self.insert.is_empty() {
            operations.push(format!("INSERT DATA {{\n{}}}", self.insert));
        }
        if !self.computed.templates.is_empty() {
            operations.push(format!(
                "INSERT {{\n{}}} WHERE {{\n{}}}",
                self.computed.templates, self.computed.binds
            ));
        }
        if let Some(modified) = &self.modified {
            operations.push("DELETE WHERE { osmroot: schema:dateModified ?t }".to_owned());
            operations.push(format!("INSERT DATA {{{modified}}}"));
        }
        if let Some(marker) = &self.marker {
            operations.push(format!("DELETE WHERE {{ {MARKER} ?m }}"));
            operations.push(format!("INSERT DATA {{ {MARKER} {marker} }}"));
        }
        let mut sparql = rdf::PREFIXES.join("\n");
        sparql.push('\n');
        sparql.push_str(&operations.join(" ;\n"));
        sparql
    }
}

impl Computed {
    /// Adds the statements of `text`, which have the subject `subject` and then more subjects of their own, to `data`,
    /// except for the literals that cannot be in `INSERT DATA`.
    ///
    /// SPARQL reads `\uXXXX` and `\UXXXXXXXX` in a request before it reads anything else, in a literal as well, and
    /// `\\u` is no exception: a value with a backslash and then a `u` or `U`, which [`XsdStr`](crate::str_builder::XsdStr)
    /// writes as `\\u`, would be taken for the start of a character, which it is not. Such a literal is made by an
    /// expression instead, of parts that none has a backslash before a `u` or `U`.
    ///
    /// Each statement is a line, `predicate object;`, and the last of an object ends with a `.`: the metadata, which
    /// is not a string with such a value, is always last, and so is the WKT of a geometry node.
    fn insert_escaped(&mut self, subject: &str, text: &str, data: &mut String) {
        let mut subject = subject;
        writeln!(data, "{subject}").unwrap();
        for line in text.lines() {
            let Some((predicate, rest)) = line.split_once(' ') else {
                // The subject of the geometry node, on a line of its own
                subject = line;
                writeln!(data, "{line}").unwrap();
                continue;
            };
            let (object, end) = rest.split_at(rest.len() - 1);
            match concat_expression(object) {
                Some(expression) => {
                    debug_assert_eq!(
                        end, ";",
                        "a string with a backslash is not the last statement"
                    );
                    let n = self.templates.lines().count();
                    writeln!(self.templates, "{subject} {predicate} ?v{n} .").unwrap();
                    writeln!(self.binds, "BIND({expression} AS ?v{n})").unwrap();
                }
                None => writeln!(data, "{line}").unwrap(),
            }
        }
    }
}

/// An expression that makes the literal `object` (as `"text"`, `"text"^^type` or `"text"@lang`), if it has a `\u` or
/// `\U` that SPARQL would read as a character: it is cut before each `u` or `U` that follows an even number of
/// backslashes, as `\\u`. An odd number is the `\u0001` that [`XsdStr`](crate::str_builder::XsdStr) writes for a
/// control character, which is to be read.
fn concat_expression(object: &str) -> Option<String> {
    let body = object.strip_prefix('"')?;
    let mut chars = body.char_indices();
    let end = loop {
        match chars.next()? {
            (_, '\\') => {
                chars.next();
            }
            (i, '"') => break i,
            _ => {}
        }
    };
    let (body, suffix) = (&body[..end], &body[end + 1..]);

    let mut parts = Vec::new();
    let (mut from, mut backslashes) = (0, 0);
    for (i, c) in body.char_indices() {
        if matches!(c, 'u' | 'U') && backslashes > 0 && backslashes % 2 == 0 {
            parts.push(&body[from..i]);
            from = i;
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(&body[from..]);

    let concat = format!(
        "CONCAT({})",
        parts
            .iter()
            .map(|part| format!("\"{part}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Some(if let Some(datatype) = suffix.strip_prefix("^^") {
        format!("STRDT({concat}, {datatype})")
    } else if let Some(language) = suffix.strip_prefix('@') {
        format!("STRLANG({concat}, \"{language}\")")
    } else {
        concat
    })
}

/// The marker as a Turtle statement, to end a document that an index is made from: what an UPDATE of the batch `applied`
/// leaves in the store (see [`Update::replace_marker`]), so that `update` goes on from the next diff.
pub fn marker_statement(applied: Applied) -> String {
    format!("\n{MARKER} \"{}\" .\n", format_applied(applied))
}

/// The query for the marker: none if the store has none.
pub fn marker_query() -> String {
    let mut query = rdf::PREFIXES.join("\n");
    write!(query, "\nSELECT ?m WHERE {{ {MARKER} ?m }}").unwrap();
    query
}

/// The marker from the tab-separated result of [`marker_query`]: none if there is no row, an error with what was found
/// if the result is not the header `?m` and at most one value `"<state id>:<revision>:<sequence>"`: a marker of
/// two numbers, from before the sequence was recorded, is an error that says to import again.
pub fn parse_marker(result: &str) -> Result<Option<Applied>, String> {
    let malformed = || format!("the marker is not `<state id>:<revision>:<sequence>`: {result:?}");
    let mut rows = result.lines();
    if rows.next() != Some("?m") {
        return Err(malformed());
    }
    let mut rows = rows.filter(|row| !row.is_empty());
    let Some(row) = rows.next() else {
        return Ok(None);
    };
    if rows.next().is_some() {
        return Err(malformed());
    }
    let value = row
        .strip_prefix('"')
        .and_then(|row| row.strip_suffix('"'))
        .ok_or_else(malformed)?;
    parse_applied(value).map(Some).map_err(|error| match error {
        AppliedError::OldFormat => {
            format!("the marker {value:?} is of an old format, without the sequence: import again")
        }
        AppliedError::Malformed => malformed(),
    })
}

/// The query for the time of the latest change that the store has, `osmroot: schema:dateModified`: what an import
/// leaves, and a batch replaces.
pub fn date_modified_query() -> String {
    let mut query = rdf::PREFIXES.join("\n");
    query.push_str("\nSELECT ?d WHERE { osmroot: schema:dateModified ?d }");
    query
}

/// The time from the tab-separated result of [`date_modified_query`]: none if there is no row, the latest if there are
/// several, and an error with what was found if the result is not the header `?d` and times, to the second and in UTC,
/// with or without the `Z`: `"<time>"^^<xsd:dateTime>`, or the time alone, which is how QLever writes a dateTime in this
/// format.
///
/// An index built from several Turtle files has several times: each file ends with the latest time seen so far, so the
/// last one written has the latest of all. A batch replaces them all with one.
pub fn parse_date_modified(result: &str) -> Result<Option<Timestamp>, String> {
    let malformed = || format!("the time of the latest change is not a dateTime: {result:?}");
    let mut rows = result.lines();
    if rows.next() != Some("?d") {
        return Err(malformed());
    }
    let mut latest = None;
    for row in rows.filter(|row| !row.is_empty()) {
        let time = match row.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').ok_or_else(malformed)?.0,
            None => row.trim(),
        };
        let time: Timestamp = format!("{}Z", time.trim_end_matches('Z'))
            .parse()
            .map_err(|_| malformed())?;
        latest = latest.max(Some(time));
    }
    Ok(latest)
}

/// What a batch is as the marker and the in-flight file write it: `<state id>:<revision>:<sequence>`.
pub fn format_applied(applied: Applied) -> String {
    format!("{}:{}:{}", applied.id, applied.revision, applied.sequence)
}

/// Why a text is not [`format_applied`]'s.
#[derive(Debug, PartialEq, Eq)]
pub enum AppliedError {
    /// Two numbers, as before the sequence was recorded.
    OldFormat,
    Malformed,
}

/// The batch that [`format_applied`] wrote.
pub fn parse_applied(value: &str) -> Result<Applied, AppliedError> {
    let mut parts = value.splitn(3, ':');
    let (Some(id), Some(revision), Some(sequence)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(if value.split(':').count() == 2 {
            AppliedError::OldFormat
        } else {
            AppliedError::Malformed
        });
    };
    let malformed = |_| AppliedError::Malformed;
    Ok(Applied {
        id: id.parse().map_err(malformed)?,
        revision: revision.parse().map_err(malformed)?,
        sequence: sequence.parse().map_err(malformed)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::str_builder::XsdStr;

    const PREFIXED: &str = "prefix osmm: <https://www.openstreetmap.org/meta/>\n";

    fn operations(update: &Update) -> String {
        update
            .to_sparql()
            .split_once(PREFIXED)
            .unwrap()
            .1
            .to_owned()
    }

    #[test]
    fn replacing_objects_deletes_their_subjects_then_inserts() {
        let mut update = Update::default();
        update.replace(Element::Node, 1, Some("osmt:a \"b\".\n"));
        update.replace(Element::Way, 2, Some("osmm:type \"w\".\n"));
        update.replace(Element::Relation, 3, None);
        assert!(
            update
                .to_sparql()
                .starts_with("prefix wd: <http://www.wikidata.org/entity/>\n")
        );
        assert_eq!(
            operations(&update),
            "DELETE { ?s ?p ?o } WHERE { VALUES ?s { osmnode:1 osmway:2 \
             <https://www.openstreetmap.org/geom/way/2> osmrel:3 <https://www.openstreetmap.org/geom/relation/3> } \
             ?s ?p ?o } ;\n\
             INSERT DATA {\nosmnode:1\nosmt:a \"b\".\nosmway:2\nosmm:type \"w\".\n}"
        );
    }

    #[test]
    fn a_geometry_replaces_only_what_depends_on_it() {
        let mut update = Update::default();
        update.replace_geometry(
            Element::Way,
            2,
            "osmm:loc \"Point(1.0 2.0)\"^^geo:wktLiteral.\n",
        );
        update.replace_geometry(Element::Relation, 3, "");
        assert_eq!(
            operations(&update),
            "DELETE { ?s ?p ?o } WHERE { VALUES ?s { <https://www.openstreetmap.org/geom/way/2> \
             <https://www.openstreetmap.org/geom/relation/3> } ?s ?p ?o } ;\n\
             DELETE { ?s ?p ?o } WHERE { VALUES ?s { osmway:2 osmrel:3 } \
             ?s ?p ?o FILTER(?p IN (osmm:loc, osmm:loc:error, geo:hasGeometry)) } ;\n\
             INSERT DATA {\nosmway:2\nosmm:loc \"Point(1.0 2.0)\"^^geo:wktLiteral.\n}"
        );
    }

    #[test]
    fn the_time_and_the_marker_are_replaced_last() {
        let mut update = Update::default();
        update.replace(Element::Node, 1, None);
        // a time that is too early is not a change
        update.replace_modified(0);
        update.replace_marker(Applied {
            id: -7,
            revision: 12,
            sequence: 345,
        });
        assert_eq!(
            operations(&update).split_once(" ;\n").unwrap().1,
            "DELETE WHERE { osmroot: osmm:applied ?m } ;\nINSERT DATA { osmroot: osmm:applied \"-7:12:345\" }"
        );
        update.replace_modified(1_388_534_400_000);
        let sparql = operations(&update);
        assert!(sparql.contains(
            " ;\nDELETE WHERE { osmroot: schema:dateModified ?t } ;\n\
             INSERT DATA {\nosmroot: schema:dateModified \"2014-01-01T00:00:00Z\"^^xsd:dateTime .\n} ;\n\
             DELETE WHERE { osmroot: osmm:applied ?m }"
        ));
    }

    #[test]
    fn the_marker_is_read_back() {
        assert_eq!(parse_marker("?m\n"), Ok(None));
        assert_eq!(
            parse_marker("?m\n\"-7:12:345\"\n"),
            Ok(Some(Applied {
                id: -7,
                revision: 12,
                sequence: 345
            }))
        );
        for bad in [
            "?m\n\"x\"\n",
            "?m\n\"1:2:\"\n",
            "?m\n\"1:2:3:4\"\n",
            "?m\n\"1:2:3\"\n\"1:2:4\"\n",
            "?m\n3:4:5\n",
            "?m\n\"\"1:2:3\"\"\n",
            "?x\n\"1:2:3\"\n",
            "\"1:2:3\"\n",
        ] {
            assert!(
                parse_marker(bad).unwrap_err().contains("not `<state id>"),
                "{bad}"
            );
        }
        assert!(marker_query().ends_with("SELECT ?m WHERE { osmroot: osmm:applied ?m }"));
    }

    #[test]
    fn the_time_of_the_latest_change_is_read_back() {
        let xsd = "^^<http://www.w3.org/2001/XMLSchema#dateTime>";
        let time = Timestamp::from_secs(1_388_534_400);
        assert_eq!(parse_date_modified("?d\n"), Ok(None));
        for written in ["2014-01-01T00:00:00", "2014-01-01T00:00:00Z"] {
            assert_eq!(
                parse_date_modified(&format!("?d\n\"{written}\"{xsd}\n")),
                Ok(Some(time))
            );
            // As QLever answers
            assert_eq!(
                parse_date_modified(&format!("?d\n{written}\n")),
                Ok(Some(time))
            );
        }
        // An index built from several files: the latest wins, whatever the order
        let later = Timestamp::from_secs(1_388_534_400 + 26);
        assert_eq!(
            parse_date_modified("?d\n2014-01-01T00:00:26Z\n2014-01-01T00:00:00Z\n"),
            Ok(Some(later))
        );
        assert_eq!(
            parse_date_modified("?d\n2014-01-01T00:00:00Z\n2014-01-01T00:00:26Z\n"),
            Ok(Some(later))
        );
        for bad in [
            "?d\n\"soon\"\n",
            "?d\n2014-01-01T00:00:00Z\nsoon\n",
            "?d\n2014\n",
            "?x\n\"2014-01-01T00:00:00\"\n",
        ] {
            assert!(
                parse_date_modified(bad)
                    .unwrap_err()
                    .contains("not a dateTime"),
                "{bad}"
            );
        }
        assert!(
            date_modified_query().ends_with("SELECT ?d WHERE { osmroot: schema:dateModified ?d }")
        );
    }

    #[test]
    fn a_marker_without_the_sequence_is_refused() {
        let error = parse_marker("?m\n\"-7:12\"\n").unwrap_err();
        assert!(error.contains("import again"), "{error}");
    }

    #[test]
    fn the_marker_of_a_document_is_the_marker_of_an_update() {
        let applied = Applied {
            id: -7,
            revision: 3,
            sequence: 30,
        };
        let statement = marker_statement(applied);
        assert_eq!(statement, "\nosmroot: osmm:applied \"-7:3:30\" .\n");
        let mut update = Update::default();
        update.replace_marker(applied);
        assert!(
            update
                .to_sparql()
                .contains("osmroot: osmm:applied \"-7:3:30\" }")
        );
    }

    #[test]
    fn the_marker_written_is_the_marker_read() {
        let applied = Applied {
            id: i64::MIN,
            revision: u64::MAX - 1,
            sequence: u64::MAX,
        };
        let mut update = Update::default();
        update.replace_marker(applied);
        let written = update.marker.unwrap();
        assert_eq!(parse_marker(&format!("?m\n{written}\n")), Ok(Some(applied)));
    }

    #[test]
    fn a_backslash_before_a_u_is_inserted_by_an_expression() {
        let tags = [
            ("name", "uni\\u0041x"),
            ("note", "ends with \\"),
            ("emoji", "\\U0001F600 \\\\u0041 \u{1}\\u"),
            ("plain", "a\\b"),
        ];
        let mut text = String::new();
        for (key, value) in tags {
            writeln!(text, "osmt:{key} {};", XsdStr(value)).unwrap();
        }
        text.push_str("osmm:changeset \"1\"^^xsd:integer.\n");
        let mut update = Update::default();
        update.replace(Element::Node, 5, Some(&text));
        assert_eq!(
            operations(&update),
            "DELETE { ?s ?p ?o } WHERE { VALUES ?s { osmnode:5 } ?s ?p ?o } ;\n\
             INSERT DATA {\nosmnode:5\nosmt:note \"ends with \\\\\";\nosmt:plain \"a\\\\b\";\n\
             osmm:changeset \"1\"^^xsd:integer.\n} ;\n\
             INSERT {\nosmnode:5 osmt:name ?v0 .\nosmnode:5 osmt:emoji ?v1 .\n} WHERE {\n\
             BIND(CONCAT(\"uni\\\\\", \"u0041x\") AS ?v0)\n\
             BIND(CONCAT(\"\\\\\", \"U0001F600 \\\\\\\\\", \"u0041 \\u0001\\\\\", \"u\") AS ?v1)\n}"
        );
    }

    #[test]
    fn only_a_backslash_before_a_u_cuts_a_literal() {
        let cut = |value| concat_expression(&XsdStr(value).to_string());
        assert_eq!(cut("plain \\ \\n u"), None);
        // the `\u0001` for a control character is for SPARQL to read
        assert_eq!(cut("\u{1}u\u{1f}"), None);
        assert_eq!(cut("a\\ub").unwrap(), "CONCAT(\"a\\\\\", \"ub\")");
        assert_eq!(
            concat_expression("\"a\\\\ub\"^^xsd:string").unwrap(),
            "STRDT(CONCAT(\"a\\\\\", \"ub\"), xsd:string)"
        );
        assert_eq!(
            concat_expression("\"a\\\\ub\"@en").unwrap(),
            "STRLANG(CONCAT(\"a\\\\\", \"ub\"), \"en\")"
        );
    }
}
