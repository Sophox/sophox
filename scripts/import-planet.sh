#!/usr/bin/env bash
# The first import of the planet, as sophox-import.service runs it (installed by scripts/install.sh). Runs as root; the
# containers that write the index and the updater state run as the user `sophox` (-u), since QLever and the updater run
# as it, and those files must be theirs.
#
# Resumable: every step writes $SOPHOX_DATA/import/<step>.done and is skipped when that exists; at the end
# $SOPHOX_DATA/import/complete is written, and the unit then no longer starts. After a failure, fix the cause and run
#   systemctl start sophox-import
# To redo a step, delete its .done file. The steps are those of docs/planet-import.md:
#   images -> download -> init-state -> index -> start -> timer -> cleanup
#
# Settings: docker/.env (read, never sourced), and /etc/sophox/import.env or the environment for the rest:
#   PLANET_URL=https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf  what to download; PLANET_URL.md5 must exist
#   PLANET_FILE=/path/x.osm.pbf  use this local file, download nothing (md5 is checked if x.osm.pbf.md5 is beside it);
#                                it is never deleted. (A planet put on the disk beforehand can be used this way.)
#   STXXL_MEMORY=12G             memory for the index sort (default as measured on the 125 GB server)
#   EXTRA_PARSE_FLAGS=           more flags for `osm2rdf parse` (they must then also go to the updater service)
#   QLEVER_WAIT_MINUTES=45       how long to wait for QLever to load the index
#   REPLICATION_URL, REPLICATION_SEQUENCE  for a test with a small file: the replication stream and the sequence that
#                                the file is up to (osm2rdf init-state --replication-url, --sequence)
#   SOPHOX_SKIP_BUILD=1          do not build the images; fail if they are not there (CI loads them from a cache)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

log() { echo "[import $(TZ=America/New_York date '+%F %T %Z')] $*"; }
die() { log "ERROR: $*"; exit 1; }
[[ $EUID -eq 0 ]] || { echo "Run as root (systemctl start sophox-import)" >&2; exit 1; }

# The value of KEY in a dotenv file (the last such line), or nothing. The file is data, not shell: it is never sourced.
env_val() { # file key
  { grep -E "^$2=" "$1" 2>/dev/null || true; } | tail -n1 | cut -d= -f2-
}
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
    ((free_gb >= 2500)) || log "WARNING: the planet import needs about 2.5 TB free (3.2 TB at the peak); $free_gb GB are"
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
    # A dropped connection resumes (-c) and is retried; the 96 GB file takes 20-60 minutes.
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

# --- c. updater state -----------------------------------------------------------------------------------------------
init_state() {
  # This step runs only when there is no finished state, so what is in the directory is left over from a failed run
  mkdir -p "$SOPHOX_DATA/state"
  find "$SOPHOX_DATA/state" -mindepth 1 -delete
  chown "$SUID:$SGID" "$SOPHOX_DATA/state"
  local extra=()
  [[ -z "${REPLICATION_URL:-}" ]] || extra+=(--replication-url "$REPLICATION_URL")
  [[ -z "${REPLICATION_SEQUENCE:-}" ]] || extra+=(--sequence "$REPLICATION_SEQUENCE")
  osm2rdf init-state --state-dir /state ${extra[@]+"${extra[@]}"} "/planet/$(basename "$PBF")"
}

# --- d. index (docs/planet-import.md: the streamed build). One after the other with init-state: memory. ---------------
build_index() {
  mkdir -p "$SOPHOX_DATA/cache" "$SOPHOX_DATA/index"
  chown "$SUID:$SGID" "$SOPHOX_DATA/cache" "$SOPHOX_DATA/index"
  # This unit is a oneshot, so no other build of ours can be running: containers left by an earlier, killed one go
  local old
  old="$(docker ps -aq --filter "label=sophox-index-dir=$SOPHOX_DATA/index")"
  if [[ -n "$old" ]]; then
    log "removing containers of an earlier index build that was interrupted"
    # shellcheck disable=SC2086 # container IDs
    docker rm -f $old >/dev/null
  fi
  # EXTRA_PARSE_FLAGS is split at spaces on purpose
  # shellcheck disable=SC2086
  RUN_USER="$SUID:$SGID" NODE_CACHE_DIR="$SOPHOX_DATA/cache" STXXL_MEMORY="$STXXL_MEMORY" \
    scripts/build-index.sh --from-pbf "$PBF" --add-rel-loc --max-geometry-bytes 16384 $EXTRA_PARSE_FLAGS "$SOPHOX_DATA/index"
  # The script's own files (logs, settings) are root's; the index and its directory must be sophox's
  chown -R "$SUID:$SGID" "$SOPHOX_DATA/index"
}

# --- e. start the stack and check it --------------------------------------------------------------------------------
start_stack() {
  # Traefik runs as the sophox user and keeps its certificates here (install.sh makes it; this is for a hand-made setup)
  mkdir -p "$SOPHOX_DATA/acme"
  chown "$SUID:$SGID" "$SOPHOX_DATA/acme"
  chmod 700 "$SOPHOX_DATA/acme"
  systemctl enable --now sophox.service
  local deadline=$((SECONDS + QLEVER_WAIT_MINUTES * 60)) health="" status="" cid
  log "waiting for QLever to load the index (up to $QLEVER_WAIT_MINUTES min)"
  until [[ "$health" == healthy ]]; do
    cid="$("${COMPOSE[@]}" ps -aq qlever)"
    if [[ -n "$cid" ]]; then
      status="$(docker inspect -f '{{.State.Status}}' "$cid")"
      health="$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{end}}' "$cid")"
      if [[ "$status" == exited || "$status" == restarting || "$status" == dead ]]; then
        log "QLever is $status; its last log lines (the line with the access token left out):"
        docker logs --tail 30 "$cid" 2>&1 | grep -v 'Access token' || true
        return 1
      fi
    fi
    ((SECONDS < deadline)) || { log "QLever is not healthy after $QLEVER_WAIT_MINUTES min (state: ${health:-no container}); see docker compose logs qlever"; return 1; }
    [[ "$health" == healthy ]] || sleep 15
  done
  log "QLever is healthy"

  # Through Traefik, as a client would. The certificate may still be Traefik's self-signed one (Let's Encrypt needs a
  # moment, and DNS), so -k.
  local port="${TRAEFIK_HTTPS_PORT:-443}" bind="${TRAEFIK_BIND:-127.0.0.1}" out="" _
  [[ "$bind" != 0.0.0.0 ]] || bind=127.0.0.1
  for _ in $(seq 1 24); do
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
mkdir -p "$MARK"
preflight
step images build_images
step download download
step init-state init_state
step index build_index
step start start_stack
step timer enable_timer
step cleanup cleanup
touch "$MARK/complete"
log "import complete: https://$SOPHOX_HOST/ is up (the Let's Encrypt certificate may take a minute more: docker compose logs traefik). The updater now catches up with the planet's age; follow it with: docker compose logs -f osm2rdf-update (in $ROOT)"
