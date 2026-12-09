//! Rendering one OSM object as RDF statements, with its locations and full geometry: the entry points both the PBF
//! converter ([`crate::parser`]) and an updater that reads osmChange files use.
//!
//! The functions take plain data: the ID, the tags as an iterator of `(key, value)`, the node IDs of a way or the
//! [`Member`]s of a relation, and the object's [`ElementInfo`]. That is what osmflow's PBF blocks give, and also its
//! osmChange objects ([`osmflow::osc::Node`], [`Way`](osmflow::osc::Way) and [`Relation`](osmflow::osc::Relation)).
//! What else the object needs (node locations, the nodes of member ways) comes from a [`Lookup`], which the caller
//! implements over its own storage: a node store, or the state of an updater.
//!
//! | Object   | Statements                                                                                          |
//! |----------|-----------------------------------------------------------------------------------------------------|
//! | node     | [`node`]: tags, `osmm:loc`; no geometry node                                                        |
//! | way      | [`way`]: `osmm:loc`; a `POLYGON` if closed and its tags make it an area, else a `LINESTRING`         |
//! | relation | [`relation`]: `osmm:loc`; a (multi)polygon for `multipolygon` and `boundary`, else a collection      |
//!
//! A geometry that cannot be built, because a node or a member way is missing or its rings do not close, is left out
//! of the statements and reported in [`Rendered::geometry`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use geo::{Coord, Geometry, GeometryCollection, LineString, Point, Polygon};
use osmflow::nodes::NodeReader;
use osmflow::{AreaRules, GeometryError, Location, Locator, Member, MemberType};

use crate::geom::{interior_point, relation_loc};
use crate::rdf::{self, LatLon, LocError};
use crate::str_builder::StringBuf;
use crate::utils::{Element, ElementInfo, Stats};

/// What a conversion does.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Gives ways an `osmm:loc`, a point on the way.
    pub way_geo: bool,
    /// Gives relations an `osmm:loc`, as `updateRelLoc.py` does.
    pub add_rel_loc: bool,
    /// Gives ways and relations a full geometry, the WKT of a `geo:hasGeometry` node.
    pub geometry: bool,
    /// A geometry whose WKT is longer than this many bytes is left out. `usize::MAX` leaves none out.
    pub max_geometry_bytes: usize,
}

/// The size of a geometry's WKT that [`Rendered::tally`] warns about: most programs reading it are not made for more.
pub const HUGE_GEOMETRY_BYTES: usize = 64 << 20;

impl Options {
    /// Whether node locations are looked up at all.
    pub fn needs_nodes(&self) -> bool {
        self.way_geo || self.add_rel_loc || self.geometry
    }
}

/// What rendering ways and relations needs to know besides the object itself.
pub trait Lookup {
    /// The location of a node, if known.
    fn node(&self, id: i64) -> Option<Location>;

    /// The IDs of the nodes of a way, in order, if the way is known. Only ways that are members of relations are
    /// looked up.
    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>>;

    /// The `osmm:loc` point of a way that a relation has as a member, if it has one. Relations' locations are made of
    /// these. The default makes it from the way's nodes; an implementation that has the points already can return
    /// them.
    fn way_point(&self, id: i64) -> Option<LatLon> {
        let nodes = self.way_nodes(id)?;
        interior_point(&line_string(self, &nodes).ok()?).ok()
    }
}

/// A [`Lookup`] in memory, for tests and small data.
#[derive(Debug, Default, Clone)]
pub struct MemoryLookup {
    nodes: HashMap<i64, Location>,
    ways: HashMap<i64, Vec<i64>>,
}

impl MemoryLookup {
    pub fn add_node(&mut self, id: i64, location: Location) {
        self.nodes.insert(id, location);
    }

    pub fn add_way(&mut self, id: i64, nodes: Vec<i64>) {
        self.ways.insert(id, nodes);
    }
}

impl Lookup for MemoryLookup {
    fn node(&self, id: i64) -> Option<Location> {
        self.nodes.get(&id).copied()
    }

    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>> {
        self.ways.get(&id).map(|n| Cow::Borrowed(n.as_slice()))
    }
}

/// Why an object has no geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeomError {
    /// A node has no location: it is not in the data, as when a way leaves an extract.
    MissingNode(i64),
    /// A member way of a multipolygon is not known.
    MissingWay(i64),
    /// None of the nodes and ways that a relation has as members is known.
    NoMembers,
    /// A line needs two different locations.
    TooFewNodes,
    /// The member ways join into no closed ring that covers an area.
    NoRing,
    /// The WKT would be this many bytes, which is over the maximum of [`Options::max_geometry_bytes`].
    TooLarge(usize),
}

impl GeomError {
    /// Whether it is for lack of data, as in an extract, and not because of what the object is.
    pub fn is_missing_data(self) -> bool {
        matches!(
            self,
            Self::MissingNode(_) | Self::MissingWay(_) | Self::NoMembers
        )
    }
}

impl From<GeometryError> for GeomError {
    fn from(e: GeometryError) -> Self {
        match e {
            GeometryError::MissingNode(id) => Self::MissingNode(id),
            GeometryError::TooFewNodes => Self::TooFewNodes,
            GeometryError::NotClosed | GeometryError::NoRing => Self::NoRing,
        }
    }
}

