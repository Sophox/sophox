# Sophox

Sophox is the whole of OpenStreetMap as RDF triples, queryable with SPARQL. The data lives in [QLever](https://github.com/ad-freiburg/qlever); [`osm2rdf`](crates/osm2rdf) converts the planet and applies the minutely OSM diffs. A SPARQL endpoint and a query GUI with a map editor are served at [sophox.org](https://sophox.org). See [docs/design.md](docs/design.md) for how it fits together.

## Run your own server

**Requirements.** The production server has a 12-core / 24-thread CPU, 125 GB RAM and 2 x 1.92 TB NVMe as RAID0 (3.5 TB). The planet import needs about 3.2 TB of disk at its peak. The host name's DNS must point at the server, and ports 80 and 443 must be reachable (Let's Encrypt).

**1. Install the OS**: Ubuntu 24.04 or newer, or Debian 12/13, with your ssh key (for example Hetzner `installimage` with Ubuntu 24.04).

**2. Run one command, as root:**

```bash
curl -fsSL https://raw.githubusercontent.com/Sophox/sophox/main/scripts/install.sh | bash -s -- sophox.org admin@sophox.org
```

(Host name, then the Let's Encrypt e-mail.) That is all. The script sets up the server (Docker, firewall, automatic security updates, ssh keys only, disk and memory monitoring), clones this repo to `/opt/sophox`, makes `docker/.env` with a fresh access token, and starts `sophox-import.service`, which survives logout and reboots. You can log out.

Follow the progress:

```bash
journalctl -fu sophox-import
```

| Step | Time (measured on the production server) |
|---|---|
| Download the planet (96 GB) | 20-60 min |
| Updater state (`osm2rdf init-state`) | about 35 min |
| QLever index build (streamed conversion) | about 4 h |
| Start, health check, test query through Traefik | minutes |
| The updater catches up from the planet's date | about 40 times real time |

When it prints `import complete`, `https://sophox.org/` is up. If a step fails, the journal says which; fix the cause and run `systemctl start sophox-import`: finished steps are skipped.

## What runs afterwards

- **Minutely updates.** The `osm2rdf-update` container applies each OSM diff to QLever.
- **Weekly index compaction.** QLever keeps updates in a delta that every query has to merge in, and the delta grows by the minute. `sophox-rebuild-index.timer` runs `scripts/rebuild-index.sh` on Sundays, which has QLever fold the delta into its main index in-process: no downtime and no re-import. It needs free disk for a second copy of the index.
- **Security.** Unattended security updates; Docker's minor and patch releases install automatically (`live-restore` keeps the containers running); a new major version of Docker is installed on purpose, see `/etc/apt/preferences.d/sophox-docker`. Traefik runs as the unprivileged `sophox` user. Only Traefik publishes ports (80 and 443). Other users' processes are hidden (`/proc` with `hidepid=2`, group `procview`): the user who ran the installer with `sudo` is in the group and sees everything after logging in again; add other administrators with `usermod -aG procview NAME`, as the QLever token is on a command line.

## Day 2

As root:

```bash
cd /opt/sophox
docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater ps
docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater logs -f osm2rdf-update
journalctl -u sophox-rebuild-index          # the weekly rebuild
```

To upgrade, as root: run the install command again, with the same host and e-mail (it updates the repo, the units and the host settings, and keeps `.env` and the running stack), then `cd /opt/sophox && docker compose --env-file docker/qlever.env --env-file docker/.env -f docker/compose.yml --profile updater build --pull && systemctl restart sophox.service`. The build rebuilds the images whose inputs changed and takes newer base images; restarting the unit runs `docker compose build` again (cached, and a failed build does not stop the services that are built), then `docker compose up -d`. The same happens at each boot. A new QLever image (`docker/qlever.env`) may need a new index.

Settings are in `docker/.env` (see `docker/.env.example`). Details, measured numbers, troubleshooting and the manual procedure: [docs/planet-import.md](docs/planet-import.md).

## Development

```bash
just test    # fmt, clippy, tests, docs: what CI runs
just e2e     # converts a small file, indexes it in QLever (Docker), applies a diff, queries through sparql-proxy
```

Shell scripts in `scripts/` must pass `shellcheck`. CI also runs `scripts/install.sh` on a fresh runner with a tiny fixture (`scripts/ci-install-test.sh`; it changes the host, so use a throwaway VM, never your own machine).
