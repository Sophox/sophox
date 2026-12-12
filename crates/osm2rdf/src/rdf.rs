//! The RDF (Turtle) encoding of OSM objects, as the production Python importer (`osm2rdf/osmutils.py`,
//! `RdfHandler.py` and `RdfFileHandler.py`) writes it. It knows nothing about where objects come from, so a SPARQL
//! update mode can use it as well.

use std::fmt::Write as _;

use geo::Geometry;
use osmflow::Member;

use crate::str_builder::{StringBuf, XsdBoolean, XsdDateTime, XsdPoint, XsdRelMember, XsdStr};
use crate::utils::{Element, ElementInfo};

//noinspection HttpUrlsUsage
pub static PREFIXES: &[&str] = &[
    // Wikidata
    "prefix wd: <http://www.wikidata.org/entity/>",
    "prefix xsd: <http://www.w3.org/2001/XMLSchema#>",
    "prefix geo: <http://www.opengis.net/ont/geosparql#>",
    "prefix schema: <http://schema.org/>",
    // OSM
    "prefix osmroot: <https://www.openstreetmap.org>",
    "prefix osmnode: <https://www.openstreetmap.org/node/>",
    "prefix osmway: <https://www.openstreetmap.org/way/>",
    "prefix osmrel: <https://www.openstreetmap.org/relation/>",
    "prefix osmt: <https://wiki.openstreetmap.org/wiki/Key:>",
    "prefix osmm: <https://www.openstreetmap.org/meta/>",
];

/// A point in degrees, as the Python importer writes `osmm:loc`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

/// The text at the start of every file: the prefixes, one per line as `@prefix wd: <...> .`, and an empty line.
pub fn file_header() -> String {
    let mut header = String::new();
    for prefix in PREFIXES {
        writeln!(header, "@{prefix} .").unwrap();
    }
    header.push('\n');
    header
}

/// The statement ending a file, with the latest modification time seen so far, or `None` for a time not after the year
/// 2000, such as the epoch, which means that no object had one. Unlike the Python importer's, it ends with a newline, so
/// that files can be concatenated.
pub fn date_modified_trailer(milli_timestamp: i64) -> Option<String> {
    // 2001-01-01T00:00:00Z
    if milli_timestamp < 978_307_200_000 {
        return None;
    }
    Some(format!(
        "\nosmroot: schema:dateModified {} .\n",
        XsdDateTime(milli_timestamp)
    ))
}

/// Why a way has no `osmm:loc`, worded as the Python importer (pyosmium + shapely) words it in production.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocError {
    /// A node of the way has no location.
    InvalidLocation,
    /// A line needs two different points.
    TooFewPoints,
}

impl LocError {
    fn message(self, way_id: i64) -> String {
        match self {
            LocError::InvalidLocation => "invalid location (InvalidLocationError)".to_string(),
            LocError::TooFewPoints => {
                format!("need at least two points for linestring (way_id={way_id}) (RuntimeError)")
            }
        }
    }
}

/// The statements of a node, or `None` for a node without tags, which is not stored.
///
/// Like the Python importer, a node whose only tags are skipped ones (`created_by`) is stored with its metadata but
/// without `osmm:loc`.
pub fn node<'t>(
    tags: impl Iterator<Item = (&'t str, &'t str)>,
    loc: LatLon,
    info: &ElementInfo,
) -> Option<StringBuf> {
    let mut tags = tags.peekable();
    tags.peek()?;
    let mut value = StringBuf::default();
    value.add_tags(tags);
    if !value.is_empty() {
        value.add_value(
            "osmm:loc",
            XsdPoint {
                lat: loc.lat,
                lon: loc.lon,
            },
        );
    }
    Some(value.finalize(Element::Node, info))
}

/// What became of a geometry given to [`way`] or [`relation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryText {
    /// There was none.
    Absent,
    /// It was written, as WKT of this many bytes.
    Written(usize),
    /// Its WKT would have been this many bytes, over the maximum, so it was left out.
    TooLarge(usize),
}

