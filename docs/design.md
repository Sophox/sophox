# Sophox design

Sophox serves OpenStreetMap as RDF through a SPARQL endpoint and a query GUI. Since December 2026 it runs on QLever instead of Blazegraph. The commands to build and run it are in [planet-import.md](planet-import.md); this page records why it looks the way it does.

## Decisions

- **Engine: [QLever](https://github.com/ad-freiburg/qlever).** Wikidata is moving to it (`query-next.wikidata.org` has run on it since 2026-11-23, and Blazegraph at `query.wikidata.org` is to be shut down by 2027-06-30). Oxigraph was rejected: it has no report of a multi-billion-triple load, uses about 170 bytes a triple, and has no spatial index.
- **QLever is pinned by digest** in `docker/qlever.env`, which `docker/compose.yml` and the tests read. Upgrading it is a deliberate one-line change, followed by a re-index if the index format changed.
- **All Sophox code is Rust, in one Cargo workspace:**
  - `crates/osm2rdf`: planet import (`parse`), the updater's state (`init-state`) and minutely updates (`update`).
  - `crates/sparql-proxy`: the public `/sparql` in front of QLever. It adds missing `PREFIX` lines, allows only read queries and sets CORS.
- **No release process.** The server builds everything from source when it starts (`docker compose up -d --build`); `Cargo.lock`, `rust-toolchain.toml`, `package-lock.json` and pinned image digests make builds repeatable. CI checks that `rust-toolchain.toml` and `docker/rust.Dockerfile` agree.
- **The schema is kept** (`osmnode:`, `osmway:`, `osmrel:`, `osmt:`, `osmm:`), so the Map Editor and most queries still work. Queries had to change only for what Blazegraph allowed and QLever does not (`SERVICE wikibase:label`, `wikibase:around`/`box`, `hint:`, `bd:`, `mwapi`).
- **Federate Wikidata, don't copy it.** Wikidata is reached with `SERVICE <https://query.wikidata.org/sparql>`.
- **Geometries are in the index.** Every way and relation with a valid shape has `geo:hasGeometry` pointing to `osmgeom:way/ID` or `osmgeom:relation/ID`, whose `geo:asWKT` is the WKT shape, in the form Freiburg's osm2rdf uses, so spatial joins (`geof:sfContains`, `geof:distance`) run at query time. Nodes keep only `osmm:loc`. No spatial relations are precomputed, which is what made Freiburg's dump so large. The importer keeps every geometry by default, but the planet index and the updater leave out those over 16 KiB of WKT (`--max-geometry-bytes 16384`, 0.1% of the planet's), until the pinned QLever can merge longer ones; see [planet-import.md](planet-import.md).
- **Updates go to QLever with SPARQL UPDATE,** one request per batch of merged minutely diffs, with a marker triple that makes a batch apply exactly once. The state (node locations, way and relation members, reverse indexes) lives on disk, so relation locations and moved ways are computed locally. The state keeps the tags too, so it holds all the data of the index: a monthly `sophox-reindex` makes a new index from it (`osm2rdf export` streamed into `qlever-index`) while the old QLever keeps serving, then switches, with an outage of minutes; the new index has no accumulated delta. QLever's own in-process `rebuild-index` is not used, as it crashes at planet scale (ad-freiburg/qlever#4178).
- **The GUI is rebuilt on upstream.** `wikidata-query-gui` was restarted from upstream's GitLab `main` (the fork split in 2018, so a rebase could not work), with the Sophox features, above all the Map Editor, re-applied by hand. It is built in a `node` stage and served by nginx.
- **The server is rebuilt, not migrated.** The switch reinstalls the server and rebuilds it from this repo alone: a fresh planet import (which catches the state up to the present and makes the index from it), then the updater and the monthly reindex.

## Dropped, and why

| Dropped | Why |
|---|---|
| Blazegraph, Java and the `wikidata-query-rdf` fork | QLever replaces them; the fork's extras (such as `SERVICE wikibase:tabular` and the Overpass integration) go with it |
| Wikipedia pageviews | Not OSM data; Wikidata is federated instead |
| osm2pgsql, PostGIS and `osm-regions-server` | They existed only for the GUI's MapRegions view, which returns once shapes come from the index with `geof:asGeoJSON` |
| MapRegions (and generating polygon files) | Waits for that return |
| Votes, the vote server and the `osmm:task` triples | Unused; the vote UI left the Map Editor |
| The OSM wiki's own Wikibase items (`osmd:`, `osmdt:`) and the key usage counts (`osmm:count_*`) | The wiki has no SPARQL endpoint, so they cannot be federated. An `osm2rdf wiki` subcommand could bring them back |
| `updateRelLoc.py` | Relation locations come from the local state now |
| The Python importers and updaters, `metabot`, and the old `dc-*.yml` and startup scripts | Replaced by the Rust crates and `docker/compose.yml` |

## User documentation still to change on the OSM wiki

The user documentation is on the OSM wiki, not in this repo. At the switch:

- [Sophox](https://wiki.openstreetmap.org/wiki/Sophox): announce QLever and link the Blazegraph-to-QLever rewrites; the code is Rust and JavaScript, no longer Python; fix the JOSM examples that use `wikibase:box` and `wikibase:around`; remove the pageviews, *OSM Metadata*, *Key Usage Statistics*, *Overpass Integration* and *Generating Polygon Files* sections; document `geo:hasGeometry`/`geo:asWKT`; timestamps end in `Z`; "OSM geometries are not imported" is no longer true.
- [Sophox/Example queries/Raw](https://wiki.openstreetmap.org/wiki/Sophox/Example_queries/Raw): of its 133 examples, 36 use Blazegraph-only syntax, 16 use the dropped `osmd:`/`osmdt:`/`osmm:count_*` items, and 1 uses MapRegions; rewrite or remove them.
- [Sophox Editor](https://wiki.openstreetmap.org/wiki/Sophox_Editor): remove voting.
