#!/usr/bin/env bash
# The first import of the planet, as sophox-import.service runs it (installed by scripts/install.sh). Runs as root; the
# containers that write the index and the updater state run as the user `sophox` (-u), since QLever and the updater run
# as it, and those files must be theirs.
#
# Resumable: every step writes $SOPHOX_DATA/import/<step>.done and is skipped when that exists; at the end
# $SOPHOX_DATA/import/complete is written, and the unit then no longer starts. After a failure, fix the cause and run
#   systemctl start sophox-import
# To redo a step, delete its .done file. The steps are those of docs/planet-import.md:
#   images -> download -> init-state -> catch-up -> wiki -> index -> start -> caught-up -> timer -> cleanup
# The index is made from the updater's state, not from the planet file: init-state keeps the tags, catch-up brings the state
# to the present (so that the index is current when it starts, and the planet file, 96 GB, can be deleted before the build),
# and `osm2rdf export` streams the state into qlever-index. The updater then only has the last hours to apply.
#
# Settings: docker/.env (read, never sourced), and /etc/sophox/import.env or the environment for the rest:
#   PLANET_URL=https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf  what to download; PLANET_URL.md5 must exist
#   PLANET_FILE=/path/x.osm.pbf  use this local file, download nothing (md5 is checked if x.osm.pbf.md5 is beside it);
#                                it is never deleted. (A planet put on the disk beforehand can be used this way.)
#   STXXL_MEMORY=12G             memory for the index sort (default as measured on the 125 GB server)
#   EXTRA_PARSE_FLAGS=           more conversion flags for `osm2rdf export` (they must then also go to the updater service,
#                                and to REINDEX_EXTRA_FLAGS); the standard ones are in docker/qlever.env
#   QLEVER_WAIT_MINUTES=45       how long to wait for QLever to load the index
#   CATCHUP_MAX_LAG_MINUTES=30   the data counts as caught up when it is at most this far behind the replication server
#   CATCHUP_WAIT_HOURS=12        how long to wait for that after the stack starts
#   REPLICATION_URL, REPLICATION_SEQUENCE  for a test with a small file: the replication stream and the sequence that
#                                the file is up to (osm2rdf init-state --replication-url, --sequence). The stream is also
#                                the one the caught-up check compares with; without it, it is the planet's minutely one
#   WIKI_API_URL=                the OSM wiki's API for its Wikibase items (default https://wiki.openstreetmap.org/w/api.php);
#                                `off` leaves the wiki's items out (the osm2rdf-wiki service reads docker/.env for the same name)
#   SOPHOX_SKIP_BUILD=1          do not build the images; fail if they are not there (CI loads them from a cache)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

log() { echo "[import $(TZ=America/New_York date '+%F %T %Z')] $*"; }
die() { log "ERROR: $*"; exit 1; }
[[ $EUID -eq 0 ]] || { echo "Run as root (systemctl start sophox-import)" >&2; exit 1; }

# shellcheck source=lib.sh
source "$ROOT/scripts/lib.sh"
ENV_FILE=docker/.env
[[ -r "$ENV_FILE" ]] || die "$ROOT/$ENV_FILE is missing (scripts/install.sh writes it)"
SOPHOX_DATA="$(env_val $ENV_FILE SOPHOX_DATA)"
SOPHOX_HOST="$(env_val $ENV_FILE SOPHOX_HOST)"
ACME_EMAIL="$(env_val $ENV_FILE ACME_EMAIL)"
TOKEN="$(env_val $ENV_FILE QLEVER_ACCESS_TOKEN)"
SUID="$(env_val $ENV_FILE SOPHOX_UID)"
SGID="$(env_val $ENV_FILE SOPHOX_GID)"
TRAEFIK_HTTPS_PORT="$(env_val $ENV_FILE TRAEFIK_HTTPS_PORT)"
TRAEFIK_BIND="$(env_val $ENV_FILE TRAEFIK_BIND)"
QLEVER_IMAGE="$(env_val docker/qlever.env QLEVER_IMAGE)"
[[ -n "$SOPHOX_DATA" && -n "$SOPHOX_HOST" && -n "$ACME_EMAIL" && -n "$TOKEN" && -n "$SUID" && -n "$SGID" && -n "$QLEVER_IMAGE" ]] ||
  die "$ENV_FILE must have SOPHOX_DATA, SOPHOX_HOST, ACME_EMAIL, QLEVER_ACCESS_TOKEN, SOPHOX_UID and SOPHOX_GID (and docker/qlever.env QLEVER_IMAGE)"
