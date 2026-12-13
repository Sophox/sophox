# osm2rdf

[![GitHub](https://img.shields.io/badge/github-nyurik/osm2rdf-8da0cb?logo=github)](https://github.com/nyurik/osm2rdf)
[![crates.io version](https://img.shields.io/crates/v/osm2rdf.svg)](https://crates.io/crates/osm2rdf)
[![docs.rs docs](https://docs.rs/osm2rdf/badge.svg)](https://docs.rs/osm2rdf)
[![crates.io version](https://img.shields.io/crates/l/osm2rdf.svg)](https://github.com/nyurik/osm2rdf/blob/main/LICENSE-APACHE)
[![CI build](https://github.com/nyurik/osm2rdf/workflows/CI/badge.svg)](https://github.com/nyurik/osm2rdf/actions)

A tool to convert OpenStreetMap database dump into RDF TTL files for injesting into an RDF database

## Usage

```shell
# A planet: node locations go to a file of about 5 bytes per node (the default), kept next to the output
osm2rdf parse planet.osm.pbf ttl/ --node-cache /fast-disk/osm2rdf-nodes.cache

# One uncompressed Turtle stream to stdout, for `qlever-index -f - -F ttl -p true` to read as it is made
# (needs --node-cache; the log and the statistics go to stderr)
osm2rdf parse planet.osm.pbf - --node-cache /fast-disk/osm2rdf-nodes.cache > ttl.fifo

# A small extract: node locations stay in memory
osm2rdf parse --node-store memory city.osm.pbf ttl/
```

Options of `parse`:

| Option                    | Default                           | What it does                                                                                                      |
|---------------------------|-----------------------------------|-------------------------------------------------------------------------------------------------------------------|
| `-s, --node-store <kind>` | `paged`                           | Where node locations are kept: `paged` (a file, about 55 GB for the planet), `dense` (a sparse file, fastest reads, 107 GB), or `memory` (about 30 bytes per node) |
| `-c, --node-cache <file>` | `<output dir>/osm2rdf-nodes.cache` | The file of the `paged` and `dense` stores, which stays after the run                                              |
| `--add-rel-loc[=<bool>]`  | `true`                            | Give relations an `osmm:loc`, as `updateRelLoc.py` does; `--add-rel-loc=false` leaves it out                      |
| `--skip-geometry`         | off                               | Do not give ways and relations a full geometry (see [Geometries](#geometries)); with `--add-rel-loc`, the points of relations' ways are still kept |
| `--max-geometry-bytes <n>` | none                             | Leave out a geometry whose WKT is longer than this, and count it as `geometry_too_large`                           |
| `--skip-way-geo`          | off                               | Do not give ways an `osmm:loc` (Python: `--skip-way-geo`)                                                         |
| `-m, --max-file-size <MB>` | `100`                            | Uncompressed size after which an output file is closed                                                            |
| `-w, --workers <n>`       | CPUs - 2                          | Threads that read and convert the file; 0 is one                                                                  |
| `--writers <n>`           | `4`                               | Threads that compress and write the files                                                                         |
| `--gzip-level <0-9>`      | `3`                               | Compression of the files. On us-west, 1 was 20% faster to convert, with files a third larger                      |

The file is read in passes with [osmflow](https://crates.io/crates/osmflow): with `--add-rel-loc` or geometries, a scan
of the relations for the IDs of the ways they use; then all node locations go to the node store; then nodes and ways are
converted in parallel; then the relations, which need the points and nodes of those ways. For each way that a relation
uses (not all of the planet's ways), a sorted array with no locks keeps its ID (8 bytes), its point (16 bytes, for
`--add-rel-loc`), and its node IDs, delta and varint coded in big buffers with an 8 byte offset per way (for
geometries). On the us-west extract (1.4 million such ways) that is 114 MB, about 80 bytes a way in all: 32 bytes of
ID, point and offset, and about 48 of node IDs. That makes about 8 GB for the planet's ~100 million. Without these
options, a single pass converts everything. The input must be sorted by type and ID, as published files are, or be
small enough to sort in memory. A history file (`.osh`) is not supported with geometries or `--add-rel-loc`: relations
get the data of whichever version of a way was read last, which need not be the latest (a warning says so).

## Geometries

Ways and relations get a full geometry, as [Freiburg's osm2rdf](https://github.com/ad-freiburg/osm2rdf) writes them
(`qlever.dev/osm-planet`): a `geo:hasGeometry` link to a geometry node that has `geo:asWKT`. The shape of the triples is
the same, but the IRIs differ: Freiburg's is `osm2rdfgeom:osmway_123`, Sophox's is `<https://www.openstreetmap.org/geom/way/123>`
(`.../geom/relation/ID` for relations). It is written in full, since the `/` of `osmgeom:way/123` would need escaping in a
prefixed name:

```turtle
osmway:123
osmm:loc "Point(20.5 10.0)"^^geo:wktLiteral;
geo:hasGeometry <https://www.openstreetmap.org/geom/way/123>;
...
<https://www.openstreetmap.org/geom/way/123>
geo:asWKT "POLYGON((20 10,20.5 10,20.5 10.5,20 10.5,20 10))"^^geo:wktLiteral.
```

* `osmm:loc` stays as it was, and nodes get no geometry node.
* A way is a `POLYGON` if it is closed (four nodes or more) and its tags make it an area, by osmflow's `AreaRules`
  (building, landuse, natural=water, ... but not highway or barrier=fence; `area=yes`/`no` overrides), else a
  `LINESTRING`. Consecutive nodes at the same place count once.
* A relation of `type=multipolygon` or `boundary` is a `POLYGON`, or a `MULTIPOLYGON` for several outer rings, made by
  osmflow's `Locator::multi_polygon` from its ways joined into rings. Only ways with a role of `outer`, `inner` or none
  are used; other roles (`label`, `subarea`...) are ignored. Roles decide nothing else: a ring inside another is a hole
  whatever it is called. A multipolygon that has a member way that is not in the file gets no geometry, since its area
  would be wrong.
* Any other relation is a `GEOMETRYCOLLECTION` of its member nodes (points) and member ways (lines), without relation
  members. It is left out when empty. Unlike a multipolygon, it is written without the members that are not in the file
  (as in an extract), and counted as `geometry_partial`. A member listed twice is in it twice.
* The polygon of a single way is not validated: a ring that crosses itself is written as it is. QLever indexes it.
* WKT is `lon lat`, with at most 7 decimals and no trailing zeros, and is not simplified. It is one line, and so are
  all statements: the files have no blank nodes, no multi-line literals, and the prefixes are at the top of each file,
  as QLever's parallel parser needs.
* A geometry that cannot be built, because a node or a member way is not in the file, a line has one place only, or
  member ways make no ring, is left out, and counted in the run statistics as `geometry_missing_data` or
  `geometry_invalid`. The rest of the object is written.
* Big geometries are never left out unless `--max-geometry-bytes` says so: country boundaries are the most valuable
  ones. The run statistics have the length of the largest WKT literal and its object (`largest_geometry_bytes`,
  `largest_geometry`; 3.8 MB, relation 8633581, on us-west), and a warning is logged for one over 64 MiB. Each is
  one line of one statement, which QLever's `PARSER_BUFFER_SIZE` must hold.

On the us-west extract, geometries make the output 2.1 times larger (6.0 GB, from 2.8 GB) and the conversion 2.2 times
slower (124 s, from 56 s).

## Using the rendering from other code

`render` makes the statements of one object, from plain data, so that an updater reading osmChange files uses the same
code as the PBF converter (`osmflow::osc` objects give a tag iterator, `refs: Vec<i64>`, `members()` and `Meta`, and
`ElementInfo` converts from `&Meta`):

```text
use osm2rdf::render::{self, Lookup, Options};

/// What a way or relation needs besides itself, from the updater's own state.
trait Lookup {
    fn node(&self, id: i64) -> Option<Location>;
    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>>;
    fn way_point(&self, id: i64) -> Option<LatLon> { /* from way_nodes, unless overridden */ }
}

render::node(tags, location, &info) -> Option<StringBuf>;
render::way(id, tags, &refs, &lookup, &opts, need_loc, &info) -> Rendered;
render::relation(id, tags, members, &lookup, &opts, &info) -> Rendered;
```

`Rendered` has the `text` to write after the subject (`osmway:123\n`), the `osmm:loc` that was computed, and whether the
geometry was written or why not; `Rendered::tally` adds these to `Stats`. `render::MemoryLookup` is a `Lookup` in memory.

## Keeping QLever current

```shell
osm2rdf init-state --state-dir state planet.osm.pbf
osm2rdf update --state-dir state --sparql-url http://localhost:7001/ --access-token-env QLEVER_ACCESS_TOKEN
```

`init-state` keeps the topology of the file (node locations, the nodes of ways, the members of relations) and, unless
`--no-tags`, the tags and metadata of its objects (the state is then about twice the size) in
`--state-dir`, with its place in the replication stream (`--replication-url`, `--sequence`). `update` applies the
diffs after that place to the state and to QLever, as SPARQL UPDATE requests with the bearer token in the named
environment variable, until `--once`, or for ever (`--max-diffs`, `--wait`). Created, modified and deleted objects have
their statements replaced or deleted; ways and relations that only moved get a new `osmm:loc` and geometry
(`render::way_geometry_part` and `render::relation_geometry_part`). `--replication-url` is a server's URL, or a
`file://` URL or path of a directory laid out as a server is, instead of a server; `init-state` stores only a server's; for a directory it keeps the URL in the file's header, if it has one, and `update` needs the flag otherwise. A batch is one request, which ends
with a marker (`osmroot: osmm:applied "<state id>:<revision>:<sequence>"`) that `update` reads to skip a batch QLever has.
`dateModified` is the replication time of the batch's last diff. The conversion flags of `parse` (`--skip-geometry` and
the others) must be given to `update` as they were to `parse`. A failure that may have left part of a batch in QLever stops `update` with a `halted` file in the state directory, which
must be deleted after checking the data; so does a request that a kill cut off (named in `in-flight`) that QLever does not have. See `src/update.rs`, `src/sparql.rs` and
[docs/planet-import.md](../../docs/planet-import.md).

### Making the index from the state

A state with tags has all the data of the index, so a new index can be made from it, with no planet download:

```shell
# Bring the state to the present, with no QLever (the stream is the state's, or --replication-url)
osm2rdf catch-up --state-dir state
# The same Turtle as `parse` writes, from the state; `-` is stdout
osm2rdf export --state-dir state [--workers n] [the conversion flags of parse] ttl.fifo
```

`export` writes, for every tagged node, way and relation of the state, the statements `parse` writes for the same data
(the same triples: the tests compare them on the fixtures, and it was checked by hand on Massachusetts, 56.8 M statements identical apart from the two `osmroot:` lines), with the prefixes once at the top.
The ID space is cut into ranges that threads (`--workers`, CPUs less two by default) take as they finish, so objects come
in no particular order, each with its statements together, and memory is bounded. It reads one snapshot of the state.
The document ends with two statements about the dataset: `osmroot: schema:dateModified`, the time of the state's
position (of the last diff it applied, as `update` writes it, not that of the newest object as `parse` does), and the
marker `osmroot: osmm:applied "<state id>:<revision>:<sequence>"` of the state's position, exactly as an `update` leaves
it, so that `update --state-dir state` on an index made from the export goes on with the next diff. Give `export` the
conversion flags the index is to be kept current with. They are written only after every part of the state was read:
an export that fails ends without them, and is not a whole index.

It refuses a state made with `--no-tags`, one with a `halted` or `in-flight` file (`update` was stopped in the middle of a
request, so what the index is at is unknown), and one with a batch left unfinished by a crash (`catch-up` or `update`
finishes it). A state's files are locked while a process has it open, so `update`, `catch-up` and another `export` fail
with "in use" on a state being exported, and the export cannot see a half-applied batch.

`catch-up` applies the diffs to the state alone, with a sink that stores nothing, until the state is up to date (it
never waits for newer diffs). It is for a state that is new, or whose index is to be replaced by one made from the state:
a state with a running index that `update` keeps current must not be caught up alone, since its index would be behind the
state, and `update` refuses an index that is out of step with the state. It cannot tell, except by refusing a state with a
`halted` or `in-flight` file.

## Relation to the Python importer

`tests/fixtures/osm2rdf/src/sophox.osm` is a tiny extract that uses every encoding rule. CI converts it (as
`dense_sophox.osm.pbf`) and compares the result two ways: with the insta snapshot of the expected TTL, and statement for
statement with `tests/fixtures/osm2rdf/python/dense_sophox.ttl`, the Python importer's output for the same file (made with
pyosmium 3.2 and shapely 1.7, with `--add-rel-loc=false --skip-geometry`, since Python adds relation locations later). `osmm:loc:error`
texts are the ones production Blazegraph holds, such as
`need at least two points for linestring (way_id=123) (RuntimeError)`.

The output follows `osm2rdf/osmutils.py`, `RdfHandler.py` and `RdfFileHandler.py` of Sophox, with these differences:

* A trailing newline in a tag value, which Python's `$` accepts, makes no difference here: a value of `Q42\n` is a string,
  not `wd:Q42`, and a key ending in a newline is a `osmm:badkey`.
* Output files are written by several threads and the objects in them come in no particular order, where Python
  keeps the file's order within each batch. The trailing `schema:dateModified` is the latest time among the files
  written so far, so with several writers it can differ from run to run.
* Output files are compressed at level 3 by default, as Python's (`--gzip-level`), but are cut by size
  (`--max-file-size`) rather than by number of statements (`--max-statements`).
* Ways and relations have geometries, which the Python importer does not write: it needs `--skip-geometry` to give the
  same output.
* The node cache of the Python importer is not read or written: node locations are in osmflow's stores.
* `init-state` and `update` (below) keep QLever current from replication diffs (see "Keeping QLever current"); the Python updaters are not reproduced.

`--add-rel-loc` computes `osmm:loc` of relations at import time as `updateRelLoc.py` does later: the centroid of the
member nodes' locations and the member ways' `osmm:loc` points; relations with relation members, and those with no
located member, get none.

## Development
* This project is easier to develop with [just](https://github.com/casey/just#readme), a modern alternative to `make`. Install it with `cargo install just`.
* To get a list of available commands, run `just`.
* To run tests, use `just test`.
* On `git push`, it will run a few validations, including `cargo fmt`, `cargo clippy`, and `cargo test`.  Use `git push --no-verify` to skip these checks.
* Install `cargo install cargo-insta` to simplify running tests with [insta](https://insta.rs/docs/quickstart/).  Then run `cargo insta review` to review the changes, and `cargo insta test` to update the reference images.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
* MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)
  at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
