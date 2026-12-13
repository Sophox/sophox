#!/usr/bin/env bash
# Makes a new QLever index from the updater's state and switches to it, while the old QLever keeps answering queries.
# sophox-reindex.timer runs it monthly (sophox-reindex.service); run it by hand with  systemctl start sophox-reindex
#
# Why: QLever keeps the updates in a delta that every query merges in, and that grows by the minute; a new index has none.
# QLever's own `cmd=rebuild-index` crashes at planet scale (ad-freiburg/qlever#4178), so the index is made as the first
# one was, from a stream of Turtle, but from the state (`osm2rdf export`) instead of the planet file.
#
# What it does (docs/planet-import.md, "Monthly reindex"):
#   1. checks: the import is complete, the state keeps tags, enough disk; removes an index.new left by a failed run
#   2. stops the updater (the state is then still), QLever goes on answering from the data it has
#   3. builds $SOPHOX_DATA/index.new from the state with scripts/build-index.sh --from-state, as the sophox user, with less
#      memory than the first import, so that it fits beside the serving QLever
#   4. the switch, the only time QLever is away (minutes): stops qlever, index -> index.old, index.new -> index (the same
#      file system: instant), starts qlever, waits until it is healthy, and checks that it has the data the old one had
#   5. starts the updater, which continues from the state's position; deletes index.old
# A failure before the switch removes index.new and starts the updater; one during the switch puts the old index back and
# starts QLever and the updater. The exit status is non-zero in both, and the journal (journalctl -u sophox-reindex) says
# what happened. The live index is never deleted, and the state is only read, by the export.
#
# Settings, in /etc/sophox/reindex.env (read by the unit) or the environment. The defaults are estimates for the 24 CPU,
# 125 GB server with QLever serving (~27-45 GiB of memory for the build, from the planet import's 75 GiB peak at
# STXXL_MEMORY=12G, 12 threads and 10 M triples per batch), not measurements: see docs/planet-import.md.
#   REINDEX_STXXL_MEMORY=6G           memory for the sort (STXXL_MEMORY of build-index.sh)
#   REINDEX_THREADS=8                 threads of qlever-index (NUM_THREADS)
#   REINDEX_TRIPLES_PER_BATCH=5000000 triples per parser batch (TRIPLES_PER_BATCH)
#   REINDEX_EXPORT_WORKERS=8          threads of `osm2rdf export`
#   REINDEX_MEMORY=60g                hard memory limit of each build container (docker --memory); one over it is killed
#                                     and the reindex fails, rather than QLever being squeezed. The build is also
#                                     the first the kernel's OOM killer takes (--oom-score-adj 600)
#   REINDEX_EXTRA_FLAGS=              more conversion flags of `osm2rdf export`, if the updater service has the same more
#   REINDEX_WAIT_MINUTES=45           how long to wait for QLever to load the new (and, on a failure, the old) index
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

log() { echo "[reindex $(TZ=America/New_York date '+%F %T %Z')] $*"; }
die() { log "ERROR: $*"; exit 1; }
[[ $EUID -eq 0 ]] || { echo "Run as root (systemctl start sophox-reindex)" >&2; exit 1; }
# shellcheck source=lib.sh
source "$ROOT/scripts/lib.sh"

ENV_FILE=docker/.env
[[ -r "$ENV_FILE" ]] || die "$ROOT/$ENV_FILE is missing"
SOPHOX_DATA="$(env_val $ENV_FILE SOPHOX_DATA)"
SOPHOX_HOST="$(env_val $ENV_FILE SOPHOX_HOST)"
SUID="$(env_val $ENV_FILE SOPHOX_UID)"
SGID="$(env_val $ENV_FILE SOPHOX_GID)"
TRAEFIK_HTTPS_PORT="$(env_val $ENV_FILE TRAEFIK_HTTPS_PORT)"
TRAEFIK_BIND="$(env_val $ENV_FILE TRAEFIK_BIND)"
[[ -n "$SOPHOX_DATA" && -n "$SOPHOX_HOST" && -n "$SUID" && -n "$SGID" ]] || die "$ENV_FILE must have SOPHOX_DATA, SOPHOX_HOST, SOPHOX_UID and SOPHOX_GID"

