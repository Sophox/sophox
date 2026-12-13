#!/usr/bin/env bash
# Tests scripts/install.sh end to end on a throwaway Ubuntu/Debian machine with systemd, sudo and Docker (a GitHub
# Actions runner): installs the server from THIS checkout, imports a tiny fixture instead of the planet, lets the
# updater apply the fixture's replication diffs, and checks the result. It changes the host (ufw, /proc, ssh, systemd
# units, /opt/sophox, /srv/sophox): never run it on a machine you care about.
#
# Needs the images sophox/osm2rdf:local, sophox/sparql-proxy:local and sophox/gui:local in Docker (CI restores them
# from a cache or builds them; see .github/workflows/rust.yml); they are not built here (SOPHOX_SKIP_BUILD).
# Usage: scripts/ci-install-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="${CI_WORK:-/tmp/sophox-ci}"
FIXTURE="$ROOT/crates/osm2rdf/tests/fixtures/update/basic"
HOST=sophox.test
DATA=/srv/sophox
FAILED=0

log() { echo "[ci $(date +%T)] $*"; }
fail() { echo "[ci FAIL] $*"; FAILED=1; }
check() { # description, command...
  local what="$1"
  shift
  if "$@" >/dev/null 2>&1; then log "ok   $what"; else fail "$what"; fi
}
dump() {
  echo "::group::journal and compose logs"
  sudo journalctl -u sophox-import -u sophox --no-pager | tail -150 || true
  (cd /opt/sophox && sudo docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater logs --tail 60) || true
  echo "::endgroup::"
}

for img in sophox/osm2rdf:local sophox/sparql-proxy:local sophox/gui:local; do
  docker image inspect "$img" >/dev/null || { echo "missing image $img"; exit 1; }
done