/// The statements of an object, and what was found out while making them.
#[derive(Debug)]
pub struct Rendered {
    pub element: Element,
    pub id: i64,
    /// The statements, as `osmm:type "n";`, one per line, the last ending with a `.`, and for an object with a geometry,
    /// the geometry node's after them.
    pub text: StringBuf,
    /// The `osmm:loc` point of a way or relation, or why a way has none. Present if it was written, or asked for.
    pub loc: Option<Result<LatLon, LocError>>,
    /// `None` if no geometry was asked for, or a relation has no members that can have one; `Some(Ok)` if it was
    /// written; `Some(Err)` if it could not be built, and is left out.
    pub geometry: Option<Result<(), GeomError>>,
    /// The length of the WKT, written or not, or 0 if there is no geometry.
    pub geometry_bytes: usize,
    /// A collection that is written without some members, which are not in the data. A multipolygon with a missing
    /// way has no geometry at all instead, as the area would be wrong.
    pub geometry_partial: bool,
}

impl Rendered {
    /// Counts the object's locations and geometry, which the caller got `opts` for, in `stats`.
    pub fn tally(&self, opts: &Options, stats: &mut Stats) {
        match (self.element, self.loc) {
            (Element::Way, Some(Err(_))) if opts.way_geo => stats.way_loc_errors += 1,
            (Element::Relation, Some(Ok(_))) => stats.rel_locs += 1,
            _ => {}
        }
        match self.geometry {
            Some(Ok(())) => stats.geometries += 1,
            Some(Err(GeomError::TooLarge(_))) => stats.geometry_too_large += 1,
            Some(Err(e)) if e.is_missing_data() => stats.geometry_missing_data += 1,
            Some(Err(_)) => stats.geometry_invalid += 1,
            None => {}
        }
        stats.geometry_partial += u64::from(self.geometry_partial);
        if self.geometry_bytes > HUGE_GEOMETRY_BYTES {
            log::warn!(
                "The geometry of {} {} is {} MB of WKT{}",
                self.element,
                self.id,
                self.geometry_bytes >> 20,
                if opts.max_geometry_bytes < self.geometry_bytes {
                    ", and is left out"
                } else {
                    ""
                }
            );
        }
        if self.geometry_bytes as u64 > stats.largest_geometry_bytes {
            stats.largest_geometry_bytes = self.geometry_bytes as u64;
            stats.largest_geometry = Some((self.element, self.id));
        }
    }
}

/// The statements of a node, or `None` for a node without tags, which is not stored.
pub fn node<'t>(
    tags: impl Iterator<Item = (&'t str, &'t str)>,
    location: Location,
    info: &ElementInfo,
) -> Option<StringBuf> {
    let loc = LatLon {
        lat: location.lat_degrees(),
        lon: location.lon_degrees(),
    };
    rdf::node(tags, loc, info)
}

/// The statements of a way, with its nodes' locations from `lookup`.
///
/// `need_loc` asks for the point of the way in [`Rendered::loc`] even if it is not written (without `opts.way_geo`),
/// because relations that have the way as a member use it.
pub fn way<'t>(
    id: i64,
    tags: impl Iterator<Item = (&'t str, &'t str)> + Clone,
    refs: &[i64],
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
    need_loc: bool,
    info: &ElementInfo,
) -> Rendered {
    let is_closed = !refs.is_empty() && refs.first() == refs.last();
    let area = opts.geometry && is_area_way(tags.clone());
    let (loc, geometry) = way_parts(refs, area, lookup, opts, need_loc);
    let (text, text_geometry) = rdf::way(
        id,
        tags,
        is_closed,
        written_loc(opts, loc),
        geometry.as_ref().and_then(|g| g.as_ref().ok()),
        opts.max_geometry_bytes,
        info,
    );
    way_rendered(id, text, text_geometry, loc, geometry)
}

/// Only the statements of a way that depend on where its nodes are (`osmm:loc`, the link to its geometry, and the
/// geometry node), for a way whose nodes moved and whose tags are not at hand. `area` is whether its tags make a closed
/// way an area, which the state keeps: [`is_area_way`] tells it from the tags. They are the statements [`way`] makes
/// of the same way, without the rest.
pub fn way_geometry_part(
    id: i64,
    refs: &[i64],
    area: bool,
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
) -> Rendered {
    let (loc, geometry) = way_parts(refs, area, lookup, opts, false);
    let (text, text_geometry) = rdf::geometry_part(
        Element::Way,
        id,
        written_loc(opts, loc),
        geometry.as_ref().and_then(|g| g.as_ref().ok()),
        opts.max_geometry_bytes,
    );
    way_rendered(id, text, text_geometry, loc, geometry)
}

/// A way's point, or why it has none, if it was asked for.
type WayLoc = Option<Result<LatLon, LocError>>;

/// A way's geometry, if it was asked for.
type WayGeometry = Option<Result<Geometry<f64>, GeomError>>;