/// The statements of a way. `loc` is the point on the way, or why there is none. `geometry` is the way's full
/// geometry, which becomes a node of its own, the `geo:hasGeometry` of the way, unless its WKT is over `max_geometry`
/// bytes.
pub fn way<'t>(
    id: i64,
    tags: impl Iterator<Item = (&'t str, &'t str)>,
    is_closed: bool,
    loc: Option<Result<LatLon, LocError>>,
    geometry: Option<&Geometry<f64>>,
    max_geometry: usize,
    info: &ElementInfo,
) -> (StringBuf, GeometryText) {
    let mut value = StringBuf::default();
    value.add_tags(tags);
    value.add_value("osmm:isClosed", XsdBoolean(is_closed));
    add_loc(&mut value, id, loc);
    finish(value, Element::Way, id, geometry, max_geometry, |v| {
        v.finalize(Element::Way, info)
    })
}

/// The predicates of the statements of an object that depend on where its nodes are, which [`geometry_part`] makes. The
/// link to the geometry node is one of them, and the geometry node's own `geo:asWKT` is not: it has a subject of its own.
pub const GEOMETRY_PREDICATES: [&str; 3] = ["osmm:loc", "osmm:loc:error", "geo:hasGeometry"];

/// Only the statements of a way or relation that depend on where its nodes are: its `osmm:loc` (for a way, or why it
/// has none), the link to its geometry, and the geometry node. An update that moved the nodes replaces just these,
/// as the object's tags and members did not change. They are the same as in [`way`] and [`relation`], without the
/// rest; the text is empty if there is nothing to say.
pub fn geometry_part(
    element: Element,
    id: i64,
    loc: Option<Result<LatLon, LocError>>,
    geometry: Option<&Geometry<f64>>,
    max_geometry: usize,
) -> (StringBuf, GeometryText) {
    let mut value = StringBuf::default();
    add_loc(&mut value, id, loc);
    finish(
        value,
        element,
        id,
        geometry,
        max_geometry,
        StringBuf::end_statement,
    )
}

/// Adds the point of a way or relation, or why a way has none.
fn add_loc(value: &mut StringBuf, id: i64, loc: Option<Result<LatLon, LocError>>) {
    match loc {
        Some(Ok(p)) => value.add_value(
            "osmm:loc",
            XsdPoint {
                lat: p.lat,
                lon: p.lon,
            },
        ),
        Some(Err(e)) => value.add_value("osmm:loc:error", XsdStr(&e.message(id))),
        None => {}
    }
}

/// Ends the object's statements with `end`, with the link to its geometry in them if there is one, and then the
/// geometry's, unless it is over `max_geometry` bytes.
fn finish(
    mut value: StringBuf,
    element: Element,
    id: i64,
    geometry: Option<&Geometry<f64>>,
    max_geometry: usize,
    end: impl FnOnce(StringBuf) -> StringBuf,
) -> (StringBuf, GeometryText) {
    let Some(geometry) = geometry else {
        return (end(value), GeometryText::Absent);
    };
    let mut node = StringBuf::default();
    let len = node.add_geometry_node(element, id, geometry);
    if len > max_geometry {
        return (end(value), GeometryText::TooLarge(len));
    }
    value.add_has_geometry(element, id);
    let mut value = end(value);
    value.push_str(&node);
    (value, GeometryText::Written(len))
}

/// The statements of a relation. Each member gives two: the relation `osmm:has` the member, and the member's role,
/// which is also written when empty:
///
/// ```text
/// osmrel:123  osmm:has    osmway:456
/// osmrel:123  osmway:456  "inner"
/// ```
///
/// `geometry` is as for [`way`].
pub fn relation<'t, 'm>(
    id: i64,
    tags: impl Iterator<Item = (&'t str, &'t str)>,
    members: impl Iterator<Item = Member<'m>>,
    loc: Option<LatLon>,
    geometry: Option<&Geometry<f64>>,
    max_geometry: usize,
    info: &ElementInfo,
) -> (StringBuf, GeometryText) {
    let mut value = StringBuf::default();
    value.add_tags(tags);
    for member in members {
        value.add_value("osmm:has", XsdRelMember(&member));
        value.add_value(XsdRelMember(&member), XsdStr(member.role));
    }
    add_loc(&mut value, id, loc.map(Ok));
    finish(value, Element::Relation, id, geometry, max_geometry, |v| {
        v.finalize(Element::Relation, info)
    })
}

#[cfg(test)]
mod tests {
    use geo::LineString;
    use osmflow::MemberType;

    use super::*;

