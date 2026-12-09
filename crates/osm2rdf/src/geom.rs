//! The locations in the RDF: the point of a way, and the point of a relation.

use std::cmp::Ordering;

use geo::{Centroid as _, Coord, InteriorPoint as _, LineString, MultiPoint, Point};
use osmflow::{Member, MemberType};

use crate::rdf::{LatLon, LocError};
use crate::render::Lookup;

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
pub fn interior_point(line: &LineString<f64>) -> Result<LatLon, LocError> {
    if line.0.windows(2).any(|w| w[0] == w[1]) {
        // Rare: only then is a copy needed
        let mut coords = line.0.clone();
        coords.dedup();
        return interior_point(&LineString::new(coords));
    }
    if line.0.len() < 2 {
        return Err(LocError::TooFewPoints);
    }
    line.interior_point()
        .map(Into::into)
        .ok_or(LocError::TooFewPoints)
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
/// the locations of the member nodes, and the points of the member ways ([`Lookup::way_point`]).
///
/// Members that have no location are left out, as are relation members, which `updateRelLoc.py` cannot place yet, so
/// it gives no location to a relation that has any. Nothing is given for a relation with no located members. Each
/// member counts once, even if the relation lists it more than once, as the RDF has only one `osmm:has` statement for
/// it, and the points are added in the order of the members' URLs, as the Python code sorts them, so the sum rounds the
/// same way.
pub fn relation_loc<'a>(
    members: impl Iterator<Item = Member<'a>>,
    lookup: &(impl Lookup + ?Sized),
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
            MemberType::Node => lookup.node(m.id).map(|loc| {
                Point::from(Coord {
                    x: loc.lon_degrees(),
                    y: loc.lat_degrees(),
                })
            }),
            MemberType::Way => lookup.way_point(m.id).map(|p| Point::new(p.lon, p.lat)),
            MemberType::Relation => None,
        })
        .collect();
    MultiPoint::new(points).centroid().map(Into::into)
}

#[cfg(test)]
mod tests {
    use osmflow::Location;

    use super::*;
    use crate::render::MemoryLookup;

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
            interior_point(&line(&[(0., 0.), (1., 0.), (3., 0.), (10., 0.)])),
            Ok(ll(3., 0.))
        );
        // A "V": the centroid (2.5, 1.25) is off the line, the middle vertex is on it
        assert_eq!(
            interior_point(&line(&[(0., 0.), (2., 2.), (5., 0.)])),
            Ok(ll(2., 2.))
        );
        // two vertices: the first, since the middle is not a vertex, while the centroid would be
        assert_eq!(
            interior_point(&line(&[(1., 1.), (1.1, 1.)])),
            Ok(ll(1., 1.))
        );
        // a closed way is still a line: a vertex other than the shared end
        let ring =
            interior_point(&line(&[(0., 0.), (4., 0.), (4., 4.), (0., 4.), (0., 0.)])).unwrap();
        assert!([(4., 0.), (4., 4.), (0., 4.)].contains(&(ring.lon, ring.lat)));
    }

    #[test]
    fn interior_point_merges_repeated_vertices_and_needs_two_places() {
        // libosmium drops consecutive repeats: this is a line of two vertices, so the first one
        assert_eq!(
            interior_point(&line(&[(0., 0.), (0., 0.), (2., 0.), (2., 0.)])),
            Ok(ll(0., 0.))
        );
        assert_eq!(
            interior_point(&line(&[(1., 1.), (1., 1.), (1., 1.)])),
            Err(LocError::TooFewPoints)
        );
        assert_eq!(
            interior_point(&line(&[(1., 1.)])),
            Err(LocError::TooFewPoints)
        );
        assert_eq!(interior_point(&line(&[])), Err(LocError::TooFewPoints));
        // not consecutive: kept
        assert_eq!(
            interior_point(&line(&[(0., 0.), (1., 1.), (0., 0.)])),
            Ok(ll(1., 1.))
        );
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
        let mut lookup = MemoryLookup::default();
        // 10: (lon 1, lat 1), 11: (lon 3, lat 5)
        lookup.add_node(10, Location::new(10_000_000, 10_000_000));
        lookup.add_node(11, Location::new(50_000_000, 30_000_000));
        // Way 20 has its point at (8, 0): the middle vertex. Way 21 has no nodes that are known.
        for (id, lat) in [(30, -10_000_000), (31, 0), (32, 10_000_000)] {
            lookup.add_node(id, Location::new(lat, 80_000_000));
        }
        lookup.add_way(20, vec![30, 31, 32]);
        lookup.add_way(21, vec![99, 98]);
        let loc = |members: &[Member<'static>]| relation_loc(members.iter().copied(), &lookup);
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
        let mut lookup = MemoryLookup::default();
        for (id, lon) in [(9, 22_000_000), (10, 1_000_000), (11, 2_000_000)] {
            lookup.add_node(id, Location::new(0, lon));
        }
        assert_ne!((0.1 + 0.2 + 2.2) / 3.0, (2.2 + 0.1 + 0.2) / 3.0);
        let members = [11, 9, 10].map(|id| member(MemberType::Node, id));
        let p = relation_loc(members.iter().copied(), &lookup).unwrap();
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
