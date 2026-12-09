//! The locations in the RDF: the point of a way, and the point of a relation.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use geo::{Centroid as _, Coord, InteriorPoint as _, LineString, MultiPoint, Point};
use osmflow::nodes::NodeReader;
use osmflow::{GeometryError, Locator, Member, MemberType, Tags, Way};

use crate::rdf::{LatLon, LocError};

impl From<Point<f64>> for LatLon {
    fn from(p: Point<f64>) -> Self {
        Self {
            lat: p.y(),
            lon: p.x(),
        }
    }
}

/// A point that lies on the line, as the Python importer's shapely `representative_point()` finds it, which the `geo`
/// crate's `InteriorPoint` follows: the vertex nearest to the line's centroid, leaving out the ends, or the first
/// vertex of a line of two. Consecutive vertices at the same place are one, as libosmium's geometry factory makes them,
/// and a line left with fewer than two is an error.
pub fn interior_point(line: LineString<f64>) -> Result<LatLon, LocError> {
    let mut coords = line.0;
    coords.dedup();
    if coords.len() < 2 {
        return Err(LocError::TooFewPoints);
    }
    LineString::new(coords)
        .interior_point()
        .map(Into::into)
        .ok_or(LocError::TooFewPoints)
}

/// The `osmm:loc` of a way, from the locations of its nodes.
pub fn way_loc<R: NodeReader>(
    locator: &mut Locator<R>,
    way: &Way<'_, Tags>,
) -> Result<LatLon, LocError> {
    match locator.line_string(way) {
        Ok(line) => interior_point(line),
        Err(GeometryError::MissingNode(_)) => Err(LocError::InvalidLocation),
        Err(_) => Err(LocError::TooFewPoints),
    }
}

/// Whether a way is closed, as libosmium says it: it has nodes, and the first and the last are the same node.
pub fn is_closed(way: &Way<'_, Tags>) -> bool {
    let mut refs = way.refs();
    let first = refs.next();
    first.is_some() && first == refs.last().or(first)
}

/// The points of the ways that relations have as members, kept for the relations that come after them, as filled by
/// many threads at once.
///
/// It holds a sorted list of the wanted way IDs, which a scan of the relations makes, and for each one two atomics for
/// the point, so a way costs 24 bytes, with no hashing and no locks: a lookup is a binary search. A way whose point is
/// not set (it has none, or has not been read) reads as having no point.
pub struct WayPoints {
    ids: Vec<i64>,
    lon: Vec<AtomicU64>,
    lat: Vec<AtomicU64>,
}

/// The bits of a NaN, which no point has.
const UNSET: u64 = f64::NAN.to_bits();

impl WayPoints {
    pub fn new(mut ids: Vec<i64>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        let unset = || (0..ids.len()).map(|_| AtomicU64::new(UNSET)).collect();
        let (lon, lat) = (unset(), unset());
        Self { ids, lon, lat }
    }

    /// The number of ways that points are wanted for.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn index(&self, id: i64) -> Option<usize> {
        self.ids.binary_search(&id).ok()
    }

    /// Whether the point of way `id` is wanted.
    pub fn wants(&self, id: i64) -> bool {
        match (self.ids.first(), self.ids.last()) {
            (Some(&first), Some(&last)) if (first..=last).contains(&id) => self.index(id).is_some(),
            _ => false,
        }
    }

    /// Keeps the point of way `id`, if it is wanted.
    pub fn set(&self, id: i64, point: LatLon) {
        if let Some(i) = self.index(id) {
            self.lon[i].store(point.lon.to_bits(), AtomicOrdering::Relaxed);
            self.lat[i].store(point.lat.to_bits(), AtomicOrdering::Relaxed);
        }
    }

    pub fn get(&self, id: i64) -> Option<LatLon> {
        let i = self.index(id)?;
        let lon = f64::from_bits(self.lon[i].load(AtomicOrdering::Relaxed));
        let lat = f64::from_bits(self.lat[i].load(AtomicOrdering::Relaxed));
        (!lon.is_nan() && !lat.is_nan()).then_some(LatLon { lat, lon })
    }
}

/// Whether a relation's `osmm:loc` is computed at all: not when it has relation members, as `updateRelLoc.py` leaves
/// those for later, when their own locations are known.
pub fn wants_rel_loc<'a>(mut members: impl Iterator<Item = Member<'a>>) -> bool {
    members.all(|m| m.kind != MemberType::Relation)
}

