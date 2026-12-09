#!/usr/bin/env bash
# Builds the QLever index `sophox` from the *.ttl.gz files written by `osm2rdf parse`, using qlever-index
# from the QLever image pinned in docker/qlever.env.
#
# Usage: scripts/build-index.sh TTL_DIR INDEX_DIR
#   TTL_DIR    directory with osm-*.ttl.gz (every file starts with its own @prefix block)
#   INDEX_DIR  where sophox.* index files are written (created if missing; needs room for the index plus temporary files)
#
# Settings, overridable through the environment (defaults are for the 125 GB / 24 CPU server; see docs/planet-import.md):
#   STXXL_MEMORY=60G           memory for sorting (--stxxl-memory)
#   PARSER_BUFFER_SIZE=100M    must hold the biggest single triple, i.e. the biggest polygon (--parser-buffer-size)
#   TRIPLES_PER_BATCH=10000000 triples per parser batch (settings key num-triples-per-batch); memory grows with threads * this
#   NUM_THREADS=               threads for the first pass (default: all)
#   NOFILE=1048576             open-files limit inside the container
#
# Why one `-f <(zcat FILE) -F ttl -p true` per file: the parallel Turtle parser only works when all prefix declarations
# are in one block at the start of its input. A single `zcat *.ttl.gz | qlever-index -p true` would have a prefix block
# in the middle of the stream at every file boundary. With one input per file, each starts with its own prefix block.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  sed -n '2,/^set -e/p' "$0" | sed '$d;s/^# \{0,1\}//' >&2
  exit 2
fi
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=../docker/qlever.env
source "$ROOT/docker/qlever.env"
TTL_DIR="$(cd "$1" && pwd)"
mkdir -p "$2"
INDEX_DIR="$(cd "$2" && pwd)"

STXXL_MEMORY="${STXXL_MEMORY:-60G}"
PARSER_BUFFER_SIZE="${PARSER_BUFFER_SIZE:-100M}"
TRIPLES_PER_BATCH="${TRIPLES_PER_BATCH:-10000000}"
NUM_THREADS="${NUM_THREADS:-}"
NOFILE="${NOFILE:-1048576}"

# IRIs that are an ID prefix followed by digits are stored in the ID itself, with no vocabulary entry.
ENCODE_AS_ID="https://www.openstreetmap.org/node/ https://www.openstreetmap.org/way/ https://www.openstreetmap.org/relation/ https://www.openstreetmap.org/geom/way/ https://www.openstreetmap.org/geom/relation/"

shopt -s nullglob
files=("$TTL_DIR"/*.ttl.gz)
if ((${#files[@]} == 0)); then
  echo "No *.ttl.gz files in $TTL_DIR" >&2
  exit 1
fi

# The command is one string that the container's bash parses, which is what makes <(...) work. A function argument
# is limited to 128 KB, which is about 2000 files: use `osm2rdf parse --max-file-size` to make fewer, bigger files.
inputs=""
for f in "${files[@]}"; do
  inputs+=" -f <(zcat '/ttl/$(basename "$f")') -F ttl -p true"
done
if ((${#inputs} > 100000)); then
  echo "Too many files (${#files[@]}); rerun osm2rdf parse with a bigger --max-file-size" >&2
  exit 1
fi

echo "{ \"num-triples-per-batch\": $TRIPLES_PER_BATCH }" >"$INDEX_DIR/sophox.settings.json"
cmd="qlever-index -i sophox -s sophox.settings.json --vocabulary-type on-disk-compressed-geo-split"
cmd+=" --encode-as-id '$ENCODE_AS_ID' --parser-buffer-size $PARSER_BUFFER_SIZE --stxxl-memory $STXXL_MEMORY"
[[ -n "$NUM_THREADS" ]] && cmd+=" --num-threads $NUM_THREADS"
cmd+="$inputs 2>&1 | tee sophox.index-log.txt; exit \${PIPESTATUS[0]}"

echo "Indexing ${#files[@]} files from $TTL_DIR into $INDEX_DIR (log: $INDEX_DIR/sophox.index-log.txt)"
docker run --rm -u "$(id -u):$(id -g)" --ulimit "nofile=$NOFILE:$NOFILE" \
  -v "$TTL_DIR:/ttl:ro" -v "$INDEX_DIR:/data" -w /data "$QLEVER_IMAGE" -c "$cmd" \
  | { if [[ -n "${QUIET:-}" ]]; then grep -E 'ERROR|WARN|Index build completed|Processing triples' || true; else cat; fi; }
test -s "$INDEX_DIR/sophox.index.pso" || { echo "Index build failed" >&2; exit 1; }
