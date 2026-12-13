# shellcheck shell=bash
# Helpers that scripts/import-planet.sh and scripts/reindex.sh share. Sourced, not run.
#
# What the caller defines:
#   log MESSAGE...     prints a message
#   COMPOSE            the `docker compose ...` command, as an array
#   SOPHOX_HOST, TRAEFIK_HTTPS_PORT, TRAEFIK_BIND   for sparql_via_traefik (the last two may be empty)

# The value of KEY in a dotenv file (the last such line), or nothing. The file is data, not shell: it is never sourced.
env_val() { # file key
  { grep -E "^$2=" "$1" 2>/dev/null || true; } | tail -n1 | cut -d= -f2-
}

# Waits until the qlever container is healthy (it is loading the index until then); returns 1, with a message and the
# container's last log lines, if it stops or does not get healthy in MINUTES.
wait_qlever_healthy() { # minutes
  local minutes="$1" deadline health="" status="" cid
  deadline=$((SECONDS + minutes * 60))
  log "waiting for QLever to load the index (up to $minutes min)"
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
    ((SECONDS < deadline)) || {
      log "QLever is not healthy after $minutes min (state: ${health:-no container}); see docker compose logs qlever"
      return 1
    }
    [[ "$health" == healthy ]] || sleep 15
  done
  log "QLever is healthy"
}

# Runs the SPARQL query through Traefik and the proxy, as a client would, and prints the tab-separated result (nothing
# if there is none). The certificate may still be Traefik's self-signed one (Let's Encrypt needs a moment, and DNS), so -k.
sparql_via_traefik() { # query
  local port="${TRAEFIK_HTTPS_PORT:-443}" bind="${TRAEFIK_BIND:-127.0.0.1}"
  [[ "$bind" != 0.0.0.0 ]] || bind=127.0.0.1
  [[ "$bind" != *:* ]] || bind="[$bind]" # an IPv6 address
  curl -sk -m 60 --resolve "$SOPHOX_HOST:$port:$bind" "https://$SOPHOX_HOST:$port/sparql" \
    -H 'Accept: text/tab-separated-values' --data-urlencode "query=$1" || true
}

# The time part (2021-03-04T05:06:07) of a dateModified value, read from stdin
iso_time() { grep -oE '[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}' | head -n1 || true; }

# What the data is of, as one line `"<state id>:<revision>:<sequence>" <time>` (the position the updater continues from,
# and its time), or nothing if QLever does not answer with one.
DATA_POSITION_QUERY='SELECT ?m ?d { <https://www.openstreetmap.org> <https://www.openstreetmap.org/meta/applied> ?m ; <http://schema.org/dateModified> ?d }'
data_position() {
  local row line
  row="$(sparql_via_traefik "$DATA_POSITION_QUERY" | tail -n +2 | head -n1 | tr -d '\r')"
  [[ -n "$row" ]] || return 0
  line="$(cut -f1 <<<"$row") $(iso_time <<<"$(cut -f2 <<<"$row")")"
  if [[ "$line" =~ ^\"-?[0-9]+:[0-9]+:[0-9]+\"\ [0-9]{4}- ]]; then echo "$line"; fi
}