# The fixture: the "old" file of the update scenario, and its replication stream served over HTTP, as a real server does
# (the diffs gzipped). The containers reach it through the docker bridge's address.
rm -rf "$WORK"
mkdir -p "$WORK"
cp -R "$FIXTURE/replication" "$WORK/replication"
gzip "$WORK/replication"/000/000/*.osc
cp "$FIXTURE/old.osm.pbf" "$WORK/old.osm.pbf"
chmod -R a+rX "$WORK"
GATEWAY="$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')"
(cd "$WORK/replication" && exec python3 -m http.server 8000 --bind 0.0.0.0 >"$WORK/http.log" 2>&1) &
HTTP_PID=$!
trap 'kill $HTTP_PID 2>/dev/null || true' EXIT

# The firewall that install.sh turns on would block the containers' requests to this server.
sudo apt-get install -y -qq ufw >/dev/null
sudo ufw allow 8000/tcp >/dev/null
# Images are loaded already: no build before the stack starts (a drop-in, so that the production unit has no CI logic)
sudo mkdir -p /etc/systemd/system/sophox.service.d
printf '[Service]\nExecStartPre=\n' | sudo tee /etc/systemd/system/sophox.service.d/ci.conf >/dev/null
sudo git config --system --add safe.directory '*'

BRANCH=ci-install-test
git -C "$ROOT" checkout -q -B "$BRANCH"
t0=$SECONDS
# Piped into bash, as an operator runs it with curl
INSTALL_ENV=(REPO_URL="$ROOT" REPO_BRANCH="$BRANCH"
  PLANET_FILE="$WORK/old.osm.pbf" REPLICATION_URL="http://$GATEWAY:8000" REPLICATION_SEQUENCE=1 SOPHOX_SKIP_BUILD=1
  STXXL_MEMORY=1G QLEVER_MEMORY_FOR_QUERIES=1G QLEVER_CACHE_MAX_SIZE=512M QLEVER_CACHE_MAX_SIZE_SINGLE_ENTRY=256M
  ACME_CA_SERVER=https://127.0.0.1:1/unreachable TRAEFIK_BIND=127.0.0.1)
# shellcheck disable=SC2002 # a pipe on purpose: this is how `curl | bash` feeds the script
install_sh() { cat "$ROOT/scripts/install.sh" | sudo env "${INSTALL_ENV[@]}" bash -s -- "$HOST" ci@your-domain.org; }
started() { sudo docker ps -q | xargs -r sudo docker inspect -f '{{.Name}} {{.State.StartedAt}}' | sort; }
install_sh
log "install.sh took $((SECONDS - t0)) s"

# The import runs on its own now
deadline=$((SECONDS + 600))
until [[ -e "$DATA/import/complete" ]]; do
  if systemctl is-failed --quiet sophox-import; then
    dump
    fail "sophox-import failed"
    exit 1
  fi
  ((SECONDS < deadline)) || {
    dump
    fail "the import did not finish in 10 minutes"
    exit 1
  }
  sleep 3
done
log "import complete after $((SECONDS - t0)) s in all"

q() { curl -sk -m 30 --resolve "$HOST:443:127.0.0.1" "https://$HOST/sparql" -H 'Accept: text/tab-separated-values' "$@"; }
compose() { (cd /opt/sophox && sudo docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater "$@"); }
applied() { local o; o="$(compose logs osm2rdf-update 2>&1)"; grep -q 'Revision [0-9]*:' <<<"$o"; }
date_modified() { q --data-urlencode 'query=SELECT ?d { <https://www.openstreetmap.org> schema:dateModified ?d }'; }

check "sophox.service is active" systemctl is-active --quiet sophox.service
check "the rebuild timer is enabled" systemctl is-enabled --quiet sophox-rebuild-index.timer
check "the import unit is done and will not run again" test -e "$DATA/import/complete"
check "daemon.json has log rotation" grep -q max-size /etc/docker/daemon.json
check "ufw is active with ssh, 80 and 443" bash -c "sudo ufw status | grep -q 'Status: active' && sudo ufw status | grep -E '^(22|80|443)(/tcp)? ' | wc -l | grep -qx '[3-9]'"
check "/proc is mounted with hidepid=2" bash -c "grep -E ' /proc proc .*hidepid=(2|invisible)' /proc/mounts"
if [[ -e /etc/ssh/sshd_config.d/10-sophox.conf ]]; then
  check "the sshd drop-in is valid" sudo sshd -t
else
  log "ok   no ssh key on this machine: the sshd drop-in was skipped"
fi
env_mode="$(sudo stat -c '%a %U' /opt/sophox/docker/.env)"
if [[ "$env_mode" == '600 root' ]]; then log "ok   docker/.env is mode 600 and root's"; else fail "docker/.env is '$env_mode', not '600 root'"; fi
check "daemon.json has live-restore" grep -q '"live-restore": true' /etc/docker/daemon.json
check "unattended-upgrades covers Docker's origin" grep -q 'origin=Docker' /etc/apt/apt.conf.d/52sophox-docker-upgrades
check "Docker's packages are not held" bash -c '! apt-mark showhold | grep -q docker'
check "docker-ce is pinned to its major.minor" grep -qE "^Pin: version [0-9]+:[0-9]+\.[0-9]+\.\*$" /etc/apt/preferences.d/sophox-docker
check "Traefik's state is in a sophox-owned directory of mode 700" bash -c "[[ \$(sudo stat -c '%a %U' $DATA/acme) == '700 sophox' ]]"
check "Traefik runs as sophox, not root" bash -c "[[ \$(sudo docker inspect -f '{{.Config.User}}' sophox-traefik-1) != ''  && \$(sudo docker inspect -f '{{.Config.User}}' sophox-traefik-1) != root ]]"
check "the index belongs to sophox" bash -c "[[ \$(stat -c %U $DATA/index/sophox.index.pso) == sophox ]]"

# The updater applies the fixture's diff: poll, as it needs a moment after the stack starts
for _ in $(seq 1 60); do
  ! applied || break
  sleep 2
done
if applied; then log "ok   the updater applied a batch"; else fail "the updater applied no batch"; fi
out="$(date_modified)"
if grep -q '2021-03-04T05:06:07' <<<"$out"; then log "ok   dateModified is the last diff's time: $(tail -n1 <<<"$out")"; else fail "dateModified is not the last diff's: $out"; fi
code="$(curl -sk -o /dev/null -w '%{http_code}' --resolve "$HOST:443:127.0.0.1" "https://$HOST/sparql" --data-urlencode 'update=CLEAR ALL')"
if [[ "$code" == 403 ]]; then log "ok   an update through /sparql is refused (403)"; else fail "an update through /sparql got $code, not 403"; fi
code="$(curl -sk -o /dev/null -w '%{http_code}' --resolve "$HOST:443:127.0.0.1" "https://$HOST/")"
if [[ "$code" == 200 ]]; then log "ok   the GUI answers 200"; else fail "the GUI got $code, not 200"; fi

# A second run: succeeds, keeps .env, and does not touch the running stack
token_before="$(sudo sha256sum /opt/sophox/docker/.env | cut -d' ' -f1)"
started_before="$(started)"
if install_sh >"$WORK/install2.log" 2>&1; then log "ok   install.sh run again exits 0"; else fail "install.sh run again failed"; tail -30 "$WORK/install2.log"; fi
[[ "$(sudo sha256sum /opt/sophox/docker/.env | cut -d' ' -f1)" == "$token_before" ]] || fail ".env changed on the second run"
[[ "$(started)" == "$started_before" ]] || fail "the second run restarted containers"
log "ok   the second run kept .env and the containers"

if ((FAILED)); then
  dump
  exit 1
fi
log "all checks passed"
