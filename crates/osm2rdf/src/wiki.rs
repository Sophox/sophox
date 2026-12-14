//! The OSM wiki's own Wikibase (the data items and properties, `osmd:` and friends) in QLever: `osm2rdf wiki`.
//!
//! The wiki serves every entity as Turtle in the standard Wikibase RDF form (`Special:EntityData/Q5.ttl`). Sophox's
//! old data had the same triples with `http://` for the namespaces of the entity, its statements, references, values and
//! properties (the wiki's concept URI was `http://` then; see `sparql-proxy`'s prefixes), while the wiki now says
//! `https://`. [`rewrite`] puts `http://` back, so existing queries keep working.
//!
//! * The **cache** (`--dir`) has one file per entity, `entities/Q5.2976943.ttl` (the id and the revision), and `wiki.ttl`,
//!   all of them in one file with one prefix block, which `scripts/build-index.sh` feeds into every new index.
//! * `wiki sync` brings the cache to what the wiki has now: it lists the pages (with their revisions), downloads the new
//!   and changed ones, and removes the gone. It does not touch QLever. The first import runs it.
//! * `wiki follow` does that, then polls `recentchanges` and keeps QLever current with one SPARQL UPDATE per batch of
//!   changed entities. The update deletes everything of an entity (the item, its statements, the references and values
//!   no other entity uses, its `Special:EntityData` and page triples) and inserts the new Turtle, so applying it again
//!   gives the same data. What QLever has is read back from the `schema:version` of each entity's dataset node and
//!   compared with the cache ("reconcile": at the start, after any failure, and every 10 polls), so a
//!   new index (made from `wiki.ttl` some time ago), a failed request or a restarted QLever need no marker.
//!
//! A wiki that cannot be reached is logged and tried again; it never stops anything else.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use clap::Args;
use log::{info, warn};
use serde_json::Value;
use ureq::Agent;

/// The API of the OSM wiki.
pub const DEFAULT_API_URL: &str = "https://wiki.openstreetmap.org/w/api.php";
/// The environment variable that sets the API, for `sync` and `follow`: unset is the OSM wiki, `off` or empty disables.
pub const API_ENV: &str = "WIKI_API_URL";
/// The environment variable that overrides the User-Agent.
pub const USER_AGENT_ENV: &str = "WIKI_USER_AGENT";
/// How many polls (of a minute) pass between two comparisons of QLever with the cache.
const RECONCILE_EVERY: u32 = 10;
/// How many polls pass between two full listings of the wiki, which find what `recentchanges` did not.
const FULL_SYNC_EVERY: u32 = 24 * 60;
/// Entities per request that only inserts (entities QLever does not have): the insert is cheap.
const FRESH_BATCH: usize = 500;
/// Entities per request that replaces or deletes: each costs a dozen DELETE operations, each of which takes about half
/// a second on a big index even when it matches nothing, and a request has QLever's timeout.
const REPLACE_BATCH: usize = 5;
/// The timeout asked of QLever for an update (the access token allows more than the 120 s of a query).
const UPDATE_TIMEOUT: &str = "600s";
/// Parallel downloads.
/// The subject of the time of the wiki data (`schema:dateModified`), as `https://www.openstreetmap.org` is for the OSM
/// data: the GUI shows how old it is next to the OSM one.
const FRESHNESS_ROOT: &str = "https://wiki.openstreetmap.org";
const THREADS: usize = 4;
const ITEM_NS: &str = "120";
const PROPERTY_NS: &str = "122";

/// The namespaces whose `https://` the wiki writes and Sophox's data has as `http://`.
const HTTP_NAMESPACES: [&str; 5] = [
    "wiki.openstreetmap.org/entity/",
    "wiki.openstreetmap.org/prop/",
    "wiki.openstreetmap.org/reference/",
    "wiki.openstreetmap.org/value/",
    "wiki.openstreetmap.org/wiki/Special:EntityData/",
];
const SKOLEM: &str = "http://wiki.openstreetmap.org/skolem/";
const COMPLEMENT: &str = "http://www.w3.org/2002/07/owl#complementOf";
const NAMESPACE: &str = "http://wiki.openstreetmap.org/";
/// Subjects of a property's own: `prop/P1`, `prop/direct/P1`, ... (the id is added).
const PROPERTY_FORMS: [&str; 13] = [
    "prop/",
    "prop/direct/",
    "prop/direct-normalized/",
    "prop/statement/",
    "prop/statement/value/",
    "prop/statement/value-normalized/",
    "prop/qualifier/",
    "prop/qualifier/value/",
    "prop/qualifier/value-normalized/",
    "prop/reference/",
    "prop/reference/value/",
    "prop/reference/value-normalized/",
    "prop/novalue/",
];
const ENTITY: &str = "http://wiki.openstreetmap.org/entity/";
const STATEMENT: &str = "http://wiki.openstreetmap.org/entity/statement/";
const VALUE: &str = "http://wiki.openstreetmap.org/value/";
const DATA: &str = "http://wiki.openstreetmap.org/wiki/Special:EntityData/";
const ABOUT: &str = "http://schema.org/about";
const VERSION: &str = "http://schema.org/version";
const DERIVED: &str = "http://www.w3.org/ns/prov#wasDerivedFrom";

#[derive(Args, Debug)]
pub struct WikiArgs {
    #[command(subcommand)]
    pub cmd: WikiCommand,
}

#[derive(clap::Subcommand, Debug)]
pub enum WikiCommand {
    /// Bring the cache to what the wiki has now (no QLever): download what is new or changed, remove what is gone.
    Sync(SyncArgs),
    /// Sync, then keep the cache and QLever current from the wiki's recent changes, until stopped.
    Follow(FollowArgs),
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// The cache directory: entities/ and wiki.ttl.
    #[arg(long, value_name = "dir")]
    pub dir: PathBuf,
    /// The wiki's API. Default: the environment variable WIKI_API_URL, else the OSM wiki; `off` or an empty one
    /// disables the command (it does nothing and succeeds).
    #[arg(long, value_name = "url")]
    pub api_url: Option<String>,
}

#[derive(Args, Debug)]
pub struct FollowArgs {
    #[command(flatten)]
    pub sync: SyncArgs,
    /// The SPARQL endpoint of QLever that takes the updates.
    #[arg(long, value_name = "url")]
    pub sparql_url: String,
    /// The environment variable with the access token of QLever.
    #[arg(long, value_name = "name")]
    pub access_token_env: Option<String>,
    /// Seconds between two polls of the wiki's recent changes.
    #[arg(long, value_name = "seconds", default_value = "60")]
    pub interval: u64,
}

/// The API to use: the flag, else the environment, else the default; none if it is disabled.
fn api_url(flag: Option<&str>) -> Option<String> {
    let url = match flag {
        Some(url) => url.to_owned(),
        None => std::env::var(API_ENV).unwrap_or_else(|_| DEFAULT_API_URL.to_owned()),
    };
    let url = url.trim();
    (!url.is_empty() && !url.eq_ignore_ascii_case("off")).then(|| url.to_owned())
}

