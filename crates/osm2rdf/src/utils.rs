use std::fmt::{Debug, Display};

use osmflow::Info;
use osmflow::osc::Meta;

/// Counters of what a run did, as the Python importer reports them.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Stats {
    pub added_nodes: u64,
    pub added_rels: u64,
    pub added_ways: u64,
    /// Nodes without any tag worth storing (none, or only `created_by`).
    pub skipped_nodes: u64,
    /// Objects marked as deleted, in history files. Nothing is written for them.
    pub deleted_nodes: u64,
    pub deleted_rels: u64,
    pub deleted_ways: u64,
    /// Ways whose `osmm:loc` could not be computed, and got `osmm:loc:error` instead.
    pub way_loc_errors: u64,
    /// Relations that got an `osmm:loc`, with `--add-rel-loc`.
    pub rel_locs: u64,
    /// Ways and relations that got a full geometry.
    pub geometries: u64,
    /// Ways and relations whose geometry was left out because a node or member way is not in the data, as in an
    /// extract.
    pub geometry_missing_data: u64,
    /// Ways and relations whose geometry was left out because it is not valid: a line of one place, or member ways
    /// that join into no ring.
    pub geometry_invalid: u64,
    pub blocks: u64,
}

impl Stats {
    pub fn combine(&mut self, other: &Stats) {
        self.added_nodes += other.added_nodes;
        self.added_rels += other.added_rels;
        self.added_ways += other.added_ways;
        self.skipped_nodes += other.skipped_nodes;
        self.deleted_nodes += other.deleted_nodes;
        self.deleted_rels += other.deleted_rels;
        self.deleted_ways += other.deleted_ways;
        self.way_loc_errors += other.way_loc_errors;
        self.rel_locs += other.rel_locs;
        self.geometries += other.geometries;
        self.geometry_missing_data += other.geometry_missing_data;
        self.geometry_invalid += other.geometry_invalid;
        self.blocks += other.blocks;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Element {
    Node,
    Way,
    Relation,
}

impl Display for Element {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Element::Node => write!(f, "osmnode"),
            Element::Way => write!(f, "osmway"),
            Element::Relation => write!(f, "osmrel"),
        }
    }
}

/// The metadata of an object, as the RDF has it. Missing metadata reads as osmium gives it to the Python importer:
/// version and changeset 0, an empty user, and the epoch as the timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ElementInfo<'a> {
    pub is_deleted: bool,
    pub version: i64,
    pub user: &'a str,
    pub milli_timestamp: i64,
    pub changeset: i64,
}

impl<'a> From<Option<Info<'a>>> for ElementInfo<'a> {
    fn from(info: Option<Info<'a>>) -> Self {
        let Some(info) = info else {
            return Self::default();
        };
        Self {
            is_deleted: !info.visible,
            version: i64::from(info.version.max(0)),
            user: info.user,
            milli_timestamp: info.timestamp.as_millis(),
            changeset: info.changeset,
        }
    }
}

/// The metadata of an object of an osmChange file, where it may be missing: as for a PBF file's, it reads as 0, an
/// empty user and the epoch. Whether the object is deleted is the section of the file it is in, so it is not set.
impl<'a> From<&'a Meta> for ElementInfo<'a> {
    fn from(meta: &'a Meta) -> Self {
        Self {
            is_deleted: false,
            version: i64::from(meta.version.unwrap_or(0).max(0)),
            user: meta.user.as_deref().unwrap_or(""),
            milli_timestamp: meta.timestamp.map_or(0, |t| t.as_millis()),
            changeset: meta.changeset.unwrap_or(0),
        }
    }
}