/// Compares the IDs as their decimal text, as the Python importer's sorting of member URLs does.
fn cmp_as_text(a: i64, b: i64) -> Ordering {
    fn text(id: i64, buf: &mut [u8; 20]) -> &[u8] {
        let mut pos = buf.len();
        let mut n = id.unsigned_abs();
        loop {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        if id < 0 {
            pos -= 1;
            buf[pos] = b'-';
        }
        &buf[pos..]
    }
    text(a, &mut [0; 20]).cmp(text(b, &mut [0; 20]))
}

/// The `osmm:loc` of a relation, as `updateRelLoc.py` makes it: the centroid, which is the mean, of a multipoint of
/// the locations of the member nodes, and the points of the member ways (`ways`).
///
/// Members that have no location are left out, as are relation members, which `updateRelLoc.py` cannot place yet, so
/// it gives no location to a relation that has any. Nothing is given for a relation with no located members. Each
/// member counts once, even if the relation lists it more than once, as the RDF has only one `osmm:has` statement for
/// it, and the points are added in the order of the members' URLs, as the Python code sorts them, so the sum rounds the
/// same way.
pub fn relation_loc<'a, R: NodeReader>(
    members: impl Iterator<Item = Member<'a>>,
    locator: &mut Locator<R>,
    ways: &WayPoints,
) -> Option<LatLon> {
    let mut members: Vec<Member> = members.collect();
    if !wants_rel_loc(members.iter().copied()) {
        return None;
    }
    // https://www.openstreetmap.org/node/ID sorts before .../way/ID
    members.sort_unstable_by(|a, b| {
        let rank = |m: &Member| u8::from(m.kind == MemberType::Way);
        rank(a).cmp(&rank(b)).then_with(|| cmp_as_text(a.id, b.id))
    });
    members.dedup_by(|a, b| a.kind == b.kind && a.id == b.id);

    let points: Vec<Point<f64>> = members
        .iter()
        .filter_map(|m| match m.kind {
            MemberType::Node => locator.location(m.id).map(|loc| {
                Point::from(Coord {
                    x: loc.lon_degrees(),
                    y: loc.lat_degrees(),
                })
            }),
            MemberType::Way => ways.get(m.id).map(|p| Point::new(p.lon, p.lat)),
            MemberType::Relation => None,
        })
        .collect();
    MultiPoint::new(points).centroid().map(Into::into)
}

#[cfg(test)]
mod tests {
    use osmflow::Location;
    use osmflow::nodes::{MemoryStore, NodeRead as _, NodeStore as _};

    use super::*;

    fn line(points: &[(f64, f64)]) -> LineString<f64> {
        points.iter().copied().collect()
    }

    fn ll(lon: f64, lat: f64) -> LatLon {
        LatLon { lat, lon }
    }

    #[test]
    fn interior_point_is_on_the_line() {
        // the vertex nearest to the centroid, not the ends
        assert_eq!(
            interior_point(line(&[(0., 0.), (1., 0.), (3., 0.), (10., 0.)])),
            Ok(ll(3., 0.))
        );
        // A "V": the centroid (2.5, 1.25) is off the line, the middle vertex is on it
        assert_eq!(
            interior_point(line(&[(0., 0.), (2., 2.), (5., 0.)])),
            Ok(ll(2., 2.))
        );
        // two vertices: the first, since the middle is not a vertex, while the centroid would be
        assert_eq!(interior_point(line(&[(1., 1.), (1.1, 1.)])), Ok(ll(1., 1.)));
        // a closed way is still a line: a vertex other than the shared end
        let ring =
            interior_point(line(&[(0., 0.), (4., 0.), (4., 4.), (0., 4.), (0., 0.)])).unwrap();
        assert!([(4., 0.), (4., 4.), (0., 4.)].contains(&(ring.lon, ring.lat)));
    }

    #[test]
    fn interior_point_merges_repeated_vertices_and_needs_two_places() {
        // libosmium drops consecutive repeats: this is a line of two vertices, so the first one
        assert_eq!(
            interior_point(line(&[(0., 0.), (0., 0.), (2., 0.), (2., 0.)])),
            Ok(ll(0., 0.))
        );
        assert_eq!(
            interior_point(line(&[(1., 1.), (1., 1.), (1., 1.)])),
            Err(LocError::TooFewPoints)
        );
        assert_eq!(
            interior_point(line(&[(1., 1.)])),
            Err(LocError::TooFewPoints)
        );
        assert_eq!(interior_point(line(&[])), Err(LocError::TooFewPoints));
        // not consecutive: kept
        assert_eq!(
            interior_point(line(&[(0., 0.), (1., 1.), (0., 0.)])),
            Ok(ll(1., 1.))
        );
    }

