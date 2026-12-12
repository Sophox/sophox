# Sophox on QLever: plan

Status: 2026-12-11. Work happens on branch `qlever` of this repo, which merges into `main` at the switch through the draft PR [#42](https://github.com/Sophox/sophox/pull/42). Every change goes into `qlever` as its own PR, after `just test` passes locally and in CI.

At the switch, the server is reinstalled from scratch with the latest Linux and rebuilt from this repo on GitHub alone, as `docs/planet-import.md` says: a fresh planet import, then the updater and the weekly rebuild. Blazegraph, its journal and the rest of the old stack go with the reinstall; nothing is migrated.

## Decisions

- **Engine: [QLever](https://github.com/ad-freiburg/qlever)**, the engine Wikidata is moving to.
  - `query-next.wikidata.org` has run on QLever since 2026-11-23.
  - Blazegraph at `query.wikidata.org` is to be shut down by 2027-06-30.
  - Oxigraph was considered and rejected; see [Alternatives considered](#alternatives-considered).
- **All Sophox code is Rust, in this repo, as one Cargo workspace:**
  - `crates/osm2rdf`: planet import and minutely updates. It was imported from [nyurik/osm2rdf](https://github.com/nyurik/osm2rdf) with its history.
  - `crates/sparql-proxy`: a small async proxy in front of QLever. It adds missing `PREFIX` lines (the prefix list is hard-coded) and blocks updates and admin commands.
- **No release process.** The server builds everything from source when it starts (see [Builds](#builds)). `Cargo.lock`, `rust-toolchain.toml`, `package-lock.json` and pinned image digests make every build repeatable.
- **Federate, don't copy.** Wikidata is reached with `SERVICE <https://query.wikidata.org/sparql>`. Wikipedia pageview stats are dropped.
- **Dropped:**
  - `vote-server`, votes, and the `osmm:task` triples, along with the vote UI in the Map Editor.
  - Pageviews and the Python importers and updaters.
  - The `wikidata-query-rdf` fork, Blazegraph and Java.
- **The Map Editor is the most important feature.** Each step is judged first by whether the Map Editor still works.
- **Keep the Sophox schema** (`osmnode:`/`osmway:`/`osmrel:`/`osmt:`/`osmm:`), and add full geometries in the shape Freiburg's osm2rdf uses (next section). Queries will still have to change for QLever's stricter SPARQL.

## Schema: adding full geometries the way the QLever team does

Freiburg's [osm2rdf](https://github.com/ad-freiburg/osm2rdf) (what [qlever.dev/osm-planet](https://qlever.dev/osm-planet) runs on) gives every object a WKT geometry through a separate geometry node:

```turtle
osmway:392389446 geo:hasGeometry osm2rdfgeom:osmway_392389446 .
osm2rdfgeom:osmway_392389446 geo:asWKT "POLYGON((105.68 -10.43,...))"^^geo:wktLiteral .
```

- A way is a `POLYGON` if its tags make it an area, otherwise a `LINESTRING`.
- A multipolygon or boundary relation is a `POLYGON` or `MULTIPOLYGON`.
- Other relations are a `GEOMETRYCOLLECTION` of their members.
- Coordinates have 7 decimals and are not simplified.
- Their old precomputed `ogc:sfContains`/`sfIntersects` triples made up most of the dump. QLever is dropping them as of 2026-12, in favour of spatial joins computed at query time: `FILTER geof:sfContains(?a, ?b)` and `geof:distance(...) <= d`. QLever precomputes a bounding box and centroid for every WKT literal in the index (`VOCABULARY_TYPE = on-disk-compressed-geo-split`).

Sophox does the same, except for nodes:

```turtle
osmway:123  osmm:loc "Point(lon lat)"^^geo:wktLiteral ;   # unchanged: representative point, used by the Map Editor
            geo:hasGeometry <https://www.openstreetmap.org/geom/way/123> .
<https://www.openstreetmap.org/geom/way/123>  geo:asWKT "LINESTRING(...)"^^geo:wktLiteral .
```

- **Nodes:** keep only `osmm:loc`, which is already a WKT point. A geometry node would add two triples per node and no information. Queries use `?node osmm:loc ?g` where Freiburg's use `geo:hasGeometry/geo:asWKT`.
- **Ways and relations:** `geo:hasGeometry` points to `osmgeom:way/ID` or `osmgeom:relation/ID`, where `osmgeom:` = `https://www.openstreetmap.org/geom/`.
  - These are numeric-suffix IRIs, so QLever's `ENCODE_AS_ID` stores them as 64-bit IDs, like `osmnode:`/`osmway:`/`osmrel:`.
- **Area rules:** osmflow's `AreaRules::default()`, which follows the common OSM area tag rules (`building`, `landuse`, `natural=water`, ... but not `highway` except a few values, and `area=yes`/`no` overrides). Only a closed way of four nodes or more can be a polygon. Multipolygon rings are assembled with osmflow's `Locator::multi_polygon`, from the member ways with role `outer`, `inner` or none.
- **Other relations:** a `GEOMETRYCOLLECTION` of member node points and member way lines. Relation members are skipped, and members missing from the file are left out (counted as `geometry_partial`). A multipolygon with a missing member way gets no geometry instead. Single-way polygons are not validated (a ring that crosses itself passes through); multipolygons use only member ways with role `outer`, `inner` or none.
- **IRIs differ from Freiburg's** (`osm2rdfgeom:osmway_123`), though the triples have the same shape; queries that name geometry IRIs must be rewritten, and those that go through `geo:hasGeometry/geo:asWKT` work as they are.
- **Big geometries are kept** unless `--max-geometry-bytes` is given. On us-west the largest WKT literal is 3.8 MB (relation 8633581); the run statistics report it, and a warning is logged over 64 MiB.
- **Output:** WKT is `lon lat`, at most 7 decimals, no trailing zeros, no simplification, on one line. A geometry that cannot be built (a missing node, a line of one place, rings that do not close) is left out and counted in the run statistics; the rest of the object is still written.
- **Size (us-west extract, 2.7 GB PBF):** 32.7 million geometries make the TTL 2.1 times larger (6.0 GB gzipped at level 3, from 2.8 GB) and the conversion 2.2 times slower (124 s, from 56 s).
- **No precomputed spatial relations.** That is the main reason Freiburg's dump is so large.
- **Inserted geometries work.** In `scripts/e2e.sh`, a polygon added by SPARQL UPDATE matched a `geof:sfContains` spatial join right away. Still to measure on a real region: whether these are slower until the next `rebuild-index`, because QLever writes its geo metadata only when it builds the index.
- In SPARQL and Turtle, the `/` in `osmgeom:way/123` must be escaped (`osmgeom:way\/123`), so the importer writes full IRIs. Users reach geometries through `geo:hasGeometry/geo:asWKT` and never type these IRIs.

## Components

| Component | What | Notes |
|---|---|---|
| `qlever` | `adfreiburg/qlever` image, pinned by digest | One index, `sophox`. Updates and admin need an access token. `--persist-updates` is on. |
| `sparql-proxy` | `crates/sparql-proxy` | Public `/sparql`. Adds missing prefixes, allows only read queries, sets CORS. |
| `osm2rdf-update` | `crates/osm2rdf`, `update` subcommand | Applies minutely diffs to QLever. |
| `osm2rdf parse` | same binary | Planet import, run by hand. |
| `gui` | wikidata-query-gui, rebuilt (Phase C) | Static files, served by nginx with the GUI repo's `production/nginx.conf`. Sophox/wikidata-query-gui rebuilt on upstream GitLab `main` ([#6](https://github.com/Sophox/wikidata-query-gui/pull/6)). |
| `traefik` | v3.8 (already upgraded) | TLS and routing. |
| `rebuild` | a scheduled `qlever rebuild-index` | Folds accumulated updates into the main index, weekly to start. |

Dropped at the switch: the OSM wiki's own Wikibase items (`osmd:`, `osmdt:`) and the key usage counts (`osmm:count_*`). They are not Wikidata, and the OSM wiki has no SPARQL endpoint of its own, so federation isn't possible. A small `osm2rdf wiki` subcommand can bring them back later if they are missed.

Retired at the switch: osm2pgsql, PostGIS and `osm-regions-server`. They exist only for the GUI's MapRegions view, which comes back once the index has full geometries, fetching shapes with `geof:asGeoJSON`. This also ends the open Dependabot alert on `osm-regions-server`'s `pg-promise`.

## Builds

- **Rust:** one multi-stage `docker/rust.Dockerfile`.
  - Build stage: `FROM rust:<rust-toolchain.toml version>`, then `cargo build --release --locked`, with BuildKit cache mounts for the cargo registry and `target/`.
  - Runtime stage: `debian:<pinned>-slim`, holding only the binaries.
  - Compose services use `build:`, so `docker compose up -d --build` at server start rebuilds only what changed. There is no registry, no tags and no `docker save | docker load`.
- **GUI:** a `node:<LTS>` build stage with `npm ci`, then static files in a small pinned web server image.
- **QLever:** pinned by digest. Upgrading it is a deliberate one-line change, followed by a re-index if the index format changed.
- **CI:** checks that `rust-toolchain.toml` and the Dockerfile's Rust version agree.

## Phase A: importer (`osm2rdf parse`)

Done:
- `crates/sparql-proxy`, `docker/rust.Dockerfile`, `scripts/e2e.sh` (tiny file → QLever → proxy → queries and an update), and CI in `.github/workflows/rust.yml`.
- The osmflow port.
- Output that matches the Python importer.
- `--add-rel-loc`.
- A tiny test file checked against the Python importer's output.
- Moved into this repo.

To do:

1. **Geometries** (done), as in the [Schema](#schema-adding-full-geometries-the-way-the-qlever-team-does) section; `--skip-geometry` turns them off.
   - Way geometry is built in the same pass as `osmm:loc`.
   - Relation geometry needs member way node lists. A first pass over the relations finds the ways they use, and the pass over ways keeps their node lists (delta and varint coded: about 80 bytes a way in all, 32 for its ID, point and offset and about 48 of node IDs; 114 MB for the 1.4 million of us-west, so about 8 GB for the planet's ~100 million). History files are not supported.
   - The rendering of each object (`osm2rdf::render`) takes plain data and a `Lookup` trait, so the updater reuses it.
2. **Output for QLever's parallel parser:**
   - All `@prefix` lines at the start of the stream.
   - No blank nodes; the Sophox schema has none.
   - Either only the first file carries the prefix header and the index is built from one `zcat 0*.ttl.gz` stream, or each file is its own stream in `MULTI_INPUT_JSON`. Pick whichever indexes faster in the small-region test.
   - Compression: `--gzip-level` (default 3). On us-west with geometries, level 1 converted 20% faster (101 s, from 124 s) to files 32% larger (7.9 GB, from 6.0 GB), so it was left at 3; `zstd` is still to try if QLever takes `zstdcat` as input.
   - Done: every file has its `@prefix` lines first, no blank nodes, no multi-line literals. Each file starts with the full prefix header, so a single stream of several files must drop the later headers (`grep -v '^@prefix'`, as `scripts/e2e.sh` does when it joins two); the small-region test still has to settle this against `MULTI_INPUT_JSON`.
3. **Build the updater's state in the same pass,** so the updater can start right after indexing:
   - node locations (osmflow `PagedStore`, mmap, about 56 GB for the planet)
   - way → node list
   - relation → members
   - reverse indexes: node → ways, way → relations, relation → parent relations, in redb
   - the planet's replication timestamp and sequence number
4. **Speed:**
   - Measure on the 2.7 GB us-west extract and on the planet (it converts us-west in 58 s today).
   - Writers must keep up with parsing; output compression is the usual bottleneck.

**Planet import (run by hand):**
1. Download `planet-latest.osm.pbf`.
2. Run `osm2rdf parse`, which writes TTL plus the updater state.
3. Build the QLever index with `ENCODE_AS_ID` for `osmnode:`/`osmway:`/`osmrel:`/`osmgeom:`, `VOCABULARY_TYPE = on-disk-compressed-geo-split`, a large `PARSER_BUFFER_SIZE` for huge polygons, and parallel parsing.
4. Start `qlever`, `sparql-proxy` and `osm2rdf-update`.

`docs/planet-import.md` will hold the exact commands, written during the small-region work.

## Phase B: minutely updates (`osm2rdf update`)

Built (`crates/osm2rdf/src/update.rs` and `sparql.rs`; the commands are in `docs/planet-import.md`):

- **State:** `osm2rdf init-state` makes the state of a PBF file with `osmflow-state`, without tags: node locations, the nodes of ways, the members of relations, and the ways through each node and relations of each member, with the file's place in the replication stream. QLever has the tags.
- **Fetching:** `osm2rdf update` reads the minutely stream the state records (the planet's by default for `init-state`; `--replication-url` for a state that has none) through osmflow's `Replication`, and applies up to `--max-diffs` diffs (60) at a time, merged into one batch that keeps only the last version of each object, so catching up costs far less than replaying minute by minute. `--replication-url` takes a server's URL, or a `file://` URL or path of a local directory of diffs, for tests.
- **Applying a batch:** the state applies it and tells what changed, which `QleverSink` sends as one SPARQL UPDATE request with the bearer token read from an environment variable:
  - A created or modified node, way or relation: its statements, and those of its geometry node, are replaced by what `render` makes of it, with its node locations read from the state after the batch. A deleted one: they are deleted. A node without tags has no statements, so a change to one only deletes.
  - A way whose nodes moved, or a relation whose members moved or changed, while it did not change itself: only its `osmm:loc` (or `osmm:loc:error`), its `geo:hasGeometry` and its geometry node's `geo:asWKT` are replaced. The ways and relations are for the state to tell: it is the Python updater that never moved ways. Relations of relations are not followed.
  - `osmroot: schema:dateModified` becomes the replication time of the batch's last diff.
  - A batch is one request: `DELETE { ?s ?p ?o } WHERE { VALUES ?s { … } ?s ?p ?o }` for the subjects, `INSERT DATA { … }`, then the replacement of `dateModified` and of the marker `osmroot: osmm:applied "<state id>:<revision>:<sequence>"`. A literal with a backslash before `u` or `U` is inserted by `INSERT { … } WHERE { BIND(CONCAT(…) AS ?v) }` in the same request, cut so that no part has one, since SPARQL resolves `\uXXXX` before it reads the string.
- **Crash safety:** the state keeps its place only after the sink has the whole batch. `applied()` reads the marker from QLever, so a batch it has is skipped, and osmflow-state refuses a state that is not the one that updated it. A request that fails in a way that may have left part of itself in QLever's memory halts the updater (a `halted` file in the state directory) after the marker shows the batch is not there, since sending it again can bring back deleted triples or duplicate inserted ones in the pinned QLever, and so does a request that a kill cut off (`in-flight`) that QLever does not have (see `docs/planet-import.md`).
- **Not built:** `schema:version`, and `updateRelLoc.py`'s other duties; the conversion flags of `parse` must be given to `update` as they were to `parse`; nothing checks that they are.
- **Rebuilds:** schedule `rebuild-index` weekly to start. Measure query slowdown from delta triples to tune the interval.
  - QLever reports about 20 minutes per 10 B triples on fast NVMe.
  - A rebuild needs room for a second copy of the index. The pinned QLever swaps the new index in without a restart, so there is no downtime (verified; see `docs/planet-import.md`). `scripts/rebuild-index.sh` and `docker/systemd/` run it weekly.
- **Retired by this:** `updateRelLoc.py`. Relation locations come from the local state now, not from SPARQL queries.

## Phase C: GUI, Map Editor first

Start a fresh branch from upstream and re-apply Sophox features by hand. The fork split from upstream in 2018, so a rebase can't work. Upstream moved from Gerrit/GitHub to [GitLab `wmde/wikidata-query-gui`](https://gitlab.wikimedia.org/repos/wmde/wikidata-query-gui); its `main` is what `query-next.wikidata.org` runs (ES modules, an enforced Content Security Policy, and a `sparql.engine: "qlever"` mode). The port is based on GitLab `main` of December 2026. The policy and the nginx config that serves the GUI are in the GUI repo's `production/nginx.conf`.

1. **Minimal config:** endpoint `/sparql`, OSM wiki as the Wikibase, brand.
2. **Map Editor** (top priority).
   - Port `EditorResultBrowser.js`, `EditorData.js`, `EditorMarker.js`, `templates.mustache`, `land.html` and the editor styles.
   - Include the December 2026 work: `6453d4b` OAuth 2.0, `c93d011` popup fix, `71396e9` dots and expired-token recovery.
   - Remove votes and their UI.
   - Send full `PREFIX` lines rather than relying on the proxy. Today `EditorData.js:441` sends `osmroot:` undeclared, but that query only reads votes, so it goes away.
   - Browser checklist against `master.apis.dev.openstreetmap.org`, after the switch (the test site has no TLS, so it checks only the read-only parts):
     - OAuth2 login and logout
     - load a task query
     - dots and popups at zoom 14–19
     - save a single choice and a multiple choice
     - changeset reuse and close
     - an expired token
3. **OSM prefixes, entity links, labels for `osm*` IDs, iD link.**
4. **Examples from the OSM wiki** (`Template:Sophox`), rewritten for QLever (see the next section).
5. **The data-freshness icon**, read from `schema:dateModified`. **MapRegions** waits for the geometry rebuild and then uses `geof:asGeoJSON`.

## Phase D: query compatibility

`sparql-proxy` only adds prefixes. Everything else Blazegraph allowed has to be rewritten in the queries themselves:

| Blazegraph | QLever |
|---|---|
| `SERVICE wikibase:label` | `OPTIONAL { ?x rdfs:label ?l FILTER(LANG(?l)="en") }`, or ask Wikidata inside a `SERVICE` block |
| `wikibase:around` / `wikibase:box` on `osmm:loc` | `FILTER(geof:distance(?a, ?b) <= km)`, which QLever runs as a spatial join, or a lat/lon `FILTER`, or `SERVICE qlss:` |
| Containment ("which boundary contains this") | `FILTER geof:sfContains(?boundaryGeom, ?loc)` on the new geometries; this was impossible before |
| `hint:`, `bd:sample`, `bd:slice`, named subqueries `%x`, GAS, `mwapi` | Subqueries, `LIMIT`/`ORDER BY`, QLever path search; `mwapi` is gone |
| Lenient dates | `xsd:dayTimeDuration` and range comparisons on `osmm:timestamp` |

A test script runs every `Template:Sophox` example from the OSM wiki against the small-region server and lists failures. The examples are then fixed on the wiki.

## OSM wiki pages to update at the cut-over

The user documentation is on the OSM wiki, not in this repo. Checked 2026-12-11:

- [Sophox/Example queries/Raw](https://wiki.openstreetmap.org/wiki/Sophox/Example_queries/Raw) holds the 133 examples of the GUI's Examples panel, in `{{SPARQL}}` templates (not `Template:Sophox`), so the test script must read both.
  - 36 use Blazegraph-only syntax outside a Wikidata `SERVICE` block: `SERVICE wikibase:label` (10), `wikibase:around` (4), `wikibase:box` (2), and `hint:` or `bd:` parameters.
  - 16 use the wiki's own items (`osmd:`, `osmdt:`, `osmm:count_*`), which are dropped: rewrite them without those items, or remove them.
  - 1 uses MapRegions, which is gone until the index has geometries.
- [Sophox](https://wiki.openstreetmap.org/wiki/Sophox):
  - **Infobox:** the code is Rust and JavaScript, no longer Python.
  - **Important Changes:** announce QLever, and link the Blazegraph-to-QLever rewrites (the table above).
  - **Current Challenges:** the three linked queries use `SERVICE wikibase:label`, and Wikidata paths (`wdt:P31/wdt:P279*`) with no Wikidata `SERVICE` block. That has been broken since Wikidata left Sophox.
  - **Using from JOSM:** JOSM's `{{boxParams}}` writes `wikibase:box` parameters, and the second example uses `wikibase:around`; both are gone. The `geof:distance({{center}}, ?loc)` example still works.
  - **How OSM data is stored:**
    - Drop the pageviews from the note on what the one table holds.
    - Add `geo:hasGeometry`/`geo:asWKT` once the index has geometries.
    - Timestamps are written with `Z`, not `+00:00`.
  - **Other Data Sources:**
    - Remove *Wikipedia Page View Counters*.
    - Remove *OSM Metadata* and *Key Usage Statistics*, since `osmd:` and `osmm:count_*` are dropped.
  - **External Data Sources:** remove *Overpass Integration* and its *Parameters*. `SERVICE wikibase:tabular` lived in the `wikidata-query-rdf` fork, and its example also needs `hint:Query hint:optimizer`.
  - **Generating Polygon Files:** remove it until MapRegions comes back with the geometries.
  - **Current limitations:** "OSM geometries are not imported" is no longer true once the index has them.
- [Sophox Editor](https://wiki.openstreetmap.org/wiki/Sophox_Editor): remove voting (`"vote"` in the task JSON, "vote on changes before saving"), since votes are dropped. Blazegraph held no vote triples on 2026-12-11; its journal dates from 2024-01-10.

## Testing: a small region, locally and in CI

- **Fixture:** commit a Geofabrik extract of a small region, Monaco (about 0.6 MB), plus the next few daily diffs for it.
  - Pinned files keep results stable.
  - Public Geofabrik extracts have no user names; that's fine for tests.
  - The tiny hand-written `sophox.osm` test stays for unit-level checks.
- **Rust tests** (`cargo test`):
  - The importer's TTL against snapshots.
  - The updater: apply the diffs to an in-memory state, and snapshot the generated SPARQL UPDATEs.
  - The proxy's prefix rewriting.
- **End to end** (`just e2e`, run the same way locally and in CI):
  1. Build the binaries.
  2. Convert Monaco and build a QLever index in Docker.
  3. Start `qlever` and `sparql-proxy`.
  4. Run a query suite through the proxy and compare the results with snapshots.
  5. Apply the diffs with `osm2rdf update`.
  6. Check that changed objects and their geometries changed, then call `rebuild-index` and check again.
- **CI:** GitHub Actions runs `fmt`, `clippy -D warnings`, `cargo test` and `just e2e` on every push.

## Housekeeping

- `apt-mark hold docker-ce docker-ce-cli containerd.io` on the new server.
- Set `ulimits: nofile` on the services.
- After the cut-over, delete these from the repo:
  - `osm2rdf/` (Python), `osm2rdf.rs/`, `vote-server/`, `wikidata-query-rdf`
  - the old compose files
  - `osm-to-pgsql/` and `osm-regions-server/`

## Alternatives considered

**Oxigraph** (Rust, RocksDB) is not suitable for the planet:
- I found no report of it loading a multi-billion-triple dataset.
- Disk use is about 170 bytes per triple, so roughly 2 TB at Sophox's size.
- Its join ordering uses fixed estimates, and queries averaged about 93 s on a 390 M-triple benchmark where QLever answered in under a second.
- Its GeoSPARQL support is partial, with no spatial index, so every spatial filter is a full scan.

**Freiburg's osm2rdf and osm-live-updates as the whole pipeline:**
- Their schema differs from Sophox's and would break every existing query and the Map Editor.
- osm-live-updates is a research tool with no production record, and its per-diff time grows faster than the data.
- Both are GPL-3.0, while osmflow forbids reading GPL code. Sophox reuses their schema ideas and QLever settings only.
