//! The SPARQL UPDATE requests that bring a triple store up to date with changed OSM objects.
//!
//! An [`Update`] collects objects whose statements are replaced, and writes them as one request: first the old
//! statements are deleted, by subject, then the new ones inserted. A request can be sent again, as when an update is
//! repeated after a crash, and leaves the store as it was after the first: what it deletes is found by subject, not by
//! the statements the store had, and what it inserts replaces exactly that.

use std::fmt::Write as _;

use crate::rdf::{self, GEOMETRY_PREDICATES};
use crate::str_builder::XsdGeometryIri;
use crate::utils::Element;

/// Statements are added to a request until it is this large, in bytes, which the subjects to delete count towards, so
/// that a request stays a size the store reads in a moment. One object larger than this makes a request of its own.
const MAX_REQUEST_BYTES: usize = 4 << 20;

/// What each subject to delete adds to a request, about.
const SUBJECT_BYTES: usize = 40;

/// The objects of one SPARQL UPDATE request: whose statements to replace, and with what.
#[derive(Debug, Default)]
pub struct Update {
    /// Subjects that lose every statement.
    replaced: Vec<String>,
    /// Subjects that lose only the statements that depend on geometry.
    geometry_replaced: Vec<String>,
    /// Whether the time of the last change is replaced, with the statement in `insert`.
    modified: bool,
    /// The new statements, as Turtle.
    insert: String,
}

impl Update {
    /// Replaces the statements of an object with `text`, which is what [`render`](crate::render) makes of it, or removes
    /// them for a deleted object, or a node that has no tags. A way or relation has a geometry node as well, which is
    /// replaced with it.
    pub fn replace(&mut self, element: Element, id: i64, text: Option<&str>) {
        self.replaced.push(format!("{element}:{id}"));
        if element != Element::Node {
            self.replaced.push(XsdGeometryIri(element, id).to_string());
        }
        self.insert(element, id, text.unwrap_or_default());
    }

    /// Replaces only the statements of a way or relation that depend on geometry, with `text`: those of
    /// [`geometry_part`](rdf::geometry_part). The tags and members stay as they are. The text may be empty, if the
    /// object has no geometry now.
    pub fn replace_geometry(&mut self, element: Element, id: i64, text: &str) {
        self.geometry_replaced.push(format!("{element}:{id}"));
        self.replaced.push(XsdGeometryIri(element, id).to_string());
        self.insert(element, id, text);
    }

    /// Replaces the time of the latest change, `osmroot: schema:dateModified`, with `milli_timestamp`, unless it is
    /// too early to be a real time (see [`rdf::date_modified_trailer`]).
    pub fn replace_modified(&mut self, milli_timestamp: i64) {
        if let Some(statement) = rdf::date_modified_trailer(milli_timestamp) {
            self.modified = true;
            self.insert.push_str(&statement);
        }
    }

    fn insert(&mut self, element: Element, id: i64, text: &str) {
        if !text.is_empty() {
            writeln!(self.insert, "{element}:{id}").unwrap();
            self.insert.push_str(text);
        }
    }

    /// Whether nothing is to be replaced.
    pub fn is_empty(&self) -> bool {
        self.replaced.is_empty() && self.geometry_replaced.is_empty() && !self.modified
    }

    /// Whether the request is large enough: it should be sent before more is added.
    pub fn is_full(&self) -> bool {
        let subjects = self.replaced.len() + self.geometry_replaced.len();
        self.insert.len() + subjects * SUBJECT_BYTES >= MAX_REQUEST_BYTES
    }

    /// The request: the prefixes, the deletes, and the insert, which a store runs in this order. An empty update has
    /// no request, and gives none.
    pub fn to_sparql(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut operations = Vec::new();
        if !self.replaced.is_empty() {
            operations.push(format!(
                "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{ {} }} ?s ?p ?o }}",
                self.replaced.join(" ")
            ));
        }
        if !self.geometry_replaced.is_empty() {
            operations.push(format!(
                "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{ {} }} VALUES ?p {{ {} }} ?s ?p ?o }}",
                self.geometry_replaced.join(" "),
                GEOMETRY_PREDICATES.join(" ")
            ));
        }
        if self.modified {
            operations.push("DELETE WHERE { osmroot: schema:dateModified ?t }".to_owned());
        }
        if !self.insert.is_empty() {
            operations.push(format!("INSERT DATA {{\n{}}}", self.insert));
        }
        let mut sparql = rdf::PREFIXES.join("\n");
        sparql.push('\n');
        sparql.push_str(&operations.join(" ;\n"));
        Some(sparql)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_update_has_no_request() {
        let mut update = Update::default();
        assert!(update.is_empty() && update.to_sparql().is_none());
        // a time that is too early is not a change
        update.replace_modified(0);
        assert!(update.is_empty());
    }

    #[test]
    fn replacing_objects_deletes_their_subjects_then_inserts() {
        let mut update = Update::default();
        update.replace(Element::Node, 1, Some("osmt:a \"b\".\n"));
        update.replace(Element::Way, 2, Some("osmm:type \"w\".\n"));
        update.replace(Element::Relation, 3, None);
        let sparql = update.to_sparql().unwrap();
        assert!(sparql.starts_with("prefix wd: <http://www.wikidata.org/entity/>\n"));
        let operations = sparql.split_once("prefix osmm: <https://www.openstreetmap.org/meta/>\n");
        assert_eq!(
            operations.unwrap().1,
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
        update.replace_modified(1_388_534_400_000);
        let sparql = update.to_sparql().unwrap();
        let operations = sparql.split_once("meta/>\n").unwrap().1;
        assert_eq!(
            operations,
            "DELETE { ?s ?p ?o } WHERE { VALUES ?s { <https://www.openstreetmap.org/geom/way/2> \
             <https://www.openstreetmap.org/geom/relation/3> } ?s ?p ?o } ;\n\
             DELETE { ?s ?p ?o } WHERE { VALUES ?s { osmway:2 osmrel:3 } \
             VALUES ?p { osmm:loc osmm:loc:error geo:hasGeometry } ?s ?p ?o } ;\n\
             DELETE WHERE { osmroot: schema:dateModified ?t } ;\n\
             INSERT DATA {\nosmway:2\nosmm:loc \"Point(1.0 2.0)\"^^geo:wktLiteral.\n\
             \nosmroot: schema:dateModified \"2014-01-01T00:00:00Z\"^^xsd:dateTime .\n}"
        );
    }

    #[test]
    fn a_request_is_full_at_its_maximum_size() {
        let mut update = Update::default();
        update.replace(Element::Node, 1, Some("x"));
        assert!(!update.is_full());
        update.replace(Element::Node, 2, Some(&"x".repeat(MAX_REQUEST_BYTES)));
        assert!(update.is_full());
    }
}
