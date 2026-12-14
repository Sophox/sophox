#!/usr/bin/env bash
# Sets up a freshly installed Sophox server (Ubuntu 24.04+ or Debian 12/13) and starts the first planet import.
# Run once, as root. Safe to run again: every step checks what is already there.
#
#   curl -fsSL https://raw.githubusercontent.com/Sophox/sophox/main/scripts/install.sh | bash -s -- HOST EMAIL
#
#   HOST   public host name, e.g. sophox.org; its DNS must point at this server (Let's Encrypt needs ports 80 and 443)
#   EMAIL  Let's Encrypt account e-mail
#
# What it does: installs Docker Engine (security updates automatic), ufw, unattended-upgrades and disk/memory monitoring;
# hardens ssh (only if a key is installed for you, so you cannot lock yourself out) and /proc; makes the system user
# `sophox` that owns the data; clones this repo into REPO_DIR (owned by root); writes docker/.env; installs the systemd
# units and starts sophox-import.service, which downloads the planet, makes the updater's state, catches it up, builds the
# index from it, starts the stack and enables the monthly reindex (scripts/import-planet.sh; docs/planet-import.md). Follow it with: journalctl -fu sophox-import
#
# Environment, all optional:
#   REPO_URL=https://github.com/Sophox/sophox.git  REPO_BRANCH=main  REPO_DIR=/opt/sophox  SOPHOX_DATA=/srv/sophox
#   Written to docker/.env when set (first install only; see docker/.env.example): ACME_CA_SERVER, TRAEFIK_BIND,
#     TRAEFIK_HTTP_PORT, TRAEFIK_HTTPS_PORT, QLEVER_MEMORY_FOR_QUERIES, QLEVER_CACHE_MAX_SIZE,
#     QLEVER_CACHE_MAX_SIZE_SINGLE_ENTRY, QLEVER_PARALLEL_QUERIES, QLEVER_TIMEOUT, QLEVER_KEEP_PREVIOUS_INDEX, WIKI_API_URL
#     (the OSM wiki's API for its Wikibase items; `off` leaves them out)
#   Passed on to the import in /etc/sophox/import.env (a run with any of these sets them and keeps the others that
#     are there): PLANET_URL, PLANET_FILE (use this local file instead of downloading; it is never deleted),
#     STXXL_MEMORY, EXTRA_PARSE_FLAGS, QLEVER_WAIT_MINUTES, REPLICATION_URL and REPLICATION_SEQUENCE (for init-state, for
#     a test), SOPHOX_SKIP_BUILD=1 (use the images that are there; for CI)
#   SOPHOX_UPGRADE=0  skip the full system upgrade that comes first (for CI). On a first install, an upgrade that needs a
#     reboot (a new kernel) makes the install reboot the machine instead of starting the import; it starts after the boot.
#
# `main` wraps everything so that bash has read the whole script before it runs anything: nothing below can eat the
# rest of the script from stdin when it is piped from curl.
set -euo pipefail

log() { echo "[install $(TZ=America/New_York date '+%F %T %Z')] $*"; }
warn() {
  echo "[install WARNING] $*" >&2
  WARNINGS+=("$*")
}
die() {
  echo "[install ERROR] $*" >&2
  exit 1
}
WARNINGS=()
# Every apt-get waits for another apt (unattended-upgrades on a fresh machine) instead of failing
APT=(apt-get -o DPkg::Lock::Timeout=600 -y -qq)

# Sets KEY=VALUE in a dotenv file: replaces the line `KEY=...` or its commented form `#KEY=...`, else appends.
set_env() { # file key value
  # mktemp makes the new file 0600 and chmod makes sure of it (the directory may have a default ACL that widens what a
  # shell redirect creates): the file holds the access token, and mv keeps the mode of the new file
  local new
  new="$(mktemp "$1.XXXXXX")"
  chmod 600 "$new"
  VALUE="$3" awk -v key="$2" '
    BEGIN { done = 0 }
    $0 ~ "^#?" key "=" && !done { print key "=" ENVIRON["VALUE"]; done = 1; next }
    { print }
    END { if (!done) print key "=" ENVIRON["VALUE"] }' "$1" >"$new"
  mv "$new" "$1"
}
# Writes the text to a file unless it is there already
write_if_changed() { # file text
  [[ "$(cat "$1" 2>/dev/null || true)" == "$2" ]] || printf '%s\n' "$2" >"$1"
}
# The value of KEY in a dotenv file (the last such line), or nothing
env_val() { # file key
  { grep -E "^$2=" "$1" 2>/dev/null || true; } | tail -n1 | cut -d= -f2-
}