[[ "$SOPHOX_HOST" != sophox.example.org && "$ACME_EMAIL" != admin@example.org ]] || die "$ENV_FILE still has the example host or e-mail"

CUSTOM_PLANET="${PLANET_URL+x}${PLANET_FILE:+x}"
PLANET_URL="${PLANET_URL:-https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf}"
PLANET_FILE="${PLANET_FILE:-}"
STXXL_MEMORY="${STXXL_MEMORY:-12G}"
EXTRA_PARSE_FLAGS="${EXTRA_PARSE_FLAGS:-}"
QLEVER_WAIT_MINUTES="${QLEVER_WAIT_MINUTES:-45}"
CATCHUP_MAX_LAG_MINUTES="${CATCHUP_MAX_LAG_MINUTES:-30}"
CATCHUP_WAIT_HOURS="${CATCHUP_WAIT_HOURS:-12}"
MARK="$SOPHOX_DATA/import"
PLANET_DIR="$SOPHOX_DATA/planet"
COMPOSE=(docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater)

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
  touch "$MARK/$name.done"
  log "step $name: done in $(((SECONDS - t0) / 60)) min"
}

# --- 0. what this machine has ---------------------------------------------------------------------------------------
preflight() {
  mkdir -p "$SOPHOX_DATA"
  local free_gb ram_gb
  free_gb=$(($(df -B1 --output=avail "$SOPHOX_DATA" | tail -n1) / 1000000000))
  ram_gb=$(($(awk '/^MemTotal:/ {print $2}' /proc/meminfo) / 1000000))
  log "this machine: $(nproc) CPUs, $ram_gb GB RAM, $free_gb GB free in $SOPHOX_DATA"
  if [[ -z "$CUSTOM_PLANET" ]]; then
    ((free_gb >= 2700)) || log "WARNING: the planet import needs about 2.7 TB free (3.4 TB at the peak); $free_gb GB are"
    ((ram_gb >= 100)) || log "WARNING: the planet index is tuned for 125 GB RAM; $ram_gb GB may be killed by the OOM killer (lower STXXL_MEMORY)"
  fi
}

# --- a. images ------------------------------------------------------------------------------------------------------
build_images() {
  if [[ -n "${SOPHOX_SKIP_BUILD:-}" ]]; then # CI loads the images it has cached
    local img
    for img in sophox/osm2rdf:local sophox/sparql-proxy:local sophox/gui:local; do
      docker image inspect "$img" >/dev/null 2>&1 || die "SOPHOX_SKIP_BUILD is set but the image $img is missing"
    done
  else
    # The first build compiles the importer (a few minutes) and the GUI; later `compose up --build` reuses the layers.
    docker build -f docker/rust.Dockerfile --target osm2rdf -t sophox/osm2rdf:local .
    "${COMPOSE[@]}" build gui sparql-proxy
  fi
  docker image inspect "$QLEVER_IMAGE" >/dev/null 2>&1 || docker pull "$QLEVER_IMAGE"
}

# --- b. the planet --------------------------------------------------------------------------------------------------
check_md5() { (cd "$(dirname "$1")" && md5sum -c "$(basename "$1").md5"); }
download() {
  if [[ -n "$PLANET_FILE" ]]; then
    [[ -s "$PLANET_FILE" ]] || die "PLANET_FILE $PLANET_FILE does not exist"
    if [[ -s "$PLANET_FILE.md5" ]]; then check_md5 "$PLANET_FILE"; else log "no $PLANET_FILE.md5: not checking"; fi
    return
  fi
  mkdir -p "$PLANET_DIR"
  local attempt
  for attempt in 1 2; do
    # A dropped connection resumes (-c) and is retried; the 96 GB file took 21 minutes on the production server.
    wget -c --tries=30 --retry-connrefused --waitretry=30 --read-timeout=120 --progress=dot:giga -P "$PLANET_DIR" "$PLANET_URL"
    wget -q --tries=10 --retry-connrefused --waitretry=30 -O "$PBF.md5" "$PLANET_URL.md5"
    # The .md5 file names the file it is for, so the name must stay.
    if check_md5 "$PBF"; then return; fi
    ((attempt == 1)) || die "the planet's md5 does not match twice; the download or the server is bad"
    log "md5 mismatch: deleting the file and downloading it once more"
    rm -f "$PBF" "$PBF.md5"
  done
}

# docker run of the osm2rdf image as sophox, with the planet's directory mounted read-only
osm2rdf() {
  docker run --rm -u "$SUID:$SGID" -v "$(dirname "$(realpath "$PBF")"):/planet:ro" -v "$SOPHOX_DATA/state:/state" \
    sophox/osm2rdf:local "$@"
}