    const INFO: ElementInfo<'static> = ElementInfo {
        is_deleted: false,
        version: 3,
        user: "a \"user\"",
        milli_timestamp: 1_388_534_400_123,
        changeset: 77,
    };
    const META: &str = "osmm:type \"n\";\nosmm:version \"3\"^^xsd:integer;\nosmm:user \"a \\\"user\\\"\";\nosmm:timestamp \"2014-01-01T00:00:00Z\"^^xsd:dateTime;\nosmm:changeset \"77\"^^xsd:integer.\n";

    #[test]
    fn header_lists_prefixes_with_a_space_before_the_dot() {
        let header = file_header();
        assert!(header.starts_with("@prefix wd: <http://www.wikidata.org/entity/> .\n"));
        assert!(header.ends_with("@prefix osmm: <https://www.openstreetmap.org/meta/> .\n\n"));
        assert_eq!(header.lines().count(), PREFIXES.len() + 1);
    }

    #[test]
    fn trailer_needs_a_time_after_2000() {
        assert_eq!(
            date_modified_trailer(1_388_534_400_000).unwrap(),
            "\nosmroot: schema:dateModified \"2014-01-01T00:00:00Z\"^^xsd:dateTime .\n"
        );
        assert_eq!(date_modified_trailer(0), None);
        // the last second of 2000
        assert_eq!(date_modified_trailer(978_307_199_000), None);
        assert!(date_modified_trailer(978_307_200_000).is_some());
    }

    #[test]
    fn nodes() {
        let loc = LatLon { lat: 1.0, lon: 1.4 };
        let tagged = node([("amenity", "pub")].into_iter(), loc, &INFO).unwrap();
        assert_eq!(
            tagged.buf,
            format!("osmt:amenity \"pub\";\nosmm:loc \"Point(1.4 1.0)\"^^geo:wktLiteral;\n{META}")
        );
        // no tags: not stored
        assert!(node(std::iter::empty(), loc, &INFO).is_none());
        // only a skipped tag: stored, as the Python importer does, but with no location
        let created_by = node([("created_by", "x")].into_iter(), loc, &INFO).unwrap();
        assert_eq!(created_by.buf, META);
    }

    #[test]
    fn ways() {
        let loc = LatLon { lat: 2.0, lon: 1.0 };
        let way = |is_closed, loc| {
            way(
                7,
                [("highway", "x")].into_iter(),
                is_closed,
                loc,
                None,
                usize::MAX,
                &INFO,
            )
            .0
            .buf
        };
        let tail = META.replace("\"n\"", "\"w\"");
        assert_eq!(
            way(true, Some(Ok(loc))),
            format!(
                "osmt:highway \"x\";\nosmm:isClosed \"true\"^^xsd:boolean;\nosmm:loc \"Point(1.0 2.0)\"^^geo:wktLiteral;\n{tail}"
            )
        );
        assert_eq!(
            way(false, Some(Err(LocError::InvalidLocation))),
            format!(
                "osmt:highway \"x\";\nosmm:isClosed \"false\"^^xsd:boolean;\nosmm:loc:error \"invalid location (InvalidLocationError)\";\n{tail}"
            )
        );
        assert_eq!(
            way(false, Some(Err(LocError::TooFewPoints))),
            format!(
                "osmt:highway \"x\";\nosmm:isClosed \"false\"^^xsd:boolean;\nosmm:loc:error \"need at least two points for linestring (way_id=7) (RuntimeError)\";\n{tail}"
            )
        );
        // no location asked for
        assert_eq!(
            way(false, None),
            format!("osmt:highway \"x\";\nosmm:isClosed \"false\"^^xsd:boolean;\n{tail}")
        );
    }

    #[test]
    fn geometry_is_a_node_of_its_own_with_a_full_iri() {
        let tail = META.replace("\"n\"", "\"w\"");
        let line: Geometry<f64> = LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]).into();
        let (way, text) = way(
            7,
            [("highway", "x")].into_iter(),
            false,
            None,
            Some(&line),
            usize::MAX,
            &INFO,
        );
        assert_eq!(text, GeometryText::Written("LINESTRING(0 0,1 1)".len()));
        assert_eq!(
            way.buf,
            format!(
                "osmt:highway \"x\";\nosmm:isClosed \"false\"^^xsd:boolean;\ngeo:hasGeometry <https://www.openstreetmap.org/geom/way/7>;\n{tail}<https://www.openstreetmap.org/geom/way/7>\ngeo:asWKT \"LINESTRING(0 0,1 1)\"^^geo:wktLiteral.\n"
            )
        );
        let empty: Geometry<f64> = geo::MultiPolygon::<f64>::new(vec![]).into();
        let (rel, _) = relation(
            9,
            std::iter::empty(),
            std::iter::empty(),
            None,
            Some(&empty),
            usize::MAX,
            &INFO,
        );
        assert!(rel.buf.starts_with(
            "geo:hasGeometry <https://www.openstreetmap.org/geom/relation/9>;\nosmm:type \"r\""
        ));
        assert!(rel.buf.ends_with(
            "<https://www.openstreetmap.org/geom/relation/9>\ngeo:asWKT \"MULTIPOLYGON EMPTY\"^^geo:wktLiteral.\n"
        ));
    }

    #[test]
    fn a_geometry_over_the_maximum_is_left_out_with_its_link() {
        let line: Geometry<f64> = LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]).into();
        let wkt_len = "LINESTRING(0 0,1 1)".len();
        let make = |max| {
            way(
                7,
                [("highway", "x")].into_iter(),
                false,
                None,
                Some(&line),
                max,
                &INFO,
            )
        };
        let (kept, text) = make(wkt_len);
        assert_eq!(text, GeometryText::Written(wkt_len));
        assert!(kept.buf.contains("geo:hasGeometry"));
        let (left_out, text) = make(wkt_len - 1);
        assert_eq!(text, GeometryText::TooLarge(wkt_len));
        let (without, _) = way(
            7,
            [("highway", "x")].into_iter(),
            false,
            None,
            None,
            0,
            &INFO,
        );
        assert_eq!(left_out.buf, without.buf);
    }

    #[test]
    fn relations_have_a_role_statement_for_every_member_even_empty() {
        let members = [
            Member {
                kind: MemberType::Way,
                id: 20,
                role: "outer",
            },
            Member {
                kind: MemberType::Node,
                id: 5,
                role: "",
            },
            Member {
                kind: MemberType::Relation,
                id: 6,
                role: "a\"b",
            },
        ];
        let (rel, _) = relation(
            9,
            [("type", "x")].into_iter(),
            members.into_iter(),
            Some(LatLon { lat: 1.0, lon: 2.0 }),
            None,
            usize::MAX,
            &INFO,
        );
        assert_eq!(
            rel.buf,
            format!(
                "osmt:type \"x\";\nosmm:has osmway:20;\nosmway:20 \"outer\";\nosmm:has osmnode:5;\nosmnode:5 \"\";\nosmm:has osmrel:6;\nosmrel:6 \"a\\\"b\";\nosmm:loc \"Point(2.0 1.0)\"^^geo:wktLiteral;\n{}",
                META.replace("\"n\"", "\"r\"")
            )
        );
    }

    #[test]
    fn missing_metadata_is_written_as_osmium_gives_it() {
        let info = ElementInfo::default();
        let n = node(
            [("a", "b")].into_iter(),
            LatLon { lat: 0.0, lon: 0.0 },
            &info,
        )
        .unwrap();
        assert!(n.buf.ends_with(
            "osmm:version \"0\"^^xsd:integer;\nosmm:user \"\";\nosmm:timestamp \"1970-01-01T00:00:00Z\"^^xsd:dateTime;\nosmm:changeset \"0\"^^xsd:integer.\n"
        ));
    }

    #[test]
    fn a_geometry_part_has_only_the_geometry_predicates() {
        let line: Geometry<f64> = LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]).into();
        let loc = Some(Err(LocError::TooFewPoints));
        let (part, _) = geometry_part(Element::Way, 7, loc, Some(&line), usize::MAX);
        let statements = part.buf.lines().take_while(|l| !l.starts_with('<'));
        let predicates: Vec<_> = statements.map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(predicates, GEOMETRY_PREDICATES[1..]);
        assert!(part.buf.ends_with("^^geo:wktLiteral.\n"));
        // nothing to say: no statements
        let (none, _) = geometry_part(Element::Relation, 9, None, None, usize::MAX);
        assert!(none.is_empty());
    }
}
