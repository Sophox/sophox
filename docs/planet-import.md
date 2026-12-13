# Planet import: first start of the Sophox server

Run by hand, once, on the new server (24 CPUs, 125 GB RAM, 3.5 TB disk, Docker 29 with Compose v5). Afterwards the stack runs by itself: minutely updates and a weekly index rebuild.

Paths used below (change them if you like, but keep `SOPHOX_DATA` the same in `docker/.env`):

```bash
export SOPHOX_DATA=/srv/sophox                    # index/ and state/ are used by the stack; the rest is scratch space
export REPO=/opt/sophox                           # this repo
mkdir -p $SOPHOX_DATA/{planet,ttl,cache,index,state}
```

Before that, on a freshly installed server (Ubuntu or Debian), as the one non-root user that runs everything below and is in the `docker` group:

```bash
# Docker Engine with the Compose plugin, from Docker's apt repository: https://docs.docker.com/engine/install/
sudo apt-mark hold docker-ce docker-ce-cli containerd.io docker-compose-plugin   # upgrade Docker on purpose only
sudo mkdir -p $REPO $SOPHOX_DATA && sudo chown "$(id -u):$(id -g)" $REPO $SOPHOX_DATA
git clone https://github.com/Sophox/sophox.git $REPO
sudo ufw allow OpenSSH && sudo ufw allow 80,443/tcp && sudo ufw enable   # the stack publishes only Traefik's 80 and 443
```

