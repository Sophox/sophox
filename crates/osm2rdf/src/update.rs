//! Keeping QLever current with OpenStreetMap: `init-state` makes the state of the data it was indexed from, and
//! `update` applies the replication diffs after it to the state and, through [`QleverSink`], to QLever.
//!
//! The state ([`osmflow_state`]) keeps the topology of the whole planet in local files: node locations, the nodes of
//! ways, the members of relations, and by default their tags and metadata too, which `export` needs to make the whole
//! index from the state (see [`crate::export`]); with `init-state --no-tags` it keeps no tags, which QLever has. A
//! state with tags keeps them current as it applies the diffs. For each batch of diffs the state tells what changed,
//! and what [`QleverSink`] sends QLever is, by what changed:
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
//! marker, `osmroot: osmm:applied`, with the state's identity, revision and the sequence its last diff is. The state asks for the marker
//! ([`Sink::applied`]) to skip a batch that went through, as when it crashed after QLever took it.
//!
//! Objects are rendered with the options that the flags of `parse` give ([`ConvertArgs`]), which must be those of the
//! conversion the index was made with.
//!
//! `catch-up` applies the diffs to the state alone ([`StateOnlySink`]), to bring a state up to the present before an
//! index is exported from it.

use std::borrow::Cow;
use std::cell::RefCell;
use std::env::{self, VarError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fmt, fs, io};

use anyhow::{Context as _, bail};
use clap::Args;
use log::{info, warn};
use osmflow_state::osmflow::osc::Replication;
use osmflow_state::osmflow::{Location, Member, Timestamp};
use osmflow_state::{
    Applied, Batch, FollowOpts, ImportOpts, Position, Reader, Sink, State, StateBuilder,
    StateStoreError, Stop,
};
use ureq::Agent;

use crate::ConvertArgs;
use crate::render::{self, Lookup, Options};
use crate::sparql::{self, Update, format_applied, parse_applied};
use crate::utils::{Element, ElementInfo};

/// The stream the planet is kept current from, for a state that does not name one.
pub const PLANET_URL: &str = "https://planet.openstreetmap.org/replication/minute";

/// How long QLever may take for the request of one batch, which deletes and inserts what a minute or an hour of
/// diffs changed. QLever's own limit of a query is shorter, and cuts a request it applies in parts.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The file in the state directory that stops `update` after a failure that may have left part of a batch in QLever.
/// Sent again onto it, a batch can bring back what it deleted or duplicate what it inserted (see [`crate::sparql`]).
pub const HALT: &str = "halted";

/// The file in the state directory that names the batch whose request is on its way to QLever, as the marker would: it
/// is there from before the request is sent until QLever has answered it. Found at startup, it means the updater was
/// killed in the middle of a request, which QLever may have applied, applied in part, or not begun. The batch is not
/// sent again, whatever the marker says, unless QLever has it: [`QleverSink::applied`] halts instead.
pub const IN_FLIGHT: &str = "in-flight";

/// How far apart the time of an index's data (`schema:dateModified`) and the time of a state may be for the two to be
/// of the same file. They are not equal: the newest object of a file can be older than the file's replication time (by
/// hours in a quiet extract), and a state can be at an earlier sequence than the file's time (see
/// [`osmflow_state::replication_start`]). A day apart is another file, as two downloads of the planet are.
const SAME_SOURCE_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// How many ways or relations that only moved are read from the state at once.
const MOVED_READ: usize = 1000;

/// Where the diffs come from.
#[derive(Args, Debug)]
pub struct ReplicationArgs {
    /// The replication stream to read: the URL of a server (`http://` or `https://`), or a directory laid out as a
    /// server is (`state.txt` and `000/000/001.osc.gz` with `000/000/001.state.txt`), as a path or a `file://` URL.
    /// For `init-state` the default is the planet's minutely diffs; `update` reads the stream the state stores, which
    /// is the server given to `init-state` or else the one in the file's header, and needs this flag if it has none. The diffs of a server are kept in a `replication`
    /// directory in the state directory.
    #[arg(long, value_name = "url")]
    replication_url: Option<String>,
}

