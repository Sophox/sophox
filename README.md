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

# A small extract: node locations stay in memory
osm2rdf parse --node-store memory city.osm.pbf ttl/
```

Options of `parse`:

| Option                    | Default                           | What it does                                                                                                      |
|---------------------------|-----------------------------------|-------------------------------------------------------------------------------------------------------------------|
| `-s, --node-store <kind>` | `paged`                           | Where node locations are kept: `paged` (a file, about 55 GB for the planet), `dense` (a sparse file, fastest reads, 107 GB), or `memory` (about 30 bytes per node) |
| `-c, --node-cache <file>` | `<output dir>/osm2rdf-nodes.cache` | The file of the `paged` and `dense` stores, which stays after the run                                              |
| `--add-rel-loc[=<bool>]`  | `true`                            | Give relations an `osmm:loc`, as `updateRelLoc.py` does; `--add-rel-loc=false` leaves it out                      |
| `--skip-way-geo`          | off                               | Do not give ways an `osmm:loc` (Python: `--skip-way-geo`)                                                         |
| `-m, --max-file-size <MB>` | `100`                            | Uncompressed size after which an output file is closed                                                            |
| `-w, --workers <n>`       | CPUs - 2                          | Threads that read and convert the file; 0 is one                                                                  |
| `--writers <n>`           | `4`                               | Threads that compress and write the files                                                                         |

The file is read in passes with [osmflow](https://crates.io/crates/osmflow): with `--add-rel-loc`, a scan of the
relations for the IDs of the ways they use; then all node locations go to the node store; then nodes and ways are
converted in parallel; then the relations, which need the points of those ways. `--add-rel-loc` keeps one point
(24 bytes) for each way that a relation uses, not for all of the planet's ways, in a sorted array with no locks. Without
it, a single pass converts everything. The input must be sorted by type and ID, as published files are, or be small
enough to sort in memory.

## Relation to the Python importer

`tests/fixtures/osm2rdf/src/sophox.osm` is a tiny extract that uses every encoding rule. CI converts it (as
`dense_sophox.osm.pbf`) and compares the result two ways: with the insta snapshot of the expected TTL, and statement for
statement with `tests/fixtures/osm2rdf/python/dense_sophox.ttl`, the Python importer's output for the same file (made with
pyosmium 3.2 and shapely 1.7, with `--add-rel-loc=false`, since Python adds relation locations later). `osmm:loc:error`
texts are the ones production Blazegraph holds, such as
`need at least two points for linestring (way_id=123) (RuntimeError)`.

The output follows `osm2rdf/osmutils.py`, `RdfHandler.py` and `RdfFileHandler.py` of Sophox, with these differences:

* A trailing newline in a tag value, which Python's `$` accepts, makes no difference here: a value of `Q42\n` is a string,
  not `wd:Q42`, and a key ending in a newline is a `osmm:badkey`.
* Output files are written by several threads and the objects in them come in no particular order, where Python
  keeps the file's order within each batch. The trailing `schema:dateModified` is the latest time among the files
  written so far, so with several writers it can differ from run to run.
* Output files are compressed at level 3, as Python's, but are cut by size (`--max-file-size`) rather than by number of
  statements (`--max-statements`).
* The node cache of the Python importer is not read or written: node locations are in osmflow's stores.
* `update` (SPARQL updates) is not implemented.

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
