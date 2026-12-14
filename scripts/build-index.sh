#!/usr/bin/env bash
# Builds the QLever index `sophox` with qlever-index, from the QLever image pinned in docker/qlever.env, in one of three ways:
#
#   From files: the *.ttl.gz files that `osm2rdf parse PBF TTL_DIR` wrote.
#     Usage: scripts/build-index.sh TTL_DIR INDEX_DIR
#       TTL_DIR    directory with osm-*.ttl.gz (every file starts with its own @prefix block)
#       INDEX_DIR  where sophox.* index files are written (created if missing; needs room for the index plus temporary files)
#
#   Streaming, the faster way: `osm2rdf parse PBF -` writes one uncompressed Turtle stream into a FIFO, which qlever-index
#   reads as it is made. The two overlap, there is no gzip or gunzip, and no Turtle is kept on disk (so a new index
#   needs a new parse).
#     Usage: scripts/build-index.sh --from-pbf PBF [PARSE_FLAGS...] INDEX_DIR
#       PARSE_FLAGS  flags of `osm2rdf parse` for the conversion, e.g. --skip-geometry --add-rel-loc=false --workers 20.
#                    `osm2rdf update` must later be given the same ones. Not --node-cache (see NODE_CACHE_DIR).
#     If either side fails, the other is stopped, both are reported, and the sophox.* index files are deleted and
#     INDEX_DIR/sophox.BUILD-FAILED is written, since an index made from a partial stream looks like a good one.
#     That file is written at the start too ("in progress or interrupted") and removed only after a verified success,
#     and old sophox.* files in INDEX_DIR are deleted at the start, so a killed script (SIGKILL, OOM) leaves a failed build
#     and never a stale or partial index. Both containers carry the label sophox-index-dir=INDEX_DIR; the script refuses to
#     start while containers with it exist (a build may be running; after a kill, `docker rm -f` them).
#     The logs are sophox.index-log.txt and sophox.parse-log.txt in INDEX_DIR.
#
#   Streaming from the updater's state, with no PBF file: `osm2rdf export` writes the same stream from a state that keeps
#   tags (docs/planet-import.md, "Index from the state"), which must be up to date (`osm2rdf catch-up`). Everything above
#   about the stream holds; the export's log is sophox.parse-log.txt too.
#     Usage: scripts/build-index.sh --from-state STATE_DIR [EXPORT_FLAGS...] INDEX_DIR
#       EXPORT_FLAGS the conversion flags of `osm2rdf export` (the same as of `parse`, and as the updater is given), and
#                    --workers n. The state is mounted read-write: osmflow-state takes its file locks for writing, so
#                    no `osm2rdf update` or `catch-up` can run on it meanwhile (stop the updater first), and the
#                    state's files must be writable for RUN_USER. The export changes nothing in the state.
#
# Settings, overridable through the environment (defaults are for the 125 GB / 24 CPU server; see docs/planet-import.md):
#   STXXL_MEMORY=60G           memory for sorting (--stxxl-memory)
#   PARSER_BUFFER_SIZE=100M    must hold the biggest single triple, i.e. the biggest polygon (--parser-buffer-size)
#   TRIPLES_PER_BATCH=10000000 triples per parser batch (settings key num-triples-per-batch); memory grows with threads * this
#   NUM_THREADS=               threads for the first pass (default: all)
#   NOFILE=1048576             open-files limit inside the container
#   RUN_USER=UID:GID           the user of the containers (default: yours); the files they write are then that user's.
#                              Run as root, the script's own files in INDEX_DIR are root's: chown them afterwards
#   DOCKER_RUN_OPTS=           extra options for every `docker run` here, both containers in streaming mode, split at
#                              spaces: e.g. "--label job=index --cpus 20 --memory 100g". A limit is per container, so
#                              --memory caps qlever-index and, separately, parse or export
#   WIKI_DIR=                  the cache of `osm2rdf wiki` (docs/design.md, "The OSM wiki's items"): if WIKI_DIR/wiki.ttl exists, it
#                              is a second input of the index, so a new index has the wiki's items (the follower keeps QLever
#                              current from there). Unset or no file: no wiki items in the index
#   OSM2RDF_IMAGE=sophox/osm2rdf:local   the image of `osm2rdf parse` and `export` (streaming modes)
#   NODE_CACHE_DIR=            where parse keeps its node locations (streaming mode): about 55 GB for the planet.
#                              Default: a directory in INDEX_DIR. Its file osm2rdf-nodes.cache is deleted at the end, also in
#                              a directory you name (parse never reuses a loaded store)
#
# Why one `-f <(zcat FILE) -F ttl -p true` per file: the parallel Turtle parser only works when all prefix declarations
# are in one block at the start of its input. A single `zcat *.ttl.gz | qlever-index -p true` would have a prefix block
# in the middle of the stream at every file boundary. With one input per file, each starts with its own prefix block.
# The stream has one prefix block, at its start, so it is one input.
set -euo pipefail