impl ReplicationArgs {
    /// The stream of `url`, which must be an `http(s)://` or `file://` URL or a path of a directory that exists.
    fn open(url: &str, state_dir: &Path) -> anyhow::Result<Replication> {
        if url.starts_with("http://") || url.starts_with("https://") {
            return Ok(Replication::http(url, state_dir.join("replication")));
        }
        let path = url.strip_prefix("file://").unwrap_or(url);
        if let Some((scheme, _)) = path.split_once("://") {
            bail!(
                "--replication-url {url}: the scheme {scheme}:// is not one of http, https and file"
            );
        }
        if !Path::new(path).is_dir() {
            bail!("--replication-url {url}: not a directory");
        }
        Ok(Replication::local(path))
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
    /// Keep no tags or metadata of ways, relations and nodes: the state is smaller and faster to make and update, but
    /// `export` cannot make an index from it. By default the tags are kept, and `update` keeps them current.
    #[arg(long)]
    no_tags: bool,
    /// The OSM PBF file the index was made from, which must be sorted by type and ID.
    input_file: PathBuf,
}

/// Runs the `init-state` command: makes the state of a PBF file, with its tags unless `--no-tags`.
pub fn init_state(args: &InitStateArgs) -> anyhow::Result<()> {
    let url = args
        .replication
        .replication_url
        .as_deref()
        .unwrap_or(PLANET_URL);
    let replication = ReplicationArgs::open(url, &args.state_dir)?;
    let opts = ImportOpts {
        tags: !args.no_tags,
        // Only a server's stream is stored: a directory is for a test, and not where the data goes on. Without one, the
        // state keeps the URL in the file's header, if it has one, so an extract imported from a directory still
        // continues from its server.
        replication_url: (url.starts_with("http://") || url.starts_with("https://"))
            .then(|| url.to_owned()),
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
    let halt_file = args.state_dir.join(HALT);
    if let Ok(reason) = fs::read_to_string(&halt_file) {
        bail!(
            "stopped by {}: {}Check QLever's data, or rebuild the index, and then delete the file.",
            halt_file.display(),
            reason
        );
    }
    let mut state = State::open(&args.state_dir)
        .with_context(|| format!("opening the state in {}", args.state_dir.display()))?;
    let position = state.position()?;
    let url = args
        .replication
        .replication_url
        .as_deref()
        .or(position.url.as_deref())
        .context("the state names no stream of diffs: give --replication-url")?;
    let replication = ReplicationArgs::open(url, &args.state_dir)?;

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
        &args.state_dir,
        position.timestamp,
    )?;
    info!("Updating from diff {}", position.sequence + 1);
    let stats = state.follow(&replication, &mut sink, &opts)?;
    println!("Updated:\n{stats:#?}");
    Ok(())
}

/// Arguments of `catch-up`.
#[derive(Args, Debug)]
pub struct CatchUpArgs {
    /// The state made by `init-state`.
    #[arg(long, value_name = "dir")]
    state_dir: PathBuf,
    #[command(flatten)]
    replication: ReplicationArgs,
    /// The most diffs applied in one batch. Merged, they cost far less than one at a time. 60 by default.
    #[arg(long, value_name = "n")]
    max_diffs: Option<u64>,
}

/// A sink with no store behind it: it takes every batch and keeps nothing, so that the state alone goes on. It says it
/// has the state's own revision and sequence, which is what lets the state continue from where it is.
#[derive(Debug)]
pub struct StateOnlySink {
    done: Applied,
}

impl StateOnlySink {
    /// A sink that has what the state is at.
    pub fn new(position: &Position) -> Self {
        Self {
            done: Applied {
                id: position.id,
                revision: position.revision,
                sequence: position.sequence,
            },
        }
    }
}

impl Sink for StateOnlySink {
    type Error = std::convert::Infallible;

    fn applied(&mut self) -> Result<Option<Applied>, Self::Error> {
        Ok(Some(self.done))
    }