pub fn run(args: &WikiArgs) -> anyhow::Result<()> {
    match &args.cmd {
        WikiCommand::Sync(args) => {
            let Some(api) = api_url(args.api_url.as_deref()) else {
                info!("wiki: disabled ({API_ENV})");
                return Ok(());
            };
            let (wiki, cache) = (Wiki::new(&api), Cache::open(&args.dir)?);
            sync(&wiki, &cache)?;
            Ok(())
        }
        WikiCommand::Follow(args) => follow(args),
    }
}

/// The User-Agent of the requests: the environment variable `WIKI_USER_AGENT`, else a name with the project's URL, so
/// that the wiki's operators can see who is asking.
fn user_agent() -> String {
    std::env::var(USER_AGENT_ENV)
        .ok()
        .filter(|ua| !ua.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "sophox-osm2rdf-wiki/{} (+https://github.com/Sophox/sophox)",
                env!("CARGO_PKG_VERSION")
            )
        })
}

/// The wiki's API.
struct Wiki {
    agent: Agent,
    api: String,
    index: String,
}

impl Wiki {
    fn new(api: &str) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(120)))
            .user_agent(user_agent())
            .build();
        let index = match api.strip_suffix("api.php") {
            Some(base) => format!("{base}index.php"),
            None => api.to_owned(),
        };
        Self {
            agent: config.into(),
            api: api.to_owned(),
            index,
        }
    }

    /// One request of the API, with the parameters `cont` of a `continue` after those of `params`.
    fn get_json(
        &self,
        params: &[(&str, &str)],
        cont: &[(String, String)],
    ) -> anyhow::Result<Value> {
        let mut request = self
            .agent
            .get(&self.api)
            .query("action", "query")
            .query("format", "json")
            .query("formatversion", "2");
        for (k, v) in params.iter().copied() {
            request = request.query(k, v);
        }
        for (k, v) in cont {
            request = request.query(k, v);
        }
        let mut response = request.call().context("the wiki's API")?;
        if response.status().as_u16() != 200 {
            bail!("the wiki's API answered {}", response.status());
        }
        let json: Value = serde_json::from_str(&response.body_mut().read_to_string()?)
            .context("the API's JSON")?;
        if let Some(error) = json.get("error") {
            bail!("the wiki's API: {error}");
        }
        Ok(json)
    }

    /// The answers of an API query, following its `continue`.
    fn query(&self, params: &[(&str, &str)]) -> anyhow::Result<Vec<Value>> {
        let (mut answers, mut cont) = (Vec::new(), Vec::new());
        loop {
            let json = self.get_json(params, &cont)?;
            cont = json
                .get("continue")
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            answers.push(json);
            if cont.is_empty() {
                return Ok(answers);
            }
        }
    }

    /// Every item and property with its latest revision.
    fn list(&self) -> anyhow::Result<BTreeMap<String, u64>> {
        let mut all = BTreeMap::new();
        for ns in [ITEM_NS, PROPERTY_NS] {
            let params = [
                ("generator", "allpages"),
                ("gapnamespace", ns),
                ("gaplimit", "500"),
                ("prop", "info"),
            ];
            for answer in self.query(&params)? {
                for page in answer["query"]["pages"].as_array().into_iter().flatten() {
                    let (Some(title), Some(rev)) =
                        (page["title"].as_str(), page["lastrevid"].as_u64())
                    else {
                        continue;
                    };
                    if let Some(id) = entity_id(title) {
                        all.insert(id, rev);
                    }
                }
            }
        }
        Ok(all)
    }

    /// The entities that changed (or were deleted or moved) since `since`, each with the revision of its newest edit
    /// (none for a deletion or move, which are to be looked at), and the time of the newest change. `since` is
    /// inclusive, so the caller skips what it has.
    fn changes(&self, since: Option<&str>, since_rcid: u64) -> anyhow::Result<Seen> {
        let ns = format!("{ITEM_NS}|{PROPERTY_NS}");
        let mut params = vec![
            ("list", "recentchanges"),
            ("rcnamespace", ns.as_str()),
            ("rcprop", "title|timestamp|ids"),
            ("rctype", "edit|new|log"),
            ("rclimit", "500"),
        ];
        if let Some(since) = since {
            params.extend([("rcdir", "newer"), ("rcstart", since)]);
        }
        let (mut ids, mut newest) = (BTreeMap::new(), (since.map(str::to_owned), since_rcid));
        for answer in self.query(&params)? {
            for change in answer["query"]["recentchanges"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let (time, rcid) = (
                    change["timestamp"].as_str().map(str::to_owned),
                    change["rcid"].as_u64().unwrap_or(0),
                );
                // `since` is inclusive: a change that has been processed (the newest one is, at each poll) is not again
                let done = time.as_deref() == since && rcid <= since_rcid;
                newest = newest.max((time, rcid));
                let Some(id) = change["title"]
                    .as_str()
                    .and_then(entity_id)
                    .filter(|_| !done)
                else {
                    continue;
                };
                let rev = match (change["type"].as_str(), change["revid"].as_u64()) {
                    (Some("log"), _) | (_, None | Some(0)) => None,
                    (_, rev) => rev,
                };
                let known = ids.entry(id).or_insert(rev);
                *known = match (*known, rev) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
        }
        Ok((ids, newest.0, newest.1))
    }

    /// The time of the newest change of the wiki, if any (a start for `changes`): one request, whatever `continue` says.
    fn newest_change(&self) -> anyhow::Result<Option<String>> {
        let ns = format!("{ITEM_NS}|{PROPERTY_NS}");
        let params = [
            ("list", "recentchanges"),
            ("rcnamespace", ns.as_str()),
            ("rcprop", "timestamp"),
            ("rclimit", "1"),
        ];
        let answer = self.get_json(&params, &[])?;
        Ok(answer["query"]["recentchanges"][0]["timestamp"]
            .as_str()
            .map(str::to_owned))
    }

    /// The Turtle of an entity, cleaned (see [`clean`]), or none if the wiki no longer has it. A request that fails is
    /// made again, up to three times.
    fn entity(&self, id: &str) -> anyhow::Result<Option<String>> {
        let mut attempt = 0;
        loop {
            match self.fetch(id) {
                Err(error) if attempt < 3 => {
                    attempt += 1;
                    warn!("wiki: {error:#}; attempt {} of 4", attempt + 1);
                    thread::sleep(Duration::from_secs(attempt));
                }
                other => return other,
            }
        }
    }

    /// The `dump` flavor leaves out the labels of other entities and the blank-node restrictions of the full one.
    fn fetch(&self, id: &str) -> anyhow::Result<Option<String>> {
        let mut response = self
            .agent
            .get(&self.index)
            .query("title", format!("Special:EntityData/{id}.ttl"))
            .query("flavor", "dump")
            .call()
            .with_context(|| format!("downloading {id}"))?;
        match response.status().as_u16() {
            200 => {}
            404 | 410 => return Ok(None),
            status => bail!("the wiki answered {status} for {id}"),
        }
        let ttl = clean(&rewrite(&response.body_mut().read_to_string()?), id);
        // A redirect (a merged item) answers with the target's data
        Ok(ttl.contains(&format!("data:{id} ")).then_some(ttl))
    }
}

