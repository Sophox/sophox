#!/usr/bin/env bash
# The first import of the planet, as sophox-import.service runs it (installed by scripts/install.sh). Runs as root; the
# heavy work runs as the user `sophox`, who owns the index and the updater state, since QLever and the updater run as it.
#
# Resumable: every step writes $SOPHOX_DATA/import/<step>.done and is skipped when that exists; at the end
# $SOPHOX_DATA/import/complete is written, and the unit then no longer starts. After a failure, fix the cause and run
#   systemctl start sophox-import
# To redo a step, delete its .done file. The steps are those of docs/planet-import.md:
#   images -> download -> init-state -> index -> start -> timer -> cleanup
#
# Settings (docker/.env, and /etc/sophox/import.env or the environment for the rest):
#   PLANET_URL=https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf  what to download; PLANET_URL.md5 must exist
#   PLANET_FILE=/path/x.osm.pbf  use this local file, download nothing (md5 is checked if x.osm.pbf.md5 is beside it);
#                                it is never deleted
#   STXXL_MEMORY=12G             memory for the index sort (default as measured on the 125 GB server)
#   EXTRA_PARSE_FLAGS=           more flags for `osm2rdf parse` (they must then also go to the updater service)
#   QLEVER_WAIT_MINUTES=45       how long to wait for QLever to load the index
#   REPLICATION_URL, REPLICATION_SEQUENCE  for a test with a small file: the replication stream and the sequence that
#                                the file is up to (osm2rdf init-state --replication-url, --sequence)
#   SOPHOX_SKIP_BUILD=1          do not build the images; fail if they are not there (CI loads them from a cache)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# shellcheck source=../docker/.env.example
set -a && source docker/.env && set +a
# shellcheck source=../docker/qlever.env
source docker/qlever.env

: "${SOPHOX_DATA:?}" "${SOPHOX_HOST:?}"
PLANET_URL="${PLANET_URL:-https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf}"
PLANET_FILE="${PLANET_FILE:-}"
STXXL_MEMORY="${STXXL_MEMORY:-12G}"
EXTRA_PARSE_FLAGS="${EXTRA_PARSE_FLAGS:-}"
QLEVER_WAIT_MINUTES="${QLEVER_WAIT_MINUTES:-45}"
MARK="$SOPHOX_DATA/import"
PLANET_DIR="$SOPHOX_DATA/planet"
COMPOSE=(docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater)

log() { echo "[import $(TZ=America/New_York date '+%F %T %Z')] $*"; }
as_sophox() { runuser -u sophox -- "$@"; }
[[ $EUID -eq 0 ]] || { echo "Run as root (systemctl start sophox-import)" >&2; exit 1; }

if [[ -n "$PLANET_FILE" ]]; then
  PBF="$PLANET_FILE"
else
  PBF="$PLANET_DIR/$(basename "$PLANET_URL")"
fi

# step NAME FUNCTION: runs FUNCTION unless NAME is done, and records that it is
step() {
  local name="$1" fn="$2" t0=$SECONDS
  if [[ -e "$MARK/$name.done" ]]; then
    log "step $name: done before, skipped"
    return
  fi
  log "step $name: start"
  "$fn"
  as_sophox touch "$MARK/$name.done"
  log "step $name: done in $(((SECONDS - t0) / 60)) min"
}

# --- a. images ------------------------------------------------------------------------------------------------------
build_images() {
  if [[ -n "${SOPHOX_SKIP_BUILD:-}" ]]; then # CI loads the images it has cached
    local img
    for img in sophox/osm2rdf:local sophox/sparql-proxy:local sophox/gui:local; do
      docker image inspect "$img" >/dev/null 2>&1 || { log "SOPHOX_SKIP_BUILD is set but the image $img is missing"; return 1; }
    done
  else
    # The first build compiles the importer (a few minutes) and the GUI; later `compose up --build` reuses the layers.
    docker build -f docker/rust.Dockerfile --target osm2rdf -t sophox/osm2rdf:local .
    "${COMPOSE[@]}" build gui sparql-proxy
  fi
  docker image inspect "$QLEVER_IMAGE" >/dev/null 2>&1 || docker pull "$QLEVER_IMAGE"
}

# --- b. the planet --------------------------------------------------------------------------------------------------
download() {
  if [[ -n "$PLANET_FILE" ]]; then
    [[ -s "$PLANET_FILE" ]] || { log "PLANET_FILE $PLANET_FILE does not exist"; return 1; }
    if [[ -s "$PLANET_FILE.md5" ]]; then
      (cd "$(dirname "$PLANET_FILE")" && md5sum -c "$(basename "$PLANET_FILE").md5")
    else
      log "no $PLANET_FILE.md5: not checking"
    fi
    return
  fi
  as_sophox mkdir -p "$PLANET_DIR"
  # A dropped connection resumes (-c) and is retried; the 96 GB file takes 20-60 minutes.
  as_sophox wget -c --tries=30 --retry-connrefused --waitretry=30 --read-timeout=120 --progress=dot:giga -P "$PLANET_DIR" "$PLANET_URL"
  as_sophox wget -q --tries=10 --retry-connrefused --waitretry=30 -O "$PBF.md5" "$PLANET_URL.md5"
  # The .md5 file names the file it is for, so the name must stay.
  (cd "$PLANET_DIR" && as_sophox md5sum -c "$(basename "$PBF").md5")
}