    fn apply(&mut self, batch: &Batch<'_>) -> Result<(), Self::Error> {
        self.done = Applied {
            id: batch.id,
            revision: batch.revision,
            sequence: *batch.sequences.end(),
        };
        Ok(())
    }
}

/// Runs the `catch-up` command: applies the diffs after the state's sequence to the state alone, until it is up to date
/// with the stream. A signal lets the batch in progress finish first.
///
/// This is for a state whose index is to be made from the state itself (`export`), or is yet to be made: the state then
/// moves on and no index follows it. For a state with an index that `update` keeps current, it would leave the index
/// behind the state, which `update` then refuses (the index's marker is out of step). So it refuses a state that has a
/// `halted` or `in-flight` file, which only `update` leaves. It cannot tell otherwise whether an index follows the state.
pub fn catch_up(args: &CatchUpArgs) -> anyhow::Result<()> {
    refuse_updater_files(&args.state_dir)?;
    let mut state = State::open(&args.state_dir)
        .with_context(|| format!("opening the state in {}", args.state_dir.display()))?;
    let position = state.position()?;
    let url = args
        .replication
        .replication_url
        .as_deref()
        .or(position.url.as_deref())
        .context("the state names no stream of diffs: give --replication-url")?;
    let replication = ReplicationArgs::open(url, &args.state_dir)?;

    let stop = Stop::new();
    let _signals = stop.on_signals(|_| info!("Stopping once the batch in progress is done"))?;
    let mut opts = FollowOpts {
        once: true,
        stop,
        ..FollowOpts::default()
    };
    if let Some(max_diffs) = args.max_diffs {
        opts.max_diffs = max_diffs;
    }
    let mut sink = StateOnlySink::new(&position);
    info!("Catching up from diff {}", position.sequence + 1);
    let stats = state.follow(&replication, &mut sink, &opts)?;
    println!("Caught up:\n{stats:#?}");
    Ok(())
}

/// Fails if the state directory has a [`HALT`] or [`IN_FLIGHT`] file: `update` was stopped in the middle of a request to
/// an index that may have part of a batch, so the state's position is not one that an index can be said to be at.
pub(crate) fn refuse_updater_files(state_dir: &Path) -> anyhow::Result<()> {
    for name in [HALT, IN_FLIGHT] {
        let file = state_dir.join(name);
        if file.exists() {
            bail!(
                "{} exists: `update` was stopped in the middle of a request to QLever, whose index may have part of a batch. \
                 Check the index, or rebuild it, and then delete the file.",
                file.display()
            );
        }
    }
    Ok(())
}

/// What can go wrong sending a batch.
#[derive(Debug, thiserror::Error)]
pub enum QleverError {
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
    /// A request was on its way when the updater last stopped, and QLever does not have it: the updater is halted.
    #[error("{0}")]
    InFlight(String),
    /// The index has no marker, and is not of the data the state is of.
    #[error("{0}")]
    Source(String),
    /// A file in the state directory could not be written, read or removed.
    #[error("{path}: {source}")]
    File { path: PathBuf, source: io::Error },
}

impl QleverError {
    /// Whether a request that failed with this may have been applied in part, or in whole with the answer lost: not if
    /// QLever could not be reached, or did not accept the token (401, 403), which it checks before it runs anything.
    ///
    /// Any other status may follow a change. QLever runs the operations of an update one after another on its one
    /// update thread, without undoing the earlier ones when a later one fails, and answers 400 for a parse error that
    /// is found while an operation runs and for any exception that is not caught as another status, 429 for a timeout
    /// or a cancellation (never 408), and 500 for the others.
    pub fn may_be_partial(&self) -> bool {
        match self {
            Self::Http { source, .. } => !matches!(
                source,
                ureq::Error::ConnectionFailed | ureq::Error::HostNotFound
            ),
            Self::Status { status, .. } => !matches!(status, 401 | 403),
            Self::State(_)
            | Self::Token { .. }
            | Self::Marker(_)
            | Self::InFlight(_)
            | Self::Source(_)
            | Self::File { .. } => false,
        }
    }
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
/// of those it inserted. So after such a failure (see [`QleverError::may_be_partial`]), if QLever has no marker of the
/// batch, the sink writes the [`HALT`] file, and `update` refuses to run until it is deleted.
///
/// A request that is cut off by a kill leaves no answer to act on, so the batch is named in the [`IN_FLIGHT`] file
/// while its request is on its way. Found at startup by [`applied`](Sink::applied), it is removed if QLever has the
/// batch, and otherwise the sink writes the [`HALT`] file and fails, never leaving it to the state to send the batch
/// again.
#[derive(Debug)]
pub struct QleverSink {
    agent: Agent,
    url: String,
    token: Option<Token>,
    options: Options,
    /// Where a failure that may have left QLever with part of a batch is written, to stop the updater (see [`HALT`]).
    halt_file: PathBuf,
    /// Where the batch whose request is on its way is named (see [`IN_FLIGHT`]).
    in_flight_file: PathBuf,
    /// The time of the state's data, which an index with no marker has to be of (see
    /// [`applied`](Sink::applied)).
    state_time: Option<Timestamp>,
}

impl QleverSink {
    /// A sink that sends to the SPARQL endpoint `url`, with the access token in the environment variable
    /// `token_env` if there is one, and renders objects with `options`. It keeps the [`HALT`] and [`IN_FLIGHT`] files
    /// in `state_dir`. `state_time` is the time of the state's position.
    pub fn new(
        url: &str,
        token_env: Option<&str>,
        options: Options,
        state_dir: &Path,
        state_time: Option<Timestamp>,
    ) -> Result<Self, QleverError> {
        let token = token_env
            .map(|name| {
                env::var(name)
                    .map(Token)
                    .map_err(|source| QleverError::Token {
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
            halt_file: state_dir.join(HALT),
            in_flight_file: state_dir.join(IN_FLIGHT),
            state_time,
        })
    }

    /// Sends `body`, and returns what QLever answers if it is a success.
    fn post(
        &self,
        content_type: &str,
        accept: &str,
        timeout: Option<Duration>,
        with_token: bool,
        body: &str,
    ) -> Result<String, QleverError> {
        let http = |source| QleverError::Http {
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
        if let (true, Some(Token(token))) = (with_token, &self.token) {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request.send(body).map_err(http)?;
        let status = response.status().as_u16();
        let answer = response.body_mut().read_to_string().map_err(http)?;
        if (200..300).contains(&status) {
            return Ok(answer);
        }
        Err(QleverError::Status {
            url: self.url.clone(),
            status,
            body: answer.chars().take(500).collect(),
        })
    }
}

impl Sink for QleverSink {
    type Error = QleverError;

    /// What the marker says: the state and revision of the last batch that went through, none if QLever has no marker.
    ///
    /// It is read by a query, which is sent without the token: QLever answers queries to anyone.
    ///
    /// If a request was on its way when the updater last stopped ([`IN_FLIGHT`]), QLever must have its batch as the
    /// marker, which means it was committed: the file is removed and the state goes on. If not, QLever may have part of
    /// it, so the updater halts (see [`HALT`]).
    ///
    /// An index with no marker is one that no batch has been applied to, and the state trusts it to be of the data the
    /// state is of. A state imported from another file than the index (another download of the planet, say) would then
    /// skip the diffs between them, so such an index must have the time of the state's data as its own (see
    /// `SAME_SOURCE_MILLIS`), or this fails.
    fn applied(&mut self) -> Result<Option<Applied>, QleverError> {
        let marker = self.marker()?;
        let Some(sent) = self.read_in_flight()? else {
            if marker.is_none() {
                self.check_source()?;
            }
            return Ok(marker);
        };
        if marker != Some(sent) {
            let marker = marker.map_or_else(|| "none".to_owned(), format_applied);
            let text = format!(
                "A request of {} was on its way to QLever when the updater stopped, and QLever's marker is {marker}: \
                 QLever may have part of it, or all, or none.\n",
                format_applied(sent)
            );
            self.halt(&text)?;
            self.clear_in_flight()?;
            return Err(QleverError::InFlight(text));
        }
        warn!(
            "A request of {} was on its way when the updater stopped, and QLever has it",
            format_applied(sent)
        );
        self.clear_in_flight()?;
        Ok(marker)
    }

    fn apply(&mut self, batch: &Batch<'_>) -> Result<(), QleverError> {
        let request = render_batch(batch, &self.options)?;
        let this = Applied {
            id: batch.id,
            revision: batch.revision,
            sequence: *batch.sequences.end(),
        };
        // Before the request, so a kill while it is on its way leaves the batch named
        write_durable(&self.in_flight_file, &format_applied(this))?;
        let failure = match self.post(
            "application/sparql-update",
            "*/*",
            Some(UPDATE_TIMEOUT),
            true,
            &request,
        ) {
            Ok(_) => None,
            Err(error) if !error.may_be_partial() => Some(error),
            // The answer may only have been lost: QLever has the batch if it has the marker
            Err(error) if self.marker().ok().flatten() == Some(this) => {
                warn!("QLever has revision {} though: {error}", batch.revision);
                None
            }
            Err(error) => {
                self.halt(&format!(
                    "A request of revision {} (state {}, diffs {:?}) failed and may have left part of itself in QLever: {error}\n",
                    batch.revision, batch.id, batch.sequences
                ))?;
                Some(error)
            }
        };
        // Left in place only if the halt file could not be written: the next start then halts
        self.clear_in_flight()?;
        if let Some(error) = failure {
            return Err(error);
        }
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

impl QleverSink {
    /// The marker in QLever, if it has one.
    fn marker(&self) -> Result<Option<Applied>, QleverError> {
        let result = self.post(
            "application/sparql-query",
            "text/tab-separated-values",
            None,
            false,
            &sparql::marker_query(),
        )?;
        sparql::parse_marker(&result).map_err(QleverError::Marker)
    }

    /// Fails unless the data in QLever is of the time the state is of.
    fn check_source(&self) -> Result<(), QleverError> {
        let wrong = |why: String| {
            QleverError::Source(format!(
                "{why}: the index was not made from the file the state was made from. Import both again from one file."
            ))
        };
        let state = self.state_time.ok_or_else(|| {
            wrong(
                "QLever has no marker, and the state does not record the time of its data"
                    .to_owned(),
            )
        })?;
        let result = self.post(
            "application/sparql-query",
            "text/tab-separated-values",
            None,
            false,
            &sparql::date_modified_query(),
        )?;
        match sparql::parse_date_modified(&result).map_err(QleverError::Marker)? {
            Some(index) if index.millis_since(state).abs() <= SAME_SOURCE_MILLIS => Ok(()),
            Some(index) => Err(wrong(format!(
                "QLever has no marker, and its data is of {index}, but the state's is of {state}"
            ))),
            None => Err(wrong(
                "QLever has no marker, and no time of its data (schema:dateModified)".to_owned(),
            )),
        }
    }

    /// The batch the [`IN_FLIGHT`] file names, if the file is there.
    fn read_in_flight(&self) -> Result<Option<Applied>, QleverError> {
        let path = &self.in_flight_file;
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(QleverError::File {
                    path: path.clone(),
                    source,
                });
            }
        };
        parse_applied(text.trim()).map(Some).map_err(|_| {
            QleverError::InFlight(format!(
                "{} is not `<state id>:<revision>:<sequence>`: {text:?}. Check QLever's data, and delete the file.",
                path.display()
            ))
        })
    }

    /// Removes the [`IN_FLIGHT`] file, if it is there.
    fn clear_in_flight(&self) -> Result<(), QleverError> {
        match fs::remove_file(&self.in_flight_file) {
            Err(source) if source.kind() != io::ErrorKind::NotFound => Err(QleverError::File {
                path: self.in_flight_file.clone(),
                source,
            }),
            _ => Ok(()),
        }
    }

    /// Writes the halt file: sending the batch again onto what QLever may have of it can bring back what it deleted or
    /// duplicate what it inserted, so `update` refuses to run until someone has looked.
    fn halt(&self, text: &str) -> Result<(), QleverError> {
        write_durable(&self.halt_file, text)
    }
}

/// Writes `text` to `path` so that a crash leaves the file either as it was or as written: to a temporary file that is
/// synced, then renamed over `path`, and the directory is synced.
fn write_durable(path: &Path, text: &str) -> Result<(), QleverError> {
    let file_error = |source| QleverError::File {
        path: path.to_owned(),
        source,
    };
    let temporary = path.with_extension("tmp");
    let write = || -> io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        fs::File::open(dir.unwrap_or_else(|| Path::new(".")))?.sync_all()
    };
    write().map_err(file_error)
}

/// Turns the changes of a batch into the SPARQL UPDATE request that brings QLever up to date with them.
pub fn render_batch(batch: &Batch<'_>, options: &Options) -> Result<String, StateStoreError> {
    let lookup = StateLookup::new(batch.reader);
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
        sequence: *batch.sequences.end(),
    });
    Ok(update.to_sparql())
}

/// What rendering needs to know besides the object: node locations and the nodes of ways, from the state as it is
/// after the batch, or as a snapshot of it is.
pub(crate) struct StateLookup<'a> {
    reader: &'a Reader<'a>,
    /// The first read of the state that failed: [`Lookup`] has no way to say so, and a thing it cannot find is only
    /// missing, which leaves out a geometry, but one it could not read aborts the batch.
    error: RefCell<Option<StateStoreError>>,
}

impl<'a> StateLookup<'a> {
    pub(crate) fn new(reader: &'a Reader<'a>) -> Self {
        Self {
            reader,
            error: RefCell::new(None),
        }
    }

