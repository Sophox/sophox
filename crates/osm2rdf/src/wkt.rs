//! Well-known text (WKT) for the geometries the importer writes: coordinates in degrees as `lon lat`, with at most 7
//! decimals (the precision of OSM locations), no trailing zeros, and the geometry type in upper case.

use std::fmt::Write as _;

use geo::{Coord, Geometry, LineString, Polygon};

/// Writes `degrees` with at most 7 decimals and no trailing zeros: `2`, `-0.5`, `13.4050012`.
///
/// OSM locations are whole multiples of 1e-7 degrees, so this is exact for them; other values are rounded to the
/// nearest multiple. The text is made from integers, which is faster than formatting a float.
pub fn write_coordinate(out: &mut String, degrees: f64) {
    const SCALE: u64 = 10_000_000;
    // Saturating, and NaN reads as 0: callers do not pass either
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let n = (degrees * SCALE as f64).round() as i64;
    if n < 0 {
        out.push('-');
    }
    let n = n.unsigned_abs();
    write!(out, "{}", n / SCALE).unwrap();
    let mut frac = n % SCALE;
    if frac != 0 {
        let mut digits = 7;
        while frac.is_multiple_of(10) {
            frac /= 10;
            digits -= 1;
        }
        write!(out, ".{frac:0digits$}").unwrap();
    }
}

fn write_coord(out: &mut String, c: Coord<f64>) {
    write_coordinate(out, c.x);
    out.push(' ');
    write_coordinate(out, c.y);
}

/// `(x y,x y,...)`
fn write_coords(out: &mut String, coords: &[Coord<f64>]) {
    out.push('(');
    for (i, c) in coords.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_coord(out, *c);
    }
    out.push(')');
}

/// `((ring),(ring),...)`, without the type name.
fn write_polygon_body(out: &mut String, polygon: &Polygon<f64>) {
    out.push('(');
    write_coords(out, &polygon.exterior().0);
    for hole in polygon.interiors() {
        out.push(',');
        write_coords(out, &hole.0);
    }
    out.push(')');
}

fn write_line(out: &mut String, line: &LineString<f64>) {
    out.push_str("LINESTRING");
    write_coords(out, &line.0);
}

/// Appends the WKT of a geometry. An empty geometry is written as `TYPE EMPTY`.
pub fn write_geometry(out: &mut String, geometry: &Geometry<f64>) {
    match geometry {
        Geometry::Point(p) => {
            out.push_str("POINT(");
            write_coord(out, p.0);
            out.push(')');
        }
        Geometry::LineString(l) => write_line(out, l),
        Geometry::Line(l) => write_line(out, &LineString::new(vec![l.start, l.end])),
        Geometry::Polygon(p) => {
            out.push_str("POLYGON");
            write_polygon_body(out, p);
        }
        Geometry::Rect(r) => write_geometry(out, &Geometry::Polygon(r.to_polygon())),
        Geometry::Triangle(t) => write_geometry(out, &Geometry::Polygon(t.to_polygon())),
        Geometry::MultiPoint(mp) => {
            if mp.0.is_empty() {
                out.push_str("MULTIPOINT EMPTY");
                return;
            }
            out.push_str("MULTIPOINT(");
            for (i, p) in mp.0.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('(');
                write_coord(out, p.0);
                out.push(')');
            }
            out.push(')');
        }
        Geometry::MultiLineString(ml) => {
            if ml.0.is_empty() {
                out.push_str("MULTILINESTRING EMPTY");
                return;
            }
            out.push_str("MULTILINESTRING(");
            for (i, l) in ml.0.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_coords(out, &l.0);
            }
            out.push(')');
        }
        Geometry::MultiPolygon(mp) => {
            if mp.0.is_empty() {
                out.push_str("MULTIPOLYGON EMPTY");
                return;
            }
            out.push_str("MULTIPOLYGON(");
            for (i, p) in mp.0.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_polygon_body(out, p);
            }
            out.push(')');
        }
        Geometry::GeometryCollection(gc) => {
            if gc.0.is_empty() {
                out.push_str("GEOMETRYCOLLECTION EMPTY");
                return;
            }
            out.push_str("GEOMETRYCOLLECTION(");
            for (i, g) in gc.0.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_geometry(out, g);
            }
            out.push(')');
        }
    }
}

/// The WKT of a geometry.
pub fn to_wkt(geometry: &Geometry<f64>) -> String {
    let mut out = String::new();
    write_geometry(&mut out, geometry);
    out
}

