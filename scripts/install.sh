#!/usr/bin/env bash
# Sets up a freshly installed Sophox server (Ubuntu 24.04+ or Debian 12/13) and starts the first planet import.
# Run once, as root. Safe to run again: every step checks what is already there.
#
#   curl -fsSL https://raw.githubusercontent.com/Sophox/sophox/main/scripts/install.sh | bash -s -- HOST EMAIL
#
#   HOST   public host name, e.g. sophox.org; its DNS must point at this server (Let's Encrypt needs ports 80 and 443)
#   EMAIL  Let's Encrypt account e-mail
#
# What it does: installs Docker Engine (held at its version), ufw, unattended-upgrades and disk/memory monitoring;
# hardens ssh (only if a key is installed, so you cannot lock yourself out) and /proc; makes the system user `sophox`;
# clones this repo into REPO_DIR; writes docker/.env; installs the systemd units and starts sophox-import.service,
# which downloads the planet, builds the index, starts the stack and enables the weekly index rebuild
# (scripts/import-planet.sh; docs/planet-import.md). Follow it with: journalctl -fu sophox-import
#
# Environment, all optional:
#   REPO_URL=https://github.com/Sophox/sophox.git  REPO_BRANCH=main  REPO_DIR=/opt/sophox  SOPHOX_DATA=/srv/sophox
#   Written to docker/.env when set (first install only; see docker/.env.example): ACME_CA_SERVER, TRAEFIK_BIND,
#     TRAEFIK_HTTP_PORT, TRAEFIK_HTTPS_PORT, QLEVER_MEMORY_FOR_QUERIES, QLEVER_CACHE_MAX_SIZE,
#     QLEVER_CACHE_MAX_SIZE_SINGLE_ENTRY, QLEVER_PARALLEL_QUERIES, QLEVER_TIMEOUT, QLEVER_KEEP_PREVIOUS_INDEX
#   Passed on to the import (/etc/sophox/import.env): PLANET_URL, PLANET_FILE (use this local file instead of
#     downloading; it is never deleted), STXXL_MEMORY, EXTRA_PARSE_FLAGS, QLEVER_WAIT_MINUTES, REPLICATION_URL and
#     REPLICATION_SEQUENCE (for init-state, for a test), SOPHOX_SKIP_BUILD=1 (use the images that are there; for CI)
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

# Sets KEY=VALUE in a dotenv file: replaces the line `KEY=...` or its commented form `#KEY=...`, else appends.
set_env() { # file key value
  local tmp
  tmp="$(mktemp)"
  VALUE="$3" awk -v key="$2" '
    BEGIN { done = 0 }
    $0 ~ "^#?" key "=" && !done { print key "=" ENVIRON["VALUE"]; done = 1; next }
    { print }
    END { if (!done) print key "=" ENVIRON["VALUE"] }' "$1" >"$tmp"
  cat "$tmp" >"$1" # keeps the file's owner and mode
  rm -f "$tmp"
}

as_sophox() { runuser -u sophox -- "$@"; }