    /// Runs a rendering that reads through this lookup, and fails if a read of the state did.
    pub(crate) fn read<T>(&self, render: impl FnOnce(&Self) -> T) -> Result<T, StateStoreError> {
        let rendered = render(self);
        match self.error.take() {
            Some(e) => Err(e),
            None => Ok(rendered),
        }
    }
}

impl Lookup for StateLookup<'_> {
    fn node(&self, id: i64) -> Option<Location> {
        self.reader.location(id).unwrap_or_else(|e| {
            self.error.borrow_mut().get_or_insert(e);
            None
        })
    }

    fn way_nodes(&self, id: i64) -> Option<Cow<'_, [i64]>> {
        match self.reader.ways(&[id]) {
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
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use tempfile::TempDir;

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
            halt_file: PathBuf::from("halted"),
            in_flight_file: PathBuf::from("in-flight"),
            state_time: None,
        };
        let shown = format!("{sink:?}");
        assert!(!shown.contains("secret-value"), "{shown}");
        assert!(shown.contains("Token(..)"), "{shown}");
    }

    #[test]
    fn a_missing_token_variable_is_an_error_that_names_it() {
        let err = QleverSink::new(
            "http://x/",
            Some("OSM2RDF_NO_SUCH_TOKEN"),
            OPTIONS,
            Path::new("."),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("OSM2RDF_NO_SUCH_TOKEN"), "{err}");
    }