main() {
  exec </dev/null
  umask 022
  export DEBIAN_FRONTEND=noninteractive
  # needrestart (Ubuntu) would restart services after the package installs: not on a script's watch
  export NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1
  local HOST="${1:-}" EMAIL="${2:-}"
  local REPO_URL="${REPO_URL:-https://github.com/Sophox/sophox.git}"
  local REPO_BRANCH="${REPO_BRANCH:-main}"
  local REPO_DIR="${REPO_DIR:-/opt/sophox}"
  local SOPHOX_DATA="${SOPHOX_DATA:-/srv/sophox}"

  [[ $EUID -eq 0 ]] || die "Run as root (sudo -i, then the command again)."
  [[ -n "$HOST" && -n "$EMAIL" && $# -eq 2 ]] || die "Usage: install.sh HOST EMAIL   (e.g. install.sh sophox.org you@your-domain.org)"
  [[ "$HOST" =~ ^[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?$ ]] || die "Not a host name: $HOST"
  [[ "$EMAIL" == *@*.* && "$EMAIL" != *[[:space:]]* ]] || die "Not an e-mail address: $EMAIL"
  [[ "$REPO_DIR" =~ ^/[A-Za-z0-9._/-]+$ ]] || die "REPO_DIR must be an absolute path of letters, digits and . _ / - : $REPO_DIR"
  [[ "$SOPHOX_DATA" =~ ^/[A-Za-z0-9._/-]+$ ]] || die "SOPHOX_DATA must be an absolute path of letters, digits and . _ / - : $SOPHOX_DATA"
  [[ -r /etc/os-release ]] || die "No /etc/os-release: only Ubuntu and Debian are supported."
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID:-}" in
    ubuntu | debian) ;;
    *) die "Unsupported OS '${ID:-?}': Ubuntu 24.04+ or Debian 12/13 are supported." ;;
  esac
  local CODENAME="${UBUNTU_CODENAME:-${VERSION_CODENAME:-}}"
  [[ -n "$CODENAME" ]] || die "No release codename in /etc/os-release."

  # A second run must not mix a new layout into an installed one
  local ENV_FILE="$REPO_DIR/docker/.env"
  if [[ -e "$ENV_FILE" ]]; then
    [[ "$(env_val "$ENV_FILE" SOPHOX_DATA)" == "$SOPHOX_DATA" ]] ||
      die "$ENV_FILE has SOPHOX_DATA=$(env_val "$ENV_FILE" SOPHOX_DATA), not $SOPHOX_DATA. Run with the same SOPHOX_DATA, or edit it by hand."
  fi
  if [[ -r /etc/systemd/system/sophox.service ]]; then
    local installed_dir
    installed_dir="$(sed -n 's/^WorkingDirectory=//p' /etc/systemd/system/sophox.service)"
    [[ "$installed_dir" == "$REPO_DIR" ]] || die "sophox.service is installed for $installed_dir, not $REPO_DIR. Run with the same REPO_DIR."
  fi
  log "Installing Sophox for $HOST on $PRETTY_NAME; repo $REPO_URL ($REPO_BRANCH) in $REPO_DIR, data in $SOPHOX_DATA"

  # ---- Packages -----------------------------------------------------------------------------------------------------
  # Docker from the distribution or snap would be replaced by Docker's own: not without the operator's say
  if dpkg -s docker.io >/dev/null 2>&1 || { command -v snap >/dev/null 2>&1 && snap list docker >/dev/null 2>&1; }; then
    die "Docker is installed from the distribution (docker.io) or snap. Remove it first (apt remove docker.io, or snap remove docker) and run this again; Sophox uses Docker's own packages."
  fi
  log "apt: base packages"
  "${APT[@]}" update
  if [[ "${SOPHOX_UPGRADE:-1}" != 0 ]]; then
    log "apt: full upgrade of the system first"
    "${APT[@]}" -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold full-upgrade >/dev/null
  fi
  "${APT[@]}" install ca-certificates curl git ufw openssl wget smartmontools rasdaemon unattended-upgrades \
    gnupg util-linux tzdata >/dev/null

  # ---- Docker Engine, Buildx and Compose from Docker's apt repository (docs.docker.com/engine/install) ----------------
  local docker_conf_new=""
  if [[ ! -s /etc/docker/daemon.json ]]; then
    log "docker: log rotation and live-restore in /etc/docker/daemon.json"
    mkdir -p /etc/docker
    cat >/etc/docker/daemon.json <<'EOF'
{
  "log-driver": "json-file",
  "log-opts": { "max-size": "10m", "max-file": "3" },
  "live-restore": true
}
EOF
    docker_conf_new=1
  elif ! grep -q max-size /etc/docker/daemon.json; then
    warn "/etc/docker/daemon.json exists without log rotation; left as it is. Add \"log-opts\": {\"max-size\": \"10m\", \"max-file\": \"3\"} (the Sophox containers set their own)."
  fi
  if [[ -s /etc/docker/daemon.json && -z "$docker_conf_new" ]] && ! grep -q live-restore /etc/docker/daemon.json; then
    warn "/etc/docker/daemon.json exists without live-restore; left as it is. Add \"live-restore\": true, so that a Docker upgrade does not stop the containers (QLever takes long to reload the index)."
  fi
  if ! { docker compose version && docker buildx version; } >/dev/null 2>&1; then
    log "docker: installing Docker Engine from download.docker.com"
    install -m 0755 -d /etc/apt/keyrings
    curl -fsSL "https://download.docker.com/linux/$ID/gpg" -o /etc/apt/keyrings/docker.asc
    chmod a+r /etc/apt/keyrings/docker.asc
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/$ID $CODENAME stable" \
      >/etc/apt/sources.list.d/docker.list
    "${APT[@]}" update
    "${APT[@]}" install docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin >/dev/null
  else
    log "docker: already installed with compose and buildx; kept"
  fi
  # Docker's minor and patch releases (security fixes; containerd.io bundles runc) come from unattended-upgrades, as Docker
  # patches only its newest minor release. live-restore keeps the containers running while dockerd is replaced (should
  # it not, the restart policy brings them back and QLever reloads). docker-ce is pinned to its installed major version:
  # a new major version is installed on purpose. Without live-restore, an upgrade would stop QLever
  # (up to 30 min to reload), so the packages stay held.
  local p
  if grep -q live-restore /etc/docker/daemon.json; then
    for p in docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin; do
      ! dpkg -s "$p" >/dev/null 2>&1 || apt-mark unhold "$p" >/dev/null
    done
    # download.docker.com's Release files say "Origin: Docker" (Ubuntu and Debian)
    write_if_changed /etc/apt/apt.conf.d/52sophox-docker-upgrades 'Unattended-Upgrade::Origins-Pattern { "origin=Docker"; };'
    # 5:29.10.2-1~ubuntu.24.04~noble -> 5:29.*
    local dver
    dver="$(dpkg-query -W -f '${Version}' docker-ce 2>/dev/null | sed -n 's/^\([0-9]*:[0-9]*\)\..*/\1/p')"
    if [[ -n "$dver" ]]; then
      write_if_changed /etc/apt/preferences.d/sophox-docker "# Written by scripts/install.sh. Docker's minor and patch releases install by themselves (live-restore keeps the
# containers running); a new major version does not. To move to one: remove or edit this pin, apt upgrade, and expect
# the containers to restart. A run of install.sh then pins the new major version.
Package: docker-ce docker-ce-cli
Pin: version $dver.*
Pin-Priority: 1001"
    else
      warn "could not read the version of docker-ce; Docker is not pinned to its major version"
    fi
  else
    for p in docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin; do
      ! dpkg -s "$p" >/dev/null 2>&1 || apt-mark hold "$p" >/dev/null
    done
    warn "Docker stays held and gets no automatic upgrades: /etc/docker/daemon.json has no live-restore, so an upgrade would stop all containers. Add \"live-restore\": true to it and run systemctl reload docker; then run this script again to enable the upgrades."
  fi
  systemctl enable docker >/dev/null 2>&1 || true
  # A running Docker (a re-run, a host that had it) is restarted only for a daemon.json that was just written.
  if [[ -n "$docker_conf_new" ]]; then systemctl restart docker; else systemctl start docker; fi
  docker compose version >/dev/null || die "docker compose is not working"

  # ---- Automatic security updates, disk and memory health -----------------------------------------------------------
  log "unattended-upgrades, smartd, rasdaemon"
  cat >/etc/apt/apt.conf.d/20auto-upgrades <<'EOF'
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";
EOF
  systemctl enable --now unattended-upgrades >/dev/null 2>&1 || warn "could not enable unattended-upgrades"
  # needrestart restarts the services that use an upgraded library (libc, openssl) after the nightly upgrade, Sophox's
  # oneshot units too: that would stop a monthly reindex hours into its build. They run their programs anew each time.
  if [[ -d /etc/needrestart/conf.d ]]; then
    # shellcheck disable=SC2016 # $nrconf is Perl, written as is
    write_if_changed /etc/needrestart/conf.d/sophox.conf '# Written by scripts/install.sh: never restart the Sophox units
$nrconf{override_rc}{qr(^sophox)} = 0;'
  fi
  systemctl enable --now smartmontools >/dev/null 2>&1 || warn "smartd did not start (no SMART-capable disk, or a virtual machine)"
  systemctl enable --now rasdaemon >/dev/null 2>&1 || warn "rasdaemon did not start (no hardware error reporting, or a virtual machine)"

  # ---- ssh: keys only, but only when a key is there to log in with; and the firewall --------------------------------
  harden_ssh # sets SSH_PORTS
  # Docker publishes container ports past ufw (its own iptables rules come first), so ufw does not protect them:
  # docker/compose.yml publishes only Traefik's 80 and 443, and that is the rule that keeps everything else closed.
  log "ufw: allow ssh ($SSH_PORTS), 80/tcp, 443/tcp"
  local port ufw_ok=1
  for port in $SSH_PORTS 80 443; do ufw allow "$port/tcp" >/dev/null || ufw_ok=""; done
  [[ -z "$ufw_ok" ]] || ufw --force enable >/dev/null || ufw_ok=""
  [[ -n "$ufw_ok" ]] || warn "could not enable ufw (kernel without netfilter, or a container?); set up a firewall: ssh, 80 and 443 only"

  # ---- /proc without other users' processes -------------------------------------------------------------------------
  # The QLever access token is on qlever-server's command line (docs/planet-import.md, "Access token"). hidepid=2 hides
  # other users' processes from everyone not in group procview. Root sees everything; the services that need to see
  # other users' processes (logind, polkit) are put in the group, and so is the admin who ran sudo.
  log "/proc: hidepid=2, visible to group procview"
  getent group procview >/dev/null || groupadd --system procview
  local pv_gid
  pv_gid="$(getent group procview | cut -d: -f3)"
  if grep -qE '^[^#]*[[:space:]]/proc[[:space:]]' /etc/fstab; then
    # A line there already (the Hetzner installer writes `proc /proc proc defaults 0 0`): its options get hidepid=2 and
    # procview's gid, replacing any hidepid= and gid= it has; every other line is kept as it is
    local fstab
    fstab="$(awk -v gid="$pv_gid" '
      !/^[[:space:]]*#/ && $2 == "/proc" {
        n = split($4, o, ","); opts = ""
        for (i = 1; i <= n; i++) if (o[i] !~ /^(hidepid|gid)=/) opts = opts (opts == "" ? "" : ",") o[i]
        $4 = (opts == "" ? "defaults" : opts) ",hidepid=2,gid=" gid
      }
      { print }' /etc/fstab)"
    if [[ "$fstab" != "$(cat /etc/fstab)" ]]; then
      log "/etc/fstab: hidepid=2 on its /proc line"
      cp -p /etc/fstab /etc/fstab.sophox-backup
      printf '%s\n' "$fstab" >/etc/fstab
    fi
  else
    echo "proc /proc proc defaults,hidepid=2,gid=$pv_gid 0 0" >>/etc/fstab
  fi
  local unit
  for unit in systemd-logind polkit; do
    if systemctl cat "$unit.service" >/dev/null 2>&1; then
      mkdir -p "/etc/systemd/system/$unit.service.d"
      printf '[Service]\nSupplementaryGroups=procview\n' >"/etc/systemd/system/$unit.service.d/procview.conf"
    fi
  done
  if [[ -n "${SUDO_USER:-}" && "$SUDO_USER" != root ]] && id "$SUDO_USER" >/dev/null 2>&1; then
    log "adding $SUDO_USER to group procview, to see all processes (log in again for it to apply)"
    usermod -aG procview "$SUDO_USER"
  fi
  systemctl daemon-reload
  mount -o "remount,hidepid=2,gid=$pv_gid" /proc || warn "could not remount /proc with hidepid=2; it applies after a reboot"
  systemctl try-restart systemd-logind polkit >/dev/null 2>&1 || true

  # ---- The sophox user, its directories ------------------------------------------------------------------------------
  # sophox only owns the data: QLever and the updater run as it. Root runs docker and the import.
  if ! id sophox >/dev/null 2>&1; then
    log "user sophox"
    # A fixed ID range, not the system range that useradd picks from: the QLever image's own user has UID/GID 999, and
    # its entrypoint then takes a container started with `-u 999:...` for that user and fails (groupmod). Any ID but 999 works.
    local sid=1200
    while getent passwd "$sid" >/dev/null || getent group "$sid" >/dev/null; do sid=$((sid + 1)); done
    groupadd --gid "$sid" sophox
    useradd --uid "$sid" --gid sophox --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin sophox
  else
    [[ "$(id -u sophox)" != 999 && "$(id -g sophox)" != 999 ]] || warn "user sophox has ID 999, the ID of QLever's user in its image; QLever will not start. Use another ID."
  fi
  local SUID SGID
  SUID="$(id -u sophox)" SGID="$(id -g sophox)"
  mkdir -p "$REPO_DIR" "$SOPHOX_DATA"
  chown sophox:sophox "$SOPHOX_DATA"
  # Traefik runs as sophox and keeps its certificates here; it makes acme.json (mode 600) itself
  mkdir -p "$SOPHOX_DATA/wiki"
  chown "$SUID:$SGID" "$SOPHOX_DATA/wiki"
  mkdir -p "$SOPHOX_DATA/acme"
  chown "$SUID:$SGID" "$SOPHOX_DATA/acme"
  chmod 700 "$SOPHOX_DATA/acme"

  # ---- The repo, owned by root and readable by all ------------------------------------------------------------------
  if [[ -d "$REPO_DIR/.git" ]]; then
    if systemctl is-active --quiet sophox-import.service; then
      log "repo: the import is running; $REPO_DIR is not updated now"
    else
      log "repo: updating $REPO_DIR to $REPO_BRANCH"
      git -C "$REPO_DIR" fetch --quiet origin || warn "git fetch failed"
      git -C "$REPO_DIR" checkout --quiet "$REPO_BRANCH" || warn "could not check out $REPO_BRANCH (local changes?)"
      git -C "$REPO_DIR" merge --ff-only --quiet "origin/$REPO_BRANCH" || warn "$REPO_DIR was not fast-forwarded to origin/$REPO_BRANCH (local changes or commits); left as is"
    fi
  else
    [[ -z "$(ls -A "$REPO_DIR")" ]] || die "$REPO_DIR is not empty and not a git repository"
    log "repo: cloning $REPO_URL ($REPO_BRANCH) into $REPO_DIR"
    git clone --quiet --branch "$REPO_BRANCH" "$REPO_URL" "$REPO_DIR"
  fi
  git -C "$REPO_DIR" submodule update --init wikidata-query-gui # the GUI; the other submodule is not needed (a no-op while the import runs)

  # ---- docker/.env: the only secret is the QLever access token; an existing file is never touched ------------------------
  if [[ ! -e "$ENV_FILE" ]]; then
    log "writing $ENV_FILE"
    local tmp
    tmp="$(mktemp "$REPO_DIR/docker/.env.XXXXXX")" # same directory, so that the final mv is atomic
    cp "$REPO_DIR/docker/.env.example" "$tmp"
    chmod 600 "$tmp"
    set_env "$tmp" SOPHOX_HOST "$HOST"
    set_env "$tmp" ACME_EMAIL "$EMAIL"
    set_env "$tmp" QLEVER_ACCESS_TOKEN "$(openssl rand -hex 32)"
    set_env "$tmp" SOPHOX_DATA "$SOPHOX_DATA"
    set_env "$tmp" SOPHOX_UID "$SUID"
    set_env "$tmp" SOPHOX_GID "$SGID"
    local k
    for k in ACME_CA_SERVER TRAEFIK_BIND TRAEFIK_HTTP_PORT TRAEFIK_HTTPS_PORT QLEVER_MEMORY_FOR_QUERIES QLEVER_CACHE_MAX_SIZE \
      QLEVER_CACHE_MAX_SIZE_SINGLE_ENTRY QLEVER_PARALLEL_QUERIES QLEVER_TIMEOUT QLEVER_KEEP_PREVIOUS_INDEX WIKI_API_URL; do
      [[ -z "${!k:-}" ]] || set_env "$tmp" "$k" "${!k}"
    done
    chmod 600 "$tmp"
    mv "$tmp" "$ENV_FILE"
  else
    log "$ENV_FILE exists; kept"
    [[ "$(env_val "$ENV_FILE" SOPHOX_HOST)" == "$HOST" ]] || warn "$ENV_FILE has SOPHOX_HOST=$(env_val "$ENV_FILE" SOPHOX_HOST), not $HOST; kept"
  fi

  # ---- Import settings that are not compose settings ----------------------------------------------------------------
  mkdir -p /etc/sophox
  touch /etc/sophox/import.env
  local k
  for k in PLANET_URL PLANET_FILE STXXL_MEMORY EXTRA_PARSE_FLAGS QLEVER_WAIT_MINUTES REPLICATION_URL REPLICATION_SEQUENCE SOPHOX_SKIP_BUILD WIKI_API_URL; do
    if [[ -n "${!k:-}" ]]; then
      { grep -v "^$k=" /etc/sophox/import.env || true; } >/etc/sophox/import.env.new
      printf '%s="%s"\n' "$k" "${!k}" >>/etc/sophox/import.env.new
      mv /etc/sophox/import.env.new /etc/sophox/import.env
    fi
  done

  # ---- systemd units ------------------------------------------------------------------------------------------------
  log "systemd: installing units"
  local f
  for f in sophox.service sophox-reindex.service sophox-reindex.timer sophox-import.service; do
    # Through tokens, so that neither value can be changed by the other's replacement; both are plain path characters
    sed -e 's|/opt/sophox|@REPO_DIR@|g' -e 's|/srv/sophox|@SOPHOX_DATA@|g' \
      -e "s|@REPO_DIR@|$REPO_DIR|g" -e "s|@SOPHOX_DATA@|$SOPHOX_DATA|g" "$REPO_DIR/docker/systemd/$f" >"/etc/systemd/system/$f"
  done
  # An install of before the monthly reindex had the weekly in-process rebuild, which crashes at planet scale
  # (ad-freiburg/qlever#4178): disable and remove it
  if [[ -e /etc/systemd/system/sophox-rebuild-index.timer || -e /etc/systemd/system/sophox-rebuild-index.service ]]; then
    log "systemd: removing the old weekly sophox-rebuild-index timer and service"
    systemctl disable --now sophox-rebuild-index.timer >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/sophox-rebuild-index.timer /etc/systemd/system/sophox-rebuild-index.service
  fi
  systemctl daemon-reload
  mkdir -p "$SOPHOX_DATA/import"
  # A finished import does not run again, so it cannot enable the timer of a later version: do it here, if the state can be
  # exported (an older state keeps no tags)
  if [[ -e "$SOPHOX_DATA/import/complete" ]]; then
    if [[ -e "$SOPHOX_DATA/import/state-with-tags" ]]; then
      systemctl enable --now sophox-reindex.timer >/dev/null 2>&1 || warn "could not enable sophox-reindex.timer"
    else
      warn "the updater's state keeps no tags, so sophox-reindex (the monthly new index) is not enabled; the index is never compacted. See docs/planet-import.md, \"Monthly reindex\"."
    fi
  fi

  local reboot=""
  if [[ -e "$SOPHOX_DATA/import/complete" ]]; then
    log "The import is complete already; nothing more to start. Check: docker compose ps (in $REPO_DIR)"
    [[ ! -e /var/run/reboot-required ]] || warn "the system upgrade needs a reboot; do it at a quiet time (the stack comes back by itself)"
  elif [[ "${SOPHOX_UPGRADE:-1}" != 0 && -e /var/run/reboot-required ]]; then
    log "the system upgrade needs a reboot (a new kernel): rebooting now; sophox-import starts after the boot"
    systemctl enable sophox-import.service >/dev/null 2>&1
    reboot=1
  else
    log "starting sophox-import.service (it continues after a reboot, and runs on its own from here)"
    systemctl enable sophox-import.service >/dev/null 2>&1
    systemctl start --no-block sophox-import.service
  fi

  if ((${#WARNINGS[@]})); then
    echo
    log "Warnings:"
    printf '  - %s\n' "${WARNINGS[@]}"
  fi
  if [[ ! -e "$SOPHOX_DATA/import/complete" ]]; then
    cat <<EOF

Done with the setup; the import runs by itself now. You can log out.
  Follow it:     journalctl -fu sophox-import
  Typical time:  download ~20 min, updater state with tags ~35 min, catching the state up ~30 min, index build
                 from the state ~3.5 h, then the stack starts and the updater closes the gap (under 30 min): about
                 5.5 h in all on the production server. Then https://$HOST/ is up.
                 Its certificate (Let's Encrypt) may take a minute more after that: check with
                 docker compose logs traefik (in $REPO_DIR), or curl -sI https://$HOST/.
  If a step fails: fix the cause (the journal says which), then  systemctl start sophox-import  (done steps are skipped).
EOF
  fi
  if [[ -n "$reboot" ]]; then
    echo
    log "Rebooting in 10 s for the upgrade; log in again in a few minutes and follow the import as above."
    sleep 10
    systemctl reboot
  fi
}

# Hardens sshd when it is safe; sets SSH_PORTS to the ports it listens on (22 if that is not known)
SSH_PORTS="22"
harden_ssh() {
  if ! command -v sshd >/dev/null 2>&1 && [[ ! -x /usr/sbin/sshd ]]; then
    log "ssh: openssh-server is not installed; skipping"
    return
  fi
  mkdir -p /run/sshd
  # Ports of sshd's configuration, and of its socket on a distribution that starts it by socket
  local found
  found="$( {
    /usr/sbin/sshd -T 2>/dev/null | sed -n 's/^port //p'
    systemctl cat ssh.socket 2>/dev/null | sed -n 's/^ListenStream=.*[: ]\([0-9][0-9]*\)$/\1/p; s/^ListenStream=\([0-9][0-9]*\)$/\1/p'
  } | sort -un | tr '\n' ' ')"
  [[ -z "${found// /}" ]] || SSH_PORTS="${found% }"

  # The account that runs this needs a key, or hardening could lock it out
  local account="${SUDO_USER:-root}" home keys=0 f others=""
  home="$(getent passwd "$account" | cut -d: -f6)"
  has_key() { [[ -s "$1" ]] && grep -qE '^[[:space:]]*(ssh-|ecdsa-|sk-)' "$1"; }
  if [[ -n "$home" ]] && has_key "$home/.ssh/authorized_keys"; then keys=1; fi
  for f in /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys; do
    [[ "$f" == "$home/.ssh/authorized_keys" ]] || ! has_key "$f" || others+=" $f"
  done
  if ((!keys)); then
    if [[ -n "$others" ]]; then
      warn "ssh passwords NOT turned off: $account has no ssh key, only$others do. Log in as one of them, run this script again from there (sudo), and passwords are turned off."
    else
      warn "ssh passwords NOT turned off: no ssh key in any authorized_keys. Add a key, then rerun this script."
    fi
    return
  fi
  log "ssh: passwords off, root by key only (/etc/ssh/sshd_config.d/10-sophox.conf)"
  mkdir -p /etc/ssh/sshd_config.d
  cat >/etc/ssh/sshd_config.d/10-sophox.conf <<'EOF'
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
EOF
  if /usr/sbin/sshd -t; then
    systemctl try-reload-or-restart ssh 2>/dev/null || systemctl try-reload-or-restart sshd 2>/dev/null || warn "could not reload ssh; the new settings apply at its next restart"
  else
    rm -f /etc/ssh/sshd_config.d/10-sophox.conf
    warn "sshd rejected the hardening drop-in; removed it, ssh left as it was"
  fi
}

main "$@"