REINDEX_STXXL_MEMORY="${REINDEX_STXXL_MEMORY:-6G}"
REINDEX_THREADS="${REINDEX_THREADS:-8}"
REINDEX_TRIPLES_PER_BATCH="${REINDEX_TRIPLES_PER_BATCH:-5000000}"
REINDEX_EXPORT_WORKERS="${REINDEX_EXPORT_WORKERS:-8}"
REINDEX_MEMORY="${REINDEX_MEMORY:-60g}"
REINDEX_EXTRA_FLAGS="${REINDEX_EXTRA_FLAGS:-}"
REINDEX_WAIT_MINUTES="${REINDEX_WAIT_MINUTES:-45}"
COMPOSE=(docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater)
# Only the service named: no other container is recreated or restarted
UP=("${COMPOSE[@]}" up -d --no-deps --no-recreate)
INDEX="$SOPHOX_DATA/index" NEW="$SOPHOX_DATA/index.new" OLD="$SOPHOX_DATA/index.old" FAILED="$SOPHOX_DATA/index.failed"
STATE="$SOPHOX_DATA/state"

# One reindex at a time, and not together with scripts/rebuild-index.sh (which uses the same lock). Not in /tmp, which a
# unit may make private.
exec 9>/run/lock/sophox-reindex.lock
flock -n 9 || die "Another reindex (or rebuild-index.sh) is running"

# --- what to undo on the way out -------------------------------------------------------------------------------------
# STAGE says how far it got, and so what the exit has to do:
#   start     nothing changed yet
#   building  the updater is stopped and index.new is being made: remove index.new, start the updater
#   swapping  qlever is stopped (and the directories may be moved: the existing ones say how far): put the old index back, start qlever and the updater
#   switched  the new index is live and checked: only the updater is to be started
#   finished  nothing to undo
STAGE=start SAMPLER_PID="" MINFREE_FILE=""
T0=$SECONDS
PHASES=()
phase() { # name: ends the phase before, starts this one
  local now=$SECONDS
  if [[ -n "${PHASE_NAME:-}" ]]; then
    PHASES+=("$PHASE_NAME $(((now - PHASE_T0 + 30) / 60)) min")
    log "phase $PHASE_NAME took $(((now - PHASE_T0) / 60)) min $(((now - PHASE_T0) % 60)) s"
  fi
  PHASE_NAME="${1:-}" PHASE_T0=$now
}
PHASE_NAME="" PHASE_T0=$SECONDS

rollback_swap() {
  log "putting the old index back"
  "${COMPOSE[@]}" stop qlever || true
  # index.old exists only once the live index was moved to it; then whatever is in index is the new one, and goes
  if [[ -d "$OLD" ]]; then
    if [[ -e "$INDEX" ]]; then
      rm -rf "$FAILED"
      mv "$INDEX" "$FAILED"
    fi
    mv "$OLD" "$INDEX"
  fi
  rm -rf "$FAILED" "$NEW"
  "${UP[@]}" qlever || log "ERROR: could not start qlever: docker compose up -d qlever"
  wait_qlever_healthy "$REINDEX_WAIT_MINUTES" || log "ERROR: QLever with the old index is not healthy; look at docker compose logs qlever"
}
on_exit() {
  local rc=$?
  set +e
  trap - EXIT
  trap '' INT TERM
  [[ -z "$SAMPLER_PID" ]] || kill "$SAMPLER_PID" 2>/dev/null || true
  case "$STAGE" in
    building)
      log "removing $NEW and starting the updater again"
      docker ps -aq --filter "label=sophox-index-dir=$NEW" | xargs -r docker rm -f >/dev/null 2>&1 || true
      rm -rf "$NEW"
      ;;
    swapping)
      log "the switch failed"
      rollback_swap
      ;;
  esac
  if [[ "$STAGE" != start && "$STAGE" != finished ]]; then
    "${UP[@]}" osm2rdf-update || log "ERROR: could not start the updater: docker compose --profile updater up -d osm2rdf-update"
  fi
  if ((rc != 0)); then
    log "FAILED (exit $rc) after $(((SECONDS - T0) / 60)) min. The old index is the live one; nothing was lost. See above for the cause."
  fi
  exit "$rc"
}
trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- 1. checks ---------------------------------------------------------------------------------------------------------
phase checks
log "starting; data in $SOPHOX_DATA; memory limit $REINDEX_MEMORY, sort memory $REINDEX_STXXL_MEMORY, $REINDEX_THREADS threads, $REINDEX_TRIPLES_PER_BATCH triples per batch"
[[ -e "$SOPHOX_DATA/import/complete" ]] || die "the import is not complete ($SOPHOX_DATA/import/complete is missing); this is for a running server"
[[ -e "$SOPHOX_DATA/import/state-with-tags" ]] ||
  die "the state keeps no tags (it was made by an older install or with --no-tags), so no index can be made from it. Make it again with osm2rdf init-state from a planet file, as docs/planet-import.md step 3 says, and create $SOPHOX_DATA/import/state-with-tags"
