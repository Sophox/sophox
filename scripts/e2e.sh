#!/usr/bin/env bash
# End-to-end test: convert an OSM file with osm2rdf, index it in QLever, serve it through sparql-proxy, and query it.
# Then, for the updater: apply the replication diffs of each tests/fixtures/update scenario to an index of its old PBF
# with `osm2rdf update`, and check that QLever has exactly the triples of an index of its new PBF.
# Usage: scripts/e2e.sh [file.osm.pbf]   (default: the tiny Sophox fixture, and a fixture with geometries)
# Needs Docker. The QLever image is pinned in docker/qlever.env.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FIXTURES="$ROOT/crates/osm2rdf/tests/fixtures/osm2rdf"
UPDATE_FIXTURES="$ROOT/crates/osm2rdf/tests/fixtures/update"
TARGET="$(cargo metadata --format-version 1 --no-deps --manifest-path "$ROOT/Cargo.toml" |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
OSM2RDF="$TARGET/release/osm2rdf"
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

# shellcheck disable=SC2329,SC2317 # runs through the EXIT trap
cleanup() {
  docker ps -aq --filter "name=^$NET-" | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "== Building"
cargo build --release --locked --bins --manifest-path "$ROOT/Cargo.toml"
# The image of `osm2rdf parse` for the streaming build, with the binary just built
mkdir -p "$WORK/osm2rdf-image"
cp "$TARGET/release/osm2rdf" "$WORK/osm2rdf-image/"
docker build -q -t sophox/osm2rdf:e2e -f - "$WORK/osm2rdf-image" >/dev/null <<'DOCKERFILE'
FROM debian:trixie-slim
RUN useradd --system --uid 1000 --create-home sophox
COPY osm2rdf /usr/local/bin/
ENTRYPOINT ["osm2rdf"]
DOCKERFILE
# The image of the binary just built, so docker/rust.Dockerfile does not build it again
mkdir -p "$WORK/proxy"
cp "$TARGET/release/sparql-proxy" "$WORK/proxy/"
docker build -q -t sophox/sparql-proxy:e2e -f - "$WORK/proxy" >/dev/null <<'DOCKERFILE'
FROM debian:trixie-slim
COPY sparql-proxy /usr/local/bin/
EXPOSE 8080
ENTRYPOINT ["sparql-proxy"]
DOCKERFILE

echo "== Converting $PBF"
mkdir -p "$WORK/ttl" "$WORK/ttl2"
"$OSM2RDF" parse --node-store memory --max-file-size "${E2E_MAX_FILE_SIZE:-1}" "$PBF" "$WORK/ttl"
if [[ -n "$GEOMETRY_PBF" ]]; then
  "$OSM2RDF" parse --node-store memory "$GEOMETRY_PBF" "$WORK/ttl2"
  # Its files have the same names as the first's: move them, renamed, to the one directory build-index.sh reads
  for f in "$WORK/ttl2"/*.ttl.gz; do mv "$f" "$WORK/ttl/geometry-$(basename "$f")"; done
fi

build_index() { # name, ttl dir: indexes the files in the directory, as docs/planet-import.md does, into $WORK/NAME
  mkdir -p "$WORK/$1"
  QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M TRIPLES_PER_BATCH=100000 \
    "$ROOT/scripts/build-index.sh" "$2" "$WORK/$1"
}
start_qlever() { # name, [host port]: serves the index in $WORK/NAME, which takes updates with the token
  docker run -d --name "$NET-$1" --network "$NET" ${2:+-p "127.0.0.1:$2:7001"} -u "$(id -u):$(id -g)" \
    -v "$WORK/$1:/data" -w /data "$QLEVER_IMAGE" \
    -c "qlever-server -i sophox -p 7001 -j 2 -m 1G -a $TOKEN --persist-updates" >/dev/null
}
wait_for() { # url
  for _ in $(seq 60); do
    curl -sf --data-urlencode 'query=ASK {}' "$1" >/dev/null 2>&1 && return
    sleep 0.5
  done
}

echo "== Indexing $(find "$WORK/ttl" -type f | wc -l) file(s)"
build_index main "$WORK/ttl"

echo "== Starting QLever and sparql-proxy"
docker network create "$NET" >/dev/null
start_qlever main
docker run -d --name "$NET-proxy" --network "$NET" -p "127.0.0.1:$PORT:8080" \
  -e "QLEVER_URL=http://$NET-main:7001/" sophox/sparql-proxy:e2e >/dev/null

query() {
  curl -sf -H 'Accept: text/tab-separated-values' --data-urlencode "query=$1" "http://127.0.0.1:$PORT/sparql"
}
update() {
  docker exec "$NET-main" curl -sf -H "Authorization: Bearer $TOKEN" --data-urlencode "update=$1" http://localhost:7001/ >/dev/null
}
wait_for "http://127.0.0.1:$PORT/sparql"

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

echo "== Replication updates"
# Each scenario of tests/fixtures/update has an old PBF and a new one, which is the old with the replication diffs applied.
# The PBFs have no sequence in their header: the old is of the first diff, which the replication has as a state only.
# The old is indexed and brought up to date by `osm2rdf init-state` and `osm2rdf update` from the scenario's replication
# directory; the new is indexed directly. QLever must end up with the same triples, except for the marker of what
# `update` applied, which only the updated index has: it is checked on its own.
# --max-diffs of 1 makes each diff a batch of its own, as a run with more diffs than that would.
OLD_URL="http://127.0.0.1:$((PORT + 1))/"
NEW_URL="http://127.0.0.1:$((PORT + 2))/"
MARKER_IRI='<https://www.openstreetmap.org/meta/applied>'

triples() { # url: every triple but the marker, sorted. Turtle prints a subject's triples together, N-Triples one each.
  curl -sf -H 'Accept: application/n-triples' --data-urlencode 'query=CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }' "$1" |
    grep -vF "$MARKER_IRI" | sort
}
scenario() { # name, --max-diffs
  local dir="$UPDATE_FIXTURES/$1" version
  for version in old new; do
    mkdir -p "$WORK/$1-ttl-$version" "$WORK/$1-$version"
    "$OSM2RDF" parse --node-store memory "$dir/$version.osm.pbf" "$WORK/$1-ttl-$version"
    build_index "$1-$version" "$WORK/$1-ttl-$version"
    start_qlever "$1-$version" "$((PORT + $([[ $version == old ]] && echo 1 || echo 2)))"
  done
  wait_for "$OLD_URL"
  wait_for "$NEW_URL"
  # Replication servers serve gzipped diffs; the fixtures keep them as text
  cp -R "$dir/replication" "$WORK/$1-replication"
  gzip "$WORK/$1-replication"/000/000/*.osc

  triples "$OLD_URL" >"$WORK/before.nt"
  "$OSM2RDF" init-state --state-dir "$WORK/$1-state" --replication-url "$WORK/$1-replication" --sequence 1 "$dir/old.osm.pbf" >/dev/null
  QLEVER_ACCESS_TOKEN="$TOKEN" "$OSM2RDF" update --once --max-diffs "$2" --state-dir "$WORK/$1-state" \
    --replication-url "$WORK/$1-replication" --sparql-url "$OLD_URL" --access-token-env QLEVER_ACCESS_TOKEN >/dev/null

  triples "$OLD_URL" >"$WORK/old.nt"
  triples "$NEW_URL" >"$WORK/new.nt"
  if cmp -s "$WORK/before.nt" "$WORK/old.nt"; then echo "FAIL $1: the update changed nothing"; FAILED=1; fi
  if [[ -s "$WORK/new.nt" ]] && diff -u "$WORK/new.nt" "$WORK/old.nt"; then
    echo "ok   $1: the updated index has the triples of the new one ($(wc -l <"$WORK/new.nt") triples)"
  else
    echo "FAIL $1: the updated index differs from the new one"; FAILED=1
  fi
  local marker
  marker="$(curl -sf -H 'Accept: text/tab-separated-values' \
    --data-urlencode "query=SELECT ?m WHERE { <https://www.openstreetmap.org> $MARKER_IRI ?m }" "$OLD_URL" | tail -n +2)"
  if [[ "$marker" =~ ^\"-?[0-9]+:[0-9]+:[0-9]+\"$ ]]; then echo "ok   $1: the marker is $marker"; else echo "FAIL $1: marker '$marker'"; FAILED=1; fi

  docker rm -f "$NET-$1-old" "$NET-$1-new" >/dev/null
}
# The sequence scenario has a batch for each of its diffs, the others one batch
scenario basic 60
scenario special 60
scenario sequence 1

echo "== Streaming build"
# `build-index.sh --from-pbf` indexes `osm2rdf parse PBF -`, the Turtle of one stream. It must give the triples of the same
# PBF indexed from files, the same date-modified marker included, and a failing parse must leave no index.
mkdir -p "$WORK/stream-files-ttl" "$WORK/stream-files" "$WORK/stream-index"
"$OSM2RDF" parse --node-store memory "$PBF" "$WORK/stream-files-ttl"
build_index stream-files "$WORK/stream-files-ttl"
QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M TRIPLES_PER_BATCH=100000 OSM2RDF_IMAGE=sophox/osm2rdf:e2e \
  "$ROOT/scripts/build-index.sh" --from-pbf "$PBF" --node-store memory "$WORK/stream-index"
start_qlever stream-files "$((PORT + 1))"
start_qlever stream-index "$((PORT + 2))"
wait_for "$OLD_URL"
wait_for "$NEW_URL"
triples "$OLD_URL" >"$WORK/files.nt"
triples "$NEW_URL" >"$WORK/stream.nt"
if [[ -s "$WORK/files.nt" ]] && diff -u "$WORK/files.nt" "$WORK/stream.nt"; then
  echo "ok   stream: the streamed index has the triples of the files' ($(wc -l <"$WORK/files.nt") triples)"
else
  echo "FAIL stream: the streamed index differs from the files'"; FAILED=1
fi
modified() { # url: the time of the latest change, straight from QLever, which has no prefixes of its own
  curl -sf -H 'Accept: text/tab-separated-values' \
    --data-urlencode 'query=SELECT ?v WHERE { <https://www.openstreetmap.org> <http://schema.org/dateModified> ?v }' "$1"
}
if [[ "$(modified "$OLD_URL")" == "$(modified "$NEW_URL")" && "$(modified "$NEW_URL")" == *2022-12-31T23:59:59* ]]; then
  echo "ok   stream: the date-modified marker is the same"
else
  echo "FAIL stream: the date-modified marker differs"; FAILED=1
fi
docker rm -f "$NET-stream-files" "$NET-stream-index" >/dev/null

# `build-index.sh --from-state` indexes `osm2rdf export` of a state with tags: the triples of the PBF's index, but for the time
# of the data (that of the state's position, not of the newest object) and the marker of that position
mkdir -p "$WORK/stream-state-index"
"$OSM2RDF" init-state --state-dir "$WORK/stream-state" --replication-url "$WORK/basic-replication" --sequence 1 "$PBF" >/dev/null
QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M TRIPLES_PER_BATCH=100000 OSM2RDF_IMAGE=sophox/osm2rdf:e2e \
  "$ROOT/scripts/build-index.sh" --from-state "$WORK/stream-state" "$WORK/stream-state-index"
start_qlever stream-state-index "$((PORT + 2))"
wait_for "$NEW_URL"
triples "$NEW_URL" >"$WORK/state.nt"
if [[ -s "$WORK/files.nt" ]] && diff -u <(grep -v 'dateModified' "$WORK/files.nt") <(grep -v 'dateModified' "$WORK/state.nt"); then
  echo "ok   stream: the index exported from the state has the triples of the files' (but the time of the data)"
else
  echo "FAIL stream: the index exported from the state differs from the files'"; FAILED=1
fi
state_marker="$(curl -sf -H 'Accept: text/tab-separated-values' \
  --data-urlencode "query=SELECT ?m WHERE { <https://www.openstreetmap.org> $MARKER_IRI ?m }" "$NEW_URL" | tail -n +2)"
if [[ "$state_marker" =~ ^\"-?[0-9]+:[0-9]+:[0-9]+\"$ ]]; then echo "ok   stream: the exported index has the marker $state_marker"; else echo "FAIL stream: marker '$state_marker'"; FAILED=1; fi
docker rm -f "$NET-stream-state-index" >/dev/null

# A parse that fails (an input that is not a PBF) must fail the build and leave no index
mkdir -p "$WORK/stream-bad"
echo "not a pbf" >"$WORK/bad.osm.pbf"
if QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M OSM2RDF_IMAGE=sophox/osm2rdf:e2e \
  "$ROOT/scripts/build-index.sh" --from-pbf "$WORK/bad.osm.pbf" --node-store memory "$WORK/stream-bad" >/dev/null 2>&1; then
  echo "FAIL stream: a failing parse did not fail the build"; FAILED=1
elif [[ -e "$WORK/stream-bad/sophox.BUILD-FAILED" && ! -e "$WORK/stream-bad/sophox.index.pso" ]]; then
  echo "ok   stream: a failing parse fails the build and leaves no index"
else
  echo "FAIL stream: a failing parse left an index or no marker"; FAILED=1
fi
labelled() { docker ps -aq --filter "label=sophox-index-dir=$1"; } # dir: the containers of a build into it
no_containers() { # name, dir
  if [[ -n "$(labelled "$2")" ]]; then echo "FAIL stream: $1: containers left behind"; FAILED=1; labelled "$2" | xargs -r docker rm -f >/dev/null; fi
}
no_containers "a failing parse" "$WORK/stream-bad"

# One side fails before its container exists (an image that is not there, and not pulled): the other, which waits for it
# at the FIFO, must be stopped, though the first removal of it may come before it exists
early_failure() { # name, dir, the QLever image ("" for the pinned), the osm2rdf image
  local dir="$WORK/$2" rc=0
  mkdir -p "$dir"
  env QLEVER_IMAGE_OVERRIDE="$3" OSM2RDF_IMAGE="$4" DOCKER_RUN_OPTS="--pull never" QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M \
    timeout 120 "$ROOT/scripts/build-index.sh" --from-pbf "$PBF" --node-store memory "$dir" >/dev/null 2>&1 || rc=$?
  if ((rc == 0 || rc == 124)); then
    echo "FAIL stream: $1: exit status $rc"; FAILED=1
  elif [[ -s "$dir/sophox.BUILD-FAILED" && ! -e "$dir/sophox.index.pso" ]]; then
    echo "ok   stream: $1 fails the build (exit status $rc) and leaves no index"
  else
    echo "FAIL stream: $1: no failure marker"; FAILED=1
  fi
  no_containers "$1" "$dir"
}
early_failure "a QLever image that does not exist" stream-no-qlever sophox-e2e-no-such-image:none sophox/osm2rdf:e2e
early_failure "an osm2rdf image that does not exist" stream-no-parse "" sophox-e2e-no-such-image:none

# A killed script (SIGKILL) runs no trap: the failure marker is there from the start, the labelled containers may still
# run (here: an osm2rdf that only waits), and a new build into the directory refuses until they are removed
cat >"$WORK/osm2rdf-image/slow" <<'SCRIPT'
#!/bin/sh
sleep 600
SCRIPT
docker build -q -t sophox/osm2rdf:e2e-slow -f - "$WORK/osm2rdf-image" >/dev/null <<'DOCKERFILE'
FROM sophox/osm2rdf:e2e
COPY slow /usr/local/bin/osm2rdf
RUN chmod +x /usr/local/bin/osm2rdf
DOCKERFILE
KILLED="$WORK/stream-killed"
mkdir -p "$KILLED"
QUIET=1 STXXL_MEMORY=1G PARSER_BUFFER_SIZE=10M OSM2RDF_IMAGE=sophox/osm2rdf:e2e-slow \
  "$ROOT/scripts/build-index.sh" --from-pbf "$PBF" --node-store memory "$KILLED" >/dev/null 2>&1 &
BUILD_PID=$!
for _ in $(seq 120); do
  [[ "$(labelled "$KILLED" | wc -l)" -ge 2 ]] && break
  sleep 0.5
done
kill -9 "$BUILD_PID"
wait "$BUILD_PID" 2>/dev/null || true
if [[ "$(labelled "$KILLED" | wc -l)" -eq 2 ]] && grep -q 'in progress or interrupted' "$KILLED/sophox.BUILD-FAILED"; then
  echo "ok   stream: a killed script leaves the marker, and its containers"
else
  echo "FAIL stream: a killed script left $(labelled "$KILLED" | wc -l) containers, marker: $(cat "$KILLED/sophox.BUILD-FAILED" 2>&1)"; FAILED=1
fi
if QUIET=1 OSM2RDF_IMAGE=sophox/osm2rdf:e2e "$ROOT/scripts/build-index.sh" --from-pbf "$PBF" --node-store memory "$KILLED" >"$WORK/refused.log" 2>&1; then
  echo "FAIL stream: a build ran into a directory that has containers"; FAILED=1
elif grep -q 'Containers of a build' "$WORK/refused.log" && grep -q 'in progress or interrupted' "$KILLED/sophox.BUILD-FAILED"; then
  echo "ok   stream: a new build refuses while the containers exist, and keeps the marker"
else
  echo "FAIL stream: the new build did not refuse as it should:"; cat "$WORK/refused.log"; FAILED=1
fi
labelled "$KILLED" | xargs -r docker rm -f >/dev/null 2>&1 || true

exit $FAILED
