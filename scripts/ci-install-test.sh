#!/usr/bin/env bash
# Tests scripts/install.sh end to end on a throwaway Ubuntu/Debian machine with systemd, sudo and Docker (a GitHub
# Actions runner): installs the server from THIS checkout, imports a tiny fixture instead of the planet (the import
# applies the fixture's replication diffs to its state, indexes the state, and waits for the data to be current), and
# checks the result. Then it runs sophox-reindex, which makes a new index from the state and switches to it. It changes the host (ufw, /proc, ssh, systemd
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
  sudo journalctl -u sophox-import -u sophox -u sophox-reindex --no-pager | tail -200 || true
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
INSTALL_ENV=(SOPHOX_UPGRADE=0 REPO_URL="$ROOT" REPO_BRANCH="$BRANCH"
  PLANET_FILE="$WORK/old.osm.pbf" REPLICATION_URL="http://$GATEWAY:8000" REPLICATION_SEQUENCE=1 SOPHOX_SKIP_BUILD=1 WIKI_API_URL=off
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
date_modified() { q --data-urlencode 'query=SELECT ?d { <https://www.openstreetmap.org> schema:dateModified ?d }'; }
marker() { q --data-urlencode 'query=SELECT ?m { <https://www.openstreetmap.org> <https://www.openstreetmap.org/meta/applied> ?m }' | tail -n1; }

check "sophox.service is active" systemctl is-active --quiet sophox.service
check "the reindex timer is enabled" systemctl is-enabled --quiet sophox-reindex.timer
check "the reindex timer has a next run" bash -c "systemctl list-timers sophox-reindex.timer --no-legend | grep -q sophox-reindex"
check "the updater's state keeps tags" test -e "$DATA/import/state-with-tags"
check "the planet file the operator gave is kept" test -e "$WORK/old.osm.pbf"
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
check "docker-ce is pinned to its major version" grep -qE "^Pin: version [0-9]+:[0-9]+\.\*$" /etc/apt/preferences.d/sophox-docker
check "Traefik's state is in a sophox-owned directory of mode 700" bash -c "[[ \$(sudo stat -c '%a %U' $DATA/acme) == '700 sophox' ]]"
check "Traefik runs as sophox, not root" bash -c "[[ \$(sudo docker inspect -f '{{.Config.User}}' sophox-traefik-1) != ''  && \$(sudo docker inspect -f '{{.Config.User}}' sophox-traefik-1) != root ]]"
check "the index belongs to sophox" bash -c "[[ \$(stat -c %U $DATA/index/sophox.index.pso) == sophox ]]"

# The import's catch-up applied the fixture's last diff to the state before the index was made, so the data is of that diff
# already and the updater has nothing to apply: the time and the marker's sequence are those of the last diff
out="$(date_modified)"
if grep -q '2021-03-04T05:06:07' <<<"$out"; then log "ok   dateModified is the last diff's time: $(tail -n1 <<<"$out")"; else fail "dateModified is not the last diff's: $out"; fi
if [[ "$(marker)" =~ ^\"-?[0-9]+:[0-9]+:2\"$ ]]; then log "ok   the marker's sequence is the last diff's: $(marker)"; else fail "the marker is not of the last diff's sequence (2): $(marker)"; fi
check "the updater is running" bash -c "[[ \$(sudo docker inspect -f '{{.State.Running}}' sophox-osm2rdf-update-1) == true ]]"
code="$(curl -sk -o /dev/null -w '%{http_code}' --resolve "$HOST:443:127.0.0.1" "https://$HOST/sparql" --data-urlencode 'update=CLEAR ALL')"
if [[ "$code" == 403 ]]; then log "ok   an update through /sparql is refused (403)"; else fail "an update through /sparql got $code, not 403"; fi
code="$(curl -sk -o /dev/null -w '%{http_code}' --resolve "$HOST:443:127.0.0.1" "https://$HOST/")"
if [[ "$code" == 200 ]]; then log "ok   the GUI answers 200"; else fail "the GUI got $code, not 200"; fi
# The routes ask Let's Encrypt for the host's certificate (the CA here is unreachable, so the request fails and is logged):
# a route without the resolver gets Traefik's own self-signed default certificate, and no request is made at all
check "Traefik asks the ACME CA for the host's certificate" bash -c "sudo docker logs sophox-traefik-1 2>&1 | grep 'Unable to obtain ACME certificate' | grep -qF '$HOST'"

# A second run: succeeds, keeps .env, does not touch the running stack, and removes the units of an older install (the weekly
# rebuild, which crashes at planet scale)
printf '[Service]\nExecStart=/bin/true\n' | sudo tee /etc/systemd/system/sophox-rebuild-index.service >/dev/null
printf '[Timer]\nOnCalendar=weekly\n[Install]\nWantedBy=timers.target\n' | sudo tee /etc/systemd/system/sophox-rebuild-index.timer >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable sophox-rebuild-index.timer >/dev/null 2>&1
# A /proc line of another installer's (Hetzner's installimage writes this one): the second run adds hidepid=2 to it
sudo sed -i -E 's|^([^#]*[[:space:]]/proc[[:space:]]+proc[[:space:]]+)[^[:space:]]+|\1defaults|' /etc/fstab
token_before="$(sudo sha256sum /opt/sophox/docker/.env | cut -d' ' -f1)"
started_before="$(started)"
if install_sh >"$WORK/install2.log" 2>&1; then log "ok   install.sh run again exits 0"; else fail "install.sh run again failed"; tail -30 "$WORK/install2.log"; fi
[[ "$(sudo sha256sum /opt/sophox/docker/.env | cut -d' ' -f1)" == "$token_before" ]] || fail ".env changed on the second run"
[[ "$(started)" == "$started_before" ]] || fail "the second run restarted containers"
log "ok   the second run kept .env and the containers"
check "the second run put hidepid=2 on the fstab /proc line" bash -c "grep -qE '^proc[[:space:]]+/proc[[:space:]]+proc[[:space:]]+defaults,hidepid=2,gid=[0-9]+[[:space:]]' /etc/fstab && [[ \$(grep -cE '[[:space:]]/proc[[:space:]]' /etc/fstab) == 1 ]]"
check "the old weekly rebuild units are gone" bash -c "! ls /etc/systemd/system/sophox-rebuild-index.* /etc/systemd/system/timers.target.wants/sophox-rebuild-index.* 2>/dev/null | grep -q ."
check "the reindex timer is still enabled" systemctl is-enabled --quiet sophox-reindex.timer

# ---- sophox-reindex ----------------------------------------------------------------------------------------------------
# Small settings, as an operator would put in /etc/sophox/reindex.env
printf '%s\n' REINDEX_MEMORY=2g REINDEX_STXXL_MEMORY=1G REINDEX_THREADS=2 REINDEX_TRIPLES_PER_BATCH=100000 \
  REINDEX_EXPORT_WORKERS=2 REINDEX_WAIT_MINUTES=5 REINDEX_UPDATER_SETTLE_SECONDS=10 | sudo tee /etc/sophox/reindex.env >/dev/null
running() { [[ "$(sudo docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" == true ]]; }
started_of() { sudo docker inspect -f '{{.State.StartedAt}}' "$1"; }
index_before="$(sudo stat -c %i "$DATA/index")"

# A build that cannot work (a memory limit of 8 MB) fails before the switch: the live index and the updater are as they were
printf 'REINDEX_MEMORY=8m\n' | sudo tee -a /etc/sophox/reindex.env >/dev/null
t1=$SECONDS t_fail="$(date '+%F %T')"
if timeout 300 sudo systemctl start sophox-reindex; then fail "the reindex with a memory limit of 8 MB succeeded"; else log "ok   a failing build fails the reindex ($((SECONDS - t1)) s)"; fi
# It failed for the intended reason: the updater was stopped, the build failed, and the cleanup ran
failed_log="$(sudo journalctl -u sophox-reindex --since "$t_fail" --no-pager)"
for what in 'stopping the updater' 'removing .*index.new and starting the updater again' 'FAILED'; do
  if grep -q "$what" <<<"$failed_log"; then log "ok   the failed run's journal has '$what'"; else fail "the failed run's journal lacks '$what'"; fi
done
check "after the failed build: its logs were kept" bash -c "ls $DATA/reindex-logs/*/sophox.BUILD-FAILED"
check "after the failed build: index.new is gone" test ! -e "$DATA/index.new"
check "after the failed build: the live index is the old one" bash -c "[[ \$(sudo stat -c %i $DATA/index) == $index_before ]]"
check "after the failed build: the updater is running again" running sophox-osm2rdf-update-1
check "after the failed build: QLever answers" bash -c "[[ -n \"\$(sudo curl -sk -m 30 --resolve $HOST:443:127.0.0.1 https://$HOST/sparql -H 'Accept: text/tab-separated-values' --data-urlencode 'query=ASK {}')\" ]]"
sudo sed -i '/^REINDEX_MEMORY=8m$/d' /etc/sophox/reindex.env

before_date="$(date_modified)" before_marker="$(marker)"
others_before="$(started | grep -v -e qlever -e osm2rdf-update)"
qlever_before="$(started_of sophox-qlever-1)" updater_before="$(started_of sophox-osm2rdf-update-1)"
t1=$SECONDS
if timeout 600 sudo systemctl start sophox-reindex; then
  log "ok   sophox-reindex succeeded in $((SECONDS - t1)) s"
else
  fail "sophox-reindex failed"
  dump
  exit 1
fi
check "the reindex unit's result is success" bash -c "[[ \$(systemctl show -p Result --value sophox-reindex) == success ]]"
check "index.old and index.new are gone" bash -c "[[ ! -e $DATA/index.old && ! -e $DATA/index.new && ! -e $DATA/index.failed ]]"
check "the index is a new one" bash -c "[[ \$(sudo stat -c %i $DATA/index) != $index_before ]]"
check "the new index belongs to sophox" bash -c "[[ \$(stat -c %U $DATA/index/sophox.index.pso) == sophox ]]"
check "the new index has no updates" bash -c "[[ ! -s $DATA/index/sophox.update-triples ]]"
if [[ "$(date_modified)" == "$before_date" && "$(marker)" == "$before_marker" ]]; then log "ok   QLever has the same dateModified and marker after the switch"; else fail "the data changed: $(date_modified) $(marker)"; fi
check "QLever was restarted" bash -c "[[ \"$qlever_before\" != \"\$(sudo docker inspect -f '{{.State.StartedAt}}' sophox-qlever-1)\" ]]"
check "the updater was restarted and is running" bash -c "[[ \"$updater_before\" != \"\$(sudo docker inspect -f '{{.State.StartedAt}}' sophox-osm2rdf-update-1)\" ]]"
check "the updater is running" running sophox-osm2rdf-update-1
check "QLever is running" running sophox-qlever-1
[[ "$(started | grep -v -e qlever -e osm2rdf-update)" == "$others_before" ]] || fail "the reindex restarted a container other than qlever and the updater"
log "ok   no other container was restarted"
code="$(curl -sk -o /dev/null -w '%{http_code}' --resolve "$HOST:443:127.0.0.1" "https://$HOST/")"
if [[ "$code" == 200 ]]; then log "ok   the GUI answers 200 after the reindex"; else fail "the GUI got $code after the reindex"; fi

if ((FAILED)); then
  dump
  exit 1
fi
log "all checks passed"