# --- b2. the wiki's items: the cache that build-index.sh adds to the index (docs/design.md). The wiki being down is only a
# warning: the index is then made without them, and the follower (osm2rdf-wiki) fills the cache and QLever when it can.
# The step is repeatable (delete import/wiki.done); WIKI_API_URL=off skips it.
wiki_items() {
  mkdir -p "$SOPHOX_DATA/wiki"
  chown "$SUID:$SGID" "$SOPHOX_DATA/wiki"
  local env=()
  [[ -z "${WIKI_API_URL+x}" ]] || env=(-e "WIKI_API_URL=$WIKI_API_URL")
  docker run --rm -u "$SUID:$SGID" ${env[@]+"${env[@]}"} -v "$SOPHOX_DATA/wiki:/wiki" sophox/osm2rdf:local wiki sync --dir /wiki ||
    log "WARNING: the wiki's items could not be downloaded; the index is made without what is missing, and osm2rdf-wiki adds it later"
}

# --- c. updater state, with tags (they are what `export` makes the index from) ----------------------------------------
init_state() {
  # This step runs only when there is no finished state, so what is in the directory is left over from a failed run
  [[ -s "$PBF" ]] || die "the planet file $PBF is not there (it is deleted after the catch-up): delete $MARK/download.done and run systemctl start sophox-import again"
  # A new state invalidates what was made from the old one
  rm -f "$MARK/state-with-tags" "$MARK/catch-up.done" "$MARK/index.done"
  mkdir -p "$SOPHOX_DATA/state"
  find "$SOPHOX_DATA/state" -mindepth 1 -delete
  chown "$SUID:$SGID" "$SOPHOX_DATA/state"
  local extra=()
  [[ -z "${REPLICATION_URL:-}" ]] || extra+=(--replication-url "$REPLICATION_URL")
  [[ -z "${REPLICATION_SEQUENCE:-}" ]] || extra+=(--sequence "$REPLICATION_SEQUENCE")
  osm2rdf init-state --state-dir /state ${extra[@]+"${extra[@]}"} "/planet/$(basename "$PBF")"
  # What scripts/reindex.sh (and install.sh) check before they rely on the state to make an index
  touch "$MARK/state-with-tags"
}

# --- d. bring the state to the present; the planet file is then not needed -----------------------------------------------
catch_up() {
  local extra=()
  [[ -z "${REPLICATION_URL:-}" ]] || extra+=(--replication-url "$REPLICATION_URL")
  osm2rdf catch-up --state-dir /state ${extra[@]+"${extra[@]}"}
  if [[ -z "$PLANET_FILE" ]]; then # a file the operator gave is never deleted
    log "deleting the planet file: the rest is made from the state"
    rm -f "$PBF" "$PBF.md5"
  fi
}

# --- e. index, streamed from the state (docs/planet-import.md). No QLever runs yet, so the build has the memory. -----------
build_index() {
  mkdir -p "$SOPHOX_DATA/index"
  chown "$SUID:$SGID" "$SOPHOX_DATA/index"
  # This unit is a oneshot, so no other build of ours can be running: containers left by an earlier, killed one go
  local old
  old="$(docker ps -aq --filter "label=sophox-index-dir=$SOPHOX_DATA/index")"
  if [[ -n "$old" ]]; then
    log "removing containers of an earlier index build that was interrupted"
    # shellcheck disable=SC2086 # container IDs
    docker rm -f $old >/dev/null
  fi
  local add_rel_loc max_geometry_bytes
  add_rel_loc="$(env_val docker/qlever.env OSM2RDF_ADD_REL_LOC)"
  max_geometry_bytes="$(env_val docker/qlever.env OSM2RDF_MAX_GEOMETRY_BYTES)"
  [[ -n "$add_rel_loc" && -n "$max_geometry_bytes" ]] || die "docker/qlever.env has no OSM2RDF_ADD_REL_LOC and OSM2RDF_MAX_GEOMETRY_BYTES"
  # EXTRA_PARSE_FLAGS is split at spaces on purpose
  # shellcheck disable=SC2086
  RUN_USER="$SUID:$SGID" STXXL_MEMORY="$STXXL_MEMORY" \
    WIKI_DIR="$SOPHOX_DATA/wiki" scripts/build-index.sh --from-state "$SOPHOX_DATA/state" --add-rel-loc="$add_rel_loc" --max-geometry-bytes "$max_geometry_bytes" \
    $EXTRA_PARSE_FLAGS "$SOPHOX_DATA/index"
  # The script's own files (logs, settings) are root's; the index and its directory must be sophox's
  chown -R "$SUID:$SGID" "$SOPHOX_DATA/index"
}

