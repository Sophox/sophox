#!/usr/bin/env bash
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
# This script: checks there is something to do and enough disk, triggers the rebuild through `docker compose exec` (the
# server's port is not published, and the token never leaves the container), waits, and checks the result.
#
# Usage: scripts/rebuild-index.sh [--force] [--restart]
#   --force    rebuild even when there are no delta triples
#   --restart  restart the qlever container afterwards (not needed; it reloads the index in a few seconds to minutes,
#              and queries fail meanwhile). Use it to return memory if the server's RSS grew a lot.
# Environment:
#   COMPOSE_ARGS  how to call compose; default: --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
FORCE=0
RESTART=0
for arg in "$@"; do
  case "$arg" in
    --force) FORCE=1 ;;
    --restart) RESTART=1 ;;
    *) sed -n '2,/^set -e/p' "$0" | sed '$d;s/^# \{0,1\}//' >&2; exit 2 ;;
  esac
done
read -r -a COMPOSE <<<"docker compose ${COMPOSE_ARGS:---env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml}"

log() { echo "$(date -Is) $*"; }
qexec() { "${COMPOSE[@]}" exec -T qlever "$@"; }

# Only one rebuild at a time (a timer run and a manual one, for instance).
exec 9>"${TMPDIR:-/tmp}/sophox-rebuild-index.lock"
flock -n 9 || { log "Another rebuild is running"; exit 1; }

# Runs inside the container, where the token is in the environment. Prints "<inserted> <deleted>" delta triples:
# an empty INSERT DATA changes nothing and reports the current delta.
DELTA_PY='
import json, os, urllib.request
req = urllib.request.Request("http://localhost:7001/", data=b"update=INSERT+DATA+%7B%7D", headers={
    "Authorization": "Bearer " + os.environ["QLEVER_ACCESS_TOKEN"],
    "Content-Type": "application/x-www-form-urlencoded"})
d = json.load(urllib.request.urlopen(req))["operations"][0]["delta-triples"]["after"]
print(d["inserted"], d["deleted"])'
delta() { qexec python3 -c "$DELTA_PY"; }

qexec true || { log "The qlever container is not running"; exit 1; }
read -r ins del <<<"$(delta)"
log "Delta triples before: $ins inserted, $del deleted"
if ((ins + del == 0 && FORCE == 0)); then
  log "Nothing to fold in (use --force to rebuild anyway)"
  exit 0
fi

# The new index is about as big as the old one (a bit bigger with the delta). Need that much free, plus 5 %.
read -r index_kb free_kb <<<"$(qexec bash -c 'echo $(stat -c %s /data/sophox.index.* /data/sophox.vocabulary.* /data/sophox.internal.* | awk "{s+=\$1} END {print int(s/1024)}") $(df -Pk /data | awk "NR==2 {print \$4}")')"
if ((free_kb < index_kb + index_kb / 20)); then
  log "Not enough disk: the index is $((index_kb / 1024 / 1024)) GiB, $((free_kb / 1024 / 1024)) GiB free"
  exit 1
fi

log "Rebuilding (the request stays open until the new index is swapped in; progress: <index dir>/sophox.rebuild-index-log.txt)"
start=$SECONDS
if ! response="$(qexec bash -c 'curl -sS -w "\n%{http_code}" -H "Authorization: Bearer $QLEVER_ACCESS_TOKEN" -d cmd=rebuild-index http://localhost:7001/')"; then
  log "The rebuild request failed; the server may still be rebuilding. Check the container log and <index dir>/sophox.rebuild-index-log.txt"
  exit 1
fi
code="${response##*$'\n'}"
if [[ "$code" != 200 ]]; then
  log "Rebuild failed with HTTP $code: ${response%$'\n'*}"
  exit 1
fi
log "Rebuilt and swapped in after $((SECONDS - start)) s: $(tr -s '\n ' ' ' <<<"${response%$'\n'*}")"

if ((RESTART)); then
  log "Restarting qlever"
  "${COMPOSE[@]}" restart qlever
  for _ in $(seq 360); do
    qexec curl -sf -m 5 -o /dev/null 'http://localhost:7001/?cmd=get-settings' 2>/dev/null && break
    sleep 5
  done
fi

# The new index must answer, and the delta must be empty (or contain only updates that arrived during the rebuild).
qexec curl -sf -m 60 -G --data-urlencode 'query=SELECT * { ?s ?p ?o } LIMIT 1' -o /dev/null http://localhost:7001/ \
  || { log "The test query failed after the rebuild"; exit 1; }
read -r ins del <<<"$(delta)"
log "Delta triples after: $ins inserted, $del deleted. Test query ok."
