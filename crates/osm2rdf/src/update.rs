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
//!
//! A batch is one SPARQL UPDATE request ([`Update`]), which also replaces `osmroot: schema:dateModified` with the time
//! of the batch's last diff, which is the time of replication, not that of the newest object as after `parse`, and a
//! marker, `osmroot: osmm:applied`, with the state's identity and revision. The state asks for the marker
//! ([`Sink::applied`]) to skip a batch that went through, as when it crashed after QLever took it.
//!
//! Objects are rendered with the options that the flags of `parse` give ([`ConvertArgs`]), which must be those of the
//! conversion the index was made with.

use std::borrow::Cow;
use std::cell::RefCell;
use std::env::{self, VarError};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use log::info;
use osmflow_state::osmflow::osc::Replication;
use osmflow_state::osmflow::{Location, Member};
use osmflow_state::{
    Applied, Batch, FollowOpts, ImportOpts, Sink, State, StateBuilder, StateStoreError, Stop,
};
use ureq::Agent;

use crate::ConvertArgs;
use crate::render::{self, Lookup, Options};
use crate::sparql::{self, Update};
use crate::utils::{Element, ElementInfo};

/// The stream the planet is kept current from, for a state that does not name one.
pub const PLANET_URL: &str = "https://planet.openstreetmap.org/replication/minute";

/// How long QLever may take for the request of one batch, which deletes and inserts what a minute or an hour of
/// diffs changed. QLever's own limit of a query is shorter, and cuts a request it applies in parts.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How many ways or relations that only moved are read from the state at once.
const MOVED_READ: usize = 1000;

/// Where the diffs come from.
#[derive(Args, Debug)]
pub struct ReplicationArgs {
    /// The replication stream to read: the URL of a server (`http://` or `https://`), or a directory laid out as a
    /// server is (`state.txt` and `000/000/001.osc.gz` with `000/000/001.state.txt`), as a path or a `file://` URL.
    /// The default is the stream the state is of, or for `init-state` the planet's minutely diffs. The diffs of a
    /// server are kept in a `replication` directory in the state directory.
    #[arg(long, value_name = "url")]
    replication_url: Option<String>,
}