[[ -d "$INDEX" && -s "$INDEX/sophox.index.pso" ]] || die "there is no index in $INDEX"
[[ ! -e "$OLD" && ! -e "$FAILED" ]] ||
  die "$OLD or $FAILED is left by a run that died during the switch. Check which index is the good one (the one QLever serves is $INDEX), put it in $INDEX, and delete the others; then run this again"
if [[ -e "$NEW" ]]; then
  log "removing $NEW, left by an earlier run that failed"
  docker ps -aq --filter "label=sophox-index-dir=$NEW" | xargs -r docker rm -f >/dev/null 2>&1 || true
  rm -rf "$NEW"
fi
STACK_CID="$("${COMPOSE[@]}" ps -q qlever)"
[[ -n "$STACK_CID" && "$(docker inspect -f '{{.State.Health.Status}}' "$STACK_CID")" == healthy ]] || die "QLever is not healthy: not touching anything"
BEFORE="$(data_position)"
[[ -n "$BEFORE" ]] || die "QLever (through Traefik) has no marker and dateModified; the updater has not run yet?"
log "the data now: $BEFORE"

index_bytes="$(du -sb "$INDEX" | cut -f1)"
free_bytes="$(df -B1 --output=avail "$SOPHOX_DATA" | tail -n1 | tr -d ' ')"
need_bytes=$((index_bytes * 13 / 10 + 50 * 1000 * 1000 * 1000))
log "the index is $((index_bytes / 1000000000)) GB; free space $((free_bytes / 1000000000)) GB; needed (1.3 x the index + 50 GB) $((need_bytes / 1000000000)) GB"
((free_bytes >= need_bytes)) || die "not enough free disk space in $SOPHOX_DATA"

# --- 2. the updater stops; QLever goes on ------------------------------------------------------------------------------
phase stop-updater
STAGE=building
log "stopping the updater (it finishes the batch in progress, up to 5 min); QLever keeps serving, without new updates"
"${COMPOSE[@]}" stop osm2rdf-update