/// The point of a way and its geometry, which every way's statements are made from.
fn way_parts(
    refs: &[i64],
    area: bool,
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
    need_loc: bool,
) -> (WayLoc, WayGeometry) {
    let want_loc = opts.way_geo || need_loc;
    // The line is only made if something needs it
    let line = (want_loc || opts.geometry).then(|| line_string(lookup, refs));
    let loc = if want_loc {
        line.as_ref().map(|line| match line {
            Ok(line) => interior_point(line),
            Err(GeomError::MissingNode(_)) => Err(LocError::InvalidLocation),
            Err(_) => Err(LocError::TooFewPoints),
        })
    } else {
        None
    };
    let geometry = if opts.geometry {
        line.map(|line| line.map(|line| way_shape(line, area)))
    } else {
        None
    };
    (loc, geometry)
}

/// The point of a way as written: `loc` is also made for relations that need it, without being written.
fn written_loc(opts: &Options, loc: WayLoc) -> WayLoc {
    if opts.way_geo { loc } else { None }
}

fn way_rendered(
    id: i64,
    text: StringBuf,
    text_geometry: rdf::GeometryText,
    loc: WayLoc,
    geometry: WayGeometry,
) -> Rendered {
    let (geometry, geometry_bytes) = outcome(geometry.map(|g| g.map(|_| false)), text_geometry);
    Rendered {
        element: Element::Way,
        id,
        text,
        loc,
        geometry,
        geometry_bytes,
        geometry_partial: false,
    }
}

/// The statements of a relation, with the locations of its members and the nodes of its member ways from `lookup`.
pub fn relation<'t, 'm>(
    id: i64,
    tags: impl Iterator<Item = (&'t str, &'t str)> + Clone,
    members: impl IntoIterator<Item = Member<'m>>,
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
    info: &ElementInfo,
) -> Rendered {
    let members: Vec<Member> = members.into_iter().collect();
    let area = opts.geometry && is_area_relation(tags.clone());
    let (loc, geometry) = relation_parts(&members, area, lookup, opts);
    let (text, text_geometry) = rdf::relation(
        id,
        tags,
        members.iter().copied(),
        loc,
        geometry
            .as_ref()
            .and_then(|g| g.as_ref().ok())
            .map(|(g, _)| g),
        opts.max_geometry_bytes,
        info,
    );
    relation_rendered(id, text, text_geometry, loc, geometry)
}

/// Only the statements of a relation that depend on where its members are (`osmm:loc`, the link to its geometry, and
/// the geometry node), for a relation whose members moved and whose tags are not at hand. `area` is whether it is a
/// `multipolygon` or `boundary`, which the state keeps: [`is_area_relation`] tells it from the tags. They are the
/// statements [`relation`] makes of the same relation, without the rest.
pub fn relation_geometry_part<'m>(
    id: i64,
    members: impl IntoIterator<Item = Member<'m>>,
    area: bool,
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
) -> Rendered {
    let members: Vec<Member> = members.into_iter().collect();
    let (loc, geometry) = relation_parts(&members, area, lookup, opts);
    let (text, text_geometry) = rdf::geometry_part(
        Element::Relation,
        id,
        loc.map(Ok),
        geometry
            .as_ref()
            .and_then(|g| g.as_ref().ok())
            .map(|(g, _)| g),
        opts.max_geometry_bytes,
    );
    relation_rendered(id, text, text_geometry, loc, geometry)
}

/// The point of a relation and its geometry, which every relation's statements are made from.
fn relation_parts(
    members: &[Member<'_>],
    area: bool,
    lookup: &(impl Lookup + ?Sized),
    opts: &Options,
) -> (Option<LatLon>, Option<RelationGeometry>) {
    let loc = if opts.add_rel_loc {
        relation_loc(members.iter().copied(), lookup)
    } else {
        None
    };
    let geometry = opts
        .geometry
        .then(|| relation_geometry(area, members, lookup))
        .flatten();
    (loc, geometry)
}

fn relation_rendered(
    id: i64,
    text: StringBuf,
    text_geometry: rdf::GeometryText,
    loc: Option<LatLon>,
    geometry: Option<RelationGeometry>,
) -> Rendered {
    let partial = matches!(geometry, Some(Ok((_, true))));
    let (geometry, geometry_bytes) = outcome(
        geometry.map(|g| g.map(|(_, partial)| partial)),
        text_geometry,
    );
    Rendered {
        element: Element::Relation,
        id,
        text,
        loc: loc.map(Ok),
        geometry,
        geometry_bytes,
        // A geometry that is left out is not partial
        geometry_partial: partial && matches!(geometry, Some(Ok(()))),
    }
}

/// What was built, and what was written of it.
fn outcome(
    built: Option<Result<bool, GeomError>>,
    text: rdf::GeometryText,
) -> (Option<Result<(), GeomError>>, usize) {
    match (built, text) {
        (Some(Ok(_)), rdf::GeometryText::Written(n)) => (Some(Ok(())), n),
        (Some(Ok(_)), rdf::GeometryText::TooLarge(n)) => (Some(Err(GeomError::TooLarge(n))), n),
        (Some(Err(e)), _) => (Some(Err(e)), 0),
        (Some(Ok(_)), rdf::GeometryText::Absent) | (None, _) => (None, 0),
    }
}

/// The rules that make a closed way an area.
static AREA_RULES: LazyLock<AreaRules> = LazyLock::new(AreaRules::default);

fn coord(location: Location) -> Coord<f64> {
    Coord {
        x: location.lon_degrees(),
        y: location.lat_degrees(),
    }
}

/// The line through the nodes of a way. Nodes at the same place as the one before are left out, as they are not a line
/// that is longer.
pub fn line_string(
    lookup: &(impl Lookup + ?Sized),
    refs: &[i64],
) -> Result<LineString<f64>, GeomError> {
    let mut coords: Vec<Coord<f64>> = Vec::with_capacity(refs.len());
    for &id in refs {
        let c = coord(lookup.node(id).ok_or(GeomError::MissingNode(id))?);
        if coords.last() != Some(&c) {
            coords.push(c);
        }
    }
    if coords.len() < 2 {
        return Err(GeomError::TooFewNodes);
    }
    Ok(LineString::new(coords))
}

/// Whether the tags of a way make it an area when it is closed, by osmflow's default [`AreaRules`], which the state of
/// an updater uses as well.
pub fn is_area_way<'t>(tags: impl Iterator<Item = (&'t str, &'t str)>) -> bool {
    AREA_RULES.is_area(tags)
}

