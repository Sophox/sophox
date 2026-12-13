#!/usr/bin/env bash
# A manual tool only: QLever's in-process rebuild currently crashes at planet scale (ad-freiburg/qlever#4178), so no timer
# runs this. The supported way to get rid of the delta is sophox-reindex (scripts/reindex.sh), which makes a new index
# from the updater's state and switches to it. This script is for a small index, or to try a QLever that has fixed it.
#
# Folds the updates that accumulated in QLever (the "delta triples" the minutely updater sends) into the main index.
#
# How QLever does it (QLever docs: https://docs.qlever.dev/rebuild-index/): `POST /` with `cmd=rebuild-index` and the
# access token makes the server write a new index from the current data, including all updates, into a temporary
# directory next to the index (rebuild.<time>.tmp), move the old index away (previous.<time>; here the server is started
# with --rebuild-keep-previous-index-dirs none, so it deletes it), move the new one into place, and switch to it
# in-process. The HTTP request stays open until all of that is done. The server keeps answering queries and accepting
# updates meanwhile, and does not restart, so this script has no downtime to manage. It needs room for a second copy of
# the index. After the swap the update file is empty.
#
# This script: waits for the server, checks there is something to do and enough disk, triggers the rebuild through
# `docker compose exec` (the server's port is not published), waits, and checks the result. The token is read from the
# container's environment by python, so it is not in the argv of any process this script starts.
#
# Usage: scripts/rebuild-index.sh [--force] [--restart] [--clean]
#   --force    rebuild even when there are no delta triples
#   --restart  restart the qlever container afterwards (not needed; it reloads the index in a few seconds to minutes,
#              and queries fail meanwhile). Use it to return memory if the server's RSS grew a lot.
#   --clean    delete a stale rebuild.*.tmp directory left by an interrupted rebuild, then go on
# Environment:
#   COMPOSE_ARGS  how to call compose; default: --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml
#   WAIT_SECONDS  how long to wait for the server to answer before giving up (default 900), so a timer that fires
#                 while the index is still loading after a boot does not skip silently
# The exit status is non-zero whenever the server could not be reached or the rebuild did not complete.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
FORCE=0
RESTART=0
CLEAN=0
WAIT_SECONDS="${WAIT_SECONDS:-900}"
for arg in "$@"; do
  case "$arg" in
    --force) FORCE=1 ;;
    --restart) RESTART=1 ;;
    --clean) CLEAN=1 ;;
    *) sed -n '2,/^set -e/p' "$0" | sed '$d;s/^# \{0,1\}//' >&2; exit 2 ;;
  esac
done
read -r -a COMPOSE <<<"docker compose ${COMPOSE_ARGS:---env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml}"

log() { echo "$(date -Is) $*"; }
die() { log "$*"; exit 1; }
qexec() { "${COMPOSE[@]}" exec -T qlever "$@"; }

# Only one rebuild at a time, and not together with scripts/reindex.sh, which uses the same lock. /run/lock is shared by all
# processes (a /tmp may be private to a unit).
exec 9>/run/lock/sophox-reindex.lock
flock -n 9 || die "Another rebuild or reindex is running"

# Wait (bounded) until the server answers: after a boot the index may still be loading.
ready() { qexec curl -sf -m 5 -o /dev/null 'http://localhost:7001/?cmd=get-settings' 2>/dev/null; }
wait_ready() {
  local deadline=$((SECONDS + WAIT_SECONDS))
  until ready; do
    ((SECONDS < deadline)) || die "QLever did not answer within $WAIT_SECONDS s (container down, or the index is still loading)"
    sleep 10
  done
}
wait_ready

# Python runs inside the container, where the token is in the environment. Prints "<inserted> <deleted>" delta triples:
# an empty INSERT DATA changes nothing and reports the current delta.
DELTA_PY='
import json, os, urllib.request
req = urllib.request.Request("http://localhost:7001/", data=b"update=INSERT+DATA+%7B%7D", headers={
    "Authorization": "Bearer " + os.environ["QLEVER_ACCESS_TOKEN"],
    "Content-Type": "application/x-www-form-urlencoded"})
d = json.load(urllib.request.urlopen(req))["operations"][0]["delta-triples"]["after"]
print(d["inserted"], d["deleted"])'
# Starts the rebuild and waits for the answer (no timeout). Prints the response; exits 3 on an HTTP error that says this rebuild failed (not 429: another rebuild is running, which is not ours to clean up).
REBUILD_PY='
import os, sys, urllib.error, urllib.request
req = urllib.request.Request("http://localhost:7001/", data=b"cmd=rebuild-index", headers={
    "Authorization": "Bearer " + os.environ["QLEVER_ACCESS_TOKEN"],
    "Content-Type": "application/x-www-form-urlencoded"})
try:
    print(" ".join(urllib.request.urlopen(req).read().decode().split()))
except urllib.error.HTTPError as e:
    print("HTTP %d: %s" % (e.code, e.read().decode()[:500]))
    sys.exit(1 if e.code == 429 else 3)'

