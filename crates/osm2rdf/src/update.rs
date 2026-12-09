//! Keeping QLever current with OpenStreetMap: `init-state` makes the state of the data it was indexed from, and
//! `update` applies the replication diffs after it to the state and, through [`QleverSink`], to QLever.
//!
//! The state ([`osmflow_state`]) keeps the topology of the whole planet in local files: node locations, the nodes of
//! ways, the members of relations. QLever has the tags and everything else, so the state keeps no tags. For each batch
//! of diffs the state tells what changed, and what [`QleverSink`] sends QLever is, by what changed:
//!
//! | Change                                      | Sent                                                            |
//! |---------------------------------------------|-----------------------------------------------------------------|
//! | a node, way or relation created or modified | all its statements replaced by [`render`]'s, with a geometry's  |
//! | a node, way or relation deleted             | all its statements deleted, with a geometry's                   |
//! | a way whose nodes moved, none of it changed | its `osmm:loc`, link to its geometry and the geometry replaced  |
//! | a relation whose members moved or changed   | the same                                                        |
//!
//! Which ways and relations moved is for the state to tell: it has the ways through each node and the relations that
//! have each member. An untagged node that moved has no statements of its own, so only the ways through it change.

use std::borrow::Cow;
use std::cell::RefCell;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use log::info;
use osmflow::osc::Replication;
use osmflow::{Location, Member};
use osmflow_state::{
    Batch, FollowOpts, ImportOpts, Sink, State, StateBuilder, StateError, StateOpts, Stop, osmflow,
};
use reqwest::blocking::Client;

use crate::render::{self, Lookup, Options};
use crate::sparql::Update;
use crate::utils::{Element, ElementInfo};

/// The stream the planet is kept current from, for a state that does not name one.
pub const PLANET_URL: &str = "https://planet.openstreetmap.org/replication/minute";

/// What `parse` does without options, which the index the state continues was made with.
const OPTIONS: Options = Options {
    way_geo: true,
    add_rel_loc: true,
    geometry: true,
    max_geometry_bytes: usize::MAX,
};

/// How many ways or relations that only moved are read from the state at once.
const MOVED_READ: usize = 1000;

/// How long QLever has for one request, which can delete and insert many objects.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where the diffs come from.
#[derive(Args, Debug)]
pub struct ReplicationArgs {
    /// The replication stream to read, by its URL. The default is the stream the state is of, or for `init-state` the
    /// planet's minutely diffs. The diffs are kept in a `replication` directory in the state directory.
    #[arg(long, value_name = "url", conflicts_with = "replication_dir")]
    replication_url: Option<String>,
    /// Read the stream from a local directory laid out as a replication server is (`state.txt` and
    /// `000/000/001.osc.gz` with `000/000/001.state.txt`), instead of a server. For tests.
    #[arg(long, value_name = "dir")]
    replication_dir: Option<PathBuf>,
}

impl ReplicationArgs {
    /// The stream, which `recorded` is the URL of, if the state names one.
    fn open(&self, recorded: Option<&str>, state_dir: &Path) -> Replication {
        match &self.replication_dir {
            Some(dir) => Replication::local(dir),
            None => Replication::http(
                self.replication_url
                    .as_deref()
                    .or(recorded)
                    .unwrap_or(PLANET_URL),
                state_dir.join("replication"),
            ),
        }
    }
}

/// Arguments of `init-state`.
#[derive(Args, Debug)]
pub struct InitStateArgs {
    /// The directory to make the state in, which replaces a state that is there.
    #[arg(long, value_name = "dir")]
    state_dir: PathBuf,
    #[command(flatten)]
    replication: ReplicationArgs,
    /// The sequence of the stream that the file is up to, instead of the one in its header, or found from its
    /// timestamp.
    #[arg(long)]
    sequence: Option<u64>,
    /// The OSM PBF file the index was made from, which must be sorted by type and ID.
    input_file: PathBuf,
}

/// Runs the `init-state` command: makes the state, without tags, of a PBF file.
pub fn init_state(args: &InitStateArgs) -> anyhow::Result<()> {
    let replication = args.replication.open(None, &args.state_dir);
    let opts = ImportOpts {
        state: StateOpts {
            tags: false,
            ..StateOpts::default()
        },
        replication_url: args.replication.replication_url.clone(),
        sequence: args.sequence,
    };
    let stats = StateBuilder::import(&args.state_dir, &args.input_file, Some(&replication), &opts)
        .with_context(|| format!("importing {}", args.input_file.display()))?;
    println!("Imported:\n{stats:#?}");
    Ok(())
}