main() {
  exec </dev/null
  local HOST="${1:-}" EMAIL="${2:-}"
  local REPO_URL="${REPO_URL:-https://github.com/Sophox/sophox.git}"
  local REPO_BRANCH="${REPO_BRANCH:-main}"
  local REPO_DIR="${REPO_DIR:-/opt/sophox}"
  local SOPHOX_DATA="${SOPHOX_DATA:-/srv/sophox}"

  [[ $EUID -eq 0 ]] || die "Run as root (sudo -i, then the command again)."
  [[ -n "$HOST" && -n "$EMAIL" && $# -eq 2 ]] || die "Usage: install.sh HOST EMAIL   (e.g. install.sh sophox.org admin@example.org)"
  [[ "$HOST" =~ ^[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?$ ]] || die "Not a host name: $HOST"
  [[ "$EMAIL" == *@*.* && "$EMAIL" != *[[:space:]]* ]] || die "Not an e-mail address: $EMAIL"
  [[ -r /etc/os-release ]] || die "No /etc/os-release: only Ubuntu and Debian are supported."
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID:-}" in
    ubuntu | debian) ;;
    *) die "Unsupported OS '${ID:-?}': Ubuntu 24.04+ or Debian 12/13 are supported." ;;
  esac
  local CODENAME="${UBUNTU_CODENAME:-${VERSION_CODENAME:-}}"
  [[ -n "$CODENAME" ]] || die "No release codename in /etc/os-release."
  log "Installing Sophox for $HOST on $PRETTY_NAME; repo $REPO_URL ($REPO_BRANCH) in $REPO_DIR, data in $SOPHOX_DATA"

  # ---- Packages -----------------------------------------------------------------------------------------------------
  export DEBIAN_FRONTEND=noninteractive
  log "apt: base packages"
  apt-get update -qq
  apt-get install -y -qq ca-certificates curl git ufw openssl wget smartmontools rasdaemon unattended-upgrades \
    gnupg util-linux tzdata >/dev/null

  # ---- Docker Engine, Buildx and Compose from Docker's apt repository (docs.docker.com/engine/install) ----------------
  if [[ ! -s /etc/docker/daemon.json ]]; then
    log "docker: log rotation in /etc/docker/daemon.json"
    mkdir -p /etc/docker
    cat >/etc/docker/daemon.json <<'EOF'
{
  "log-driver": "json-file",
  "log-opts": { "max-size": "10m", "max-file": "3" }
}
EOF
    DOCKER_CONF_NEW=1
  fi
  if ! { docker compose version && docker buildx version; } >/dev/null 2>&1; then
    log "docker: installing Docker Engine from download.docker.com"
    install -m 0755 -d /etc/apt/keyrings
    curl -fsSL "https://download.docker.com/linux/$ID/gpg" -o /etc/apt/keyrings/docker.asc
    chmod a+r /etc/apt/keyrings/docker.asc
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/$ID $CODENAME stable" \
      >/etc/apt/sources.list.d/docker.list
    apt-get update -qq
    apt-get install -y -qq docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin >/dev/null
  else
    log "docker: already installed with compose and buildx; kept"
  fi
  # Upgrade Docker on purpose only (apt upgrade and unattended-upgrades leave held packages alone).
  local p
  for p in docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin; do
    ! dpkg -s "$p" >/dev/null 2>&1 || apt-mark hold "$p" >/dev/null
  done
  systemctl enable docker >/dev/null 2>&1 || true
  # A running Docker (a re-run, a host that had it) is restarted only for a daemon.json that was just written.
  if [[ -n "${DOCKER_CONF_NEW:-}" ]]; then systemctl restart docker; else systemctl start docker; fi
  docker compose version >/dev/null || die "docker compose is not working"

  # ---- Automatic security updates, disk and memory health -----------------------------------------------------------
  log "unattended-upgrades, smartd, rasdaemon"
  cat >/etc/apt/apt.conf.d/20auto-upgrades <<'EOF'
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";
EOF
  systemctl enable --now unattended-upgrades >/dev/null 2>&1 || warn "could not enable unattended-upgrades"
  systemctl enable --now smartmontools >/dev/null 2>&1 || warn "smartd did not start (no SMART-capable disk, or a virtual machine)"
  systemctl enable --now rasdaemon >/dev/null 2>&1 || warn "rasdaemon did not start (no hardware error reporting, or a virtual machine)"

  # ---- ssh: keys only, but only when a key is there to log in with --------------------------------------------------
  harden_ssh
  # ---- Firewall -----------------------------------------------------------------------------------------------------
  # Docker publishes container ports past ufw (its own iptables rules come first), so ufw does not protect them:
  # docker/compose.yml publishes only Traefik's 80 and 443, and that is the rule that keeps everything else closed.
  log "ufw: allow ssh, 80/tcp, 443/tcp"
  if ufw allow 22/tcp >/dev/null && ufw allow 80/tcp >/dev/null && ufw allow 443/tcp >/dev/null && ufw --force enable >/dev/null; then
    :
  else
    warn "could not enable ufw (kernel without netfilter, or a container?); set up a firewall: ssh, 80 and 443 only"
  fi

  # ---- /proc without other users' processes -------------------------------------------------------------------------
  # The QLever access token is on qlever-server's command line (docs/planet-import.md, "Access token"). hidepid=2 hides
  # other users' processes from everyone not in group procview; systemd-logind is put in it, as it needs to see them.
  log "/proc: hidepid=2"
  getent group procview >/dev/null || groupadd --system procview
  local pv_gid
  pv_gid="$(getent group procview | cut -d: -f3)"
  if grep -qE '^[^#]*[[:space:]]/proc[[:space:]]' /etc/fstab; then
    grep -qE '^[^#]*[[:space:]]/proc[[:space:]].*hidepid=2' /etc/fstab || warn "/etc/fstab already has a /proc line without hidepid=2; edit it by hand"
  else
    echo "proc /proc proc defaults,hidepid=2,gid=$pv_gid 0 0" >>/etc/fstab
  fi
  mkdir -p /etc/systemd/system/systemd-logind.service.d
  printf '[Service]\nSupplementaryGroups=procview\n' >/etc/systemd/system/systemd-logind.service.d/procview.conf
  systemctl daemon-reload
  mount -o "remount,hidepid=2,gid=$pv_gid" /proc || warn "could not remount /proc with hidepid=2; it applies after a reboot"
  systemctl try-restart systemd-logind >/dev/null 2>&1 || true

  # ---- The sophox user, its directories, the repo -------------------------------------------------------------------
  if ! id sophox >/dev/null 2>&1; then
    log "user sophox"
    # A fixed ID range, not the system range that useradd picks from: the QLever image's own user has UID/GID 999, and
    # its entrypoint then takes a container started with `-u 999:...` for that user and fails (groupmod). Any ID but 999 works.
    local sid=1200
    while getent passwd "$sid" >/dev/null || getent group "$sid" >/dev/null; do sid=$((sid + 1)); done
    groupadd --gid "$sid" sophox
    useradd --uid "$sid" --gid sophox --groups docker --create-home --home-dir /var/lib/sophox --shell /usr/sbin/nologin sophox
  else
    usermod -aG docker sophox
    [[ "$(id -u sophox)" != 999 && "$(id -g sophox)" != 999 ]] || warn "user sophox has ID 999, the ID of QLever's user in its image; QLever will not start. Use another ID."
  fi
  local SUID SGID
  SUID="$(id -u sophox)" SGID="$(id -g sophox)"
  mkdir -p "$REPO_DIR" "$SOPHOX_DATA"
  chown sophox:sophox "$REPO_DIR" "$SOPHOX_DATA"

  if [[ -d "$REPO_DIR/.git" ]]; then
    log "repo: updating $REPO_DIR to $REPO_BRANCH"
    as_sophox git -C "$REPO_DIR" fetch --quiet origin || warn "git fetch failed"
    as_sophox git -C "$REPO_DIR" checkout --quiet "$REPO_BRANCH" || warn "could not check out $REPO_BRANCH (local changes?)"
    as_sophox git -C "$REPO_DIR" merge --ff-only --quiet "origin/$REPO_BRANCH" || warn "$REPO_DIR was not fast-forwarded to origin/$REPO_BRANCH (local changes or commits); left as is"
  else
    [[ -z "$(ls -A "$REPO_DIR")" ]] || die "$REPO_DIR is not empty and not a git repository"
    log "repo: cloning $REPO_URL ($REPO_BRANCH) into $REPO_DIR"
    as_sophox git clone --quiet --branch "$REPO_BRANCH" "$REPO_URL" "$REPO_DIR"
  fi
  as_sophox git -C "$REPO_DIR" submodule update --init wikidata-query-gui # the GUI; the other submodule is not needed

  # ---- docker/.env: the only secret is the QLever access token; an existing file is never touched ------------------------
  local ENV_FILE="$REPO_DIR/docker/.env"
  if [[ ! -e "$ENV_FILE" ]]; then
    log "writing $ENV_FILE"
    install -m 600 -o sophox -g sophox "$REPO_DIR/docker/.env.example" "$ENV_FILE"
    set_env "$ENV_FILE" SOPHOX_HOST "$HOST"
    set_env "$ENV_FILE" ACME_EMAIL "$EMAIL"
    set_env "$ENV_FILE" QLEVER_ACCESS_TOKEN "$(openssl rand -hex 32)"
    set_env "$ENV_FILE" SOPHOX_DATA "$SOPHOX_DATA"
    set_env "$ENV_FILE" SOPHOX_UID "$SUID"
    set_env "$ENV_FILE" SOPHOX_GID "$SGID"
    local k
    for k in ACME_CA_SERVER TRAEFIK_BIND TRAEFIK_HTTP_PORT TRAEFIK_HTTPS_PORT QLEVER_MEMORY_FOR_QUERIES QLEVER_CACHE_MAX_SIZE \
      QLEVER_CACHE_MAX_SIZE_SINGLE_ENTRY QLEVER_PARALLEL_QUERIES QLEVER_TIMEOUT QLEVER_KEEP_PREVIOUS_INDEX; do
      [[ -z "${!k:-}" ]] || set_env "$ENV_FILE" "$k" "${!k}"
    done
  else
    log "$ENV_FILE exists; kept"
  fi

  # ---- Import settings that are not compose settings ----------------------------------------------------------------
  mkdir -p /etc/sophox
  local overrides="" k
  for k in PLANET_URL PLANET_FILE STXXL_MEMORY EXTRA_PARSE_FLAGS QLEVER_WAIT_MINUTES REPLICATION_URL REPLICATION_SEQUENCE SOPHOX_SKIP_BUILD; do
    [[ -z "${!k:-}" ]] || overrides+="$k=\"${!k}\""$'\n'
  done
  if [[ -n "$overrides" ]]; then
    printf '%s' "$overrides" >/etc/sophox/import.env
  elif [[ ! -e /etc/sophox/import.env ]]; then
    : >/etc/sophox/import.env
  fi

  # ---- systemd units ------------------------------------------------------------------------------------------------
  log "systemd: installing units"
  local f
  for f in sophox.service sophox-rebuild-index.service sophox-rebuild-index.timer sophox-import.service; do
    sed -e "s|/opt/sophox|$REPO_DIR|g" -e "s|/srv/sophox|$SOPHOX_DATA|g" "$REPO_DIR/docker/systemd/$f" >"/etc/systemd/system/$f"
  done
  systemctl daemon-reload
  install -d -o sophox -g sophox "$SOPHOX_DATA/import"

  if [[ -e "$SOPHOX_DATA/import/complete" ]]; then
    log "The import is complete already; nothing more to start. Check: docker compose ps (in $REPO_DIR)"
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
  Typical time:  download 20-60 min, updater state ~35 min, index build ~4 h, then the stack starts and the updater
                 catches up with the planet's age at about 40 times real time. Then https://$HOST/ is up.
  If a step fails: fix the cause (the journal says which), then  systemctl start sophox-import  (done steps are skipped).
EOF
  fi
}