# docker run of the osm2rdf image as sophox, with the planet's directory mounted read-only
osm2rdf() {
  local uid gid
  uid="$(id -u sophox)" gid="$(id -g sophox)"
  docker run --rm -u "$uid:$gid" -v "$(dirname "$(realpath "$PBF")"):/planet:ro" -v "$SOPHOX_DATA/state:/state" \
    sophox/osm2rdf:local "$@"
}

# --- c. updater state -----------------------------------------------------------------------------------------------
init_state() {
  as_sophox mkdir -p "$SOPHOX_DATA/state"
  local extra=()
  [[ -z "${REPLICATION_URL:-}" ]] || extra+=(--replication-url "$REPLICATION_URL")
  [[ -z "${REPLICATION_SEQUENCE:-}" ]] || extra+=(--sequence "$REPLICATION_SEQUENCE")
  osm2rdf init-state --state-dir /state ${extra[@]+"${extra[@]}"} "/planet/$(basename "$PBF")"
}

# --- d. index (docs/planet-import.md: the streamed build). One after the other with init-state: memory. ---------------
build_index() {
  as_sophox mkdir -p "$SOPHOX_DATA/cache" "$SOPHOX_DATA/index"
  # EXTRA_PARSE_FLAGS is split at spaces on purpose
  # shellcheck disable=SC2086
  as_sophox env NODE_CACHE_DIR="$SOPHOX_DATA/cache" STXXL_MEMORY="$STXXL_MEMORY" \
    scripts/build-index.sh --from-pbf "$PBF" --add-rel-loc --max-geometry-bytes 16384 $EXTRA_PARSE_FLAGS "$SOPHOX_DATA/index"
}

# --- e. start the stack and check it --------------------------------------------------------------------------------
start_stack() {
  systemctl enable --now sophox.service
  local deadline=$((SECONDS + QLEVER_WAIT_MINUTES * 60)) health="" cid
  log "waiting for QLever to load the index (up to $QLEVER_WAIT_MINUTES min)"
  until [[ "$health" == healthy ]]; do
    cid="$("${COMPOSE[@]}" ps -q qlever)"
    health="$([[ -z "$cid" ]] || docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{end}}' "$cid")"
    ((SECONDS < deadline)) || { log "QLever is not healthy after $QLEVER_WAIT_MINUTES min (state: ${health:-no container}); see docker compose logs qlever"; return 1; }
    [[ "$health" == healthy ]] || sleep 15
  done
  log "QLever is healthy"

  # Through Traefik, as a client would. The certificate may still be Traefik's self-signed one (Let's Encrypt needs a
  # moment, and DNS), so -k.
  local port="${TRAEFIK_HTTPS_PORT:-443}" bind="${TRAEFIK_BIND:-127.0.0.1}" out="" i
  [[ "$bind" != 0.0.0.0 ]] || bind=127.0.0.1
  for i in $(seq 1 24); do
    out="$(curl -sk -m 60 --resolve "$SOPHOX_HOST:$port:$bind" "https://$SOPHOX_HOST:$port/sparql" \
      -H 'Accept: text/tab-separated-values' \
      --data-urlencode 'query=SELECT ?d { <https://www.openstreetmap.org> schema:dateModified ?d }' || true)"
    if grep -qE '[0-9]{4}-[0-9]{2}-[0-9]{2}' <<<"$out"; then
      log "query through Traefik works; the data is of: $(tail -n1 <<<"$out")"
      return
    fi
    sleep 5
  done
  log "the test query through Traefik did not answer as expected: ${out:-no answer}"
  return 1
}

# --- f. weekly index rebuild ----------------------------------------------------------------------------------------
enable_timer() { systemctl enable --now sophox-rebuild-index.timer; }

# --- g. free the disk -----------------------------------------------------------------------------------------------
cleanup() {
  rm -rf "$SOPHOX_DATA/cache"
  if [[ -z "$PLANET_FILE" ]]; then
    rm -f "$PBF" "$PBF.md5"
  fi
}

log "import starting; data in $SOPHOX_DATA, planet: ${PLANET_FILE:-$PLANET_URL}"
as_sophox mkdir -p "$MARK"
step images build_images
step download download
step init-state init_state
step index build_index
step start start_stack
step timer enable_timer
step cleanup cleanup
as_sophox touch "$MARK/complete"
log "import complete: https://$SOPHOX_HOST/ is up. The updater now catches up with the planet's age; follow it with: docker compose logs -f osm2rdf-update (in $ROOT)"
