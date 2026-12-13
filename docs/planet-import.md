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

`scripts/import-planet.sh`, run by `sophox-import.service` (survives logout; starts again at boot until the import is complete; no automatic restart on failure), does steps 1 to 6 below. Each step writes `$SOPHOX_DATA/import/<step>.done` and is skipped when that exists; at the end it writes `$SOPHOX_DATA/import/complete`. Follow it with `journalctl -fu sophox-import`; after a failure fix the cause and `systemctl start sophox-import`. Steps, in order: `images`, `download`, `init-state`, `index`, `start`, `timer`, `cleanup`. Settings (the environment of `install.sh`, kept in `/etc/sophox/import.env`): `PLANET_URL`, `PLANET_FILE` (a local file instead of the download; never deleted), `STXXL_MEMORY` (default `12G`), `EXTRA_PARSE_FLAGS`, `QLEVER_WAIT_MINUTES` (45).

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
| `init-state` and its state | measured 34-35 min and 186 GB without tags; with tags (the default) estimated 330-370 GB, from Massachusetts (625 MB to 1.2 GB) | this server, below |
| Triples | measured 15.0 B without geometries, 17.5 B with (1.26 B geometries) | this server, below |
| Index | measured 503 GB with geometries (241 GB without); the index directory peaks at 1.07 TB during the build | this server, below; allow 1.5 TB |
| Index build time | measured 4 h 3 min with geometries (2 h 13 min without) | the planet of 2026-12-07 on this server, see below; Freiburg measured 20 h for 100 B triples on a 16-core machine |
| Index build RAM | measured peak 75 GiB (with geometries) | `STXXL_MEMORY=12G`, 12 threads; the peak is the vocabulary merge, see step 4 |
| Temporary disk during the index build | about as much as the index | |
| Weekly rebuild | about 20 min per 10 B triples, so about 1 h; needs free space for a second index | docs.qlever.dev/rebuild-index |

Disk, worst case: PBF 96 GB + node cache 55 GB + updater state with tags about 350 GB (estimate) + index 1.5 TB + temporary files of the index build 1.5 TB = about 3.5 TB, which is all of the 3.5 TB; the measured planet index (503 GB, 1.07 TB in the index directory at the peak) is far below this worst case. (I could not verify that `qlever-index` can put its temporary files on another volume; they are named after the index and written next to it, so plan for one volume.) After the import the PBF and the node cache are deleted (step 6). The weekly rebuild needs free space for a second index; `scripts/rebuild-index.sh` refuses to start with less than 1.25 times the index free.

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

This builds the local copy of the planet's topology that the minutely updater needs in `$SOPHOX_DATA/state`: every node's location (`nodes.cache`, about 5 bytes per node), and the nodes of ways and members of relations with the indexes to find the ways through a node and the relations of a member (`state.redb`). It keeps the tags and metadata of ways, relations and tagged nodes too, which `osm2rdf export` needs to make the index from the state alone and which `update` keeps current; `--no-tags` leaves them out, for a state about half the size (Massachusetts: 625 MB, against 1.2 GB with tags) that cannot be exported. The sizes and times measured below are those of a state without tags. The file must be sorted by type and ID, as the planet is. It replaces a state that is already in the directory.

The state also records where the file is in the replication stream, which the updater continues from: the sequence in the file's header, or if the header has none, the sequence found from the file's timestamp in the planet's minutely stream, `https://planet.openstreetmap.org/replication/minute`, which `init-state` then reads over HTTP. `--replication-url URL` names another stream (a Geofabrik extract's, say; an `http(s)://` URL, or for a test a `file://` URL or the path of a directory that exists; other schemes are refused) and `--sequence N` the sequence the file is up to, if the header's or the found one is not right. The state stores the stream named by an `http(s)://` URL, and `update` continues from it. A directory is not stored (it is for a test): the state then keeps the replication URL in the file's header, if it has one, so an extract imported from a directory still continues from its server; if it has none, `update` needs `--replication-url`. Diffs read are kept in `$SOPHOX_DATA/state/replication`, which osmflow-state prunes after each batch.

Make the state from the same file the index is made from, and keep the file until both are done.


## 4. Build the QLever index

`osm2rdf parse PBF -` writes one uncompressed Turtle stream to stdout, and `qlever-index` reads it as it is made. The conversion and QLever's input parsing (about 1.6 h on the planet) overlap, nothing is gzipped, and no Turtle is kept on disk. Run it after step 3 (one after the other: memory):