Docker publishes ports past `ufw`, so the stack must publish nothing but Traefik, as `docker/compose.yml` does. Mount `/proc` with `hidepid=2` as [Access token](#access-token) says. Everything the server runs is built from this repo and its `wikidata-query-gui` submodule; nothing else needs to be copied to it except `docker/.env`, which is made in step 1 and holds the only secret, the QLever access token.

## 0. Estimates

| What | Size / time | Basis |
|---|---|---|
| Planet PBF | 96 GB, downloads in 20-60 min | planet-261130.osm.pbf |
| Node cache of `parse` (`--node-store paged`) | 55 GB, deleted after | `osm2rdf parse --help` |
| `parse` time | about 2-2.5 h | us-west (2.7 GB) converts in 124 s with geometries (56 s without); the planet is 35 times bigger |
| TTL | about 2 TB uncompressed, 170-210 GB as `.ttl.gz` | Geometries make it 2.1 times larger (us-west). Without them, New York City: 63 MB PBF gives 638 MB TTL, 54 MB gzipped, 18.5 M triples |
| Triples | about 30 billion | 0.29 M triples per MB of PBF (New York City), plus 2 per way and relation with a geometry |
| Index | allow 1.5 TB | 0.5 TB without geometries; New York City: 16 bytes per triple. Freiburg's planet index with geometries is 1.5-2.5 TB |
| Index build time | 6-20 h | Freiburg measured 20 h for 100 B triples on a 16-core machine. New York City: 24 s |
| Index build RAM | about 60 GB for sorting plus about 1.5 GB per thread | `STXXL_MEMORY=60G`, 10 M triples per batch, 24 threads |
| Temporary disk during the index build | about as much as the index | |
| Weekly rebuild | about 20 min per 10 B triples, so about 1 h; needs free space for a second index | docs.qlever.dev/rebuild-index |

Disk, worst case: PBF 96 GB + node cache 55 GB + TTL about 200 GB + updater state about 100 GB + index 1.5 TB + temporary files of the index build 1.5 TB = about 3.4 of the 3.5 TB. That is too tight, so free space before the index build: delete the node cache right after `parse` (step 3), and the PBF once `init-state` has read it (step 4). That leaves about 3.2 TB at the peak. (I could not verify that `qlever-index` can put its temporary files on another volume; they are named after the index and written next to it, so plan for one volume.) After the import, delete the TTL as well (step 7). The weekly rebuild needs free space for a second index; `scripts/rebuild-index.sh` refuses to start with less than 1.25 times the index free.

Measured on this server on 2026-12-11, planet of 2026-12-07, without geometries (`--skip-geometry --add-rel-loc`): `parse` 45 min with 12 workers, 15.0 B triples in 98 files of 44 GB; `init-state` 35 min (20 min with the faster import of nyurik/osmflow#86, once released), a 186 GB state; index build 2 h 13 min with a peak of 54 GiB of memory, index 241 GB.

Measured on the same server on 2026-12-12, same planet, with geometries as in step 5b (`--add-rel-loc --max-geometry-bytes 16384`, `STXXL_MEMORY=12G`, 12 threads, Blazegraph stopped, the old stack's PostgreSQL still running): 4 h 3 min in all, of which `parse` into QLever 1 h 49 min and the vocabulary merge 35 min; 17.5 B triples, 1.26 B geometries, of which 1.30 M (0.10%) over 16 KiB were left out (the largest is 45.6 MB, relation 6535292); a peak of 75 GiB of memory, at the start of the merge, and 1.07 TB of disk in the index directory (with the 55 GB node cache); index 503 GB, of which the vocabulary is 251 GB (131 GB of WKT, 70 GB of QLever's precomputed geometry information) and the six permutations 275 GB.

`zcat` decompresses each file on one core, serially, in front of QLever's parallel parser. Expect up to about 1 h extra for the index build compared to the estimate. The streaming mode of step 5b avoids that and the gzip work of `parse`.

## 1. Build the tools

```bash
cd $REPO
git submodule update --init wikidata-query-gui    # the GUI, which the gui image is built from
docker build -f docker/rust.Dockerfile --target osm2rdf -t sophox/osm2rdf:local .
docker pull "$(sed -n 's/^QLEVER_IMAGE=//p' docker/qlever.env)"
```

The first build compiles the importer (a few minutes). `docker compose up --build` later reuses the same layers.

Build the GUI image now too, to find build problems (a stale `package-lock.json`, say) before the long import, not after it:

```bash
cp docker/.env.example docker/.env && chmod 600 docker/.env     # filled in for real in step 6
export COMPOSE_FILE=docker/compose.yml COMPOSE_ENV_FILES=docker/qlever.env,docker/.env
docker compose build gui sparql-proxy
```

`gui` runs `npm ci` and the Grunt build; it needs the GUI's `package-lock.json` to match `package.json`. (The compose file needs `QLEVER_ACCESS_TOKEN` to be set to anything to be read at all; the example file leaves it empty, so for this one command run `QLEVER_ACCESS_TOKEN=x docker compose build gui sparql-proxy`.)

## 2. Download the planet and check it

```bash
cd $SOPHOX_DATA/planet
wget -c https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf
wget -O planet-latest.osm.pbf.md5 https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf.md5
md5sum -c planet-latest.osm.pbf.md5        # must print: planet-latest.osm.pbf: OK
```

The `.md5` file names `planet-latest.osm.pbf`, so keep that file name.

## 3. Convert to Turtle: `osm2rdf parse`

```bash
docker run --rm -u "$(id -u):$(id -g)" \
  -v $SOPHOX_DATA/planet:/planet:ro -v $SOPHOX_DATA/ttl:/ttl -v $SOPHOX_DATA/cache:/cache \
  sophox/osm2rdf:local parse \
    --max-file-size 5000 \
    --node-cache /cache/osm2rdf-nodes.cache \
    /planet/planet-latest.osm.pbf /ttl 2>&1 | tee $SOPHOX_DATA/ttl/parse.log
ls $SOPHOX_DATA/ttl | head; ls $SOPHOX_DATA/ttl/*.ttl.gz | wc -l
```

- Output: `osm-000001.ttl.gz`, `osm-000002.ttl.gz`, and so on. **Every file starts with its own `@prefix` block.** That is why step 5 feeds the files to QLever one by one.
- `--max-file-size 5000` makes files of about 5 GB uncompressed, so about 200 files. Do not use the default of 100 (MB) for the planet: step 5 puts one input on the command line per file and stops at about 1500 files.
- Geometries are on by default (`--skip-geometry` turns them off). They keep the node lists of the ways that relations use in RAM, about 8 GB for the planet, and make `parse` about twice as slow. For the planet, step 5b leaves out geometries over 16 KiB of WKT (`--max-geometry-bytes 16384`), as it says there; use the same limit here.
- `--node-store paged` (the default) keeps node locations in a 55 GB file, which fits next to the page cache. `dense` needs 107 GB of cache in RAM; `memory` is only for small extracts.
- `--workers` defaults to the CPU count minus two; `--writers` (4) compress the output. If `parse` is slower than about 1 h and the CPUs aren't busy, try `--writers 8`.

## 4. Build the updater state: `osm2rdf init-state`

```bash
docker run --rm -u "$(id -u):$(id -g)" \
  -v $SOPHOX_DATA/planet:/planet:ro -v $SOPHOX_DATA/state:/state \
  sophox/osm2rdf:local init-state --state-dir /state /planet/planet-latest.osm.pbf
```

This builds the local copy of the planet's topology that the minutely updater needs in `$SOPHOX_DATA/state`: every node's location (`nodes.cache`, about 5 bytes per node), and the nodes of ways and members of relations with the indexes to find the ways through a node and the relations of a member (`state.redb`). It keeps no tags, which QLever has. The file must be sorted by type and ID, as the planet is. It replaces a state that is already in the directory.

The state also records where the file is in the replication stream, which the updater continues from: the sequence in the file's header, or if the header has none, the sequence found from the file's timestamp in the planet's minutely stream, `https://planet.openstreetmap.org/replication/minute`, which `init-state` then reads over HTTP. `--replication-url URL` names another stream (a Geofabrik extract's, say; an `http(s)://` URL, or for a test a `file://` URL or the path of a directory that exists; other schemes are refused) and `--sequence N` the sequence the file is up to, if the header's or the found one is not right. The state stores the stream named by an `http(s)://` URL, and `update` continues from it. A directory is not stored (it is for a test): the state then keeps the replication URL in the file's header, if it has one, so an extract imported from a directory still continues from its server; if it has none, `update` needs `--replication-url`. Diffs read are kept in `$SOPHOX_DATA/state/replication`, which osmflow-state prunes after each batch.

Make the state from the same file the index is made from, and keep the file until both are done.

## 5. Build the QLever index

```bash
cd $REPO
scripts/build-index.sh $SOPHOX_DATA/ttl $SOPHOX_DATA/index
```

Before you start, free disk: `rm -r $SOPHOX_DATA/cache` (step 3 is done with it) and, if step 4 is done, the PBF (`rm $SOPHOX_DATA/planet/planet-latest.osm.pbf`; download it again if you need `init-state` later).

It writes `sophox.*` into `$SOPHOX_DATA/index` and its log to `sophox.index-log.txt` there. Watch it with `tail -f $SOPHOX_DATA/index/sophox.index-log.txt`. Run it in `tmux` or `screen`: it takes hours.

What the script runs, in the QLever image pinned in `docker/qlever.env`, as your user, with `--ulimit nofile=1048576`:

```bash
qlever-index -i sophox -s sophox.settings.json --vocabulary-type on-disk-compressed-geo-split \
  --encode-as-id 'https://www.openstreetmap.org/node/ https://www.openstreetmap.org/way/ https://www.openstreetmap.org/relation/ https://www.openstreetmap.org/geom/way/ https://www.openstreetmap.org/geom/relation/' \
  --parser-buffer-size 100M --stxxl-memory 60G \
  -f <(zcat '/ttl/osm-000001.ttl.gz') -F ttl -p true \
  -f <(zcat '/ttl/osm-000002.ttl.gz') -F ttl -p true \
  ...                                                  # one pair for each file
# sophox.settings.json: { "num-triples-per-batch": 10000000 }
```

The settings and why:

| Setting | Value | Why |
|---|---|---|
| `-f <(zcat FILE) -F ttl -p true`, once per file | | The parallel Turtle parser needs all `@prefix` lines in one block at the start of its input. A single `zcat *.ttl.gz \| qlever-index -f - -p true` would meet a prefix block at every file boundary. With one input per file, each input starts with its prefix block. `<(...)` is a bash process substitution (the image's bash runs the command). QLever reads the inputs one after the other. |
| `--vocabulary-type on-disk-compressed-geo-split` | | Strings on disk, compressed; geometry literals in their own vocabulary for spatial joins. Needs far less RAM than the in-memory types. |
| `--encode-as-id` | the node, way, relation, geom/way and geom/relation prefixes | An IRI of such a prefix followed by digits is stored in the 64-bit ID itself, not in the vocabulary. Billions of IDs then cost no vocabulary space, and the IDs sort numerically. (Same as Freiburg's Qleverfile for the OSM planet.) `https://www.openstreetmap.org/geom/way/ID` and `.../geom/relation/ID` are the importer's geometry IRIs. |
| `--parser-buffer-size 100M` | default 10 MB | The buffer must hold a single triple, and a huge multipolygon is one `geo:wktLiteral`. The largest literal is in `parse`'s final statistics (`largest_geometry_bytes`; 3.8 MB on us-west, so expect tens of MB for the planet). If the build stops with an error about a triple that is too large, raise it (and rerun; it's cheap on RAM). |
| `--stxxl-memory 60G` | | RAM for the external sorts. Freiburg uses 60G on 128 GB. Lower it if the build is killed for lack of memory. |
| `num-triples-per-batch: 10000000` | default 100000 | Bigger batches parse faster. Each thread holds one batch, so memory grows with threads times batch size. Lower to 5000000 if memory is short, or set `NUM_THREADS=16`. |
| `--ulimit nofile` | 1048576 | The external sorts open many files. |

Override the script's defaults with environment variables if needed: `STXXL_MEMORY`, `PARSER_BUFFER_SIZE`, `TRIPLES_PER_BATCH`, `NUM_THREADS`, `NOFILE`.

When it ends with `Index build completed`, check:

```bash
ls -la $SOPHOX_DATA/index | head -40       # sophox.index.pso etc., sophox.vocabulary.*
grep -E 'ERROR|WARN' $SOPHOX_DATA/index/sophox.index-log.txt | head
```

### 5b. Faster: stream `parse` into the index, with no Turtle files

Steps 3 and 5 can run as one: `osm2rdf parse PBF -` writes one uncompressed Turtle stream to stdout, and `qlever-index` reads it as it is made. The conversion and QLever's input parsing (about 1.6 h on the planet) overlap, nothing is gzipped or gunzipped, and no Turtle is kept on disk (no 2 TB, or 170-210 GB gzipped). Expected saving: about 1-1.5 h of a full rebuild. Do steps 1, 2 and 4 as above, then, instead of steps 3 and 5:

```bash
cd $REPO
# the parse flags are those of step 3 (leave out --max-file-size, --writers and --gzip-level, which only files use)
NODE_CACHE_DIR=$SOPHOX_DATA/cache STXXL_MEMORY=12G \
scripts/build-index.sh --from-pbf $SOPHOX_DATA/planet/planet-latest.osm.pbf --add-rel-loc --max-geometry-bytes 16384 $SOPHOX_DATA/index
```

- **Interface.** The output of `parse` is `-` (stdout), as in `osm2rdf parse planet.osm.pbf -`; `scripts/build-index.sh --from-pbf PBF [PARSE_FLAGS...] INDEX_DIR` runs it. `--node-store paged` or `dense` need `--node-cache` with `-` (there is no output directory for the file); the script sets it, in `NODE_CACHE_DIR` (default: a directory in `INDEX_DIR`), and deletes the file at the end. The image of `parse` is `OSM2RDF_IMAGE` (default `sophox/osm2rdf:local`, built in step 1), QLever's the one in `docker/qlever.env`, and the `qlever-index` flags are those of step 5.
- **Use the same conversion flags in `osm2rdf update`.** The index is made with geometries of up to 16 KiB of WKT (`--max-geometry-bytes 16384`) and `--add-rel-loc` (a default), as given here, and `update` must be given the same, as with files. The `osm2rdf-update` service in `docker/compose.yml` passes `--max-geometry-bytes 16384`.
- **Why geometries over 16 KiB are left out.** With the pinned QLever, merging the partial vocabularies first loads the first and the last word of every 32 KiB block of every partial vocabulary into RAM, for all of them at once, whatever `STXXL_MEMORY` says. Long WKT literals are mostly those words: a literal over 32 KiB is a block of its own and is held twice. With all geometries, the planet's merge was killed at the 80 GB memory limit, three times. Measured on Massachusetts and scaled to the planet, these words take about 73 GB with all geometries, 15 GB with a limit of 16 KiB, which leaves out about 0.03% of the geometries (2,515 of 8.9 M in Massachusetts: big lakes, parks and boundaries) and 6% of the WKT bytes. With 32 KiB (about 24 GB) the merge got further but ran the 125 GB server out of memory next to the old Sophox stack. Open QLever PR ad-freiburg/qlever#4058 keeps only the last word of each block and cuts this memory by about 5 times; once a pinned image has it, the limit can go (rebuild the index without `--max-geometry-bytes` and drop it from the service).
- **Extra `docker run` options** for both containers (labels, limits): `DOCKER_RUN_OPTS="--label job=index --cpus 20 --memory 100g"`. The other settings of step 5 (`STXXL_MEMORY`, ...) are the same.
- **How the two are joined.** A FIFO in a temporary directory that both containers mount, not `docker run -i` and a shell pipe: the data would then go through the docker clients, and in a test on Massachusetts (3.4 GB of Turtle), `parse` writing to its stdout through `docker run` into a file took about 3 minutes, against 18 s writing a file in a mounted directory. `parse` writes at about the speed of the reader, so the FIFO's 64 KB bounds its memory. There is one FIFO and so one input, so QLever opening its inputs in order cannot block; if one side fails before it opens the FIFO, or before its container exists, the script keeps removing the other's container until it is gone.
- **Memory and CPU.** `parse` is as for files, without the gzip threads: the 4 `--writers` are one thread that writes in order, with an 8 MB buffer and up to 8 queued batches of statements. It can keep several cores free for QLever's parser, which has the whole machine's CPUs while `parse` converts; the two compete for them, so on a busy machine `--workers` can be lowered. QLever's memory is as in step 5.
- **Failures.** The script waits for both and prints both exit statuses. If `parse` fails (a bad file, no disk for the node cache, the kernel kills it), QLever would see only the end of its input and finish an index of the partial data: the script removes QLever's container at once, deletes the `sophox.*` files from `INDEX_DIR` (keeping the logs `sophox.index-log.txt` and `sophox.parse-log.txt`), writes `INDEX_DIR/sophox.BUILD-FAILED` with the reason, and exits non-zero. If QLever fails, `parse` gets a write error (`EPIPE`) and fails; the script removes it and reports both. When one side fails the script removes the other's container on every second until it is gone, so a side that waits at the FIFO for a peer that never came (an image that does not exist, say) cannot hang the build. On Ctrl-C or `kill` (SIGTERM) it removes both containers, the FIFO and the node cache and marks the build failed. A run is good only if the script prints `Index build completed from the stream` and exits 0, which also removes the marker.
- **After a SIGKILL, the OOM killer or a reboot.** No trap runs. `INDEX_DIR/sophox.BUILD-FAILED` is written when the script starts (with the time and its pid: "build in progress or interrupted") and removed only after a verified success, and the old `sophox.*` files are deleted then, so an interrupted build never leaves what looks like an index. The containers may still run, and if `parse` was the one that died, QLever finishes an index of partial data that the marker marks as bad. Both containers have the label `sophox-index-dir=<INDEX_DIR>`; a new build into the directory refuses while any exist (another build may be running). List and remove them with `docker ps -a --filter label=sophox-index-dir=$SOPHOX_DATA/index` and `docker rm -f $(docker ps -aq --filter label=sophox-index-dir=$SOPHOX_DATA/index)`, delete `INDEX_DIR/osm2rdf-cache` (or your `NODE_CACHE_DIR`'s `osm2rdf-nodes.cache`, which the script otherwise deletes even in a directory you name, as `parse` never reuses a loaded store) and the FIFO directory `/tmp/tmp.*` that holds `ttl.fifo`, and run the script again.
- **The Turtle.** The stream is the statements of the files, in a different order, with the `@prefix` block once at the start and `osmroot: schema:dateModified` (the latest modification time) once at the end, so `osm2rdf update` finds the same marker. Each statement still ends a line with ` .`, so QLever's parallel parser (`-p true`) works on it. Only the Turtle goes to stdout; the log and the final `Run statistics` go to stderr.
- **Trade-off.** No Turtle stays. To index again with other `qlever-index` settings or a new QLever, `parse` runs again (about 1-1.4 h); with files it is only step 5. A weekly `rebuild-index` of the running index (step 8) does not need the Turtle in either case.

Measured on Massachusetts (311 MB PBF, 16 CPUs, 62 GB; `STXXL_MEMORY=8G`; 48.4 M triples without geometries, 56.8 M with, the same in both modes):

| | files: parse + index | stream | QLever's input phase, files / stream |
|---|---|---|---|
| `--skip-geometry --add-rel-loc` | 11.4 s + 51.6 s = 62.9 s | 60.2 s | 25.5 s (2 files) / 30.4 s |
| with geometries | 18.6 s + 85.7 s = 104.4 s | 87.3 s | 37.1 s (4 files) / 39.3 s |

The stream's input phase includes the wait for `parse` (about 11-18 s of conversion, which in file mode is before the index build), so the stream wins the most where the conversion is slow next to the index build. At this size the gain is 3-17 s; the planet's 1-1.5 h is an estimate from the 1.6 h input phase, not a measurement.

**Does QLever parse one stream as fast as several files?** Yes. From the page cache, with the same flags, on the same 56.8 M triples: one 3.4 GB `-f single.ttl -F ttl -p true` parsed at 1.4 M triples/s (input phase 41.8 s), against 1.0 M/s (55.9 s) for five uncompressed files of 0.9 GB. Several files are not parsed in parallel with each other (QLever reads its inputs one after the other), and each file's end leaves its parser threads idle for a while. So no multiple FIFOs fed round-robin: they would gain nothing and would risk a deadlock, as a FIFO that waits to be opened blocks its writer.

## 6. Start the stack

```bash
cd $REPO
chmod 600 docker/.env                       # created in step 1; it holds the access token
sed -i "s/^QLEVER_ACCESS_TOKEN=.*/QLEVER_ACCESS_TOKEN=$(openssl rand -hex 32)/" docker/.env
$EDITOR docker/.env                         # SOPHOX_HOST, ACME_EMAIL, SOPHOX_DATA; SOPHOX_UID/GID: id -u, id -g
export COMPOSE_FILE=docker/compose.yml COMPOSE_ENV_FILES=docker/qlever.env,docker/.env

docker compose config --quiet && echo config ok
docker compose up -d --build               # without the updater
docker compose ps                          # qlever is "healthy" once the index is loaded; allow a few minutes for the planet
docker compose logs -f qlever
```

DNS for `SOPHOX_HOST` must point to the server, and ports 80 and 443 must be reachable, for Let's Encrypt. To rehearse without touching the production certificate limits, set `ACME_CA_SERVER` to the staging URL in `docker/.env` (see the comments there).

Start the updater too, once step 4 is done:

```bash
docker compose --profile updater up -d --build
docker compose logs -f osm2rdf-update
```

The service runs `osm2rdf update --state-dir /data/state --sparql-url http://qlever:7001/ --access-token-env QLEVER_ACCESS_TOKEN`. It applies the diffs after the state's sequence, up to 60 at a time (`--max-diffs`), and then waits for newer ones (`--wait`, 60 seconds; `--once` stops instead). Each batch goes to QLever as one SPARQL UPDATE request (with `?timeout=3600s`) with the token as a bearer token; the state keeps its place only after QLever has taken the whole request. The request ends with a marker, `osmroot: osmm:applied "<state id>:<revision>:<sequence>"`, which `update` reads back (with a query, without the token) before each run: a batch QLever has is not sent again, and osmflow-state refuses an index that another state, or the same state at another sequence, brought up to date. A marker without the sequence, from an older version, is refused: import again. A stop (SIGTERM) lets the batch in progress finish, and the service waits up to 5 minutes for it (`stop_grace_period`); a batch still running then is killed, which the `in-flight` file makes safe (see below). With no marker yet, `update` checks that the index is of the state's file: the index's `schema:dateModified` must be within a day of the time of the state's position, or it refuses to start (import the index and the state again from one file; a re-downloaded planet is not the one the index was made from).

The conversion flags of `update` (`--skip-geometry`, `--add-rel-loc`, and the others `parse` takes) must be the ones the index was made with. The service passes `--max-geometry-bytes 16384`, so it matches an index built as step 5b does: geometries of up to 16 KiB and `--add-rel-loc`.

`dateModified` after an update is the replication time of the last diff of the batch, not the time of the newest object, which is what the import's is.

One hole is left: a request that fails midway, without QLever crashing, can leave part of itself in QLever's memory, which a later update publishes. The pinned QLever keeps inserts of triples that are already there and deletes of triples that are gone, so sending that request again can bring back triples it deleted, or duplicate those it inserted. So the updater never sends a batch again onto what QLever may already have of it:

- When a request fails in a way that may have applied part of it (a timeout, a transport error after sending, or any answer but 401 and 403: QLever runs the operations of an update one after another without undoing the earlier ones when a later one fails, and answers 400 for a parse error found while one runs, 429 for a timeout and 500 for other errors), `update` first asks QLever for the marker: if it is the batch's, the answer was only lost and the update goes on. If not, `update` writes `halted` in the state directory with the batch, its diffs and the error, and exits with an error. Only a request QLever refused for its token (401, 403, checked before anything runs) or that found no connection changed nothing and halts nothing.
- Before sending a request the updater writes `in-flight` in the state directory, naming the batch as the marker does, and removes it once the request is settled. If the updater is killed in between (SIGKILL after the grace period, an OOM kill, a crash of the host), the restarted updater finds the file and asks QLever for the marker before anything is sent: if it is that batch, QLever committed it, and the update goes on; if not, QLever may have part of it, or all, or none, and `update` writes `halted` and exits, as above, without sending anything.

An updater that finds `halted` refuses to start (Compose restarting it does not resend the batch). Check QLever's data, or rebuild the index, and then delete the file. If QLever has none of the batch and the request failed for its size (a timeout, say), start the updater with a lower `--max-diffs`: the state drops the batch and sends its diffs again in smaller ones, and the dropped batch's revision is skipped, never given to another batch. A batch is dropped only if it has more diffs than `--max-diffs` and QLever's marker is the state's position; otherwise it is sent again as it was.

`update` never logs the token: `ureq`, which logs the bytes of requests at trace level, is held to info whatever `RUST_LOG` says.

Start everything at boot: copy `docker/systemd/sophox.service` to `/etc/systemd/system/`, fix `WorkingDirectory`, add `--profile updater` as that file says, then `systemctl enable --now sophox.service`. Each boot then runs `docker compose up -d --build`, which rebuilds only what changed.

## 7. Check it

```bash
HOST=https://your.sophox.host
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

Free the disk once all of this works:

```bash
rm -r $SOPHOX_DATA/ttl $SOPHOX_DATA/cache $SOPHOX_DATA/planet/planet-latest.osm.pbf
```

(Keep the PBF if you want to re-run `init-state` later.)

## 8. Weekly index rebuild

Updates sit in a delta that QLever merges into every query; the delta grows by the minute. `rebuild-index` folds it into the main index.

```bash
sudo cp docker/systemd/sophox-rebuild-index.{service,timer} /etc/systemd/system/
sudoedit /etc/systemd/system/sophox-rebuild-index.service     # WorkingDirectory and ExecStart: the repo path
sudo systemctl daemon-reload
sudo systemctl enable --now sophox-rebuild-index.timer
systemctl list-timers sophox-rebuild-index.timer
sudo systemctl start sophox-rebuild-index.service             # run once by hand; follow with journalctl -fu sophox-rebuild-index
```

`scripts/rebuild-index.sh` asks the server to rebuild through `cmd=rebuild-index` (the token is read by python inside the container, so it is in no command line the script starts; see "Access token" below). With the pinned QLever the server does all the work itself: it writes the new index next to the old one, moves it into place and switches over in-process. The old index is deleted afterwards (`QLEVER_KEEP_PREVIOUS_INDEX=none`; set it to `most-recent-only` in `docker/.env` to keep one for rollback if there is disk). Queries and updates keep working throughout; there is no restart. The script then checks a query works and the delta is empty (`--restart` restarts the container as well). Updates that arrive while the rebuild runs are not lost; they are in the next delta.

The script waits up to 15 minutes (`WAIT_SECONDS`) for QLever to answer, so a timer firing right after a boot does not give up while the index loads. It fails, with a message and a non-zero exit status, when QLever cannot be reached, when the answers are not what it expects, or when disk is short. A leftover `rebuild.*.tmp` directory from an interrupted rebuild stops it too; delete that directory or run it with `--clean`. Nothing sends an alert on failure: after a timer run check `systemctl status sophox-rebuild-index` and `journalctl -u sophox-rebuild-index`.

## Access token

`QLEVER_ACCESS_TOKEN` in `docker/.env` (mode 600) gates updates and admin commands. `osm2rdf update` and the rebuild script read it from the environment. `qlever-server`, however, only accepts it as `-a TOKEN`, so it is in that process's command line: visible in `docker inspect qlever` and, via `/proc`, to every local user on the host. QLever itself is not published, and the public proxy refuses updates and admin commands, so the exposure is to people with a shell on the server. Mount `/proc` with `hidepid=2` (`/etc/fstab`: `proc /proc proc defaults,hidepid=2 0 0`, then `mount -o remount /proc`) and keep the `docker` group to administrators.

## If something goes wrong

- `qlever` is unhealthy for a long time: `docker compose logs qlever`. Loading a planet index takes minutes (longer from a cold disk); the healthcheck `start_period` allows 30 minutes.
- The index build is killed: lower `STXXL_MEMORY` or `TRIPLES_PER_BATCH` (`dmesg | grep -i oom`). Killed right after `Merging partial vocabularies` in `sophox.index-log.txt`: that memory is not `STXXL_MEMORY`; lower `--max-geometry-bytes` (in the service too), see step 5b.
- `ERROR opening file "/dev/fd/N"`: the inputs must be written inline in the command (that is what the script does). A `<(...)` stored in a bash array is closed before use.
- Too many files: `Too many files; rerun osm2rdf parse with a bigger --max-file-size`.
- The rebuild script says `Leftover directory from an interrupted rebuild`: `scripts/rebuild-index.sh --clean`.
- A rebuild fails or is interrupted: read `sophox.rebuild-index-log.txt` in the index directory and the qlever log. Leftover `rebuild.*.tmp` directories there can be deleted when no rebuild is running.

## How this was verified

On this branch, in Docker with the pinned QLever image:

- `osm2rdf parse --max-file-size 1` of Liechtenstein gives 22 files, each with its own prefix block; `scripts/build-index.sh` reads all 22 as separate parallel inputs ("Processing triples from 22 input streams") and builds an index of 747,727 triples. New York City, 29 files: 18,489,348 triples. `just e2e` and `scripts/e2e.sh <file>` use the same script.
- For comparison, `zcat ttl/*.ttl.gz | qlever-index -f - -p true` also gave identical triple counts on both. That works only because every file repeats the same prefixes; it is outside what the QLever documentation promises, so it is not used.
- The rebuild: insert a triple with the token, run `scripts/rebuild-index.sh`, then restart the container. The triple is still there, the delta is 0 inserted and 0 deleted, and 40 updates sent while a rebuild ran were all kept.
- `scripts/e2e.sh` makes the state of a small "old" file, indexes the file, applies an osmChange diff (tag changes, created and deleted objects of each kind, a tagged and an untagged node moved, a member way of a multipolygon moved) with `osm2rdf update --once`, and compares all triples of QLever with those of an index of the "new" file (`crates/osm2rdf/tests/fixtures/update`): they are the same.
- Not run: the planet itself, and `init-state` and `update` on anything but those fixtures. Also known: the pinned QLever does not keep a batch sent twice idempotent. After the same diff is applied a second time, triples that the first time deleted are back, though a lookup by subject does not find them. The updater sends a batch twice only if it crashes after QLever took the batch and before the state kept it; the weekly `rebuild-index` does not remove such triples.