/// Arguments of `update`.
#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// The state made by `init-state`.
    #[arg(long, value_name = "dir")]
    state_dir: PathBuf,
    #[command(flatten)]
    replication: ReplicationArgs,
    /// The URL of QLever's SPARQL endpoint, which takes updates.
    #[arg(long, value_name = "url")]
    sparql_url: String,
    /// The environment variable that has QLever's access token, which is sent as a bearer token.
    #[arg(long, value_name = "name")]
    access_token_env: Option<String>,
    /// Stop when the state is up to date, instead of waiting for newer diffs.
    #[arg(long)]
    once: bool,
    /// The most diffs applied in one batch. Merged, they cost far less than one at a time. 60 by default.
    #[arg(long, value_name = "n")]
    max_diffs: Option<u64>,
    /// How many seconds to wait for a newer diff when up to date. 60 by default.
    #[arg(long, value_name = "seconds")]
    wait: Option<u64>,
}

/// Runs the `update` command: applies the diffs after the state's sequence to it and to QLever, and keeps doing it
/// as new diffs come, until `--once` or a signal ends it. A signal lets the batch in progress finish first.
pub fn update(args: &UpdateArgs) -> anyhow::Result<()> {
    let token = args
        .access_token_env
        .as_deref()
        .map(|name| env::var(name).with_context(|| format!("the environment variable {name}")))
        .transpose()?;
    let mut state = State::open(&args.state_dir)
        .with_context(|| format!("opening the state in {}", args.state_dir.display()))?;
    let position = state.position()?;
    let replication = args
        .replication
        .open(position.url.as_deref(), &args.state_dir);

    let stop = Stop::new();
    let _signals = stop.on_signals(|_| info!("Stopping once the batch in progress is done"))?;
    let mut opts = FollowOpts {
        once: args.once,
        stop,
        ..FollowOpts::default()
    };
    if let Some(max_diffs) = args.max_diffs {
        opts.max_diffs = max_diffs;
    }
    if let Some(seconds) = args.wait {
        opts.wait = Duration::from_secs(seconds);
    }

    let mut sink = QleverSink::new(&args.sparql_url, token)?;
    info!("Updating from diff {}", position.sequence + 1);
    let stats = state.follow(&replication, &mut sink, &opts)?;
    println!("Updated:\n{stats:#?}");
    Ok(())
}

/// What can go wrong sending a batch.
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    /// The state cannot be read.
    #[error(transparent)]
    State(#[from] StateError),
    /// The request did not get an answer.
    #[error("sending an update to {url}: {source}")]
    Http { url: String, source: reqwest::Error },
    /// QLever refused the update.
    #[error("{url} answered {status} to an update: {body}")]
    Status {
        url: String,
        status: reqwest::StatusCode,
        body: String,
    },
}

/// Brings QLever up to date with the batches of an [`osmflow_state::State`], in SPARQL UPDATE requests (see
/// [`Update`]) with a bearer token. See the [module](self) for what is sent.
///
/// A batch is sent in several requests, one for each few MB of statements, so it is not applied as a whole, and one
/// that fails leaves the others applied, and the state does not keep the batch: the next update sends all of it again.
/// A request replaces the statements of its objects, found by subject, and does not add to them, so as SPARQL, sending
/// it twice leaves the same triples as sending it once. The QLever of `docker/qlever.env` does not keep to that: after
/// a second send, some triples that the first deleted are back, in a full scan though not in a lookup by subject. A
/// crash between a batch's last request and the state keeping it, which is how a batch is sent twice, is therefore the
/// one case that can leave stale triples, until QLever is fixed or its index is rebuilt.
#[derive(Debug)]
pub struct QleverSink {
    client: Client,
    url: String,
    token: Option<String>,
}

impl QleverSink {
    /// A sink that sends to the SPARQL endpoint `url`, `http` only, with the access token `token` if there is one.
    pub fn new(url: &str, token: Option<String>) -> anyhow::Result<Self> {
        Ok(Self {
            client: Client::builder().timeout(REQUEST_TIMEOUT).build()?,
            url: url.to_owned(),
            token,
        })
    }