usage() {
  sed -n '2,/^set -e/p' "$0" | sed '$d;s/^# \{0,1\}//' >&2
  exit 2
}

STREAM="" STATE_ARG=""
if [[ "${1:-}" == "--from-pbf" || "${1:-}" == "--from-state" ]]; then
  STREAM=1
  [[ $# -ge 3 ]] || usage
  if [[ "$1" == "--from-state" ]]; then STATE_ARG="$2"; else PBF_ARG="$2"; fi
  INDEX_ARG="${*: -1}"
  PARSE_FLAGS=("${@:3:$#-3}") # may be empty: expanded as ${PARSE_FLAGS[@]+"${PARSE_FLAGS[@]}"}, for bash before 4.4
elif [[ $# -eq 2 && "$1" != -* ]]; then
  TTL_ARG="$1"
  INDEX_ARG="$2"
else
  usage
fi
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=../docker/qlever.env
source "$ROOT/docker/qlever.env"
QLEVER_IMAGE="${QLEVER_IMAGE_OVERRIDE:-$QLEVER_IMAGE}" # for tests
mkdir -p "$INDEX_ARG"
INDEX_DIR="$(cd "$INDEX_ARG" && pwd)"

STXXL_MEMORY="${STXXL_MEMORY:-60G}"
PARSER_BUFFER_SIZE="${PARSER_BUFFER_SIZE:-100M}"
TRIPLES_PER_BATCH="${TRIPLES_PER_BATCH:-10000000}"
NUM_THREADS="${NUM_THREADS:-}"
NOFILE="${NOFILE:-1048576}"
RUN_USER="${RUN_USER:-$(id -u):$(id -g)}"
OSM2RDF_IMAGE="${OSM2RDF_IMAGE:-sophox/osm2rdf:local}"
NODE_CACHE_DIR="${NODE_CACHE_DIR:-}"
read -r -a EXTRA_OPTS <<<"${DOCKER_RUN_OPTS:-}"

# IRIs that are an ID prefix followed by digits are stored in the ID itself, with no vocabulary entry.
ENCODE_AS_ID="https://www.openstreetmap.org/node/ https://www.openstreetmap.org/way/ https://www.openstreetmap.org/relation/ https://www.openstreetmap.org/geom/way/ https://www.openstreetmap.org/geom/relation/"

# The wiki's items, one Turtle file with its own prefix block, read in the same container as a second, small input (no -p)
WIKI_DIR="${WIKI_DIR:-}"
WIKI_MOUNT=() WIKI_INPUT=""
if [[ -n "$WIKI_DIR" && -s "$WIKI_DIR/wiki.ttl" ]]; then
  WIKI_MOUNT=(-v "$(cd "$WIKI_DIR" && pwd):/wiki:ro")
  WIKI_INPUT=" -f /wiki/wiki.ttl -F ttl"
  echo "Adding the wiki's items from $WIKI_DIR/wiki.ttl"
fi

# The qlever-index command, without its inputs, which `$1` gives
qlever_command() {
  echo "{ \"num-triples-per-batch\": $TRIPLES_PER_BATCH }" >"$INDEX_DIR/sophox.settings.json"
  local cmd="qlever-index -i sophox -s sophox.settings.json --vocabulary-type on-disk-compressed-geo-split"
  cmd+=" --encode-as-id '$ENCODE_AS_ID' --parser-buffer-size $PARSER_BUFFER_SIZE --stxxl-memory $STXXL_MEMORY"
  [[ -n "$NUM_THREADS" ]] && cmd+=" --num-threads $NUM_THREADS"
  cmd+="$1 2>&1 | tee sophox.index-log.txt; exit \${PIPESTATUS[0]}"
  echo "$cmd"
}
# The output of qlever-index, all of it unless QUIET is set
show() { if [[ -n "${QUIET:-}" ]]; then grep -E 'ERROR|WARN|Index build completed|Processing triples' || true; else cat; fi; }

if [[ -z "$STREAM" ]]; then
  TTL_DIR="$(cd "$TTL_ARG" && pwd)"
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

  cmd="$(qlever_command "$inputs$WIKI_INPUT")"
  echo "Indexing ${#files[@]} files from $TTL_DIR into $INDEX_DIR (log: $INDEX_DIR/sophox.index-log.txt)"
  docker run --rm -u "$RUN_USER" --ulimit "nofile=$NOFILE:$NOFILE" ${EXTRA_OPTS[@]+"${EXTRA_OPTS[@]}"} \
    -v "$TTL_DIR:/ttl:ro" ${WIKI_MOUNT[@]+"${WIKI_MOUNT[@]}"} -v "$INDEX_DIR:/data" -w /data "$QLEVER_IMAGE" -c "$cmd" | show
  test -s "$INDEX_DIR/sophox.index.pso" || { echo "Index build failed" >&2; exit 1; }
  exit 0
fi

# ---- Streaming: osm2rdf parse (or export) | qlever-index, through a FIFO that both containers have mounted -----------------------
#
# Why a FIFO in a mounted directory, not `docker run -i` and a shell pipe: the data would then pass through two docker
# clients. Why it cannot deadlock: there is one input, and each side opens it at its start. A side that opens it waits
# for the other; whichever side fails first is noticed below, and the other is removed, again and again until its
# container is gone, even if that container did not exist yet when the first removal ran.
#
# What a kill of this script (SIGKILL, the OOM killer, a reboot) leaves: no trap runs, so the containers may still run
# (they have --rm and are labelled), and INDEX_DIR/sophox.BUILD-FAILED, written at the start and removed only after a
# verified success, says the build did not complete. A parse that died while QLever lived would let it finish an index
# of partial data: that index is never good. Clean up with `docker rm -f $(docker ps -aq --filter label=sophox-index-dir=INDEX_DIR)`.
if [[ -n "$STATE_ARG" ]]; then
  [[ -d "$STATE_ARG" ]] || { echo "No such directory: $STATE_ARG" >&2; exit 1; }
  STATE_DIR="$(cd "$STATE_ARG" && pwd)"
  SOURCE_NAME="the state $STATE_DIR"
else
  [[ -f "$PBF_ARG" ]] || { echo "No such file: $PBF_ARG" >&2; exit 1; }
  PBF_DIR="$(cd "$(dirname "$PBF_ARG")" && pwd)"
  PBF_NAME="$(basename "$PBF_ARG")"
  SOURCE_NAME="$PBF_NAME"
fi

LABEL="sophox-index-dir=$INDEX_DIR"
OLD="$(docker ps -a --filter "label=$LABEL" --format '{{.ID}} {{.Names}} ({{.Status}})')"
if [[ -n "$OLD" ]]; then
  echo "Containers of a build into $INDEX_DIR exist; another build may be running. Remove them with docker rm -f if not:" >&2
  echo "$OLD" >&2
  exit 1
fi
# In progress until verified: a killed script leaves this, and the index files that may be there are of no use
echo "build in progress or interrupted, started $(TZ=America/New_York date '+%F %T %Z'), pid $$" >"$INDEX_DIR/sophox.BUILD-FAILED"
find "$INDEX_DIR" -maxdepth 1 -name 'sophox.*' ! -name sophox.BUILD-FAILED -delete

RUN="sophox-index-$$"
FIFO_DIR="$(mktemp -d)"
mkfifo "$FIFO_DIR/ttl.fifo"
# Run as root (sophox-import.service does), the containers still run as RUN_USER: they must reach the FIFO
[[ $EUID -ne 0 ]] || chown "$RUN_USER" "$FIFO_DIR" "$FIFO_DIR/ttl.fifo"
MADE_CACHE_DIR=""
if [[ -z "$NODE_CACHE_DIR" ]]; then
  NODE_CACHE_DIR="$INDEX_DIR/osm2rdf-cache"
  MADE_CACHE_DIR=1
fi
mkdir -p "$NODE_CACHE_DIR"
NODE_CACHE_DIR="$(cd "$NODE_CACHE_DIR" && pwd)"
PARSE_PID="" QLEVER_PID="" OK="" MARKED=""

mark_failed() { # reason: an index made from a partial stream looks like a good one, so it must go
  find "$INDEX_DIR" -maxdepth 1 -name 'sophox.*' ! -name 'sophox.index-log.txt' ! -name 'sophox.parse-log.txt' ! -name sophox.BUILD-FAILED -delete 2>/dev/null || true
  echo "$1" >"$INDEX_DIR/sophox.BUILD-FAILED"
  MARKED=1
}
cleanup() {
  local rc=$?
  trap '' INT TERM
  docker rm -f "$RUN-parse" "$RUN-qlever" >/dev/null 2>&1 || true
  if [[ -n "$PARSE_PID" ]]; then wait "$PARSE_PID" 2>/dev/null || true; fi
  if [[ -n "$QLEVER_PID" ]]; then wait "$QLEVER_PID" 2>/dev/null || true; fi
  rm -rf "$FIFO_DIR"
  rm -f "$NODE_CACHE_DIR/osm2rdf-nodes.cache"
  if [[ -n "$MADE_CACHE_DIR" ]]; then rmdir "$NODE_CACHE_DIR" 2>/dev/null || true; fi
  if [[ -z "$OK" ]]; then
    [[ -n "$MARKED" ]] || mark_failed "stopped before the index was complete (exit status $rc)"
    echo "Index build failed: $INDEX_DIR/sophox.BUILD-FAILED" >&2
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

cmd="$(qlever_command " -f /stream/ttl.fifo -F ttl -p true$WIKI_INPUT")"
echo "Converting $SOURCE_NAME and indexing the stream into $INDEX_DIR (logs: sophox.parse-log.txt, sophox.index-log.txt)"

# `sh` opens the FIFO as stdout, then becomes osm2rdf: a write error (the reader is gone) fails it, and its exit status is the container's.
# Each side is a subshell whose status is its pipeline's (pipefail), so that the log tails are written before it ends.
if [[ -n "$STATE_ARG" ]]; then
  PRODUCER=(-v "$STATE_DIR:/state" --entrypoint sh "$OSM2RDF_IMAGE" -c 'exec osm2rdf export "$@" > /stream/ttl.fifo' sh
    --state-dir /state ${PARSE_FLAGS[@]+"${PARSE_FLAGS[@]}"} -)
else
  PRODUCER=(-v "$PBF_DIR:/planet:ro" -v "$NODE_CACHE_DIR:/cache" --entrypoint sh "$OSM2RDF_IMAGE" -c 'exec osm2rdf parse "$@" > /stream/ttl.fifo' sh
    --node-cache /cache/osm2rdf-nodes.cache ${PARSE_FLAGS[@]+"${PARSE_FLAGS[@]}"} "/planet/$PBF_NAME" -)
fi
(
  docker run --rm --name "$RUN-parse" --label "$LABEL" -u "$RUN_USER" ${EXTRA_OPTS[@]+"${EXTRA_OPTS[@]}"} \
    -v "$FIFO_DIR:/stream" "${PRODUCER[@]}" \
    2>&1 | tee "$INDEX_DIR/sophox.parse-log.txt" >&2
) &
PARSE_PID=$!
(
  docker run --rm --name "$RUN-qlever" --label "$LABEL" -u "$RUN_USER" --ulimit "nofile=$NOFILE:$NOFILE" \
    ${EXTRA_OPTS[@]+"${EXTRA_OPTS[@]}"} -v "$FIFO_DIR:/stream" ${WIKI_MOUNT[@]+"${WIKI_MOUNT[@]}"} -v "$INDEX_DIR:/data" -w /data "$QLEVER_IMAGE" -c "$cmd" | show
) &
QLEVER_PID=$!

# Wait for both. When one fails the other is of no use: remove its container on every round until it is gone, which also
# frees a side that waits to open the FIFO, and one whose container did not exist yet at the first removal. A QLever
# that ended well while parse still runs is not right either: parse gets EPIPE at once, and is removed if it does not.
PARSE_RC="" QLEVER_RC="" QLEVER_DONE_AT=""
while [[ -z "$PARSE_RC" || -z "$QLEVER_RC" ]]; do
  if [[ -z "$PARSE_RC" ]] && ! kill -0 "$PARSE_PID" 2>/dev/null; then
    wait "$PARSE_PID" && PARSE_RC=0 || PARSE_RC=$?
  fi
  if [[ -z "$QLEVER_RC" ]] && ! kill -0 "$QLEVER_PID" 2>/dev/null; then
    wait "$QLEVER_PID" && QLEVER_RC=0 || QLEVER_RC=$?
    QLEVER_DONE_AT=$SECONDS
  fi
  if [[ -n "$PARSE_RC" && "$PARSE_RC" != 0 && -z "$QLEVER_RC" ]]; then
    docker rm -f "$RUN-qlever" >/dev/null 2>&1 || true
  fi
  if [[ -z "$PARSE_RC" ]] && { [[ "${QLEVER_RC:-0}" != 0 ]] || { [[ -n "$QLEVER_DONE_AT" ]] && ((SECONDS - QLEVER_DONE_AT > 120)); }; }; then
    docker rm -f "$RUN-parse" >/dev/null 2>&1 || true
  fi
  sleep 1
done
PARSE_PID="" QLEVER_PID=""
echo "osm2rdf parse exit status: $PARSE_RC; qlever-index exit status: $QLEVER_RC"

if ((PARSE_RC != 0 || QLEVER_RC != 0)) || [[ ! -s "$INDEX_DIR/sophox.index.pso" ]]; then
  mark_failed "osm2rdf parse/export exit status $PARSE_RC, qlever-index exit status $QLEVER_RC (a status after a stop is that of the stop)"
  exit 1
fi
OK=1
rm -f "$INDEX_DIR/sophox.BUILD-FAILED"
echo "Index build completed from the stream"
