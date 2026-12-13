# Planet import: first start of the Sophox server

**`scripts/install.sh` does all of this.** On a freshly installed Ubuntu 24.04+ or Debian 12/13 server, one command as root sets up the host and starts the import (see the [README](../README.md)):

```bash
curl -fsSL https://raw.githubusercontent.com/Sophox/sophox/main/scripts/install.sh | bash -s -- sophox.org admin@sophox.org
```

This page is the reference for what the scripts do, and for doing it by hand. Server: 24 CPUs, 125 GB RAM, 3.5 TB disk, Docker 29 with Compose v5.

## What the scripts do

`scripts/install.sh HOST EMAIL` (root, safe to run again):

- installs Docker Engine, Buildx and Compose from Docker's apt repository and installs their minor and patch releases through `unattended-upgrades` (a drop-in adds Docker's apt origin; `/etc/apt/preferences.d/sophox-docker` pins the installed major version, so a new one is installed on purpose), with log rotation and `live-restore` in `/etc/docker/daemon.json` (an upgrade does not stop the containers; without `live-restore` in an existing file the packages stay held); installs `ufw` (ssh, 80, 443), `unattended-upgrades`, `smartmontools` and `rasdaemon`;
- turns off ssh passwords (`/etc/ssh/sshd_config.d/10-sophox.conf`) only if the account that runs it (root, or the `sudo` user) has a key in its `authorized_keys`, so it cannot lock you out; otherwise it warns, naming the accounts that do have keys. `ufw` allows the ports `sshd` listens on (22 by default), 80 and 443;
- mounts `/proc` with `hidepid=2,gid=procview` and puts `systemd-logind`, `polkit` and the user who ran `sudo` in group `procview` (see [Access token](#access-token)); root sees all processes anyway;
- makes the system user `sophox` (UID from 1200, never 999, which is the QLever image's own user; not in the `docker` group), which owns the data (`SOPHOX_DATA`, default `/srv/sophox`, with `acme/` for Traefik's certificates, mode 700): QLever and the updater run as it. Root runs docker and the import, and owns the repo, which it clones with the `wikidata-query-gui` submodule into `REPO_DIR` (default `/opt/sophox`). It writes `docker/.env` (host, e-mail, a fresh `QLEVER_ACCESS_TOKEN`, paths, the user's UID/GID; mode 600, root's, never overwritten) and installs the systemd units from `docker/systemd/`. On a second run it refuses a different `SOPHOX_DATA` or `REPO_DIR` than the installed ones, and does not update the repo while the import runs;
- starts `sophox-import.service`.

Docker publishes container ports past `ufw`, so the stack must publish nothing but Traefik, as `docker/compose.yml` does. Everything the server runs is built from this repo and its `wikidata-query-gui` submodule; the only secret is the QLever access token in `docker/.env`.

`scripts/import-planet.sh`, run by `sophox-import.service` (survives logout; starts again at boot until the import is complete; no automatic restart on failure), does steps 1 to 6 below, then enables the monthly reindex (step 7). Each step writes `$SOPHOX_DATA/import/<step>.done` and is skipped when that exists; at the end it writes `$SOPHOX_DATA/import/complete`. Follow it with `journalctl -fu sophox-import`; after a failure fix the cause and `systemctl start sophox-import`. Steps, in order: `images`, `download`, `init-state` (with tags; writes `import/state-with-tags`), `catch-up` (the state to the present; then the planet file is deleted, which frees 96 GB before the index build; a `PLANET_FILE` is never deleted), `index` (from the state, with the full build memory, as no QLever runs yet), `start`, `caught-up` (waits until the updater has closed the gap since the catch-up), `timer`, `cleanup`. Settings (the environment of `install.sh`, kept in `/etc/sophox/import.env`): `PLANET_URL`, `PLANET_FILE` (a local file instead of the download; never deleted), `STXXL_MEMORY` (default `12G`), `EXTRA_PARSE_FLAGS` (more conversion flags, for `osm2rdf export`), `QLEVER_WAIT_MINUTES` (45), `CATCHUP_MAX_LAG_MINUTES` (30), `CATCHUP_WAIT_HOURS` (12).

**The `caught-up` check** compares the data's `schema:dateModified` (the time of the last diff the updater applied) with the time in the replication server's `state.txt` (the newest diff there is; `REPLICATION_URL`, else the planet's minutely stream): the data is caught up when it is at most `CATCHUP_MAX_LAG_MINUTES` behind. The server's clock is the reference, not the machine's. The same check serves the planet and the CI fixture, whose last diff is from 2021: there the data is exactly at the server's time. The import logs the lag every 5 minutes and fails after `CATCHUP_WAIT_HOURS` (the updater goes on; `systemctl start sophox-import` waits again). `complete` is written only after it.

Settings in `/etc/sophox/import.env` are merged: a run of `install.sh` with some of them in its environment sets those and keeps the others. A planet file already on the disk can be used with `PLANET_FILE`. The import warns (does not stop) when `SOPHOX_DATA` has less than 2.7 TB free or the machine less than 100 GB RAM, unless `PLANET_URL` or `PLANET_FILE` is set.

Doing it by hand, as root (the containers of the index and the state run as `sophox`, `-u SOPHOX_UID:SOPHOX_GID`, which `scripts/build-index.sh` takes as `RUN_USER`):

```bash
export SOPHOX_DATA=/srv/sophox                    # index/, state/ and acme/ are used by the stack; the rest is scratch space
export REPO=/opt/sophox                           # this repo
mkdir -p $SOPHOX_DATA/{planet,cache,index,state}
mkdir -m 700 $SOPHOX_DATA/acme && chown $(id -u sophox):$(id -g sophox) $SOPHOX_DATA/acme   # Traefik's certificates; it runs as that user
```

## Estimates

| What | Size / time | Basis |
|---|---|---|
| Planet PBF | 96 GB, downloads in 20-60 min | planet-261130.osm.pbf |
| Node cache of `parse` (`--node-store paged`) | 55 GB, deleted after | `osm2rdf parse --help` |
| `parse` time | measured 45 min without geometries, 1 h 49 min with (into QLever) | this server, below; estimate was 2-2.5 h from | us-west (2.7 GB) converting in 124 s with geometries (56 s without) |
| `init-state` and its state, without tags | measured 34-35 min; 186 GB | this server, below |
| `init-state` with tags (the default now; what `export` needs) | estimate 42 min; about 330-370 GB | not measured on the planet: on Massachusetts it took 22% longer than without tags and its state grew 1.9 times (625 MB to 1.2 GB), which scaled would be 355 GB |
| `catch-up` of the state to the present | depends on the planet's age; not measured | the updater applied diffs about 40 times real time with QLever; with no QLever it should be faster |
| Index build from the state (`export` into `qlever-index`) | estimate about 4 h (as the streamed build from the PBF) | not measured; `export` reads the state with CPUs less two threads, so it should keep up with `qlever-index` |
| Monthly reindex (`scripts/reindex.sh`), with the old index serving | estimate 4-6 h, with an outage of a few minutes for the switch | not measured: lower memory and threads than the first build, and QLever serving, make it slower than 4 h |
| Triples | measured 15.0 B without geometries, 17.5 B with (1.26 B geometries) | this server, below |
| Index | measured 503 GB with geometries (241 GB without); the index directory peaks at 1.07 TB during the build | this server, below; allow 1.5 TB |
| Index build time | measured 4 h 3 min with geometries (2 h 13 min without) | the planet of 2026-12-07 on this server, see below; Freiburg measured 20 h for 100 B triples on a 16-core machine |
| Index build RAM | measured peak 75 GiB (with geometries) | `STXXL_MEMORY=12G`, 12 threads; the peak is the vocabulary merge, see step 4 |
| Temporary disk during the index build | about as much as the index | |
| In-process `rebuild-index` of QLever | crashes at planet scale (ad-freiburg/qlever#4178); not used | |

Disk, worst case (the first import's accounting; the planet file is in fact deleted before the index build now): PBF 96 GB + node cache 55 GB + updater state with tags about 350 GB (estimate) + index 1.5 TB + temporary files of the index build 1.5 TB = about 3.5 TB, which is all of the 3.5 TB; the measured planet index (503 GB, 1.07 TB in the index directory at the peak) is far below this worst case. (I could not verify that `qlever-index` can put its temporary files on another volume; they are named after the index and written next to it, so plan for one volume.) The PBF is deleted after the catch-up (step 3), before the index is built, and there is no node cache: the import's peak is the state (330-370 GB, estimate) and the index build (measured 1.07 TB in the index directory, which had the 55 GB node cache). The monthly reindex keeps the live index (503 GB), the state and the build's peak (about 1.07 TB) together: about 2 TB (estimate), and `scripts/reindex.sh` refuses to start with less than 1.3 times the index plus 50 GB free.

Measured on this server on 2026-12-11, planet of 2026-12-07, without geometries (`--skip-geometry --add-rel-loc`): `parse` 45 min with 12 workers, 15.0 B triples in 98 files of 44 GB; `init-state` 35 min (20 min with the faster import of nyurik/osmflow#86, once released), a 186 GB state; index build 2 h 13 min with a peak of 54 GiB of memory, index 241 GB.

Measured on the same server on 2026-12-12, same planet, with geometries as in step 4 (`--add-rel-loc --max-geometry-bytes 16384`, `STXXL_MEMORY=12G`, 12 threads, Blazegraph stopped, the old stack's PostgreSQL still running): 4 h 3 min in all, of which `parse` into QLever 1 h 49 min and the vocabulary merge 35 min; 17.5 B triples, 1.26 B geometries, of which 1.30 M (0.10%) over 16 KiB were left out (the largest is 45.6 MB, relation 6535292); a peak of 75 GiB of memory, at the start of the merge, and 1.07 TB of disk in the index directory (with the 55 GB node cache); index 503 GB, of which the vocabulary is 251 GB (131 GB of WKT, 70 GB of QLever's precomputed geometry information) and the six permutations 275 GB.


## 1. Build the tools

```bash
cd $REPO
git submodule update --init wikidata-query-gui    # the GUI, which the gui image is built from
docker build -f docker/rust.Dockerfile --target osm2rdf -t sophox/osm2rdf:local .
docker pull "$(sed -n 's/^QLEVER_IMAGE=//p' docker/qlever.env)"
export COMPOSE_FILE=docker/compose.yml COMPOSE_ENV_FILES=docker/qlever.env,docker/.env
docker compose build gui sparql-proxy       # needs docker/.env (made by install.sh; or copy docker/.env.example)
```

The first build compiles the importer (a few minutes). `docker compose up --build` later reuses the same layers. The GUI image is built now to find build problems (a stale `package-lock.json`, say) before the long import, not after it: `gui` runs `npm ci` and the Grunt build, which needs the GUI's `package-lock.json` to match `package.json`.

## 2. Download the planet and check it

```bash
cd $SOPHOX_DATA/planet
wget -c https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf
wget -O planet-latest.osm.pbf.md5 https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf.md5
md5sum -c planet-latest.osm.pbf.md5        # must print: planet-latest.osm.pbf: OK
```

The `.md5` file names `planet-latest.osm.pbf`, so keep that file name.

## 3. Build the updater state: `osm2rdf init-state`

```bash
docker run --rm -u "$(id -u):$(id -g)" \
  -v $SOPHOX_DATA/planet:/planet:ro -v $SOPHOX_DATA/state:/state \
  sophox/osm2rdf:local init-state --state-dir /state /planet/planet-latest.osm.pbf
```

This builds the local copy of the planet's topology that the minutely updater needs in `$SOPHOX_DATA/state`: every node's location (`nodes.cache`, about 5 bytes per node), and the nodes of ways and members of relations with the indexes to find the ways through a node and the relations of a member (`state.redb`). It keeps the tags and metadata of ways, relations and tagged nodes too, which `osm2rdf export` needs to make the index from the state alone and which `update` keeps current; `--no-tags` leaves them out, for a state about half the size (Massachusetts: 625 MB, against 1.2 GB with tags) that cannot be exported. The sizes and times measured below are those of a state without tags (the planet's state with tags was not measured). The file must be sorted by type and ID, as the planet is. It replaces a state that is already in the directory.

The state also records where the file is in the replication stream, which the updater continues from: the sequence in the file's header, or if the header has none, the sequence found from the file's timestamp in the planet's minutely stream, `https://planet.openstreetmap.org/replication/minute`, which `init-state` then reads over HTTP. `--replication-url URL` names another stream (a Geofabrik extract's, say; an `http(s)://` URL, or for a test a `file://` URL or the path of a directory that exists; other schemes are refused) and `--sequence N` the sequence the file is up to, if the header's or the found one is not right. The state stores the stream named by an `http(s)://` URL, and `update` continues from it. A directory is not stored (it is for a test): the state then keeps the replication URL in the file's header, if it has one, so an extract imported from a directory still continues from its server; if it has none, `update` needs `--replication-url`. Diffs read are kept in `$SOPHOX_DATA/state/replication`, which osmflow-state prunes after each batch.

### Catch the state up to the present

```bash
docker run --rm -u "$(id -u):$(id -g)" -v $SOPHOX_DATA/state:/state \
  sophox/osm2rdf:local catch-up --state-dir /state          # --replication-url as for init-state, for a test
```

`catch-up` applies the replication diffs to the state alone, with no QLever, up to the newest there is (it never waits for newer ones), up to 60 diffs at a time. It is for a state that is new, or whose index is to be replaced by one made from the state. It must not run on a state that a running index follows with `update`: the index would then be behind the state, which `update` refuses. The state is then of the present and the planet file is not needed any more (the import deletes it here, unless it is a `PLANET_FILE`). `osm2rdf export` refuses a state with a `halted` or `in-flight` file or an unfinished batch; `catch-up` finishes the batch.


## 4. Build the QLever index

`osm2rdf export` writes the Turtle of the whole index from the state of step 3, which has all the data (with tags) and is up to date (the catch-up), and `qlever-index` reads it as it is made. The two overlap, nothing is gzipped, and no Turtle is kept on disk. `export` writes the same triples `parse` writes for the same data (CI compares them), but for the time of the data: `schema:dateModified` is that of the state's position, and the marker `osmm:applied` of that position is in the stream, so `update` goes on with the next diff. Run it after step 3, one after the other with it (memory):

```bash
cd $REPO
RUN_USER=$(id -u sophox):$(id -g sophox) STXXL_MEMORY=12G \
scripts/build-index.sh --from-state $SOPHOX_DATA/state --add-rel-loc=true --max-geometry-bytes 16384 $SOPHOX_DATA/index
```

(The two conversion flags are `OSM2RDF_ADD_REL_LOC` and `OSM2RDF_MAX_GEOMETRY_BYTES` in `docker/qlever.env`, which the updater service and the scripts all read, so they cannot differ.) The state is mounted read-write, as osmflow-state locks its files for writing, which is also what keeps `update` and `catch-up` off the state during the export; the export changes nothing in it. `scripts/build-index.sh --from-pbf PBF [PARSE_FLAGS...] INDEX_DIR` still makes the index from a planet file (`parse` instead of `export`, about 1-1.4 h of conversion that the state does not need): that is how the index of the measurements below was made.

It writes `sophox.*` into `$SOPHOX_DATA/index`; watch it with `tail -f $SOPHOX_DATA/index/sophox.index-log.txt` (and `sophox.parse-log.txt`, which has the export's log as well). It takes hours: run it in `tmux`, or as `sophox-import.service` does. When it prints `Index build completed from the stream`, check `ls -la $SOPHOX_DATA/index | head -40` and `grep -E 'ERROR|WARN' $SOPHOX_DATA/index/sophox.index-log.txt | head`.

What the script runs for the index, in the QLever image pinned in `docker/qlever.env`, as your user, with `--ulimit nofile=1048576`:

```bash
qlever-index -i sophox -s sophox.settings.json --vocabulary-type on-disk-compressed-geo-split \
  --encode-as-id 'https://www.openstreetmap.org/node/ https://www.openstreetmap.org/way/ https://www.openstreetmap.org/relation/ https://www.openstreetmap.org/geom/way/ https://www.openstreetmap.org/geom/relation/' \
  --parser-buffer-size 100M --stxxl-memory 12G -f /stream/ttl.fifo -F ttl -p true
# sophox.settings.json: { "num-triples-per-batch": 10000000 }
```

The settings and why:

| Setting | Value | Why |
|---|---|---|
| `-f FIFO -F ttl -p true` | | One input, the stream, which has its `@prefix` block once at the start, as the parallel Turtle parser needs. |
| `--vocabulary-type on-disk-compressed-geo-split` | | Strings on disk, compressed; geometry literals in their own vocabulary for spatial joins. Needs far less RAM than the in-memory types. |
| `--encode-as-id` | the node, way, relation, geom/way and geom/relation prefixes | An IRI of such a prefix followed by digits is stored in the 64-bit ID itself, not in the vocabulary. Billions of IDs then cost no vocabulary space, and the IDs sort numerically. (Same as Freiburg's Qleverfile for the OSM planet.) `https://www.openstreetmap.org/geom/way/ID` and `.../geom/relation/ID` are the importer's geometry IRIs. |
| `--parser-buffer-size 100M` | default 10 MB | The buffer must hold a single triple, and a huge multipolygon is one `geo:wktLiteral`. The largest literal is in `parse`'s final statistics (`largest_geometry_bytes`; 3.8 MB on us-west, so expect tens of MB for the planet). If the build stops with an error about a triple that is too large, raise it (and rerun; it's cheap on RAM). |
| `--stxxl-memory` | `STXXL_MEMORY`, 12G in the scripts | RAM for the external sorts (the script default is 60G, Freiburg uses 60G on 128 GB). 12G is what the planet build with geometries was measured with, on the 125 GB server with other services running; the peak was 75 GiB, at the start of the vocabulary merge, which is not this memory (see below). Lower it if the build is killed for lack of memory. |
| `num-triples-per-batch: 10000000` | default 100000 | Bigger batches parse faster. Each thread holds one batch, so memory grows with threads times batch size. Lower to 5000000 if memory is short, or set `NUM_THREADS=16`. |
| `--ulimit nofile` | 1048576 | The external sorts open many files. |

Override the script's defaults with environment variables if needed: `STXXL_MEMORY`, `PARSER_BUFFER_SIZE`, `TRIPLES_PER_BATCH`, `NUM_THREADS`, `NOFILE`, `RUN_USER`, `OSM2RDF_IMAGE`, `DOCKER_RUN_OPTS`.

- **Interface.** The output of `export` and of `parse` is `-` (stdout), as in `osm2rdf parse planet.osm.pbf -`; `scripts/build-index.sh --from-state STATE [EXPORT_FLAGS...] INDEX_DIR` and `--from-pbf PBF [PARSE_FLAGS...] INDEX_DIR` run them (below, `parse` stands for either unless it is about the PBF or the node cache). `osm2rdf parse --help` lists the flags (leave out `--max-file-size`, `--writers` and `--gzip-level`, which only files use). `--node-store paged` or `dense` need `--node-cache` with `-` (there is no output directory for the file); the script sets it, in `NODE_CACHE_DIR` (default: a directory in `INDEX_DIR`), and deletes the file at the end. The image of `parse` is `OSM2RDF_IMAGE` (default `sophox/osm2rdf:local`, built in step 1) and QLever's the one in `docker/qlever.env`.
- **Use the same conversion flags in `osm2rdf update`.** The index is made with geometries of up to 16 KiB of WKT (`--max-geometry-bytes 16384`) and `--add-rel-loc` (a default), and `update` must be given the same. Both are set once, in `docker/qlever.env`, which `docker/compose.yml` (the `osm2rdf-update` service), `scripts/import-planet.sh` and `scripts/reindex.sh` read. Extra flags (`EXTRA_PARSE_FLAGS`, `REINDEX_EXTRA_FLAGS`) are not shared: add them to the service as well.
- **Why geometries over 16 KiB are left out.** With the pinned QLever, merging the partial vocabularies first loads the first and the last word of every 32 KiB block of every partial vocabulary into RAM, for all of them at once, whatever `STXXL_MEMORY` says. Long WKT literals are mostly those words: a literal over 32 KiB is a block of its own and is held twice. With all geometries, the planet's merge was killed at the 80 GB memory limit, three times. Measured on Massachusetts and scaled to the planet, these words take about 73 GB with all geometries, 15 GB with a limit of 16 KiB, which leaves out about 0.03% of the geometries (2,515 of 8.9 M in Massachusetts: big lakes, parks and boundaries) and 6% of the WKT bytes. With 32 KiB (about 24 GB) the merge got further but ran the 125 GB server out of memory next to the old Sophox stack. Open QLever PR ad-freiburg/qlever#4058 keeps only the last word of each block and cuts this memory by about 5 times; once a pinned image has it, the limit can go (rebuild the index without `--max-geometry-bytes` and drop it from the service).
- **Extra `docker run` options** for both containers (labels, limits): `DOCKER_RUN_OPTS="--label job=index --cpus 20 --memory 100g"`. A limit applies to each container, so `--memory` caps `qlever-index` and, separately, `export` or `parse`. The other settings (`STXXL_MEMORY`, ...) are as above.
- **How the two are joined.** A FIFO in a temporary directory that both containers mount, not `docker run -i` and a shell pipe: the data would then go through the docker clients, and in a test on Massachusetts (3.4 GB of Turtle), `parse` writing to its stdout through `docker run` into a file took about 3 minutes, against 18 s writing a file in a mounted directory. `parse` writes at about the speed of the reader, so the FIFO's 64 KB bounds its memory. There is one FIFO and so one input, so QLever opening its inputs in order cannot block; if one side fails before it opens the FIFO, or before its container exists, the script keeps removing the other's container until it is gone.
- **Memory and CPU.** `parse` writes to the stream with one thread: the 4 `--writers` are one thread that writes in order, with an 8 MB buffer and up to 8 queued batches of statements. It can keep several cores free for QLever's parser, which has the whole machine's CPUs while `parse` converts; the two compete for them, so on a busy machine `--workers` can be lowered. 
- **Failures.** The script waits for both and prints both exit statuses. If `parse` fails (a bad file, no disk for the node cache, the kernel kills it), QLever would see only the end of its input and finish an index of the partial data: the script removes QLever's container at once, deletes the `sophox.*` files from `INDEX_DIR` (keeping the logs `sophox.index-log.txt` and `sophox.parse-log.txt`), writes `INDEX_DIR/sophox.BUILD-FAILED` with the reason, and exits non-zero. If QLever fails, `parse` gets a write error (`EPIPE`) and fails; the script removes it and reports both. When one side fails the script removes the other's container on every second until it is gone, so a side that waits at the FIFO for a peer that never came (an image that does not exist, say) cannot hang the build. On Ctrl-C or `kill` (SIGTERM) it removes both containers, the FIFO and the node cache and marks the build failed. A run is good only if the script prints `Index build completed from the stream` and exits 0, which also removes the marker.
- **After a SIGKILL, the OOM killer or a reboot.** No trap runs. `INDEX_DIR/sophox.BUILD-FAILED` is written when the script starts (with the time and its pid: "build in progress or interrupted") and removed only after a verified success, and the old `sophox.*` files are deleted then, so an interrupted build never leaves what looks like an index. The containers may still run, and if `parse` was the one that died, QLever finishes an index of partial data that the marker marks as bad. Both containers have the label `sophox-index-dir=<INDEX_DIR>`; a new build into the directory refuses while any exist (another build may be running). List and remove them with `docker ps -a --filter label=sophox-index-dir=$SOPHOX_DATA/index` and `docker rm -f $(docker ps -aq --filter label=sophox-index-dir=$SOPHOX_DATA/index)`, delete `INDEX_DIR/osm2rdf-cache` (or your `NODE_CACHE_DIR`'s `osm2rdf-nodes.cache`, which the script otherwise deletes even in a directory you name, as `parse` never reuses a loaded store) and the FIFO directory `/tmp/tmp.*` that holds `ttl.fifo`, and run the script again.
- **The Turtle.** The stream has the `@prefix` block once at the start and `osmroot: schema:dateModified` (the latest modification time) once at the end, so `osm2rdf update` finds the same marker. Each statement still ends a line with ` .`, so QLever's parallel parser (`-p true`) works on it. Only the Turtle goes to stdout; the log and the final `Run statistics` go to stderr.
- **Trade-off.** No Turtle stays. To index again with other `qlever-index` settings or a new QLever, `export` runs again, from the state, with no planet download: that is what the monthly reindex (step 7) does.

Measured on Massachusetts (311 MB PBF, 16 CPUs, 62 GB; `STXXL_MEMORY=8G`; 48.4 M triples without geometries, 56.8 M with): the streamed build took 60.2 s without geometries (`--skip-geometry --add-rel-loc`) and 87.3 s with, against 62.9 s and 104.4 s for converting to files and indexing them. The planet's saving of 1-1.5 h over files is an estimate from the 1.6 h input phase, not a measurement.

**Does QLever parse one stream as fast as several files?** Yes. From the page cache, with the same flags, on the same 56.8 M triples: one 3.4 GB `-f single.ttl -F ttl -p true` parsed at 1.4 M triples/s, against 1.0 M/s for five uncompressed files of 0.9 GB. So no multiple FIFOs fed round-robin: they would gain nothing and would risk a deadlock, as a FIFO that waits to be opened blocks its writer.

## 5. Start the stack

```bash
cd $REPO
# docker/.env: install.sh makes it. By hand: cp docker/.env.example docker/.env; chmod 600 docker/.env; then set
# QLEVER_ACCESS_TOKEN=$(openssl rand -hex 32), SOPHOX_HOST, ACME_EMAIL, SOPHOX_DATA, SOPHOX_UID/GID (id -u, id -g).
export COMPOSE_FILE=docker/compose.yml COMPOSE_ENV_FILES=docker/qlever.env,docker/.env

docker compose config --quiet && echo config ok
docker compose --profile updater up -d --build    # the updater needs the state of step 3
docker compose ps                          # qlever is "healthy" once the index is loaded; allow a few minutes for the planet
docker compose logs -f qlever osm2rdf-update
```

DNS for `SOPHOX_HOST` must point to the server, and ports 80 and 443 must be reachable, for Let's Encrypt. To rehearse without touching the production certificate limits, set `ACME_CA_SERVER` to the staging URL in `docker/.env` (see the comments there).

The service runs `osm2rdf update --state-dir /data/state --sparql-url http://qlever:7001/ --access-token-env QLEVER_ACCESS_TOKEN`. It applies the diffs after the state's sequence, up to 60 at a time (`--max-diffs`), and then waits for newer ones (`--wait`, 60 seconds; `--once` stops instead). Each batch goes to QLever as one SPARQL UPDATE request (with `?timeout=3600s`) with the token as a bearer token; the state keeps its place only after QLever has taken the whole request. The request ends with a marker, `osmroot: osmm:applied "<state id>:<revision>:<sequence>"`, which `update` reads back (with a query, without the token) before each run: a batch QLever has is not sent again, and osmflow-state refuses an index that another state, or the same state at another sequence, brought up to date. A marker without the sequence, from an older version, is refused: import again. A stop (SIGTERM) lets the batch in progress finish, and the service waits up to 5 minutes for it (`stop_grace_period`); a batch still running then is killed, which the `in-flight` file makes safe (see below). With no marker yet, `update` checks that the index is of the state's file: the index's `schema:dateModified` must be within a day of the time of the state's position, or it refuses to start (import the index and the state again from one file; a re-downloaded planet is not the one the index was made from).

The conversion flags of `update` (`--skip-geometry`, `--add-rel-loc`, and the others `parse` takes) must be the ones the index was made with. The service passes `--add-rel-loc` and `--max-geometry-bytes` from `docker/qlever.env`, as the scripts that build the index do, so it matches an index built as step 4 does.

After the catch-up of step 3 the state, and the index made from it, are at the present, so the updater starts with the last hours at most; the import waits for that (`caught-up`) before it is complete.

`dateModified` after an update is the replication time of the last diff of the batch, not the time of the newest object, which is what the import's is.

One hole is left: a request that fails midway, without QLever crashing, can leave part of itself in QLever's memory, which a later update publishes. The pinned QLever keeps inserts of triples that are already there and deletes of triples that are gone, so sending that request again can bring back triples it deleted, or duplicate those it inserted. So the updater never sends a batch again onto what QLever may already have of it:

- When a request fails in a way that may have applied part of it (a timeout, a transport error after sending, or any answer but 401 and 403: QLever runs the operations of an update one after another without undoing the earlier ones when a later one fails, and answers 400 for a parse error found while one runs, 429 for a timeout and 500 for other errors), `update` first asks QLever for the marker: if it is the batch's, the answer was only lost and the update goes on. If not, `update` writes `halted` in the state directory with the batch, its diffs and the error, and exits with an error. Only a request QLever refused for its token (401, 403, checked before anything runs) or that found no connection changed nothing and halts nothing.
- Before sending a request the updater writes `in-flight` in the state directory, naming the batch as the marker does, and removes it once the request is settled. If the updater is killed in between (SIGKILL after the grace period, an OOM kill, a crash of the host), the restarted updater finds the file and asks QLever for the marker before anything is sent: if it is that batch, QLever committed it, and the update goes on; if not, QLever may have part of it, or all, or none, and `update` writes `halted` and exits, as above, without sending anything.

An updater that finds `halted` refuses to start (Compose restarting it does not resend the batch). Check QLever's data, or rebuild the index, and then delete the file. If QLever has none of the batch and the request failed for its size (a timeout, say), start the updater with a lower `--max-diffs`: the state drops the batch and sends its diffs again in smaller ones, and the dropped batch's revision is skipped, never given to another batch. A batch is dropped only if it has more diffs than `--max-diffs` and QLever's marker is the state's position; otherwise it is sent again as it was.

`update` never logs the token: `ureq`, which logs the bytes of requests at trace level, is held to info whatever `RUST_LOG` says.

Start everything at boot: `systemctl enable --now sophox.service` (the import does it; `install.sh` has put the unit in `/etc/systemd/system/` with the right paths). Each boot then runs `docker compose --profile updater up -d --build`, which rebuilds only what changed. Upgrading is running the install command again (it updates the repo, units and host settings), then `docker compose --profile updater build --pull` and `systemctl restart sophox.service` (see the README).

## 6. Check it (and free the disk)

```bash
HOST=https://your.sophox.host      # import-planet.sh runs the first query with curl -k --resolve against Traefik on this machine
curl -s "$HOST/sparql" -H 'Accept: text/tab-separated-values' \
  --data-urlencode 'query=SELECT ?d { <https://www.openstreetmap.org> schema:dateModified ?d }'
```

The answer is the time of the data: the last minutely diff applied (to the state, by the catch-up, and then by the updater). (The proxy adds missing `PREFIX` lines, so `schema:` works without a declaration.)

More checks:

```bash
curl -s "$HOST/sparql" -H 'Accept: text/tab-separated-values' \
  --data-urlencode 'query=SELECT ?s WHERE { ?s osmt:amenity "cafe" } LIMIT 5'
curl -s -o /dev/null -w '%{http_code}\n' "$HOST/sparql" --data-urlencode 'update=CLEAR ALL'   # 403: the proxy is read-only
curl -sI "$HOST/" | head -1                                                                   # the GUI: 200
docker compose exec -T qlever curl -s 'http://localhost:7001/?cmd=stats'                       # triple counts
```

The `catch-up` step has deleted the PBF and its `.md5` already (a `PLANET_FILE` you supplied is never deleted), and the `cleanup` step deletes `$SOPHOX_DATA/cache` if there is one. To make the state again (`init-state`, say for one with tags after an older install) the planet is downloaded again.

## 7. Monthly reindex

Updates sit in a delta that QLever merges into every query; the delta grows by the minute. QLever's own `cmd=rebuild-index`, which folds it into the index in-process, crashes at planet scale (reported as ad-freiburg/qlever#4178), so the index is made again from the state, which has all the data, and QLever is switched to it.

The import enables the timer (`systemctl enable --now sophox-reindex.timer`; the first Sunday of the month, 03:00 UTC, which is Saturday 10 or 11 pm in US Eastern, with up to 15 minutes of random delay; if the server was off, at the next boot). `install.sh` enables it on a server whose import is complete, if the state has tags (`import/state-with-tags`), and removes the old `sophox-rebuild-index` timer and service. Check with `systemctl list-timers sophox-reindex.timer`; run it by hand with `systemctl start sophox-reindex` (blocks until done; follow with `journalctl -fu sophox-reindex`).

`scripts/reindex.sh` (root), as `sophox-reindex.service` runs it:

Do not run `systemctl restart sophox`, `docker compose up` of the updater, or reboot while it runs: an updater started during the build changes the state and the old index. The script checks before the switch (the updater must not be running or restarting, and the old index must be of the same position as when the updater stopped), and stops without switching if it was; the updater then goes on with the old index.

1. **Checks**, and refuses (nothing is touched) unless: the import is complete; the state has tags; the index is there and QLever is healthy and answers with a marker and a `dateModified`; free space in `SOPHOX_DATA` is at least 1.3 times the index plus 50 GB (the numbers are printed); no `index.old` or `index.failed` from a run that died during the switch (checked first). It deletes an `index.new` that an earlier failed run left.
2. **Stops the updater** (it finishes its batch, up to 5 minutes), and only then reads the position (marker and time) that the new index must have. QLever keeps answering, from the data of that moment. The state is not touched by anything but the export from here on.
3. **Builds `$SOPHOX_DATA/index.new`** with `scripts/build-index.sh --from-state`, as the `sophox` user, with the conversion flags of `docker/qlever.env`. The settings are for the build to fit beside the serving QLever (which has `-m 40G` and the page cache), so they are lower than the first import's, and they are estimates, not measurements: the first import measured a 75 GiB peak at `STXXL_MEMORY=12G`, 12 threads and 10 M triples per batch, of which 21 GiB is the vocabulary merge's long WKT words (step 4); at 6G, 8 threads and 5 M per batch the peak should be about 27-45 GiB, and the build slower. Set in `/etc/sophox/reindex.env` (read by the unit) or the environment: `REINDEX_STXXL_MEMORY=6G`, `REINDEX_THREADS=8`, `REINDEX_TRIPLES_PER_BATCH=5000000`, `REINDEX_EXPORT_WORKERS=8`, `REINDEX_MEMORY=60g` (a hard `docker --memory` limit of each build container with no swap: a build that goes over it is killed and the reindex fails, instead of the kernel squeezing QLever; the build's containers also have `--oom-score-adj 600`, so they go first anyway), `REINDEX_EXTRA_FLAGS` (more flags of `export`, if the updater service has them) `REINDEX_WAIT_MINUTES=45`, `REINDEX_UPDATER_WAIT_MINUTES=10` and `REINDEX_UPDATER_SETTLE_SECONDS=30` (step 5 below). Watch it with `tail -f $SOPHOX_DATA/index.new/sophox.index-log.txt`.
4. **Switches**, the only outage: `compose stop qlever`; `index` becomes `index.old` and `index.new` becomes `index` (the same file system: instant); `compose up -d qlever`; waits until it is healthy (loading a planet index takes minutes: an estimate, not measured), and checks through Traefik that it has the same marker and time of data as before. Only `qlever` and the updater are stopped and started (`--no-deps --no-recreate`): the proxy, Traefik and the GUI are not restarted, and answer errors meanwhile.
5. **Starts the updater**, which goes on with the next diff after the exported marker, and waits (up to `REINDEX_UPDATER_WAIT_MINUTES`, 10) until it has shown that it works on the new index: it runs without restarting for `REINDEX_UPDATER_SETTLE_SECONDS` (30) with no error in its log and has started its loop, or the data has moved on. Only then it deletes `index.old`. If the updater does not, the script stops it, **keeps `index.old`**, exits non-zero and says so; the next reindex refuses while `index.old` exists. Decide by hand: read `docker compose logs osm2rdf-update`. If the updater refuses the new index (the state and the index are out of step), put the old one back: `docker compose stop qlever`, `mv index index.failed`, `mv index.old index`, start qlever and the updater, delete `index.failed`. If the cause was something else (QLever down, a network error) and is fixed, start the updater and delete `index.old` once it has applied a batch.

A failure before the switch removes `index.new` and starts the updater; the old index never stopped serving. A failure during the switch (QLever does not get healthy on the new index, or has other data) stops QLever, puts the old index back (the new one is deleted), starts QLever and the updater at once (it retries until QLever answers), then waits for QLever to load. In both cases the exit status is non-zero and the journal says why (`journalctl -u sophox-reindex`). After the new index is checked and the updater started, nothing is rolled back automatically: the updater applies diffs to the state, which the old index could not follow. The log has the duration of each phase, the sizes and the lowest free disk space during the build. Nothing sends an alert on failure: check `systemctl status sophox-reindex` after the first Sunday of a month.

The switch is not safe against a power loss: a reboot between the two `mv` commands leaves `index.old` and no `index`; the next run refuses. The compose file's volume for QLever has `create_host_path: false`, so Docker does not make an empty `index` when QLever is started meanwhile (if one exists anyway, as an empty directory, `rmdir index` it first; it must be empty). Then `mv index.old index` (or `mv index.new index` if its build had finished, it has `sophox.index.pso` and no `sophox.BUILD-FAILED`; the state is then of the position the updater stopped at, which the new index has too), delete the other, and start the stack. A kill of the script by SIGKILL, the OOM killer or a reboot during the build leaves the updater stopped until the next boot (`sophox.service` starts it) or `docker compose --profile updater up -d osm2rdf-update`; the next run removes `index.new`.

`scripts/rebuild-index.sh` (the in-process rebuild through `cmd=rebuild-index`, with the token read by python inside the container, so it is in no command line the script starts; see "Access token" below) stays as a manual tool for a small index or a QLever that has fixed #4178; nothing runs it. It uses the same lock as the reindex, so they cannot run together. With the pinned QLever it writes the new index next to the old one, moves it into place and switches over in-process; the old one is deleted (`QLEVER_KEEP_PREVIOUS_INDEX=none`). It waits up to 15 minutes (`WAIT_SECONDS`) for QLever to answer, and fails, with a message and a non-zero exit status, when QLever cannot be reached, when the answers are not what it expects, or when disk is short; a leftover `rebuild.*.tmp` directory stops it too (delete it, or `--clean`).

## Access token

`QLEVER_ACCESS_TOKEN` in `docker/.env` (mode 600) gates updates and admin commands. `osm2rdf update` and the rebuild script read it from the environment. `qlever-server`, however, only accepts it as `-a TOKEN`, so it is in that process's command line: visible in `docker inspect qlever` and, via `/proc`, to every local user on the host. QLever itself is not published, and the public proxy refuses updates and admin commands, so the exposure is to people with a shell on the server. `scripts/install.sh` mounts `/proc` with `hidepid=2,gid=procview` (`/etc/fstab`: `proc /proc proc defaults,hidepid=2,gid=<GID of procview> 0 0`, applied with `mount -o remount,hidepid=2,gid=<GID> /proc`): other users' processes are hidden from everyone not in the group `procview`. Root sees everything; `systemd-logind` and `polkit` run with `SupplementaryGroups=procview` (drop-ins in `/etc/systemd/system/*.service.d/procview.conf`), which they need; and the user who ran the installer with `sudo` is added to `procview`, so after logging in again an administrator sees all processes. Add other administrators with `usermod -aG procview NAME`. Keep the `docker` group (root-equivalent anyway) to administrators; the `sophox` user is not in it.


## If something goes wrong

- `qlever` is unhealthy for a long time: `docker compose logs qlever`. Loading a planet index takes minutes (longer from a cold disk); the healthcheck `start_period` allows 30 minutes.
- The index build is killed: lower `STXXL_MEMORY` or `TRIPLES_PER_BATCH` (`dmesg | grep -i oom`). Killed right after `Merging partial vocabularies` in `sophox.index-log.txt`: that memory is not `STXXL_MEMORY`; lower `--max-geometry-bytes` (in the service too), see step 4.
- `sophox-reindex` fails: `journalctl -u sophox-reindex` says where; the old index is still the live one unless the log says the switch failed and the rollback did too (then `docker compose logs qlever`, and see step 7). A failed build's logs (`sophox.index-log.txt`, `sophox.parse-log.txt` with the export's, `sophox.BUILD-FAILED`) are kept in `$SOPHOX_DATA/reindex-logs/<time>/` (the last five runs) when `index.new` is deleted. A build killed for memory (`dmesg | grep -i oom`, or the container limit): lower `REINDEX_STXXL_MEMORY`, `REINDEX_THREADS` or `REINDEX_TRIPLES_PER_BATCH`, or raise `REINDEX_MEMORY`, in `/etc/sophox/reindex.env`. It refuses with "the state keeps no tags": the state is of an older install; make it again (step 3, without `--no-tags`) from a planet file, then `touch $SOPHOX_DATA/import/state-with-tags`.
- The rebuild script (manual) says `Leftover directory from an interrupted rebuild`: `scripts/rebuild-index.sh --clean`.


- `sophox-import` stops at a step: `journalctl -u sophox-import` names it; fix the cause and `systemctl start sophox-import`. To redo a finished step, delete `$SOPHOX_DATA/import/<step>.done`. Deleting `init-state.done` makes the state again: the planet file was deleted after the catch-up, so it is downloaded again (the `download` step redoes itself), and the `catch-up` and `index` steps run again. A killed index build leaves `sophox.BUILD-FAILED`; see "After a SIGKILL" in step 4.

## How this was verified

On this branch, in Docker with the pinned QLever image:

- `osm2rdf parse` of Liechtenstein and New York City, indexed with `scripts/build-index.sh` from files (the path `just e2e` uses): 747,727 and 18,489,348 triples. The streamed build gives the same counts on Massachusetts.

- The in-process rebuild (on a small index; it crashes on the planet): insert a triple with the token, run `scripts/rebuild-index.sh`, then restart the container. The triple is still there, the delta is 0 inserted and 0 deleted, and 40 updates sent while a rebuild ran were all kept.
- `scripts/e2e.sh` makes an index from a state with `build-index.sh --from-state` and compares its triples with those of the same file's index (all but the time of the data, and the marker). `scripts/ci-install-test.sh` (CI) runs `install.sh` on a fixture, then `sophox-reindex` twice: with a memory limit that makes the build fail (the old index and the updater are as before) and with small settings that succeed (the new index has the same marker and time, only QLever and the updater restarted, no `index.old`). The failure of the switch itself (the rollback) is not exercised, nor is anything at planet scale.
- `scripts/e2e.sh` makes the state of a small "old" file, indexes the file, applies an osmChange diff (tag changes, created and deleted objects of each kind, a tagged and an untagged node moved, a member way of a multipolygon moved) with `osm2rdf update --once`, and compares all triples of QLever with those of an index of the "new" file (`crates/osm2rdf/tests/fixtures/update`): they are the same.
- Not run: the planet itself, and `init-state` and `update` on anything but those fixtures. Also known: the pinned QLever does not keep a batch sent twice idempotent. After the same diff is applied a second time, triples that the first time deleted are back, though a lookup by subject does not find them. The updater sends a batch twice only if it crashes after QLever took the batch and before the state kept it; neither does the in-process rebuild remove them; an index made from the state (the reindex) has the state's data only.
