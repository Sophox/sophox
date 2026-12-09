#!/usr/bin/env bash
# End-to-end test: convert an OSM file with osm2rdf, index it in QLever, serve it through sparql-proxy, and query it.
# Usage: scripts/e2e.sh [file.osm.pbf]   (default: the tiny Sophox fixture, and a fixture with geometries)
# Needs Docker. The QLever image is pinned in docker/qlever.env.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FIXTURES="$ROOT/crates/osm2rdf/tests/fixtures/osm2rdf"
PBF="${1:-$FIXTURES/dense_sophox.osm.pbf}"
# The second file is only for the default run: the queries on its geometries
GEOMETRY_PBF=""
[[ $# -eq 0 ]] && GEOMETRY_PBF="$FIXTURES/dense_geometry.osm.pbf"
# shellcheck source=../docker/qlever.env
source "$ROOT/docker/qlever.env"
WORK="$(mktemp -d)"
NET="sophox-e2e-$$"
TOKEN="e2e-token"
PORT="${E2E_PORT:-18080}"

cleanup() {
  docker rm -f "$NET-qlever" "$NET-proxy" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "== Building"
cargo build --release --locked --bins --manifest-path "$ROOT/Cargo.toml"
docker build -q -f "$ROOT/docker/rust.Dockerfile" --target sparql-proxy -t sophox/sparql-proxy:e2e "$ROOT" >/dev/null

echo "== Converting $PBF"
mkdir -p "$WORK/ttl" "$WORK/ttl2" "$WORK/index"
"$ROOT/target/release/osm2rdf" parse --node-store memory --max-file-size "${E2E_MAX_FILE_SIZE:-1}" "$PBF" "$WORK/ttl"
if [[ -n "$GEOMETRY_PBF" ]]; then
  "$ROOT/target/release/osm2rdf" parse --node-store memory "$GEOMETRY_PBF" "$WORK/ttl2"
  # Its files have the same names as the first's: move them, renamed, to the one directory build-index.sh reads
  for f in "$WORK/ttl2"/*.ttl.gz; do mv "$f" "$WORK/ttl/geometry-$(basename "$f")"; done
fi

echo "== Indexing $(ls "$WORK/ttl" | wc -l) file(s), the way docs/planet-import.md does"
QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M TRIPLES_PER_BATCH=100000 \
  "$ROOT/scripts/build-index.sh" "$WORK/ttl" "$WORK/index"

echo "== Starting QLever and sparql-proxy"
docker network create "$NET" >/dev/null
docker run -d --name "$NET-qlever" --network "$NET" -u "$(id -u):$(id -g)" -v "$WORK/index:/data" -w /data "$QLEVER_IMAGE" \
  -c "qlever-server -i sophox -p 7001 -j 2 -m 1G -a $TOKEN --persist-updates" >/dev/null
docker run -d --name "$NET-proxy" --network "$NET" -p "127.0.0.1:$PORT:8080" \
  -e "QLEVER_URL=http://$NET-qlever:7001/" sophox/sparql-proxy:e2e >/dev/null

query() {
  curl -sf -H 'Accept: text/tab-separated-values' --data-urlencode "query=$1" "http://127.0.0.1:$PORT/sparql"
}
update() {
  docker exec "$NET-qlever" curl -sf -H "Authorization: Bearer $TOKEN" --data-urlencode "update=$1" http://localhost:7001/ >/dev/null
}
for _ in $(seq 60); do
  query 'ASK {}' >/dev/null 2>&1 && break
  sleep 0.5
done

FAILED=0
expect() { # name, query, expected substring
  local out
  out="$(query "$2" || true)"
  if [[ "$out" == *"$3"* ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected '$3' in:"; echo "$out"; FAILED=1
  fi
}

expect_not() { # name, query, substring that must not be in the result
  local out
  out="$(query "$2" || true)"
  if [[ -n "$out" && "$out" != *"$3"* ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: did not expect '$3' in:"; echo "$out"; FAILED=1
  fi
}

echo "== Queries"
expect "prefixes are added" \
  'SELECT ?s WHERE { ?s osmt:name "Tour Eiffel" }' '<https://www.openstreetmap.org/node/7>'
expect "distance filter" \
  'SELECT ?s WHERE { ?s osmm:loc ?l . FILTER(geof:distance(?l, "POINT(2.2945 48.8584)"^^geo:wktLiteral) <= 1) }' \
  '<https://www.openstreetmap.org/node/7>'
expect "freshness" \
  'SELECT ?v WHERE { osmroot: schema:dateModified ?v }' '2022-12-31T23:59:59'

if [[ -n "$GEOMETRY_PBF" ]]; then
  # The building (way 100) contains the bakery (node 11) and the cafe (node 10), but not the kiosk (node 12)
  expect "way polygon contains a node" \
    'SELECT ?poi WHERE { osmway:100 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER geof:sfContains(?g, ?l) }' \
    '<https://www.openstreetmap.org/node/11>'
  expect_not "way polygon leaves out a node outside it" \
    'SELECT ?poi WHERE { osmway:100 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER geof:sfContains(?g, ?l) }' \
    '<https://www.openstreetmap.org/node/12>'
  # The forest (relation 200) is that building with the cafe's square cut out
  expect "multipolygon contains a node" \
    'SELECT ?poi WHERE { osmrel:200 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER geof:sfContains(?g, ?l) }' \
    '<https://www.openstreetmap.org/node/11>'
  expect_not "multipolygon hole leaves out a node" \
    'SELECT ?poi WHERE { osmrel:200 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER geof:sfContains(?g, ?l) }' \
    '<https://www.openstreetmap.org/node/10>'
  # LINESTRING: way 102 runs along the building's south and east sides, 2.2 km from the bakery and 8.5 km from the kiosk
  near='SELECT ?poi WHERE { osmway:102 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER(geof:distance(?g, ?l) < '
  expect "line is near a node" "${near}5) }" '<https://www.openstreetmap.org/node/11>'
  expect_not "line is not near a farther node" "${near}5) }" '<https://www.openstreetmap.org/node/12>'
  expect "line is within reach of a farther node" "${near}12) }" '<https://www.openstreetmap.org/node/12>'
  expect "line intersects a polygon it crosses" \
    'SELECT ?w WHERE { ?w geo:hasGeometry/geo:asWKT ?g . FILTER geof:sfIntersects(?g, "POLYGON((2.29 48.79,2.31 48.79,2.31 48.81,2.29 48.81,2.29 48.79))"^^geo:wktLiteral) }' \
    '<https://www.openstreetmap.org/way/102>'
  # MULTIPOLYGON: relation 202 is the building's ring and a ring around (2.65, 49.05)
  inside='SELECT ?r WHERE { ?r geo:hasGeometry/geo:asWKT ?g . FILTER geof:sfContains(?g, "POINT('
  expect "multipolygon contains a point in its second ring" "${inside}2.65 49.05)\"^^geo:wktLiteral) }" \
    '<https://www.openstreetmap.org/relation/202>'
  expect "multipolygon contains a point in its first ring" "${inside}2.25 48.82)\"^^geo:wktLiteral) }" \
    '<https://www.openstreetmap.org/relation/202>'
  expect_not "multipolygon leaves out a point between its rings" "${inside}2.5 48.95)\"^^geo:wktLiteral) }" \
    '<https://www.openstreetmap.org/relation/202>'
  # GEOMETRYCOLLECTION: relation 203 is the bakery and way 102
  expect "collection intersects a polygon its line crosses" \
    'SELECT ?r WHERE { ?r geo:hasGeometry/geo:asWKT ?g . FILTER geof:sfIntersects(?g, "POLYGON((2.29 48.79,2.31 48.79,2.31 48.81,2.29 48.81,2.29 48.79))"^^geo:wktLiteral) }' \
    '<https://www.openstreetmap.org/relation/203>'
  expect "collection distance" \
    'SELECT ?d WHERE { osmrel:203 geo:hasGeometry/geo:asWKT ?g . osmnode:12 osmm:loc ?l . BIND(geof:distance(?g, ?l) AS ?d) }' \
    '9.'
  expect "geometries are linked by full IRIs" \
    'SELECT ?g WHERE { osmway:101 geo:hasGeometry ?g }' '<https://www.openstreetmap.org/geom/way/101>'
  expect_not "nodes have no geometry node" \
    'SELECT ?g WHERE { osmnode:10 geo:hasGeometry ?g }' 'geom'
fi

status="$(curl -s -o /dev/null -w '%{http_code}' --data-urlencode 'update=CLEAR ALL' "http://127.0.0.1:$PORT/sparql")"
if [[ "$status" == 403 ]]; then echo "ok   proxy refuses updates"; else echo "FAIL proxy returned $status for an update"; FAILED=1; fi

echo "== Updates"
update 'PREFIX geo: <http://www.opengis.net/ont/geosparql#>
INSERT DATA { <https://www.openstreetmap.org/way/99> geo:hasGeometry <https://www.openstreetmap.org/geom/way/99> .
  <https://www.openstreetmap.org/geom/way/99> geo:asWKT "POLYGON((2.2 48.8,2.4 48.8,2.4 48.9,2.2 48.9,2.2 48.8))"^^geo:wktLiteral }'
expect "inserted geometry joins spatially" \
  'SELECT ?poi WHERE { osmway:99 geo:hasGeometry/geo:asWKT ?g . ?poi osmm:loc ?l . FILTER geof:sfContains(?g, ?l) }' \
  '<https://www.openstreetmap.org/node/7>'

exit $FAILED