# --- 3. the new index ----------------------------------------------------------------------------------------------------
phase build
mkdir -p "$NEW"
chown "$SUID:$SGID" "$NEW"
# The lowest free space seen, for the log
MINFREE_FILE="$(mktemp)"
(
  while :; do
    df -B1 --output=avail "$SOPHOX_DATA" | tail -n1 | tr -d ' ' >"$MINFREE_FILE.now"
    if [[ ! -s "$MINFREE_FILE" || "$(cat "$MINFREE_FILE.now")" -lt "$(cat "$MINFREE_FILE")" ]]; then cp "$MINFREE_FILE.now" "$MINFREE_FILE"; fi
    sleep 20
  done
) &
SAMPLER_PID=$!
# The conversion flags are those of the updater service, which compose reads from docker/qlever.env too. The extra flags and the build's
# settings are split at spaces on purpose.
ADD_REL_LOC="$(env_val docker/qlever.env OSM2RDF_ADD_REL_LOC)"
MAX_GEOMETRY_BYTES="$(env_val docker/qlever.env OSM2RDF_MAX_GEOMETRY_BYTES)"
[[ -n "$ADD_REL_LOC" && -n "$MAX_GEOMETRY_BYTES" ]] || die "docker/qlever.env has no OSM2RDF_ADD_REL_LOC and OSM2RDF_MAX_GEOMETRY_BYTES"
# shellcheck disable=SC2086
RUN_USER="$SUID:$SGID" STXXL_MEMORY="$REINDEX_STXXL_MEMORY" NUM_THREADS="$REINDEX_THREADS" TRIPLES_PER_BATCH="$REINDEX_TRIPLES_PER_BATCH" \
  DOCKER_RUN_OPTS="--memory $REINDEX_MEMORY --memory-swap $REINDEX_MEMORY --oom-score-adj 600" \
  scripts/build-index.sh --from-state "$STATE" --workers "$REINDEX_EXPORT_WORKERS" \
  --add-rel-loc="$ADD_REL_LOC" --max-geometry-bytes "$MAX_GEOMETRY_BYTES" $REINDEX_EXTRA_FLAGS "$NEW"
# The script's own files (logs, settings) are root's; the index and its directory must be sophox's
chown -R "$SUID:$SGID" "$NEW"
kill "$SAMPLER_PID" 2>/dev/null || true
SAMPLER_PID=""
new_bytes="$(du -sb "$NEW" | cut -f1)"
min_free="$(cat "$MINFREE_FILE")"
rm -f "$MINFREE_FILE" "$MINFREE_FILE.now"
log "the new index is $((new_bytes / 1000000000)) GB (the live one $((index_bytes / 1000000000)) GB); at the build's peak $((min_free / 1000000000)) GB of the disk were free (of $((free_bytes / 1000000000)) before)"
[[ -s "$NEW/sophox.index.pso" && ! -e "$NEW/sophox.BUILD-FAILED" ]] || die "the build left no good index in $NEW"
# The old index is still live and is of the state's position, which the export wrote to the new one as well
if [[ -e "$NEW/sophox.update-triples" && -s "$NEW/sophox.update-triples" ]]; then die "the new index has updates ($NEW/sophox.update-triples): not an index of the state alone"; fi

# --- 4. the switch ------------------------------------------------------------------------------------------------------
phase switch
STAGE=swapping
log "switching: QLever is away from now until it has loaded the new index"
"${COMPOSE[@]}" stop qlever
mv "$INDEX" "$OLD"
mv "$NEW" "$INDEX"
"${UP[@]}" qlever
wait_qlever_healthy "$REINDEX_WAIT_MINUTES"
AFTER=""
for _ in $(seq 1 24); do
  AFTER="$(data_position)"
  [[ -z "$AFTER" ]] || break
  sleep 5
done
[[ -n "$AFTER" ]] || die "the new index does not answer the test query through Traefik"
log "the data now: $AFTER"
[[ "$AFTER" == "$BEFORE" ]] || die "the new index is not of the old index's position: before '$BEFORE', after '$AFTER'"
STAGE=switched
log "the new index is live; the old one is kept until the updater is running"

# --- 5. the updater continues; the old index goes ----------------------------------------------------------------------
phase updater
"${UP[@]}" osm2rdf-update
sleep 10
UPDATER_CID="$("${COMPOSE[@]}" ps -q osm2rdf-update)"
if [[ -z "$UPDATER_CID" || "$(docker inspect -f '{{.State.Running}}' "$UPDATER_CID")" != true ]]; then
  log "ERROR: the updater is not running after the switch; its last log lines:"
  "${COMPOSE[@]}" logs --tail 30 osm2rdf-update || true
  # The new index stays: nothing is wrong with it that the old one would fix (it was of the same position)
  STAGE=finished
  die "the updater did not start on the new index"
fi
log "the updater is running"
phase delete-old
rm -rf "$OLD"
STAGE=finished
phase ""
log "done in $(((SECONDS - T0) / 60)) min: ${PHASES[*]}; the outage was the phase switch"