# --- f. start the stack and check it --------------------------------------------------------------------------------
start_stack() {
  # Traefik runs as the sophox user and keeps its certificates here (install.sh makes it; this is for a hand-made setup)
  mkdir -p "$SOPHOX_DATA/acme"
  chown "$SUID:$SGID" "$SOPHOX_DATA/acme"
  chmod 700 "$SOPHOX_DATA/acme"
  systemctl enable --now sophox.service
  wait_qlever_healthy "$QLEVER_WAIT_MINUTES" || return 1

  # Through Traefik, as a client would
  local out="" _
  for _ in $(seq 1 24); do
    out="$(sparql_via_traefik 'SELECT ?d { <https://www.openstreetmap.org> schema:dateModified ?d }')"
    if grep -qE '[0-9]{4}-[0-9]{2}-[0-9]{2}' <<<"$out"; then
      log "query through Traefik works; the data is of: $(tail -n1 <<<"$out")"
      return
    fi
    sleep 5
  done
  log "the test query through Traefik did not answer as expected: ${out:-no answer}"
  return 1
}

# --- g. wait until the updater has closed the gap -----------------------------------------------------------------------
# The data is caught up when its dateModified (the time of the last diff the updater applied) is at most
# CATCHUP_MAX_LAG_MINUTES behind the time in the replication server's state.txt, i.e. behind the newest diff there is. The
# server's clock is the reference, not this machine's, and the same check serves the planet's minutely stream and a test's
# stream, whose last diff is years old: there the data is exactly at the server's time.
replication_time() { # the time in the stream's state.txt, as 2021-03-04T05:06:07, or nothing
  local url="${REPLICATION_URL:-https://planet.openstreetmap.org/replication/minute}" text
  url="${url#file://}"
  if [[ "$url" == http://* || "$url" == https://* ]]; then
    text="$(curl -sfL -m 30 "${url%/}/state.txt" || true)" # planet.openstreetmap.org redirects to S3
  else
    text="$(cat "$url/state.txt" 2>/dev/null || true)"
  fi
  iso_time <<<"${text//\\/}"
}
wait_caught_up() {
  local deadline=$((SECONDS + CATCHUP_WAIT_HOURS * 3600)) server data lag="" next_log=0
  log "waiting for the updater to catch up (at most $CATCHUP_MAX_LAG_MINUTES min behind the replication server; up to $CATCHUP_WAIT_HOURS h)"
  while :; do
    server="$(replication_time)"
    data="$(data_position | iso_time)"
    if [[ -n "$server" && -n "$data" ]]; then
      lag=$((($(date -u -d "${server}Z" +%s) - $(date -u -d "${data}Z" +%s)) / 60))
      if ((lag <= CATCHUP_MAX_LAG_MINUTES)); then
        log "caught up: the data is of $data, the replication server's of $server ($lag min)"
        return
      fi
    fi
    if ((SECONDS >= next_log)); then
      log "the data is of ${data:-unknown}, the replication server's of ${server:-unknown}: ${lag:+$lag min }behind"
      next_log=$((SECONDS + 300))
    fi
    ((SECONDS < deadline)) || { log "not caught up after $CATCHUP_WAIT_HOURS h; the updater goes on (docker compose logs osm2rdf-update). Run systemctl start sophox-import to wait again"; return 1; }
    sleep 30
  done
}

# --- h. monthly reindex -------------------------------------------------------------------------------------------------
enable_timer() { systemctl enable --now sophox-reindex.timer; }

# --- i. free the disk -----------------------------------------------------------------------------------------------
cleanup() {
  rm -rf "$SOPHOX_DATA/cache"
  if [[ -z "$PLANET_FILE" ]]; then
    rm -f "$PBF" "$PBF.md5"
  fi
}

log "import starting; data in $SOPHOX_DATA, planet: ${PLANET_FILE:-$PLANET_URL}"
mkdir -p "$MARK"
preflight
step images build_images
# The planet file is deleted after the catch-up: if the state has to be made again, it is downloaded again
[[ -e "$MARK/init-state.done" || -s "$PBF" ]] || rm -f "$MARK/download.done"
step download download
step init-state init_state
step catch-up catch_up
step wiki wiki_items
step index build_index
step start start_stack
step caught-up wait_caught_up
step timer enable_timer
step cleanup cleanup
touch "$MARK/complete"
log "import complete: https://$SOPHOX_HOST/ is up (the Let's Encrypt certificate may take a minute more: docker compose logs traefik). The data is current; follow the updater with: docker compose logs -f osm2rdf-update (in $ROOT)"