/// Whether a relation is a `multipolygon` or `boundary`, which have an area for a geometry.
pub fn is_area_relation<'t>(mut tags: impl Iterator<Item = (&'t str, &'t str)>) -> bool {
    tags.any(|(k, v)| k == "type" && matches!(v, "multipolygon" | "boundary"))
}

/// A closed line of four nodes or more is a polygon if it is an `area`, else a line.
fn way_shape(line: LineString<f64>, area: bool) -> Geometry<f64> {
    if area && line.0.len() >= 4 && line.is_closed() {
        Polygon::new(line, Vec::new()).into()
    } else {
        line.into()
    }
}

/// Lets a [`Lookup`] serve osmflow's [`Locator`], which joins the ways of a multipolygon into rings.
struct LookupReader<'a, L: ?Sized>(&'a L);

impl<L: Lookup + ?Sized> NodeReader for LookupReader<'_, L> {
    fn get(&mut self, id: u64) -> Option<Location> {
        self.0.node(i64::try_from(id).ok()?)
    }
}

/// The roles of the member ways that make a multipolygon or boundary's rings. Other ways of a boundary, such as those
/// with a role of `label`, have nothing to do with its area.
fn is_ring_role(role: &str) -> bool {
    matches!(role, "outer" | "inner" | "")
}

/// A relation's geometry, and whether it lost members that are not known.
type RelationGeometry = Result<(Geometry<f64>, bool), GeomError>;