#[cfg(test)]
mod tests {
    use geo::{GeometryCollection, MultiPolygon, Point, polygon};

    use super::*;

    fn coordinate(v: f64) -> String {
        let mut s = String::new();
        write_coordinate(&mut s, v);
        s
    }

    #[test]
    fn coordinates_have_up_to_seven_decimals_without_trailing_zeros() {
        assert_eq!(coordinate(0.0), "0");
        assert_eq!(coordinate(2.0), "2");
        assert_eq!(coordinate(-0.5), "-0.5");
        assert_eq!(coordinate(13.405_001_2), "13.4050012");
        assert_eq!(coordinate(-179.999_999_9), "-179.9999999");
        assert_eq!(coordinate(0.000_000_1), "0.0000001");
        assert_eq!(coordinate(0.1 + 0.2), "0.3");
        assert_eq!(coordinate(180.0), "180");
        // more than 7 decimals round to the nearest
        assert_eq!(coordinate(1.234_567_84), "1.2345678");
        assert_eq!(coordinate(1.234_567_86), "1.2345679");
        // no negative zero
        assert_eq!(coordinate(-0.000_000_01), "0");
        assert_eq!(coordinate(-0.0), "0");
    }

    #[test]
    fn coordinate_extremes() {
        assert_eq!(coordinate(90.0), "90");
        assert_eq!(coordinate(-90.0), "-90");
        assert_eq!(coordinate(180.0), "180");
        assert_eq!(coordinate(-180.0), "-180");
        assert_eq!(coordinate(179.999_999_9), "179.9999999");
        assert_eq!(coordinate(-90.000_000_1), "-90.0000001");
        // OSM locations are 1e-7 units, which all come back exactly
        for units in [
            1_i32,
            -1,
            1_234_567,
            900_000_000,
            -1_800_000_000,
            1_799_999_999,
        ] {
            let degrees = f64::from(units) / 1e7;
            let text = coordinate(degrees);
            assert_eq!(text.parse::<f64>().unwrap(), degrees, "{units}");
        }
        // values far out, or not numbers, do not panic: they saturate, as callers never pass them
        assert!(coordinate(f64::MAX).starts_with("92233720368"));
        assert!(coordinate(f64::MIN).starts_with("-92233720368"));
        assert_eq!(coordinate(f64::NAN), "0");
        assert!(coordinate(f64::INFINITY).starts_with("92233720368"));
    }

    #[test]
    fn point_and_line() {
        let p: Geometry<f64> = Point::new(2.2945, 48.8584).into();
        assert_eq!(to_wkt(&p), "POINT(2.2945 48.8584)");
        let l: Geometry<f64> = LineString::from(vec![(0.0, 0.0), (1.5, -2.0)]).into();
        assert_eq!(to_wkt(&l), "LINESTRING(0 0,1.5 -2)");
    }

    #[test]
    fn polygon_with_hole_and_multipolygon() {
        let p = polygon!(
            exterior: [(x: 0.0, y: 0.0), (x: 4.0, y: 0.0), (x: 4.0, y: 4.0), (x: 0.0, y: 0.0)],
            interiors: [[(x: 1.0, y: 1.0), (x: 2.0, y: 1.0), (x: 2.0, y: 2.0), (x: 1.0, y: 1.0)]],
        );
        assert_eq!(
            to_wkt(&p.clone().into()),
            "POLYGON((0 0,4 0,4 4,0 0),(1 1,2 1,2 2,1 1))"
        );
        let mp: Geometry<f64> = MultiPolygon::new(vec![p.clone(), p]).into();
        assert_eq!(
            to_wkt(&mp),
            "MULTIPOLYGON(((0 0,4 0,4 4,0 0),(1 1,2 1,2 2,1 1)),((0 0,4 0,4 4,0 0),(1 1,2 1,2 2,1 1)))"
        );
    }

    #[test]
    fn collection() {
        let gc = Geometry::GeometryCollection(GeometryCollection::new_from(vec![
            Point::new(1.0, 2.0).into(),
            LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]).into(),
        ]));
        assert_eq!(
            to_wkt(&gc),
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,1 1))"
        );
        assert_eq!(
            to_wkt(&Geometry::GeometryCollection(GeometryCollection::default())),
            "GEOMETRYCOLLECTION EMPTY"
        );
    }
}