    #[test]
    fn way_points_keep_only_wanted_ways() {
        let points = WayPoints::new(vec![30, 10, 20, 10]);
        assert_eq!(points.len(), 3);
        assert!(points.wants(10) && points.wants(20) && points.wants(30));
        assert!(!points.wants(5) && !points.wants(15) && !points.wants(31));
        assert_eq!(points.get(20), None);
        points.set(20, ll(1.5, -2.5));
        points.set(99, ll(9., 9.));
        assert_eq!(points.get(20), Some(ll(1.5, -2.5)));
        assert_eq!(points.get(10), None);
        assert_eq!(points.get(99), None);
        assert!(!WayPoints::new(Vec::new()).wants(0));
    }

    #[test]
    fn member_order_is_that_of_the_urls() {
        // "10" < "9" as text
        assert_eq!(cmp_as_text(10, 9), Ordering::Less);
        assert_eq!(cmp_as_text(9, 10), Ordering::Greater);
        assert_eq!(cmp_as_text(5, 5), Ordering::Equal);
        assert_eq!(cmp_as_text(-5, 3), Ordering::Less);
        assert_eq!(cmp_as_text(i64::MIN, 1), Ordering::Less);
    }

    fn member(kind: MemberType, id: i64) -> Member<'static> {
        Member { kind, id, role: "" }
    }

    #[test]
    fn relation_loc_is_the_centroid_of_nodes_and_way_points() {
        let mut store = MemoryStore::new();
        // 10: (lon 1, lat 1), 11: (lon 3, lat 5)
        store
            .set(10, Location::new(10_000_000, 10_000_000))
            .unwrap();
        store
            .set(11, Location::new(50_000_000, 30_000_000))
            .unwrap();
        let ways = WayPoints::new(vec![20, 21]);
        ways.set(20, ll(8., 0.));
        let mut locator = Locator::new(store.reader());
        let mut loc = |members: &[Member<'static>]| {
            relation_loc(members.iter().copied(), &mut locator, &ways)
        };
        use MemberType::{Node, Relation, Way};

        assert_eq!(loc(&[member(Node, 10)]), Some(ll(1., 1.)));
        assert_eq!(loc(&[member(Node, 10), member(Node, 11)]), Some(ll(2., 3.)));
        // a way's point counts as much as a node's
        assert_eq!(
            loc(&[member(Node, 10), member(Node, 11), member(Way, 20)]),
            Some(ll(4., 2.))
        );
        // members without a location are left out: a missing node, a way without a point, a way not wanted
        assert_eq!(
            loc(&[
                member(Node, 10),
                member(Node, 12),
                member(Way, 21),
                member(Way, 22)
            ]),
            Some(ll(1., 1.))
        );
        // each member counts once
        assert_eq!(
            loc(&[member(Node, 10), member(Node, 10), member(Node, 11)]),
            Some(ll(2., 3.))
        );
        // no member has a location
        assert_eq!(loc(&[member(Node, 12), member(Way, 21)]), None);
        assert_eq!(loc(&[]), None);
        // a relation member: updateRelLoc.py leaves the relation for later
        assert_eq!(loc(&[member(Node, 10), member(Relation, 5)]), None);
    }

    #[test]
    fn relation_loc_adds_points_in_url_order() {
        // Added as 10, 11, 9 (text order) the longitudes sum to a different float than as 9, 10, 11
        let mut store = MemoryStore::new();
        for (id, lon) in [(9, 22_000_000), (10, 1_000_000), (11, 2_000_000)] {
            store.set(id, Location::new(0, lon)).unwrap();
        }
        assert_ne!((0.1 + 0.2 + 2.2) / 3.0, (2.2 + 0.1 + 0.2) / 3.0);
        let ways = WayPoints::new(Vec::new());
        let mut locator = Locator::new(store.reader());
        let members = [11, 9, 10].map(|id| member(MemberType::Node, id));
        let p = relation_loc(members.iter().copied(), &mut locator, &ways).unwrap();
        assert_eq!(p.lon, (0.1 + 0.2 + 2.2) / 3.0);
    }

    #[test]
    fn rel_loc_wanted_only_without_relation_members() {
        let rel = [member(MemberType::Way, 1), member(MemberType::Node, 2)];
        assert!(wants_rel_loc(rel.iter().copied()));
        let rel = [member(MemberType::Way, 1), member(MemberType::Relation, 2)];
        assert!(!wants_rel_loc(rel.iter().copied()));
        assert!(wants_rel_loc(std::iter::empty()));
    }
}