/// The geometry of a relation, if it can have one: for an `area` (`multipolygon` and `boundary`), the area made of its
/// ways; for the others, a collection of the points and lines of the members that are known, without relation members.
/// The flag is whether the collection lost members that are not known.
fn relation_geometry(
    area: bool,
    members: &[Member<'_>],
    lookup: &(impl Lookup + ?Sized),
) -> Option<RelationGeometry> {
    if area {
        return Some(multi_polygon(members, lookup).map(|g| (g, false)));
    }

    let mut parts: Vec<Geometry<f64>> = Vec::new();
    let mut candidates = 0;
    for m in members {
        match m.kind {
            MemberType::Node => {
                candidates += 1;
                if let Some(loc) = lookup.node(m.id) {
                    parts.push(Point::from(coord(loc)).into());
                }
            }
            MemberType::Way => {
                candidates += 1;
                if let Some(nodes) = lookup.way_nodes(m.id)
                    && let Ok(line) = line_string(lookup, &nodes)
                {
                    parts.push(line.into());
                }
            }
            MemberType::Relation => {}
        }
    }
    if parts.is_empty() {
        (candidates > 0).then_some(Err(GeomError::NoMembers))
    } else {
        let partial = parts.len() < candidates;
        Some(Ok((
            Geometry::GeometryCollection(GeometryCollection::new_from(parts)),
            partial,
        )))
    }
}

/// The area of the member ways of a multipolygon or boundary: a `POLYGON` if it is one, else a `MULTIPOLYGON`.
fn multi_polygon(
    members: &[Member<'_>],
    lookup: &(impl Lookup + ?Sized),
) -> Result<Geometry<f64>, GeomError> {
    let ways = members
        .iter()
        .filter(|m| m.kind == MemberType::Way && is_ring_role(m.role))
        .map(|m| lookup.way_nodes(m.id).ok_or(GeomError::MissingWay(m.id)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut locator = Locator::new(LookupReader(lookup));
    let mut area = locator.multi_polygon(ways.iter().map(|w| &**w))?;
    Ok(if area.0.len() == 1 {
        area.0.remove(0).into()
    } else {
        area.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTS: Options = Options {
        way_geo: true,
        add_rel_loc: true,
        geometry: true,
        max_geometry_bytes: usize::MAX,
    };
    const INFO: ElementInfo<'static> = ElementInfo {
        is_deleted: false,
        version: 1,
        user: "u",
        milli_timestamp: 0,
        changeset: 1,
    };

    /// Nodes 1 to 4 are the corners of a square, 5 to 8 of a smaller one inside it, and 9 and 10 are away from both.
    fn lookup() -> MemoryLookup {
        let mut l = MemoryLookup::default();
        let deg = |d: i32| d * 10_000_000;
        for (id, lon, lat) in [
            (1, 0, 0),
            (2, 10, 0),
            (3, 10, 10),
            (4, 0, 10),
            (5, 2, 2),
            (6, 4, 2),
            (7, 4, 4),
            (8, 2, 4),
            (9, 20, 20),
            (10, 21, 21),
        ] {
            l.add_node(id, Location::new(deg(lat), deg(lon)));
        }
        l.add_way(100, vec![1, 2, 3, 4, 1]); // outer ring, closed
        l.add_way(101, vec![5, 6, 7, 8, 5]); // inner ring, closed
        l.add_way(102, vec![1, 2, 3]); // the outer ring in two open halves
        l.add_way(103, vec![3, 4, 1]);
        l.add_way(104, vec![9, 10]);
        l.add_way(105, vec![1, 2, 99]); // a node that is missing
        l.add_way(106, vec![9, 9]); // one place only
        l.add_way(107, vec![1, 2, 99, 4, 1]); // a closed ring with a missing node
        l
    }

    fn way_wkt(tags: &[(&str, &str)], refs: &[i64]) -> Option<String> {
        let r = way(
            7,
            tags.iter().copied(),
            refs,
            &lookup(),
            &OPTS,
            false,
            &INFO,
        );
        wkt_of(&r)
    }

    fn relation_result(
        tags: &[(&str, &str)],
        members: &[(MemberType, i64, &str)],
        opts: &Options,
    ) -> Rendered {
        relation_result_with(tags, members, opts)
    }

    fn relation_result_with(
        tags: &[(&str, &str)],
        members: &[(MemberType, i64, &str)],
        opts: &Options,
    ) -> Rendered {
        let members = members
            .iter()
            .map(|&(kind, id, role)| Member { kind, id, role });
        relation(9, tags.iter().copied(), members, &lookup(), opts, &INFO)
    }

    fn wkt_of(r: &Rendered) -> Option<String> {
        let (_, rest) = r.text.buf.split_once("geo:asWKT \"")?;
        let (wkt, tail) = rest.split_once("\"^^geo:wktLiteral.\n")?;
        assert_eq!(tail, "", "the geometry node is last");
        assert!(!wkt.contains('\n'));
        Some(wkt.to_string())
    }

    #[test]
    fn nodes_have_no_geometry_node() {
        let text = node(
            [("amenity", "pub")].into_iter(),
            Location::new(10_000_000, 20_000_000),
            &INFO,
        )
        .unwrap();
        assert!(
            text.buf
                .contains("osmm:loc \"Point(2.0 1.0)\"^^geo:wktLiteral;")
        );
        assert!(!text.buf.contains("geo:hasGeometry") && !text.buf.contains("asWKT"));
    }

    #[test]
    fn closed_way_with_area_tags_is_a_polygon() {
        let r = way(
            100,
            [("building", "yes")].into_iter(),
            &[1, 2, 3, 4, 1],
            &lookup(),
            &OPTS,
            false,
            &INFO,
        );
        assert_eq!(wkt_of(&r).unwrap(), "POLYGON((0 0,10 0,10 10,0 10,0 0))");
        assert!(
            r.text
                .buf
                .contains("geo:hasGeometry <https://www.openstreetmap.org/geom/way/100>;\n")
        );
        assert!(
            r.text
                .buf
                .contains("\n<https://www.openstreetmap.org/geom/way/100>\ngeo:asWKT ")
        );
        // the existing point stays
        assert!(r.text.buf.contains("osmm:loc \"Point("));
        assert_eq!(r.geometry, Some(Ok(())));
    }

    #[test]
    fn closed_way_without_area_tags_is_a_line() {
        let ring = [1, 2, 3, 4, 1];
        let line = "LINESTRING(0 0,10 0,10 10,0 10,0 0)";
        assert_eq!(way_wkt(&[("highway", "residential")], &ring).unwrap(), line);
        assert_eq!(way_wkt(&[], &ring).unwrap(), line);
        // area=no overrides a tag that makes an area
        assert_eq!(
            way_wkt(&[("building", "yes"), ("area", "no")], &ring).unwrap(),
            line
        );
        assert_eq!(
            way_wkt(&[("highway", "pedestrian"), ("area", "yes")], &ring).unwrap(),
            "POLYGON((0 0,10 0,10 10,0 10,0 0))"
        );
    }

    #[test]
    fn open_way_is_a_line_whatever_its_tags() {
        assert_eq!(
            way_wkt(&[("building", "yes")], &[1, 2, 3]).unwrap(),
            "LINESTRING(0 0,10 0,10 10)"
        );
        // a ring of three nodes cannot be an area
        let mut l = lookup();
        l.add_way(1, vec![1, 2, 1]);
        let r = way(
            1,
            [("building", "yes")].into_iter(),
            &[1, 2, 1],
            &l,
            &OPTS,
            false,
            &INFO,
        );
        assert_eq!(wkt_of(&r).unwrap(), "LINESTRING(0 0,10 0,0 0)");
    }

    #[test]
    fn way_with_a_missing_node_has_no_geometry() {
        let r = way(
            7,
            [("building", "yes")].into_iter(),
            &[1, 2, 99],
            &lookup(),
            &OPTS,
            false,
            &INFO,
        );
        assert_eq!(r.geometry, Some(Err(GeomError::MissingNode(99))));
        assert!(!r.text.buf.contains("geo:hasGeometry") && !r.text.buf.contains("asWKT"));
        assert_eq!(r.loc, Some(Err(LocError::InvalidLocation)));
        assert!(r.text.buf.contains("osmm:loc:error"));
        let mut stats = Stats::default();
        r.tally(&OPTS, &mut stats);
        assert_eq!((stats.geometries, stats.geometry_missing_data), (0, 1));
        assert_eq!(stats.way_loc_errors, 1);

        // a line that is one place
        let r = way(
            7,
            std::iter::empty(),
            &[9, 9],
            &lookup(),
            &OPTS,
            false,
            &INFO,
        );
        assert_eq!(r.geometry, Some(Err(GeomError::TooFewNodes)));
        let mut stats = Stats::default();
        r.tally(&OPTS, &mut stats);
        assert_eq!(
            (stats.geometry_missing_data, stats.geometry_invalid),
            (0, 1)
        );
    }

    #[test]
    fn options_choose_what_is_written() {
        let tags = [("highway", "x")];
        let run = |opts: Options, need_loc| {
            way(
                1,
                tags.iter().copied(),
                &[1, 2],
                &lookup(),
                &opts,
                need_loc,
                &INFO,
            )
        };
        let both = run(OPTS, false);
        assert!(both.text.buf.contains("osmm:loc ") && both.text.buf.contains("asWKT"));

        let no_geometry = run(
            Options {
                geometry: false,
                ..OPTS
            },
            false,
        );
        assert!(
            no_geometry.text.buf.contains("osmm:loc ") && !no_geometry.text.buf.contains("WKT")
        );
        assert_eq!(no_geometry.geometry, None);

        // no point written, but kept for the relations that have the way
        let kept = run(
            Options {
                way_geo: false,
                geometry: false,
                ..OPTS
            },
            true,
        );
        assert!(!kept.text.buf.contains("osmm:loc"));
        assert!(matches!(kept.loc, Some(Ok(_))));
        let none = run(
            Options {
                way_geo: false,
                geometry: false,
                ..OPTS
            },
            false,
        );
        assert!(none.loc.is_none());
    }

    #[test]
    fn multipolygon_with_a_hole() {
        let r = relation_result(
            &[("type", "multipolygon")],
            &[
                (MemberType::Way, 100, "outer"),
                (MemberType::Way, 101, "inner"),
            ],
            &OPTS,
        );
        assert_eq!(
            wkt_of(&r).unwrap(),
            "POLYGON((0 10,0 0,10 0,10 10,0 10),(2 2,2 4,4 4,4 2,2 2))"
        );
        assert!(
            r.text
                .buf
                .contains("geo:hasGeometry <https://www.openstreetmap.org/geom/relation/9>;")
        );
        assert!(
            r.text
                .buf
                .contains("\n<https://www.openstreetmap.org/geom/relation/9>\ngeo:asWKT ")
        );
    }

    #[test]
    fn multipolygon_from_open_ways() {
        // two halves of the ring, in the other direction
        let r = relation_result(
            &[("type", "multipolygon")],
            &[
                (MemberType::Way, 103, "outer"),
                (MemberType::Way, 102, "outer"),
            ],
            &OPTS,
        );
        assert_eq!(wkt_of(&r).unwrap(), "POLYGON((0 10,0 0,10 0,10 10,0 10))");
    }

    #[test]
    fn several_rings_make_a_multipolygon() {
        let mut l = lookup();
        for (id, lon) in [(20, 30), (21, 33), (22, 33), (23, 30)] {
            l.add_node(
                id,
                Location::new((id as i32 - 20) / 2 * 30_000_000, lon * 10_000_000),
            );
        }
        l.add_way(110, vec![20, 21, 22, 23, 20]);
        let members = [
            Member {
                kind: MemberType::Way,
                id: 100,
                role: "outer",
            },
            Member {
                kind: MemberType::Way,
                id: 110,
                role: "outer",
            },
        ];
        let r = relation(
            9,
            [("type", "boundary")].into_iter(),
            members,
            &l,
            &OPTS,
            &INFO,
        );
        assert_eq!(
            wkt_of(&r).unwrap(),
            "MULTIPOLYGON(((0 10,0 0,10 0,10 10,0 10)),((30 3,30 0,33 0,33 3,30 3)))"
        );
    }

    #[test]
    fn multipolygon_failures_leave_the_geometry_out() {
        let ring = |ways: &[i64]| {
            let members: Vec<_> = ways
                .iter()
                .map(|&id| (MemberType::Way, id, "outer"))
                .collect();
            relation_result(&[("type", "multipolygon")], &members, &OPTS)
        };
        // a member way that is not known
        assert_eq!(
            ring(&[100, 404]).geometry,
            Some(Err(GeomError::MissingWay(404)))
        );
        // a closed ring with a node that is missing
        assert_eq!(ring(&[107]).geometry, Some(Err(GeomError::MissingNode(99))));
        // ways that do not close
        assert_eq!(ring(&[102]).geometry, Some(Err(GeomError::NoRing)));
        // no ways at all
        assert_eq!(ring(&[]).geometry, Some(Err(GeomError::NoRing)));
        let r = ring(&[102]);
        assert!(!r.text.buf.contains("geo:hasGeometry"));
        assert!(r.text.buf.contains("osmm:has osmway:102;"));
        let mut stats = Stats::default();
        ring(&[100, 404]).tally(&OPTS, &mut stats);
        r.tally(&OPTS, &mut stats);
        assert_eq!(
            (stats.geometry_missing_data, stats.geometry_invalid),
            (1, 1)
        );
    }

    #[test]
    fn other_relations_are_collections_of_member_points_and_lines() {
        let r = relation_result(
            &[("type", "route")],
            &[
                (MemberType::Node, 9, "stop"),
                (MemberType::Way, 104, ""),
                (MemberType::Relation, 5, "sub"),
                (MemberType::Node, 404, "gone"),
                (MemberType::Way, 404, "gone"),
                (MemberType::Way, 105, "bad"),
            ],
            &OPTS,
        );
        assert_eq!(
            wkt_of(&r).unwrap(),
            "GEOMETRYCOLLECTION(POINT(20 20),LINESTRING(20 20,21 21))"
        );
        // a relation without a type is one too
        let r = relation_result(&[], &[(MemberType::Node, 9, "")], &OPTS);
        assert_eq!(wkt_of(&r).unwrap(), "GEOMETRYCOLLECTION(POINT(20 20))");
    }

    #[test]
    fn collections_that_lost_members_are_partial_but_written() {
        let whole = relation_result(&[], &[(MemberType::Node, 9, "")], &OPTS);
        assert!(!whole.geometry_partial);
        let lost = relation_result(
            &[],
            &[(MemberType::Node, 9, ""), (MemberType::Way, 404, "")],
            &OPTS,
        );
        assert!(lost.geometry_partial);
        assert_eq!(wkt_of(&lost).unwrap(), "GEOMETRYCOLLECTION(POINT(20 20))");
        let mut stats = Stats::default();
        whole.tally(&OPTS, &mut stats);
        lost.tally(&OPTS, &mut stats);
        assert_eq!((stats.geometries, stats.geometry_partial), (2, 1));
        // a multipolygon is never partial: a missing way leaves it out
        let r = relation_result(
            &[("type", "multipolygon")],
            &[
                (MemberType::Way, 100, "outer"),
                (MemberType::Way, 404, "inner"),
            ],
            &OPTS,
        );
        assert!(!r.geometry_partial && r.geometry.is_some_and(|g| g.is_err()));
    }

    #[test]
    fn huge_geometries_are_kept_unless_there_is_a_maximum() {
        let members = [
            (MemberType::Way, 100, "outer"),
            (MemberType::Way, 101, "inner"),
        ];
        let tags = [("type", "multipolygon")];
        let kept = relation_result(&tags, &members, &OPTS);
        let size = kept.geometry_bytes;
        assert_eq!(size, wkt_of(&kept).unwrap().len());

        let limited = Options {
            max_geometry_bytes: size - 1,
            ..OPTS
        };
        let r = relation_result_with(&tags, &members, &limited);
        assert_eq!(r.geometry, Some(Err(GeomError::TooLarge(size))));
        assert!(!r.text.buf.contains("Geometry") && !r.text.buf.contains("asWKT"));
        // exactly the maximum is still kept
        let exact = Options {
            max_geometry_bytes: size,
            ..OPTS
        };
        assert_eq!(
            relation_result_with(&tags, &members, &exact).geometry,
            Some(Ok(()))
        );

        let mut stats = Stats::default();
        r.tally(&limited, &mut stats);
        kept.tally(&OPTS, &mut stats);
        assert_eq!((stats.geometry_too_large, stats.geometries), (1, 1));
        assert_eq!(stats.largest_geometry_bytes, size as u64);
        assert_eq!(stats.largest_geometry, Some((Element::Relation, 9)));
        let mut total = Stats::default();
        total.combine(&stats);
        total.combine(&Stats::default());
        assert_eq!(total, stats);
    }

    #[test]
    fn duplicate_members_do_not_break_geometries() {
        // The same way as the outer and the inner ring, and listed twice: counts once, and is no hole in itself
        let r = relation_result(
            &[("type", "multipolygon")],
            &[
                (MemberType::Way, 100, "outer"),
                (MemberType::Way, 100, "inner"),
                (MemberType::Way, 101, "inner"),
                (MemberType::Way, 101, "inner"),
            ],
            &OPTS,
        );
        assert_eq!(
            wkt_of(&r).unwrap(),
            "POLYGON((0 10,0 0,10 0,10 10,0 10),(2 2,2 4,4 4,4 2,2 2))"
        );
        // collections keep a member listed twice, as the RDF does
        let r = relation_result(
            &[],
            &[(MemberType::Node, 9, "a"), (MemberType::Node, 9, "b")],
            &OPTS,
        );
        assert_eq!(
            wkt_of(&r).unwrap(),
            "GEOMETRYCOLLECTION(POINT(20 20),POINT(20 20))"
        );
        assert!(!r.geometry_partial);
    }

    #[test]
    fn collections_are_left_out_when_empty() {
        // no members, or only relations: nothing to build and nothing wrong
        for members in [vec![], vec![(MemberType::Relation, 5, "")]] {
            let r = relation_result(&[("type", "route")], &members, &OPTS);
            assert_eq!(r.geometry, None);
            assert!(!r.text.buf.contains("geo:hasGeometry"));
        }
        // members that are not in the data
        let r = relation_result(
            &[],
            &[(MemberType::Node, 404, ""), (MemberType::Way, 404, "")],
            &OPTS,
        );
        assert_eq!(r.geometry, Some(Err(GeomError::NoMembers)));
        assert!(!r.text.buf.contains("asWKT"));
    }

    #[test]
    fn relations_keep_their_point_with_a_geometry() {
        let r = relation_result(&[("type", "route")], &[(MemberType::Node, 9, "")], &OPTS);
        assert!(
            r.text
                .buf
                .contains("osmm:loc \"Point(20.0 20.0)\"^^geo:wktLiteral;")
        );
        assert_eq!(
            r.loc,
            Some(Ok(LatLon {
                lat: 20.0,
                lon: 20.0
            }))
        );
        let mut stats = Stats::default();
        r.tally(&OPTS, &mut stats);
        assert_eq!((stats.rel_locs, stats.geometries), (1, 1));
        // no geometry asked for
        let opts = Options {
            geometry: false,
            ..OPTS
        };
        let r = relation_result(&[("type", "route")], &[(MemberType::Node, 9, "")], &opts);
        assert!(!r.text.buf.contains("asWKT") && r.geometry.is_none());
    }

    #[test]
    fn default_way_point_comes_from_the_nodes() {
        let l = lookup();
        assert_eq!(
            l.way_point(102),
            Some(LatLon {
                lat: 0.0,
                lon: 10.0
            })
        );
        assert_eq!(l.way_point(105), None);
        assert_eq!(l.way_point(404), None);
        assert_eq!(l.way_point(106), None);
    }

    /// The statements that depend on geometry, from a rendering's text: the lines of those predicates, and the geometry
    /// node, with each line's `;` or `.` removed.
    fn geometry_lines(text: &str) -> Vec<&str> {
        let mut lines = text.lines().skip_while(|l| l.is_empty());
        let mut found = Vec::new();
        let mut in_node = false;
        for line in &mut lines {
            let predicate = line.split(' ').next().unwrap();
            in_node |= line.starts_with("<https://www.openstreetmap.org/geom/");
            if in_node || rdf::GEOMETRY_PREDICATES.contains(&predicate) {
                found.push(line.trim_end_matches([';', '.']));
            }
        }
        found
    }

    #[test]
    fn a_geometry_part_is_what_the_full_rendering_has_of_it() {
        let tags = [("building", "yes")];
        let lookup = lookup();
        let way_refs = [1, 2, 3, 4, 1];
        let full = way(
            7,
            tags.iter().copied(),
            &way_refs,
            &lookup,
            &OPTS,
            false,
            &INFO,
        );
        let area = is_area_way(tags.iter().copied());
        let part = way_geometry_part(7, &way_refs, area, &lookup, &OPTS);
        assert!(area && full.text.buf.contains("POLYGON"));
        assert_eq!(geometry_lines(&part.text), geometry_lines(&full.text));
        assert_eq!(part.geometry, full.geometry);
        assert!(!part.text.contains("osmt:"));
        // a way with a node that is missing has the reason, and no geometry
        let missing = way(
            7,
            tags.iter().copied(),
            &[1, 2, 99, 1],
            &lookup,
            &OPTS,
            false,
            &INFO,
        );
        let part = way_geometry_part(7, &[1, 2, 99, 1], area, &lookup, &OPTS);
        assert!(part.text.contains("osmm:loc:error"));
        assert_eq!(geometry_lines(&part.text), geometry_lines(&missing.text));

        let tags = [("type", "multipolygon")];
        let members = || {
            [(100, "outer"), (101, "inner")].map(|(id, role)| Member {
                kind: MemberType::Way,
                id,
                role,
            })
        };
        let full = relation(9, tags.iter().copied(), members(), &lookup, &OPTS, &INFO);
        let area = is_area_relation(tags.iter().copied());
        let part = relation_geometry_part(9, members(), area, &lookup, &OPTS);
        assert!(area && full.text.buf.contains("POLYGON"));
        assert_eq!(geometry_lines(&part.text), geometry_lines(&full.text));
        assert_eq!(part.loc, full.loc);
        assert!(part.text.ends_with(".\n") && !part.text.contains("osmm:has"));
    }
}