    fn answered(status: u16) -> QleverError {
        QleverError::Status {
            url: String::new(),
            status,
            body: String::new(),
        }
    }

    #[test]
    fn only_a_failure_that_may_have_applied_something_halts() {
        for status in [400, 404, 408, 409, 413, 429, 500, 502, 503, 504] {
            assert!(answered(status).may_be_partial(), "{status}");
        }
        for status in [401, 403] {
            assert!(!answered(status).may_be_partial(), "{status}");
        }
        let http = |source| QleverError::Http {
            url: String::new(),
            source,
        };
        assert!(http(ureq::Error::Timeout(ureq::Timeout::Global)).may_be_partial());
        assert!(!http(ureq::Error::ConnectionFailed).may_be_partial());
        assert!(!http(ureq::Error::HostNotFound).may_be_partial());
        assert!(!QleverError::Marker(String::new()).may_be_partial());
    }

    /// A QLever that answers `answers.len()` requests, each with the next answer (a TSV result for a query), and
    /// records their bodies.
    fn fake_qlever(
        answers: Vec<&'static str>,
    ) -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&bodies);
        let server = thread::spawn(move || {
            for answer in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(body).unwrap());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                reader.into_inner().write_all(response.as_bytes()).unwrap();
            }
        });
        (url, bodies, server)
    }

    const SENT: Applied = Applied {
        id: 7,
        revision: 3,
        sequence: 30,
    };

    /// A sink for `url` with a state directory in which a request of [`SENT`] was on its way.
    fn killed_in_flight(url: &str) -> (QleverSink, TempDir) {
        let dir = TempDir::new().unwrap();
        let sink = QleverSink::new(url, None, OPTIONS, dir.path(), None).unwrap();
        write_durable(&sink.in_flight_file, &format_applied(SENT)).unwrap();
        (sink, dir)
    }

    #[test]
    fn a_request_in_flight_that_qlever_has_is_not_sent_again() {
        let (url, bodies, server) = fake_qlever(vec!["?m\n\"7:3:30\"\n"]);
        let (mut sink, dir) = killed_in_flight(&url);
        assert_eq!(sink.applied().unwrap(), Some(SENT));
        server.join().unwrap();
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "only the marker is asked for"
        );
        assert!(!dir.path().join(IN_FLIGHT).exists());
        assert!(!dir.path().join(HALT).exists());
    }

    #[test]
    fn a_request_in_flight_that_qlever_does_not_have_halts_without_a_request() {
        for marker in ["?m\n\"7:2:20\"\n", "?m\n"] {
            let (url, bodies, server) = fake_qlever(vec![marker]);
            let (mut sink, dir) = killed_in_flight(&url);
            let error = sink.applied().unwrap_err();
            server.join().unwrap();
            assert!(matches!(error, QleverError::InFlight(_)), "{error}");
            let halt = fs::read_to_string(dir.path().join(HALT)).unwrap();
            assert!(halt.contains("7:3:30"), "{halt}");
            let bodies = bodies.lock().unwrap();
            assert!(bodies.iter().all(|b| b.contains("SELECT")), "{bodies:?}");
            assert_eq!(bodies.len(), 1);
            // So that a restart after the operator deleted the halt file does not halt again for the same request
            assert!(!dir.path().join(IN_FLIGHT).exists());
        }
    }

    #[test]
    fn without_a_request_in_flight_the_marker_is_what_applied_says() {
        let (url, _, server) = fake_qlever(vec!["?m\n\"7:2:20\"\n"]);
        let dir = TempDir::new().unwrap();
        let mut sink = QleverSink::new(&url, None, OPTIONS, dir.path(), None).unwrap();
        let marker = sink.applied().unwrap().unwrap();
        server.join().unwrap();
        assert_eq!((marker.revision, marker.sequence), (2, 20));
    }

    /// What `applied` makes of an index with no marker, whose data has the time `index` (a TSV result), for a state of
    /// `state`.
    fn applied_without_a_marker(
        index: &'static str,
        state: Option<Timestamp>,
    ) -> Result<Option<Applied>, QleverError> {
        // A state with no time is refused before the index is asked for its
        let answers = if state.is_some() {
            vec!["?m\n", index]
        } else {
            vec!["?m\n"]
        };
        let (url, _, server) = fake_qlever(answers);
        let dir = TempDir::new().unwrap();
        let mut sink = QleverSink::new(&url, None, OPTIONS, dir.path(), state).unwrap();
        let applied = sink.applied();
        server.join().unwrap();
        applied
    }

    #[test]
    fn an_index_with_no_marker_must_be_of_the_data_of_the_state() {
        let state = Timestamp::from_secs(1_388_534_400); // 2014-01-01T00:00:00Z
        let at = |index| applied_without_a_marker(index, Some(state));
        assert_eq!(at("?d\n\"2014-01-01T00:00:00\"\n").unwrap(), None);
        // The newest object is a few hours older than the state's time, as in a quiet extract
        assert_eq!(at("?d\n\"2013-12-31T20:00:00\"\n").unwrap(), None);
        for other in [
            "?d\n\"2013-12-01T00:00:00\"\n",
            "?d\n\"2014-02-01T00:00:00\"\n",
            "?d\n",
        ] {
            let error = at(other).unwrap_err();
            assert!(matches!(error, QleverError::Source(_)), "{other}: {error}");
            assert!(error.to_string().contains("Import both again"), "{error}");
        }
        let error = applied_without_a_marker("", None).unwrap_err();
        assert!(matches!(error, QleverError::Source(_)), "{error}");
    }
}