harden_ssh() {
  if ! command -v sshd >/dev/null 2>&1 && [[ ! -x /usr/sbin/sshd ]]; then
    log "ssh: openssh-server is not installed; skipping"
    return
  fi
  local keys=0 f
  for f in /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys; do
    if [[ -s "$f" ]] && grep -qE '^[[:space:]]*(ssh-|ecdsa-|sk-)' "$f"; then keys=1; fi
  done
  if ((!keys)); then
    warn "no ssh key in any authorized_keys: password login left as it is. Add a key, then rerun this script to disable passwords."
    return
  fi
  log "ssh: passwords off, root by key only (/etc/ssh/sshd_config.d/10-sophox.conf)"
  mkdir -p /etc/ssh/sshd_config.d
  cat >/etc/ssh/sshd_config.d/10-sophox.conf <<'EOF'
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
EOF
  mkdir -p /run/sshd
  if /usr/sbin/sshd -t; then
    systemctl try-reload-or-restart ssh 2>/dev/null || systemctl try-reload-or-restart sshd 2>/dev/null || warn "could not reload ssh; the new settings apply at its next restart"
  else
    rm -f /etc/ssh/sshd_config.d/10-sophox.conf
    warn "sshd rejected the hardening drop-in; removed it, ssh left as it was"
  fi
}

main "$@"