# Prints "<inserted> <deleted>", or dies if the server cannot be asked or answers nonsense.
delta() {
  local out
  out="$(qexec python3 -c "$DELTA_PY")" || die "Could not read the delta triples from QLever"
  [[ "$out" =~ ^[0-9]+\ [0-9]+$ ]] || die "Unexpected delta answer: $out"
  echo "$out"
}

read -r ins del <<<"$(delta)"
log "Delta triples before: $ins inserted, $del deleted"
if ((ins + del == 0 && FORCE == 0)); then
  log "Nothing to fold in (use --force to rebuild anyway)"
  exit 0
fi

# An interrupted rebuild leaves rebuild.<time>.tmp in the index directory. Changes in the last 5 minutes mean that a
# rebuild (started by someone else) is probably still running.
# shellcheck disable=SC2016 # single quotes on purpose: the container's shell expands the variables, not this one
running="$(qexec bash -c 'find /data -maxdepth 2 -path "/data/rebuild.*.tmp*" -mmin -5 -print -quit; true')" \
  || die "Could not look for a running rebuild"
[[ -z "$running" ]] || die "A rebuild seems to be running already (recent changes in $running)"
# shellcheck disable=SC2016 # as above
stale="$(qexec bash -c 'for d in /data/rebuild.*.tmp; do [ -d "$d" ] && echo "$d"; done; true')" \
  || die "Could not look for leftover rebuild directories"
if [[ -n "$stale" ]]; then
  if ((CLEAN)); then
    log "Removing leftover: $stale"
    # shellcheck disable=SC2086 # the names have no spaces
    qexec rm -rf $stale || die "Could not remove $stale"
  else
    die "Leftover directory from an interrupted rebuild: $stale (in the index directory). Delete it, or run with --clean."
  fi
fi

# The new index is about as big as the old one (a bit bigger with the delta). Need 1.25 times that free.
# shellcheck disable=SC2016 # as above
disk="$(qexec bash -c 'echo $(stat -c %s /data/sophox.index.* /data/sophox.vocabulary.* /data/sophox.internal.* | awk "{s+=\$1} END {print int(s/1024)}") $(df -Pk /data | awk "NR==2 {print \$4}")')" \
  || die "Could not measure the index and the free disk"
[[ "$disk" =~ ^[0-9]+\ [0-9]+$ ]] || die "Unexpected disk numbers: $disk"
read -r index_kb free_kb <<<"$disk"
if ((index_kb == 0 || free_kb < index_kb + index_kb / 4)); then
  die "Not enough disk: the index is $((index_kb / 1024 / 1024)) GiB, $((free_kb / 1024 / 1024)) GiB free (need 1.25 times the index)"
fi

log "Rebuilding (the request stays open until the new index is swapped in; progress: <index dir>/sophox.rebuild-index-log.txt)"
start=$SECONDS
rc=0
response="$(qexec python3 -c "$REBUILD_PY")" || rc=$?
if ((rc == 3)); then
  # QLever answered with an error, so it is no longer writing: its rebuild.<time>.tmp (hundreds of GB on the planet) is garbage
  log "Rebuild failed: $response"
  # QLever swaps by moving the old index to previous.* and then the new files out of rebuild.*.tmp; if the second move
  # failed, the new index is in the tmp directory and must not be deleted.
  # shellcheck disable=SC2016 # as above
  left="$(qexec bash -c 'for d in /data/rebuild.*.tmp; do [ -d "$d" ] && echo "$d"; done; true')" || left=""
  # shellcheck disable=SC2016 # as above
  prev="$(qexec bash -c 'ls -d /data/previous.* 2>/dev/null; true')" || prev="x"
  if [[ -n "$prev" ]]; then
    log "WARNING: the swap failed midway: the old index is in $prev and the new one may be in ${left:-rebuild.*.tmp}. Nothing deleted; a human must look."
  elif [[ -n "$left" ]]; then
    log "Removing the failed rebuild's directory: $left"
    # shellcheck disable=SC2086 # the names have no spaces
    qexec rm -rf $left || log "Could not remove $left"
  fi
  exit 1
fi
((rc == 0)) || die "Rebuild failed: ${response:-no answer}. The server may still be rebuilding; see the container log and <index dir>/sophox.rebuild-index-log.txt"
log "Rebuilt and swapped in after $((SECONDS - start)) s: $response"

if ((RESTART)); then
  log "Restarting qlever"
  "${COMPOSE[@]}" restart qlever
  wait_ready
fi

# The new index must answer, and the delta must be empty (or contain only updates that arrived during the rebuild).
qexec curl -sf -m 60 -G --data-urlencode 'query=SELECT * { ?s ?p ?o } LIMIT 1' -o /dev/null http://localhost:7001/ \
  || die "The test query failed after the rebuild"
read -r ins del <<<"$(delta)"
log "Delta triples after: $ins inserted, $del deleted. Test query ok."