impl ReplicationArgs {
    /// The stream, which `recorded` is the URL of, if the state names one.
    fn open(&self, recorded: Option<&str>, state_dir: &Path) -> Replication {
        let url = self
            .replication_url
            .as_deref()
            .or(recorded)
            .unwrap_or(PLANET_URL);
        if url.starts_with("http://") || url.starts_with("https://") {
            Replication::http(url, state_dir.join("replication"))
        } else {
            Replication::local(url.strip_prefix("file://").unwrap_or(url))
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
        tags: false,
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
    /// What is made of each object: the flags of `parse` that the index was converted with.
    #[command(flatten)]
    conversion: ConvertArgs,
}

/// Runs the `update` command: applies the diffs after the state's sequence to it and to QLever, and keeps doing it
/// as new diffs come, until `--once` or a signal ends it. A signal lets the batch in progress finish first.
pub fn update(args: &UpdateArgs) -> anyhow::Result<()> {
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

    let mut sink = QleverSink::new(
        &args.sparql_url,
        args.access_token_env.as_deref(),
        args.conversion.options(),
    )?;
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
    State(#[from] StateStoreError),
    /// The access token is not in the environment.
    #[error("the environment variable {name} of the access token: {source}")]
    Token { name: String, source: VarError },
    /// The request did not get an answer.
    #[error("sending a request to {url}: {source}")]
    Http { url: String, source: ureq::Error },
    /// QLever refused the request.
    #[error("{url} answered {status} to a request: {body}")]
    Status {
        url: String,
        status: u16,
        body: String,
    },
    /// What QLever has as the marker is not one.
    #[error("{0}")]
    Marker(String),
}

/// The access token, which is not shown by `Debug`.
struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// Brings QLever up to date with the batches of an [`osmflow_state::State`], in one SPARQL UPDATE request each (see
/// [`Update`]), with a bearer token. See the [module](self) for what is sent.
///
/// The request is applied by QLever as a whole, and ends with the marker that [`applied`](Sink::applied) reads: a
/// batch that has the marker is there. One that failed midway, without QLever crashing, can have left part of itself in
/// QLever's memory, which a later update publishes; sending it again can then leave triples it deleted, or duplicates
/// of those it inserted.
#[derive(Debug)]
pub struct QleverSink {
    agent: Agent,
    url: String,
    token: Option<Token>,
    options: Options,
}

impl QleverSink {
    /// A sink that sends to the SPARQL endpoint `url`, with the access token in the environment variable
    /// `token_env` if there is one, and renders objects with `options`.
    pub fn new(url: &str, token_env: Option<&str>, options: Options) -> Result<Self, SinkError> {
        let token = token_env
            .map(|name| {
                env::var(name)
                    .map(Token)
                    .map_err(|source| SinkError::Token {
                        name: name.to_owned(),
                        source,
                    })
            })
            .transpose()?;
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(UPDATE_TIMEOUT + Duration::from_secs(60)))
            .build();
        Ok(Self {
            agent: config.into(),
            url: url.to_owned(),
            token,
            options,
        })
    }

    /// Sends `body`, and returns what QLever answers if it is a success.
    fn post(
        &self,
        content_type: &str,
        accept: &str,
        timeout: Option<Duration>,
        body: &str,
    ) -> Result<String, SinkError> {
        let http = |source| SinkError::Http {
            url: self.url.clone(),
            source,
        };
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", content_type)
            .header("Accept", accept);
        if let Some(timeout) = timeout {
            request = request.query("timeout", format!("{}s", timeout.as_secs()));
        }
        if let Some(Token(token)) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request.send(body).map_err(http)?;
        let status = response.status().as_u16();
        let answer = response.body_mut().read_to_string().map_err(http)?;
        if (200..300).contains(&status) {
            return Ok(answer);
        }
        Err(SinkError::Status {
            url: self.url.clone(),
            status,
            body: answer.chars().take(500).collect(),
        })
    }
}

impl Sink for QleverSink {
    type Error = SinkError;

    /// What the marker says: the state and revision of the last batch that went through, none if QLever has no marker.
    ///
    /// It is read by a query, which needs no token.
    fn applied(&mut self) -> Result<Option<Applied>, SinkError> {
        let result = self.post(
            "application/sparql-query",
            "text/tab-separated-values",
            None,
            &sparql::marker_query(),
        )?;
        sparql::parse_marker(&result).map_err(SinkError::Marker)
    }

    fn apply(&mut self, batch: &Batch<'_>) -> Result<(), SinkError> {
        let request = render_batch(batch, &self.options)?;
        self.post(
            "application/sparql-update",
            "*/*",
            Some(UPDATE_TIMEOUT),
            &request,
        )?;
        info!(
            "Revision {}: {} nodes, {} ways and {} relations changed, {} ways and {} relations moved",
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

/// Turns the changes of a batch into the SPARQL UPDATE request that brings QLever up to date with them.
pub fn render_batch(batch: &Batch<'_>, options: &Options) -> Result<String, StateStoreError> {
    let lookup = StateLookup::new(batch);
    let mut update = Update::default();

    for (&id, edit) in batch.changes.nodes() {
        let node = &edit.object;
        let text = match node.location {
            Some(location) if !edit.deleted => {
                render::node(node.tags.iter(), location, &ElementInfo::from(&node.meta))
            }
            _ => None,
        };
        update.replace(Element::Node, id, text.as_deref().map(String::as_str));
    }
    for (&id, edit) in batch.changes.ways() {
        let way = &edit.object;
        let text = if edit.deleted {
            None
        } else {
            let info = ElementInfo::from(&way.meta);
            let tags = way.tags.iter();
            let rendered =
                lookup.read(|l| render::way(id, tags, &way.refs, l, options, false, &info))?;
            Some(rendered.text)
        };
        update.replace(Element::Way, id, text.as_deref().map(String::as_str));
    }
    for (&id, edit) in batch.changes.relations() {
        let relation = &edit.object;
        let text = if edit.deleted {
            None
        } else {
            let info = ElementInfo::from(&relation.meta);
            let (tags, members) = (relation.tags.iter(), relation.members());
            let rendered =
                lookup.read(|l| render::relation(id, tags, members, l, options, &info))?;
            Some(rendered.text)
        };
        update.replace(Element::Relation, id, text.as_deref().map(String::as_str));
    }

    for ids in batch.moved_ways.chunks(MOVED_READ) {
        for way in batch.reader.ways(ids)? {
            let rendered = lookup
                .read(|l| render::way_geometry_part(way.id, &way.nodes, way.area, l, options))?;
            update.replace_geometry(Element::Way, way.id, &rendered.text);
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
                render::relation_geometry_part(relation.id, members, relation.area, l, options)
            })?;
            update.replace_geometry(Element::Relation, relation.id, &rendered.text);
        }
    }

    if let Some(timestamp) = batch.timestamp {
        update.replace_modified(timestamp.as_millis());
    }
    update.replace_marker(Applied {
        id: batch.id,
        revision: batch.revision,
    });
    Ok(update.to_sparql())
}

/// What rendering needs to know besides the object: node locations and the nodes of ways, from the state as it is
/// after the batch.
struct StateLookup<'a> {
    batch: &'a Batch<'a>,
    /// The first read of the state that failed: [`Lookup`] has no way to say so, and a thing it cannot find is only
    /// missing, which leaves out a geometry.
    error: RefCell<Option<StateStoreError>>,
}

impl<'a> StateLookup<'a> {
    fn new(batch: &'a Batch<'a>) -> Self {
        Self {
            batch,
            error: RefCell::new(None),
        }
    }

    /// Runs a rendering that reads through this lookup, and fails if a read of the state did.
    fn read<T>(&self, render: impl FnOnce(&Self) -> T) -> Result<T, StateStoreError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const OPTIONS: Options = Options {
        way_geo: true,
        add_rel_loc: true,
        geometry: true,
        max_geometry_bytes: usize::MAX,
    };

    #[test]
    fn the_token_is_not_shown() {
        let sink = QleverSink {
            agent: Agent::new_with_defaults(),
            url: "http://localhost:7001/".to_owned(),
            token: Some(Token("secret-value".to_owned())),
            options: OPTIONS,
        };
        let shown = format!("{sink:?}");
        assert!(!shown.contains("secret-value"), "{shown}");
        assert!(shown.contains("Token(..)"), "{shown}");
    }

    #[test]
    fn a_missing_token_variable_is_an_error_that_names_it() {
        let err = QleverSink::new("http://x/", Some("OSM2RDF_NO_SUCH_TOKEN"), OPTIONS).unwrap_err();
        assert!(err.to_string().contains("OSM2RDF_NO_SUCH_TOKEN"), "{err}");
    }
}