    fn send(&self, sparql: &str) -> Result<(), SinkError> {
        let mut request = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/sparql-update")
            .body(sparql.to_owned());
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().map_err(|source| SinkError::Http {
            url: self.url.clone(),
            source,
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response.text().unwrap_or_default();
        Err(SinkError::Status {
            url: self.url.clone(),
            status,
            body: body.chars().take(500).collect(),
        })
    }
}

impl Sink for QleverSink {
    type Error = SinkError;

    /// Does not know, so a batch may be sent again after a crash.
    ///
    /// QLever could keep the revision as a statement, replaced by the last request of each batch, but only when that
    /// request is the last one that went through, and the batch is several requests, so the statement would not tell
    /// more than sending the batch again does, which costs a minute's changes and leaves QLever as it is.
    fn applied(&mut self) -> Result<Option<u64>, SinkError> {
        Ok(None)
    }

    fn apply(&mut self, batch: &Batch<'_>) -> Result<(), SinkError> {
        let mut requests = 0_u32;
        render_batch(batch, &mut |sparql| {
            requests += 1;
            self.send(sparql)
        })?;
        info!(
            "Revision {}: {} nodes, {} ways and {} relations changed, {} ways and {} relations moved, in {requests} requests",
            batch.revision,
            batch.changes.nodes().len(),
            batch.changes.ways().len(),
            batch.changes.relations().len(),
            batch.moved_ways.len(),
            batch.moved_relations.len(),
        );
        Ok(())
    }
}

/// Collects the changes of a batch into [`Update`]s of a reasonable size, and hands their requests to `send`.
struct Requests<'s> {
    update: Update,
    send: &'s mut dyn FnMut(&str) -> Result<(), SinkError>,
}

impl Requests<'_> {
    /// Adds to the update, and sends it if it is large enough.
    fn add(&mut self, add: impl FnOnce(&mut Update)) -> Result<(), SinkError> {
        add(&mut self.update);
        if self.update.is_full() {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SinkError> {
        if let Some(sparql) = std::mem::take(&mut self.update).to_sparql() {
            (self.send)(&sparql)?;
        }
        Ok(())
    }
}

/// Turns the changes of a batch into SPARQL UPDATE requests, which it hands to `send`.
fn render_batch(
    batch: &Batch<'_>,
    send: &mut dyn FnMut(&str) -> Result<(), SinkError>,
) -> Result<(), SinkError> {
    let lookup = StateLookup::new(batch);
    let mut requests = Requests {
        update: Update::default(),
        send,
    };

    for (&id, edit) in batch.changes.nodes() {
        let node = &edit.object;
        let text = match node.location {
            Some(location) if !edit.deleted => {
                render::node(node.tags.iter(), location, &ElementInfo::from(&node.meta))
            }
            _ => None,
        };
        requests.add(|u| u.replace(Element::Node, id, text.as_deref().map(String::as_str)))?;
    }
    for (&id, edit) in batch.changes.ways() {
        let way = &edit.object;
        let text = if edit.deleted {
            None
        } else {
            let info = ElementInfo::from(&way.meta);
            let tags = way.tags.iter();
            let rendered =
                lookup.read(|l| render::way(id, tags, &way.refs, l, &OPTIONS, false, &info))?;
            Some(rendered.text)
        };
        requests.add(|u| u.replace(Element::Way, id, text.as_deref().map(String::as_str)))?;
    }
    for (&id, edit) in batch.changes.relations() {
        let relation = &edit.object;
        let text = if edit.deleted {
            None
        } else {
            let info = ElementInfo::from(&relation.meta);
            let (tags, members) = (relation.tags.iter(), relation.members());
            let rendered =
                lookup.read(|l| render::relation(id, tags, members, l, &OPTIONS, &info))?;
            Some(rendered.text)
        };
        requests.add(|u| u.replace(Element::Relation, id, text.as_deref().map(String::as_str)))?;
    }

    for ids in batch.moved_ways.chunks(MOVED_READ) {
        for way in batch.reader.ways(ids)? {
            let rendered = lookup
                .read(|l| render::way_geometry_part(way.id, &way.nodes, way.area, l, &OPTIONS))?;
            requests.add(|u| u.replace_geometry(Element::Way, way.id, &rendered.text))?;
        }
    }
    for ids in batch.moved_relations.chunks(MOVED_READ) {
        for relation in batch.reader.relations(ids)? {
            let members = relation.members.iter().map(|m| Member {
                kind: m.kind,
                id: m.id,
                role: &m.role,
            });
            let rendered = lookup.read(|l| {
                render::relation_geometry_part(relation.id, members, relation.area, l, &OPTIONS)
            })?;
            requests.add(|u| u.replace_geometry(Element::Relation, relation.id, &rendered.text))?;
        }
    }

    if let Some(timestamp) = batch.timestamp {
        requests.add(|u| u.replace_modified(timestamp.as_millis()))?;
    }
    requests.flush()
}

/// What rendering needs to know besides the object: node locations and the nodes of ways, from the state as it is
/// after the batch.
struct StateLookup<'a> {
    batch: &'a Batch<'a>,
    /// The first read of the state that failed: [`Lookup`] has no way to say so, and a thing it cannot find is only
    /// missing, which leaves out a geometry.
    error: RefCell<Option<StateError>>,
}

impl<'a> StateLookup<'a> {
    fn new(batch: &'a Batch<'a>) -> Self {
        Self {
            batch,
            error: RefCell::new(None),
        }
    }

    /// Runs a rendering that reads through this lookup, and fails if a read of the state did.
    fn read<T>(&self, render: impl FnOnce(&Self) -> T) -> Result<T, StateError> {
        let rendered = render(self);
        match self.error.take() {
            Some(e) => Err(e),
            None => Ok(rendered),
        }
    }
}

impl Lookup for StateLookup<'_> {
    fn node(&self, id: i64) -> Option<Location> {
        self.batch.reader.location(id)
    }

    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>> {
        match self.batch.reader.ways(&[id]) {
            Ok(mut ways) => ways.pop().map(|way| Cow::Owned(way.nodes)),
            Err(e) => {
                self.error.borrow_mut().get_or_insert(e);
                None
            }
        }
    }
}