/// The Turtle of entity `id` as QLever is to have it: with no triples about other entities (the wiki's full flavor has
/// their labels, and nothing of ours would delete them), and with the blank nodes (the "no value" restrictions of
/// properties) given IRIs made of the entity and the node's own label, since QLever makes a new blank node of each
/// one it is sent, and an update applied twice would have two copies. [`update_request`] deletes them by what owns them.
fn clean(ttl: &str, id: &str) -> String {
    let mut out = String::new();
    for block in ttl.split("\n\n") {
        let block = block.trim_matches('\n');
        let subject = block
            .lines()
            .find(|line| !line.starts_with("@prefix"))
            .and_then(|line| line.split_whitespace().next())
            .unwrap_or_default();
        let foreign = subject.strip_prefix("wd:").is_some_and(|local| local != id);
        if block.is_empty() || foreign {
            continue;
        }
        for line in block.lines() {
            out.push_str(&if line.contains('"') {
                line.to_owned()
            } else {
                skolemize(line, id)
            });
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

/// `_:label` as `<…/skolem/ID/label>`.
fn skolemize(line: &str, id: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find("_:") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        let end = tail
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(tail.len());
        let _ = write!(out, "<{SKOLEM}{id}/{}>", &tail[..end]);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `Item:Q5` is `Q5`; anything else is not an entity.
fn entity_id(title: &str) -> Option<String> {
    let id = title.rsplit(':').next()?;
    let digits = id.strip_prefix(['Q', 'P'])?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_owned())
}

/// The Turtle with the namespaces of the old Sophox data (`http://`; see the [module](self)).
pub fn rewrite(ttl: &str) -> String {
    let mut ttl = ttl.to_owned();
    for namespace in HTTP_NAMESPACES {
        ttl = ttl.replace(
            &format!("<https://{namespace}"),
            &format!("<http://{namespace}"),
        );
    }
    ttl
}

/// The revision a Turtle says it is of (the `schema:version` of its dataset node), 0 if it does not.
fn revision(ttl: &str) -> u64 {
    ttl.lines()
        .find_map(|line| line.trim().strip_prefix("schema:version \""))
        .and_then(|rest| rest.split('"').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// The cache directory.
struct Cache {
    dir: PathBuf,
}

impl Cache {
    fn open(dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(dir.join("entities"))
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    fn file(&self, id: &str, rev: u64) -> PathBuf {
        self.dir.join("entities").join(format!("{id}.{rev}.ttl"))
    }

    /// The entities in the cache, with their revisions.
    fn revisions(&self) -> anyhow::Result<BTreeMap<String, u64>> {
        let mut all = BTreeMap::new();
        for entry in fs::read_dir(self.dir.join("entities"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let parts: Vec<&str> = name.split('.').collect();
            if let [id, rev, "ttl"] = parts[..]
                && let (Some(_), Ok(rev)) = (entity_id(id), rev.parse::<u64>())
            {
                let newest = all.entry(id.to_owned()).or_insert(rev);
                *newest = (*newest).max(rev);
            }
        }
        Ok(all)
    }

    fn read(&self, id: &str, rev: u64) -> anyhow::Result<String> {
        let path = self.file(id, rev);
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    }

    /// Replaces what the cache has of `id` (none, if `ttl` is none).
    fn put(&self, id: &str, ttl: Option<&str>) -> anyhow::Result<()> {
        let new = ttl.map(|ttl| (revision(ttl), ttl));
        if let Some((rev, ttl)) = new {
            let path = self.file(id, rev);
            write_atomic(&path, ttl)?;
        }
        let keep = new.map(|n| self.file(id, n.0));
        for entry in fs::read_dir(self.dir.join("entities"))? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.starts_with(&format!("{id}.")) && Some(&path) != keep.as_ref() {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// Writes `wiki.ttl`: every entity, with one prefix block.
    fn assemble(&self) -> anyhow::Result<()> {
        let (mut prefixes, mut body) = (BTreeSet::new(), String::new());
        for (id, rev) in self.revisions()? {
            for line in self.read(&id, rev)?.lines() {
                if line.starts_with("@prefix") {
                    prefixes.insert(line.to_owned());
                } else {
                    body.push_str(line);
                    body.push('\n');
                }
            }
        }
        let mut text = String::new();
        for prefix in prefixes {
            text.push_str(&prefix);
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&body);
        write_atomic(&self.dir.join("wiki.ttl"), &text)
    }
}

fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))
}

/// The entities of the wiki's recent changes with the revision of their newest edit (none: to be looked at), and the
/// time of the newest change.
type Seen = (BTreeMap<String, Option<u64>>, Option<String>, u64);

/// A change of the cache: the entity and its new Turtle, none if it is gone.
type Change = (String, Option<String>);

/// Downloads `ids` in parallel, at most [`THREADS`] at a time over reused connections, and puts each into the cache
/// as it arrives (so that a run that is killed has not lost what it did, and the next one skips it). With `keep`, the
/// changes are returned too. Those that could not be downloaded are counted.
fn download(wiki: &Wiki, cache: &Cache, ids: &[String], keep: bool) -> (Vec<Change>, usize) {
    let (next, done, failed) = (
        AtomicUsize::new(0),
        Mutex::new(Vec::new()),
        AtomicUsize::new(0),
    );
    let finished = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..THREADS.min(ids.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(id) = ids.get(i) else { return };
                    match wiki.entity(id).and_then(|ttl| {
                        cache.put(id, ttl.as_deref())?;
                        Ok(ttl)
                    }) {
                        Ok(ttl) if keep => done.lock().unwrap().push((id.clone(), ttl)),
                        Ok(_) => {}
                        Err(error) => {
                            warn!("wiki: {error:#}");
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let n = finished.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_multiple_of(1000) {
                        info!("wiki: {n} of {} entities done", ids.len());
                    }
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort();
    (done, failed.into_inner())
}

/// Brings the cache to the wiki's list of pages: what is new or has another revision than the cache's is downloaded
/// (each file as it arrives), what is gone is removed, and `wiki.ttl` is written. Returns the number of entities
/// that changed. A download that failed is an error after the rest is in the cache.
fn sync(wiki: &Wiki, cache: &Cache) -> anyhow::Result<usize> {
    let (wanted, have) = (wiki.list()?, cache.revisions()?);
    let mut todo: Vec<String> = wanted
        .iter()
        .filter(|(id, rev)| have.get(*id) != Some(rev))
        .map(|(id, _)| id.clone())
        .collect();
    let gone: Vec<String> = have
        .keys()
        .filter(|id| !wanted.contains_key(*id))
        .cloned()
        .collect();
    info!(
        "wiki: {} entities, {} to download, {} to remove",
        wanted.len(),
        todo.len(),
        gone.len()
    );
    todo.extend(gone);
    let (_, failed) = download(wiki, cache, &todo, false);
    if !todo.is_empty() || !cache.dir.join("wiki.ttl").exists() {
        cache.assemble()?;
    }
    if failed > 0 {
        bail!("{failed} entities could not be downloaded; run it again");
    }
    Ok(todo.len())
}

/// The SPARQL UPDATE that replaces the entities of `changes` in QLever, all of which it has.
pub fn update_request(changes: &[Change]) -> String {
    update_request_for(changes, &|_| true)
}

/// The SPARQL UPDATE for `changes`, which for an entity that `exists` in QLever deletes what it has first. An entity that
/// does not exist is only inserted. The deletes of values (shared nodes, which the wiki's data has none of today) are
/// left out for an entity whose new Turtle has no value in it (one that is deleted always has them).
pub fn update_request_for(changes: &[Change], exists: &dyn Fn(&str) -> bool) -> String {
    let mut request = String::new();
    for (id, ttl) in changes {
        if ttl.is_some() && !exists(id) {
            continue;
        }
        let valued = ttl.as_deref().is_none_or(|ttl| ttl.contains(VALUE));
        let owned = format!("FILTER(STRSTARTS(STR(?st), \"{STATEMENT}{id}-\"))");
        let item = format!("<{ENTITY}{id}> ?pp ?st . {owned}");
        let other =
            format!("?s2 <{DERIVED}> ?r . FILTER(!STRSTARTS(STR(?s2), \"{STATEMENT}{id}-\"))");
        // A value is shared when something that is not a reference of this entity has it. (A `FILTER(?x != ?r)` in
        // the inner pattern does not do: QLever does not give it the outer `?r`; this form uses only `?v`.)
        let shared = format!(
            "?x ?y ?v . FILTER NOT EXISTS {{ ?s1 <{DERIVED}> ?x . FILTER(STRSTARTS(STR(?s1), \"{STATEMENT}{id}-\")) }}"
        );
        let in_value = format!("FILTER(STRSTARTS(STR(?v), \"{VALUE}\"))");
        if valued {
            // Values of the statements and qualifiers that no one else (but a reference) has
            let _ = writeln!(
                request,
                "DELETE {{ ?v ?p ?o }} WHERE {{ {item} ?st ?q ?v . {in_value} ?v ?p ?o . \
                 FILTER NOT EXISTS {{ ?x ?y ?v . FILTER(!STRSTARTS(STR(?x), \"{STATEMENT}{id}-\")) }} }} ;"
            );
            // Values of the references that no other entity uses
            let _ = writeln!(
                request,
                "DELETE {{ ?v ?p ?o }} WHERE {{ {item} ?st <{DERIVED}> ?r . ?r ?q ?v . {in_value} ?v ?p ?o . \
                 FILTER NOT EXISTS {{ {other} }} FILTER NOT EXISTS {{ {shared} }} }} ;"
            );
        }
        // The references, the statements, the item, its pages
        let _ = writeln!(
            request,
            "DELETE {{ ?r ?p ?o }} WHERE {{ {item} ?st <{DERIVED}> ?r . ?r ?p ?o . FILTER NOT EXISTS {{ {other} }} }} ;"
        );
        let _ = writeln!(
            request,
            "DELETE {{ ?st ?p ?o }} WHERE {{ {item} ?st ?p ?o }} ;"
        );
        let _ = writeln!(
            request,
            "DELETE {{ <{ENTITY}{id}> ?p ?o }} WHERE {{ <{ENTITY}{id}> ?p ?o }} ;"
        );
        if id.starts_with('P') {
            // The forms of a property's id that are subjects of their own, and the restriction (a blank node) that
            // says "no value" by what it is the complement of
            let _ = writeln!(
                request,
                "DELETE {{ ?b ?p ?o }} WHERE {{ <{NAMESPACE}prop/novalue/{id}> <{COMPLEMENT}> ?b . ?b ?p ?o }} ;"
            );
            let forms: String = PROPERTY_FORMS
                .iter()
                .map(|form| format!(" <{NAMESPACE}{form}{id}>"))
                .collect();
            let _ = writeln!(
                request,
                "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{{forms} }} ?s ?p ?o }} ;"
            );
        }
        // Last: its version is what tells that the entity is in QLever (see `reconcile`)
        let _ = writeln!(
            request,
            "DELETE {{ ?d ?p ?o }} WHERE {{ ?d <{ABOUT}> <{ENTITY}{id}> . ?d ?p ?o }} ;"
        );
    }
    let (mut prefixes, mut body) = (BTreeSet::new(), String::new());
    for (_, ttl) in changes {
        for line in ttl.iter().flat_map(|ttl| ttl.lines()) {
            match line.strip_prefix("@prefix ") {
                Some(rest) => {
                    prefixes.insert(format!(
                        "PREFIX {}",
                        rest.trim_end_matches(" .").trim_end_matches('.')
                    ));
                }
                None => {
                    body.push_str(line);
                    body.push('\n');
                }
            }
        }
    }
    let mut head = String::new();
    for prefix in prefixes {
        head.push_str(&prefix);
        head.push('\n');
    }
    format!("{head}{request}INSERT DATA {{\n{body}}}\n")
}

/// Whether QLever's failure is one that a smaller request may avoid: a 429 (its answer to a timeout) or a timeout of ours.
/// `YYYY-MM-DDThh:mm:ssZ` of a time (after 1970), by the days-to-civil-date algorithm.
fn iso_time(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, rest) = (secs / 86400, secs % 86400);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The update that replaces the time of the wiki data.
fn freshness_request(now: SystemTime) -> String {
    format!(
        "PREFIX schema: <http://schema.org/>\nPREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n\
         DELETE WHERE {{ <{FRESHNESS_ROOT}> schema:dateModified ?old }};\n\
         INSERT DATA {{ <{FRESHNESS_ROOT}> schema:dateModified \"{}\"^^xsd:dateTime }}",
        iso_time(now)
    )
}

fn overloaded(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    text.contains("answered 429") || text.contains("timed out") || text.contains("timeout")
}

/// `changes` as those that QLever has not got, which are only inserted (in requests of [`FRESH_BATCH`]), and the others,
/// which have deletes ([`REPLACE_BATCH`] to a request).
fn split(changes: Vec<Change>, exists: &dyn Fn(&str) -> bool) -> (Vec<Change>, Vec<Change>) {
    changes
        .into_iter()
        .partition(|(id, ttl)| ttl.is_some() && !exists(id))
}

/// QLever, as the wiki follower uses it.
struct Qlever {
    agent: Agent,
    url: String,
    token: Option<String>,
}

impl Qlever {
    fn new(url: &str, token_env: Option<&str>) -> anyhow::Result<Self> {
        let token = token_env
            .map(|name| {
                std::env::var(name).with_context(|| format!("the environment variable {name}"))
            })
            .transpose()?;
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30 * 60)))
            .build();
        Ok(Self {
            agent: config.into(),
            url: url.to_owned(),
            token,
        })
    }

    fn post(
        &self,
        content_type: &str,
        accept: &str,
        body: &str,
        token: bool,
        timeout: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", content_type)
            .header("Accept", accept);
        if let (true, Some(timeout)) = (token, timeout) {
            request = request.query("timeout", timeout);
        }
        if let (true, Some(token)) = (token, &self.token) {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request
            .send(body)
            .with_context(|| format!("QLever at {}", self.url))?;
        let status = response.status().as_u16();
        let answer = response.body_mut().read_to_string()?;
        if !(200..300).contains(&status) {
            bail!(
                "QLever answered {status}: {}",
                answer.chars().take(300).collect::<String>()
            );
        }
        Ok(answer)
    }

    /// Sends `changes`, in requests of the sizes of [`split`]. `exists` says which entities QLever has.
    fn update_all(
        &self,
        changes: Vec<Change>,
        exists: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<()> {
        let (fresh, replaced) = split(changes, exists);
        for batch in fresh.chunks(FRESH_BATCH) {
            self.update(batch, exists)?;
        }
        for batch in replaced.chunks(REPLACE_BATCH) {
            self.update(batch, exists)?;
        }
        Ok(())
    }

    /// Records that the data is as current as the wiki is now: `schema:dateModified` of [`FRESHNESS_ROOT`].
    fn mark_fresh(&self) -> anyhow::Result<()> {
        let body = freshness_request(SystemTime::now());
        self.post("application/sparql-update", "*/*", &body, true, Some("60s"))
            .map(|_| ())
    }

    /// One request. If QLever answers that it is overloaded or timed out, it is sent as two halves, down to one entity.
    fn update(&self, changes: &[Change], exists: &dyn Fn(&str) -> bool) -> anyhow::Result<()> {
        let started = Instant::now();
        let body = update_request_for(changes, exists);
        let result = self.post(
            "application/sparql-update",
            "*/*",
            &body,
            true,
            Some(UPDATE_TIMEOUT),
        );
        match result {
            Ok(_) => {
                info!(
                    "wiki: update of {} entities ({} bytes) took {:.1} s",
                    changes.len(),
                    body.len(),
                    started.elapsed().as_secs_f64()
                );
                Ok(())
            }
            Err(error) if changes.len() > 1 && overloaded(&error) => {
                warn!(
                    "wiki: {error:#} after {:.1} s; sending {} entities as two requests",
                    started.elapsed().as_secs_f64(),
                    changes.len()
                );
                let (first, second) = changes.split_at(changes.len() / 2);
                self.update(first, exists)?;
                self.update(second, exists)
            }
            Err(error) => Err(error),
        }
    }

    /// The entities QLever has, with their revisions.
    fn revisions(&self) -> anyhow::Result<BTreeMap<String, u64>> {
        let query = format!(
            "SELECT ?d ?v WHERE {{ ?d <{VERSION}> ?v . FILTER(STRSTARTS(STR(?d), \"{DATA}\")) }}"
        );
        let answer = self.post(
            "application/sparql-query",
            "text/tab-separated-values",
            &query,
            false,
            None,
        )?;
        let mut all = BTreeMap::new();
        for line in answer.lines().skip(1) {
            let Some((d, v)) = line.split_once('\t') else {
                continue;
            };
            let id = d
                .trim_matches(['<', '>'])
                .rsplit('/')
                .next()
                .unwrap_or_default();
            let rev = v
                .trim_start_matches('"')
                .split('"')
                .next()
                .unwrap_or_default();
            if let (Some(id), Ok(rev)) = (entity_id(id), rev.parse()) {
                all.insert(id, rev);
            }
        }
        Ok(all)
    }
}

/// Makes QLever have what the cache has: the entities whose revisions differ or that it lacks are replaced, those it has
/// and the cache has not are deleted.
fn reconcile(cache: &Cache, qlever: &Qlever) -> anyhow::Result<usize> {
    let (have, theirs) = (cache.revisions()?, qlever.revisions()?);
    let mut changes: Vec<Change> = Vec::new();
    for (id, rev) in &have {
        if theirs.get(id) != Some(rev) {
            changes.push((id.clone(), Some(cache.read(id, *rev)?)));
        }
    }
    changes.extend(
        theirs
            .keys()
            .filter(|id| !have.contains_key(*id))
            .map(|id| (id.clone(), None)),
    );
    let n = changes.len();
    qlever.update_all(changes, &|id| theirs.contains_key(id))?;
    Ok(n)
}

/// The state of `follow`.
struct Follower {
    wiki: Wiki,
    cache: Cache,
    qlever: Qlever,
    /// The time of the newest change that has been applied to the cache; none before the first listing.
    since: Option<String>,
    /// The `rcid` of the newest change applied, at `since`.
    since_rcid: u64,
    /// Polls until the next reconcile, and until the next full listing.
    reconcile_in: u32,
    full_sync_in: u32,
    /// Whether `wiki.ttl` is older than the entity files.
    stale_ttl: bool,
}

impl Follower {
    /// One poll: the cache, then QLever. Failures set what makes the next one repair them.
    fn poll(&mut self) -> anyhow::Result<usize> {
        let mut changed = 0;
        let mut changes = Vec::new();
        if self.since.is_none() || self.full_sync_in == 0 {
            // The newest change before the listing, so that nothing between the two is missed
            let newest = self.wiki.newest_change()?;
            changed = sync(&self.wiki, &self.cache)?;
            self.since = newest;
            self.since_rcid = 0;
            self.full_sync_in = FULL_SYNC_EVERY;
            // What the listing changed is too much for requests: QLever is compared with the cache instead
            self.reconcile_in = 0;
            self.stale_ttl = false;
        } else {
            let (seen, newest, rcid) = self.wiki.changes(self.since.as_deref(), self.since_rcid)?;
            let have = self.cache.revisions()?;
            // `since` is inclusive: what the cache has already is not downloaded or sent again
            let ids: Vec<String> = seen
                .into_iter()
                .filter(|(id, rev)| rev.is_none_or(|rev| have.get(id).is_none_or(|h| *h < rev)))
                .map(|(id, _)| id)
                .collect();
            let (done, failed) = download(&self.wiki, &self.cache, &ids, true);
            if failed > 0 {
                bail!("{failed} entities could not be downloaded");
            }
            self.since = newest;
            self.since_rcid = rcid;
            changed += done.len();
            self.stale_ttl |= !done.is_empty();
            changes = done;
        }
        self.full_sync_in = self.full_sync_in.saturating_sub(1);
        if self.reconcile_in == 0 {
            self.reconcile_in = RECONCILE_EVERY;
            // wiki.ttl is only read by index builds: it is written when QLever is compared, not at each change
            if self.stale_ttl {
                self.cache.assemble()?;
                self.stale_ttl = false;
            }
            let n = reconcile(&self.cache, &self.qlever)?;
            info!("wiki: QLever compared with the cache, {n} entities replaced or deleted");
        } else {
            // Whether QLever has them is not known here: they are replaced, a few at a time
            self.qlever.update_all(changes, &|_| true)?;
            self.reconcile_in -= 1;
        }
        Ok(changed)
    }
}

fn follow(args: &FollowArgs) -> anyhow::Result<()> {
    let Some(api) = api_url(args.sync.api_url.as_deref()) else {
        info!("wiki: disabled ({API_ENV}); nothing to follow");
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    };
    let mut follower = Follower {
        wiki: Wiki::new(&api),
        cache: Cache::open(&args.sync.dir)?,
        qlever: Qlever::new(&args.sparql_url, args.access_token_env.as_deref())?,
        since: None,
        since_rcid: 0,
        reconcile_in: 0,
        full_sync_in: 0,
        stale_ttl: false,
    };
    info!("wiki: following {api}");
    loop {
        let started = Instant::now();
        match follower.poll() {
            Ok(n) => {
                if n > 0 {
                    info!("wiki: {n} entities changed");
                }
                // A poll that found nothing new is the proof that the data is current
                if let Err(error) = follower.qlever.mark_fresh() {
                    warn!("wiki: the time of the data was not written: {error:#}");
                }
            }
            Err(error) => {
                warn!("wiki: {error:#}; trying again");
                // Whatever reached QLever in part is repaired by comparing it with the cache
                follower.reconcile_in = 0;
            }
        }
        thread::sleep(Duration::from_secs(args.interval).saturating_sub(started.elapsed()));
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;

    /// A server that answers each request with `handler(method, target, body)`: a status and a body.
    fn serve(handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut parts = first.split(' ');
                let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
                let (status, text) = handler(method, target, &String::from_utf8(body).unwrap());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                reader.into_inner().write_all(response.as_bytes()).unwrap();
            }
        });
        url
    }

    fn turtle(id: &str, rev: u64, label: &str) -> String {
        format!(
            "@prefix wd: <https://wiki.openstreetmap.org/entity/> .\n\
             @prefix wds: <https://wiki.openstreetmap.org/entity/statement/> .\n\
             @prefix data: <https://wiki.openstreetmap.org/wiki/Special:EntityData/> .\n\
             @prefix schema: <http://schema.org/> .\n\
             @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
             \n\
             data:{id} a schema:Dataset ;\n\
             \tschema:about wd:{id} ;\n\
             \tschema:version \"{rev}\"^^xsd:integer .\n\
             \n\
             wd:{id} <https://wiki.openstreetmap.org/prop/direct/P1> \"{label}\" .\n\
             wds:{id}-abc <https://wiki.openstreetmap.org/prop/statement/P1> \"{label}\" .\n"
        )
    }

    /// A wiki with the items `Q1`, `Q2` and `Q3`; counts the downloads of entities.
    struct Fixture {
        items: Mutex<BTreeMap<String, (u64, String)>>,
        changes: Mutex<Vec<Value>>,
        downloads: AtomicUsize,
    }

    fn fixture_wiki() -> (Arc<Fixture>, Wiki) {
        let fixture = Arc::new(Fixture {
            items: Mutex::new(
                ["Q1", "Q2", "Q3"]
                    .iter()
                    .map(|id| (id.to_string(), (10, turtle(id, 10, "old"))))
                    .collect(),
            ),
            changes: Mutex::new(vec![
                serde_json::json!({"type": "edit", "title": "Item:Q3", "revid": 10, "rcid": 1, "timestamp": "2026-01-01T00:00:00Z"}),
            ]),
            downloads: AtomicUsize::new(0),
        });
        let f = Arc::clone(&fixture);
        let url = serve(move |_, target, _| {
            if target.contains("list=recentchanges") {
                // Like the wiki: the changes from `rcstart` on, itself included
                let start = target
                    .split("rcstart=")
                    .nth(1)
                    .map(|t| t.split('&').next().unwrap().replace("%3A", ":"));
                let mut changes = f.changes.lock().unwrap().clone();
                changes.retain(|c| {
                    start
                        .as_deref()
                        .is_none_or(|s| c["timestamp"].as_str().unwrap() >= s)
                });
                let body = serde_json::json!({"query": {"recentchanges": changes}});
                (200, body.to_string())
            } else if target.contains("generator=allpages") {
                let pages: Vec<Value> = if target.contains("gapnamespace=120") {
                    f.items
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(id, (rev, _))| {
                            serde_json::json!({"title": format!("Item:{id}"), "lastrevid": rev})
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (
                    200,
                    serde_json::json!({"query": {"pages": pages}}).to_string(),
                )
            } else if let Some(rest) = target
                .split("Special%3AEntityData%2F")
                .nth(1)
                .or_else(|| target.split("Special:EntityData/").nth(1))
            {
                let id = rest.split(".ttl").next().unwrap();
                f.downloads.fetch_add(1, Ordering::Relaxed);
                match f.items.lock().unwrap().get(id) {
                    Some((_, ttl)) => (200, ttl.clone()),
                    None => (404, String::new()),
                }
            } else {
                (400, target.to_owned())
            }
        });
        (fixture, Wiki::new(&format!("{url}/w/api.php")))
    }

    /// A QLever that records what it is sent and answers queries with `index`.
    fn fake_qlever(index: &'static str) -> (Qlever, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let url = serve(move |_, _, body| {
            if body.starts_with("SELECT") {
                return (200, index.to_owned());
            }
            recorded.lock().unwrap().push(body.to_owned());
            (200, String::new())
        });
        (Qlever::new(&url, None).unwrap(), seen)
    }

    #[test]
    fn the_namespaces_are_http_as_the_old_data_had_them() {
        let ttl = rewrite(&turtle("Q1", 1, "x"));
        assert!(ttl.contains("@prefix wd: <http://wiki.openstreetmap.org/entity/> ."));
        assert!(ttl.contains("<http://wiki.openstreetmap.org/prop/direct/P1>"));
        assert!(
            ttl.contains(
                "@prefix data: <http://wiki.openstreetmap.org/wiki/Special:EntityData/> ."
            )
        );
        // The pages stay https, as `osmt:` has them
        assert_eq!(
            rewrite("<https://wiki.openstreetmap.org/wiki/Area>"),
            "<https://wiki.openstreetmap.org/wiki/Area>"
        );
        assert_eq!(revision(&ttl), 1);
        assert_eq!(entity_id("Item:Q5").as_deref(), Some("Q5"));
        assert_eq!(entity_id("Property:P12").as_deref(), Some("P12"));
        assert_eq!(entity_id("Item:../x"), None);
    }

    #[test]
    fn a_sync_downloads_everything_once_and_makes_one_file_of_it() {
        let (fixture, wiki) = fixture_wiki();
        let dir = TempDir::new().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        assert_eq!(sync(&wiki, &cache).unwrap(), 3);
        assert_eq!(cache.revisions().unwrap().len(), 3);
        let all = fs::read_to_string(dir.path().join("wiki.ttl")).unwrap();
        assert_eq!(all.matches("@prefix wd:").count(), 1);
        assert!(all.contains("@prefix wd: <http://wiki.openstreetmap.org/entity/> ."));
        assert_eq!(all.matches("a schema:Dataset").count(), 3);

        // Nothing changed: nothing is downloaded
        assert_eq!(sync(&wiki, &cache).unwrap(), 0);
        assert_eq!(fixture.downloads.load(Ordering::Relaxed), 3);
        assert_eq!(
            fs::read_to_string(dir.path().join("wiki.ttl")).unwrap(),
            all
        );
    }

    #[test]
    fn a_changed_and_a_deleted_entity_replace_theirs_in_qlever_and_the_cache() {
        let (fixture, wiki) = fixture_wiki();
        let dir = TempDir::new().unwrap();
        let (qlever, seen) = fake_qlever("?d\t?v\n");
        let mut follower = Follower {
            wiki,
            cache: Cache::open(dir.path()).unwrap(),
            qlever,
            since: None,
            since_rcid: 0,
            reconcile_in: RECONCILE_EVERY,
            full_sync_in: 0,
            stale_ttl: false,
        };
        // The first poll lists everything; QLever is not compared yet
        assert_eq!(follower.poll().unwrap(), 3);
        assert_eq!(follower.since.as_deref(), Some("2026-01-01T00:00:00Z"));
        seen.lock().unwrap().clear();

        {
            let mut items = fixture.items.lock().unwrap();
            items.insert("Q2".into(), (11, turtle("Q2", 11, "new")));
            items.remove("Q3");
            let mut changes = fixture.changes.lock().unwrap();
            changes.push(serde_json::json!({"type": "edit", "title": "Item:Q2", "revid": 11, "rcid": 2, "timestamp": "2026-01-02T00:00:00Z"}));
            changes.push(serde_json::json!({"type": "log", "title": "Item:Q3", "revid": 0, "rcid": 3, "timestamp": "2026-01-02T00:00:01Z"}));
        }
        assert_eq!(follower.poll().unwrap(), 2);
        let revisions = follower.cache.revisions().unwrap();
        assert_eq!(revisions.get("Q2"), Some(&11));
        assert!(!revisions.contains_key("Q3"));
        assert!(!follower.cache.file("Q2", 10).exists());
        follower.cache.assemble().unwrap();
        assert!(
            !fs::read_to_string(dir.path().join("wiki.ttl"))
                .unwrap()
                .contains("Q3")
        );

        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "one request for the batch");
        let request = &requests[0];
        for id in ["Q2", "Q3"] {
            assert!(
                request.contains(&format!("DELETE {{ <{ENTITY}{id}> ?p ?o }}")),
                "{id} is deleted"
            );
        }
        assert!(request.contains("PREFIX wd: <http://wiki.openstreetmap.org/entity/>"));
        let insert = request.split("INSERT DATA").nth(1).unwrap();
        assert!(insert.contains("schema:version \"11\"") && insert.contains("\"new\""));
        assert!(!insert.contains("Q3") && !insert.contains("@prefix"));

        // Polled again with the same changes (a real wiki returns the newest one again, `rcstart` being inclusive): nothing
        // is downloaded or sent again, not even the deletion
        let before = fixture.downloads.load(Ordering::Relaxed);
        seen.lock().unwrap().clear();
        follower.poll().unwrap();
        assert_eq!(fixture.downloads.load(Ordering::Relaxed), before);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn what_qlever_has_wrong_is_replaced_or_deleted_by_comparing_it_with_the_cache() {
        let (_, wiki) = fixture_wiki();
        let dir = TempDir::new().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        sync(&wiki, &cache).unwrap();
        // QLever has Q1 as the cache does, Q2 older, no Q3, and Q9, which the wiki does not have
        let index = "?d\t?v\n<http://wiki.openstreetmap.org/wiki/Special:EntityData/Q1>\t\"10\"^^<http://www.w3.org/2001/XMLSchema#integer>\n\
                     <http://wiki.openstreetmap.org/wiki/Special:EntityData/Q2>\t\"9\"^^<http://www.w3.org/2001/XMLSchema#integer>\n\
                     <http://wiki.openstreetmap.org/wiki/Special:EntityData/Q9>\t\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>\n";
        let (qlever, seen) = fake_qlever(index);
        assert_eq!(reconcile(&cache, &qlever).unwrap(), 3);
        let requests = seen.lock().unwrap().clone();
        // Q3, which QLever lacks, is only inserted; Q2 and Q9 are replaced and deleted, in another request
        assert_eq!(requests.len(), 2);
        let fresh = requests.iter().find(|r| r.contains("wd:Q3")).unwrap();
        assert!(!fresh.contains("DELETE") && fresh.contains("INSERT DATA"));
        let replaced = requests.iter().find(|r| r.contains("wd:Q2")).unwrap();
        assert!(
            !replaced
                .split("INSERT DATA")
                .nth(1)
                .unwrap()
                .contains("wd:Q1")
        );
        assert!(replaced.contains(&format!("DELETE {{ <{ENTITY}Q2> ?p ?o }}")));
        assert!(replaced.contains(&format!("DELETE {{ <{ENTITY}Q9> ?p ?o }}")));
        assert!(!replaced.contains(&format!("DELETE {{ <{ENTITY}Q1> ?p ?o }}")));
    }

    #[test]
    fn a_wiki_that_cannot_be_reached_is_an_error_not_a_stop() {
        let dir = TempDir::new().unwrap();
        let wiki = Wiki::new("http://127.0.0.1:1/w/api.php");
        let (qlever, _) = fake_qlever("");
        let mut follower = Follower {
            wiki,
            cache: Cache::open(dir.path()).unwrap(),
            qlever,
            since: None,
            since_rcid: 0,
            reconcile_in: 0,
            full_sync_in: 0,
            stale_ttl: false,
        };
        assert!(follower.poll().is_err());
        assert_eq!(api_url(Some("off")), None);
        assert_eq!(api_url(Some("")), None);
    }

    /// What the wiki's dump flavor says of a property: the restriction is a blank node, and the entity's own forms
    /// are subjects too. A block about another entity is the case that the full flavor has and the dump has not.
    fn property_turtle() -> String {
        "@prefix wd: <https://wiki.openstreetmap.org/entity/> .\n\
         @prefix wdt: <https://wiki.openstreetmap.org/prop/direct/> .\n\
         @prefix wdno: <https://wiki.openstreetmap.org/prop/novalue/> .\n\
         @prefix p: <https://wiki.openstreetmap.org/prop/> .\n\
         @prefix data: <https://wiki.openstreetmap.org/wiki/Special:EntityData/> .\n\
         @prefix schema: <http://schema.org/> .\n\
         @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
         @prefix wikibase: <http://wikiba.se/ontology#> .\n\
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
         \n\
         data:P5 a schema:Dataset ;\n\
         \tschema:about wd:P5 ;\n\
         \tschema:version \"7\" .\n\
         \n\
         wd:P5 a wikibase:Property ;\n\
         \trdfs:label \"a label with _:x in it\"@en ;\n\
         \twikibase:novalue wdno:P5 .\n\
         \n\
         wd:Q9 rdfs:label \"another entity\"@en .\n\
         \n\
         p:P5 a owl:ObjectProperty .\n\
         \n\
         wdt:P5 a owl:DatatypeProperty .\n\
         \n\
         wdno:P5 a owl:Class ;\n\
         \towl:complementOf _:b1 .\n\
         \n\
         _:b1 a owl:Restriction ;\n\
         \towl:onProperty wdt:P5 ;\n\
         \towl:someValuesFrom owl:Thing .\n"
            .to_owned()
    }

    #[test]
    fn blank_nodes_get_stable_iris_and_other_entities_triples_are_dropped() {
        let ttl = clean(&rewrite(&property_turtle()), "P5");
        assert!(!ttl.contains("wd:Q9"), "{ttl}");
        // The blank node is an IRI of the entity and its label; a literal that has `_:` in it is as it was
        assert!(ttl.contains("<http://wiki.openstreetmap.org/skolem/P5/b1>"));
        assert_eq!(ttl.matches("skolem/P5/b1").count(), 2);
        assert!(ttl.contains("\"a label with _:x in it\"@en"));
        assert_eq!(clean(&ttl, "P5"), ttl, "cleaning is idempotent");
    }

    /// The subjects of `ttl`, as IRIs.
    fn subjects(ttl: &str) -> Vec<String> {
        let prefixes: BTreeMap<String, String> = ttl
            .lines()
            .filter_map(|l| l.strip_prefix("@prefix "))
            .filter_map(|l| l.split_once(": <"))
            .map(|(p, rest)| (p.to_owned(), rest.split('>').next().unwrap().to_owned()))
            .collect();
        ttl.split("\n\n")
            .filter_map(|block| block.lines().find(|l| !l.starts_with("@prefix")))
            .filter_map(|line| {
                let subject = line.split_whitespace().next()?;
                Some(match subject.split_once(':') {
                    Some((p, local)) if prefixes.contains_key(p) => {
                        format!("{}{local}", prefixes[p])
                    }
                    _ => subject.trim_matches(['<', '>']).to_owned(),
                })
            })
            .collect()
    }

    #[test]
    fn an_update_applied_twice_is_the_same_and_deletes_every_subject_the_entity_had() {
        let ttl = clean(&rewrite(&property_turtle()), "P5");
        let request = update_request(&[("P5".into(), Some(ttl.clone()))]);
        assert_eq!(request, update_request(&[("P5".into(), Some(ttl.clone()))]));
        let (deletes, insert) = request.split_once("INSERT DATA").unwrap();
        assert!(!insert.contains("_:b1") && !insert.contains("@prefix"));
        // Every subject is deleted by the update, or is what it deletes by: the dataset and the pages by
        // `schema:about`, the restriction by the "no value" class it complements
        for subject in subjects(&ttl) {
            let owned = subject.starts_with(SKOLEM) || subject.contains("Special:EntityData/");
            assert!(
                owned || deletes.contains(&format!("<{subject}>")),
                "{subject} is not deleted"
            );
        }
        assert!(deletes.contains(&format!("<{NAMESPACE}prop/novalue/P5> <{COMPLEMENT}> ?b")));
        assert!(deletes.contains(&format!("?d <{ABOUT}> <{ENTITY}P5>")));
        // Last of the deletes, so that a request that stops in the middle leaves the entity looking out of date
        assert!(deletes.rfind("?d ?p ?o").unwrap() > deletes.rfind("?s ?p ?o").unwrap());
    }

    #[test]
    fn a_deleted_entity_is_deleted_by_the_same_operations_and_inserts_nothing() {
        let gone = update_request(&[("P5".into(), None)]);
        let (deletes, insert) = gone.split_once("INSERT DATA").unwrap();
        assert_eq!(insert.trim(), "{\n}");
        let changed =
            update_request(&[("P5".into(), Some(clean(&rewrite(&property_turtle()), "P5")))]);
        let operations = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|l| !l.starts_with("PREFIX"))
                .map(str::to_owned)
                .collect()
        };
        // The deletes of values are for an entity that is deleted, or has values in it
        let values = |ops: Vec<String>| {
            ops.into_iter()
                .partition::<Vec<_>, _>(|l| l.contains("?x ?y ?v"))
                .0
                .len()
        };
        let (gone_ops, changed_ops) = (
            operations(deletes),
            operations(changed.split_once("INSERT DATA").unwrap().0),
        );
        assert_eq!(values(gone_ops.clone()), 2);
        assert_eq!(values(changed_ops.clone()), 0);
        let others = |ops: Vec<String>| {
            ops.into_iter()
                .filter(|l| !l.contains("?x ?y ?v"))
                .collect::<Vec<_>>()
        };
        assert_eq!(others(gone_ops), others(changed_ops));
    }

    #[test]
    fn the_freshness_time_is_an_iso_time() {
        assert_eq!(iso_time(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_798_000_000 + 3661);
        assert_eq!(iso_time(t), "2026-12-23T05:27:41Z");
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_164_800 + 86_399);
        assert_eq!(iso_time(leap), "2024-02-29T23:59:59Z");
        let request = freshness_request(UNIX_EPOCH);
        assert!(request.contains(
            "DELETE WHERE { <https://wiki.openstreetmap.org> schema:dateModified ?old }"
        ));
        assert!(request.contains("\"1970-01-01T00:00:00Z\"^^xsd:dateTime"));
    }

    #[test]
    fn the_user_agent_names_the_project_and_can_be_set() {
        assert!(user_agent().contains("https://github.com/Sophox/sophox"));
    }

    #[test]
    fn a_value_is_kept_when_anything_but_a_reference_of_the_entity_has_it() {
        // The form that QLever correlates (verified by the one who ran it on QLever, not by the tests here)
        let request = update_request(&[("Q7".into(), None)]);
        let shared = format!(
            "FILTER NOT EXISTS {{ ?x ?y ?v . FILTER NOT EXISTS {{ ?s1 <{DERIVED}> ?x . FILTER(STRSTARTS(STR(?s1), \"{STATEMENT}Q7-\")) }} }}"
        );
        assert!(request.contains(&shared));
        assert!(!request.contains("FILTER(?x != ?r)"));
    }

    fn entity(id: &str, values: bool) -> Change {
        let extra = if values {
            "wds:X-1 <https://wiki.openstreetmap.org/prop/statement/value/P1> <https://wiki.openstreetmap.org/value/abc> .\n"
        } else {
            ""
        };
        (
            id.into(),
            Some(rewrite(&format!("{}{extra}", turtle(id, 1, "x")))),
        )
    }

    #[test]
    fn entities_that_qlever_lacks_are_only_inserted_and_the_others_are_replaced_five_at_a_time() {
        let exists = |id: &str| id == "Q2";
        let request = update_request_for(&[entity("Q1", false), entity("Q3", false)], &exists);
        assert!(!request.contains("DELETE") && request.contains("INSERT DATA"));
        // A deleted entity has deletes whether QLever is said to have it or not; one that exists has them with its insert
        assert!(update_request_for(&[("Q9".into(), None)], &|_| false).contains("DELETE"));
        assert!(update_request_for(&[entity("Q2", false)], &exists).contains("DELETE"));
        let changes: Vec<Change> = (1..=12)
            .map(|n| entity(&format!("Q{n}"), false))
            .chain([("Q99".into(), None)])
            .collect();
        let (fresh, replaced) = split(changes, &|id| id == "Q2" || id == "Q3");
        assert_eq!((fresh.len(), replaced.len()), (10, 3));
        const { assert!(REPLACE_BATCH == 5 && FRESH_BATCH > 100) };
    }

    #[test]
    fn the_deletes_of_values_are_left_out_unless_the_entity_has_values() {
        let without = update_request(&[entity("Q2", false)]);
        let with = update_request(&[entity("Q2", true)]);
        assert!(!without.contains("?x ?y ?v") && with.matches("?x ?y ?v").count() == 2);
        assert!(!without.contains("FILTER(STRSTARTS(STR(?v)"));
    }

    #[test]
    fn a_request_that_times_out_is_sent_again_as_halves_down_to_one_entity() {
        let seen = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
        let recorded = Arc::clone(&seen);
        let url = serve(move |_, target, body| {
            let n = body.matches("?d <http://schema.org/about>").count();
            recorded.lock().unwrap().push((target.to_owned(), n));
            // QLever's answer to a request that took too long: only a single entity is quick enough
            if n > 1 {
                (429, "Operation timed out.".to_owned())
            } else {
                (200, String::new())
            }
        });
        let qlever = Qlever::new(&url, None).unwrap();
        let changes: Vec<Change> = (1..=5).map(|n| entity(&format!("Q{n}"), false)).collect();
        qlever.update(&changes, &|_| true).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().filter(|(_, n)| *n == 1).count(), 5, "{seen:?}");
        assert_eq!(seen[0].1, 5);
        assert!(
            seen.iter()
                .all(|(target, _)| target.contains("timeout=600s"))
        );
        // One entity that times out is an error
        let (url, _) = (serve(|_, _, _| (429, "Operation timed out.".to_owned())), 0);
        assert!(
            Qlever::new(&url, None)
                .unwrap()
                .update(&changes[..1], &|_| true)
                .is_err()
        );
    }
}