```bash
cd $REPO
NODE_CACHE_DIR=$SOPHOX_DATA/cache STXXL_MEMORY=12G \
scripts/build-index.sh --from-pbf $SOPHOX_DATA/planet/planet-latest.osm.pbf --add-rel-loc --max-geometry-bytes 16384 $SOPHOX_DATA/index
```

It writes `sophox.*` into `$SOPHOX_DATA/index`; watch it with `tail -f $SOPHOX_DATA/index/sophox.index-log.txt` (and `sophox.parse-log.txt`). It takes hours: run it in `tmux`, or as `sophox-import.service` does. When it prints `Index build completed from the stream`, check `ls -la $SOPHOX_DATA/index | head -40` and `grep -E 'ERROR|WARN' $SOPHOX_DATA/index/sophox.index-log.txt | head`.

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

Override the script's defaults with environment variables if needed: `STXXL_MEMORY`, `PARSER_BUFFER_SIZE`, `TRIPLES_PER_BATCH`, `NUM_THREADS`, `NOFILE`, `OSM2RDF_IMAGE`, `DOCKER_RUN_OPTS`.

- **Interface.** The output of `parse` is `-` (stdout), as in `osm2rdf parse planet.osm.pbf -`; `scripts/build-index.sh --from-pbf PBF [PARSE_FLAGS...] INDEX_DIR` runs it. `osm2rdf parse --help` lists the flags (leave out `--max-file-size`, `--writers` and `--gzip-level`, which only files use). `--node-store paged` or `dense` need `--node-cache` with `-` (there is no output directory for the file); the script sets it, in `NODE_CACHE_DIR` (default: a directory in `INDEX_DIR`), and deletes the file at the end. The image of `parse` is `OSM2RDF_IMAGE` (default `sophox/osm2rdf:local`, built in step 1) and QLever's the one in `docker/qlever.env`.
- **Use the same conversion flags in `osm2rdf update`.** The index is made with geometries of up to 16 KiB of WKT (`--max-geometry-bytes 16384`) and `--add-rel-loc` (a default), as given here, and `update` must be given the same. The `osm2rdf-update` service in `docker/compose.yml` passes `--max-geometry-bytes 16384`.
- **Why geometries over 16 KiB are left out.** With the pinned QLever, merging the partial vocabularies first loads the first and the last word of every 32 KiB block of every partial vocabulary into RAM, for all of them at once, whatever `STXXL_MEMORY` says. Long WKT literals are mostly those words: a literal over 32 KiB is a block of its own and is held twice. With all geometries, the planet's merge was killed at the 80 GB memory limit, three times. Measured on Massachusetts and scaled to the planet, these words take about 73 GB with all geometries, 15 GB with a limit of 16 KiB, which leaves out about 0.03% of the geometries (2,515 of 8.9 M in Massachusetts: big lakes, parks and boundaries) and 6% of the WKT bytes. With 32 KiB (about 24 GB) the merge got further but ran the 125 GB server out of memory next to the old Sophox stack. Open QLever PR ad-freiburg/qlever#4058 keeps only the last word of each block and cuts this memory by about 5 times; once a pinned image has it, the limit can go (rebuild the index without `--max-geometry-bytes` and drop it from the service).
- **Extra `docker run` options** for both containers (labels, limits): `DOCKER_RUN_OPTS="--label job=index --cpus 20 --memory 100g"`. The other settings (`STXXL_MEMORY`, ...) are as above.
- **How the two are joined.** A FIFO in a temporary directory that both containers mount, not `docker run -i` and a shell pipe: the data would then go through the docker clients, and in a test on Massachusetts (3.4 GB of Turtle), `parse` writing to its stdout through `docker run` into a file took about 3 minutes, against 18 s writing a file in a mounted directory. `parse` writes at about the speed of the reader, so the FIFO's 64 KB bounds its memory. There is one FIFO and so one input, so QLever opening its inputs in order cannot block; if one side fails before it opens the FIFO, or before its container exists, the script keeps removing the other's container until it is gone.
- **Memory and CPU.** `parse` writes to the stream with one thread: the 4 `--writers` are one thread that writes in order, with an 8 MB buffer and up to 8 queued batches of statements. It can keep several cores free for QLever's parser, which has the whole machine's CPUs while `parse` converts; the two compete for them, so on a busy machine `--workers` can be lowered. 
- **Failures.** The script waits for both and prints both exit statuses. If `parse` fails (a bad file, no disk for the node cache, the kernel kills it), QLever would see only the end of its input and finish an index of the partial data: the script removes QLever's container at once, deletes the `sophox.*` files from `INDEX_DIR` (keeping the logs `sophox.index-log.txt` and `sophox.parse-log.txt`), writes `INDEX_DIR/sophox.BUILD-FAILED` with the reason, and exits non-zero. If QLever fails, `parse` gets a write error (`EPIPE`) and fails; the script removes it and reports both. When one side fails the script removes the other's container on every second until it is gone, so a side that waits at the FIFO for a peer that never came (an image that does not exist, say) cannot hang the build. On Ctrl-C or `kill` (SIGTERM) it removes both containers, the FIFO and the node cache and marks the build failed. A run is good only if the script prints `Index build completed from the stream` and exits 0, which also removes the marker.
- **After a SIGKILL, the OOM killer or a reboot.** No trap runs. `INDEX_DIR/sophox.BUILD-FAILED` is written when the script starts (with the time and its pid: "build in progress or interrupted") and removed only after a verified success, and the old `sophox.*` files are deleted then, so an interrupted build never leaves what looks like an index. The containers may still run, and if `parse` was the one that died, QLever finishes an index of partial data that the marker marks as bad. Both containers have the label `sophox-index-dir=<INDEX_DIR>`; a new build into the directory refuses while any exist (another build may be running). List and remove them with `docker ps -a --filter label=sophox-index-dir=$SOPHOX_DATA/index` and `docker rm -f $(docker ps -aq --filter label=sophox-index-dir=$SOPHOX_DATA/index)`, delete `INDEX_DIR/osm2rdf-cache` (or your `NODE_CACHE_DIR`'s `osm2rdf-nodes.cache`, which the script otherwise deletes even in a directory you name, as `parse` never reuses a loaded store) and the FIFO directory `/tmp/tmp.*` that holds `ttl.fifo`, and run the script again.
- **The Turtle.** The stream has the `@prefix` block once at the start and `osmroot: schema:dateModified` (the latest modification time) once at the end, so `osm2rdf update` finds the same marker. Each statement still ends a line with ` .`, so QLever's parallel parser (`-p true`) works on it. Only the Turtle goes to stdout; the log and the final `Run statistics` go to stderr.
- **Trade-off.** No Turtle stays. To index again with other `qlever-index` settings or a new QLever, `parse` runs again (about 1-1.4 h). The weekly `rebuild-index` of the running index (step 7) does not need the Turtle.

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

The conversion flags of `update` (`--skip-geometry`, `--add-rel-loc`, and the others `parse` takes) must be the ones the index was made with. The service passes `--max-geometry-bytes 16384`, so it matches an index built as step 4 does: geometries of up to 16 KiB and `--add-rel-loc`.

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

The answer is the time of the data: the planet file's timestamp after the import, then the last applied minutely diff. (The proxy adds missing `PREFIX` lines, so `schema:` works without a declaration.)

More checks:

```bash
curl -s "$HOST/sparql" -H 'Accept: text/tab-separated-values' \
  --data-urlencode 'query=SELECT ?s WHERE { ?s osmt:amenity "cafe" } LIMIT 5'
curl -s -o /dev/null -w '%{http_code}\n' "$HOST/sparql" --data-urlencode 'update=CLEAR ALL'   # 403: the proxy is read-only
curl -sI "$HOST/" | head -1                                                                   # the GUI: 200
docker compose exec -T qlever curl -s 'http://localhost:7001/?cmd=stats'                       # triple counts
```

The `cleanup` step then frees the disk: it deletes the PBF, its `.md5` and `$SOPHOX_DATA/cache` (a `PLANET_FILE` you supplied is never deleted). Keep the PBF if you want to re-run `init-state` later.

## 7. Weekly index rebuild

Updates sit in a delta that QLever merges into every query; the delta grows by the minute. `rebuild-index` folds it into the main index.

The import enables the timer (`systemctl enable --now sophox-rebuild-index.timer`; Sundays 03:00 UTC). Check with `systemctl list-timers sophox-rebuild-index.timer`; run once by hand with `systemctl start sophox-rebuild-index.service` and follow with `journalctl -fu sophox-rebuild-index`.

`scripts/rebuild-index.sh` asks the server to rebuild through `cmd=rebuild-index` (the token is read by python inside the container, so it is in no command line the script starts; see "Access token" below). With the pinned QLever the server does all the work itself: it writes the new index next to the old one, moves it into place and switches over in-process. The old index is deleted afterwards (`QLEVER_KEEP_PREVIOUS_INDEX=none`; set it to `most-recent-only` in `docker/.env` to keep one for rollback if there is disk). Queries and updates keep working throughout; there is no restart. The script then checks a query works and the delta is empty (`--restart` restarts the container as well). Updates that arrive while the rebuild runs are not lost; they are in the next delta.

The script waits up to 15 minutes (`WAIT_SECONDS`) for QLever to answer, so a timer firing right after a boot does not give up while the index loads. It fails, with a message and a non-zero exit status, when QLever cannot be reached, when the answers are not what it expects, or when disk is short. A leftover `rebuild.*.tmp` directory from an interrupted rebuild stops it too; delete that directory or run it with `--clean`. Nothing sends an alert on failure: after a timer run check `systemctl status sophox-rebuild-index` and `journalctl -u sophox-rebuild-index`.

## Access token

`QLEVER_ACCESS_TOKEN` in `docker/.env` (mode 600) gates updates and admin commands. `osm2rdf update` and the rebuild script read it from the environment. `qlever-server`, however, only accepts it as `-a TOKEN`, so it is in that process's command line: visible in `docker inspect qlever` and, via `/proc`, to every local user on the host. QLever itself is not published, and the public proxy refuses updates and admin commands, so the exposure is to people with a shell on the server. `scripts/install.sh` mounts `/proc` with `hidepid=2,gid=procview` (`/etc/fstab`: `proc /proc proc defaults,hidepid=2,gid=<GID of procview> 0 0`, applied with `mount -o remount,hidepid=2,gid=<GID> /proc`): other users' processes are hidden from everyone not in the group `procview`. Root sees everything; `systemd-logind` and `polkit` run with `SupplementaryGroups=procview` (drop-ins in `/etc/systemd/system/*.service.d/procview.conf`), which they need; and the user who ran the installer with `sudo` is added to `procview`, so after logging in again an administrator sees all processes. Add other administrators with `usermod -aG procview NAME`. Keep the `docker` group (root-equivalent anyway) to administrators; the `sophox` user is not in it.


## If something goes wrong

- `qlever` is unhealthy for a long time: `docker compose logs qlever`. Loading a planet index takes minutes (longer from a cold disk); the healthcheck `start_period` allows 30 minutes.
- The index build is killed: lower `STXXL_MEMORY` or `TRIPLES_PER_BATCH` (`dmesg | grep -i oom`). Killed right after `Merging partial vocabularies` in `sophox.index-log.txt`: that memory is not `STXXL_MEMORY`; lower `--max-geometry-bytes` (in the service too), see step 4.
- The rebuild script says `Leftover directory from an interrupted rebuild`: `scripts/rebuild-index.sh --clean`.
- A rebuild fails or is interrupted: read `sophox.rebuild-index-log.txt` in the index directory and the qlever log. Leftover `rebuild.*.tmp` directories there can be deleted when no rebuild is running.


- `sophox-import` stops at a step: `journalctl -u sophox-import` names it; fix the cause and `systemctl start sophox-import`. To redo a finished step, delete `$SOPHOX_DATA/import/<step>.done`. A killed index build leaves `sophox.BUILD-FAILED`; see "After a SIGKILL" in step 4.

## How this was verified

On this branch, in Docker with the pinned QLever image:

- `osm2rdf parse` of Liechtenstein and New York City, indexed with `scripts/build-index.sh` from files (the path `just e2e` uses): 747,727 and 18,489,348 triples. The streamed build gives the same counts on Massachusetts.

- The rebuild: insert a triple with the token, run `scripts/rebuild-index.sh`, then restart the container. The triple is still there, the delta is 0 inserted and 0 deleted, and 40 updates sent while a rebuild ran were all kept.
- `scripts/e2e.sh` makes the state of a small "old" file, indexes the file, applies an osmChange diff (tag changes, created and deleted objects of each kind, a tagged and an untagged node moved, a member way of a multipolygon moved) with `osm2rdf update --once`, and compares all triples of QLever with those of an index of the "new" file (`crates/osm2rdf/tests/fixtures/update`): they are the same.
- Not run: the planet itself, and `init-state` and `update` on anything but those fixtures. Also known: the pinned QLever does not keep a batch sent twice idempotent. After the same diff is applied a second time, triples that the first time deleted are back, though a lookup by subject does not find them. The updater sends a batch twice only if it crashes after QLever took the batch and before the state kept it; the weekly `rebuild-index` does not remove such triples.
