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
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Args;
use log::{info, warn};
use serde_json::Value;
use ureq::Agent;

/// The API of the OSM wiki.
pub const DEFAULT_API_URL: &str = "https://wiki.openstreetmap.org/w/api.php";
/// The environment variable that sets the API, for `sync` and `follow`: unset is the OSM wiki, `off` or empty disables.
pub const API_ENV: &str = "WIKI_API_URL";
/// How many polls (of a minute) pass between two comparisons of QLever with the cache.
const RECONCILE_EVERY: u32 = 10;
/// How many polls pass between two full listings of the wiki, which find what `recentchanges` did not.
const FULL_SYNC_EVERY: u32 = 24 * 60;
/// Entities per SPARQL UPDATE request.
const BATCH: usize = 50;
/// Parallel downloads.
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
            .user_agent("sophox-osm2rdf-wiki (https://github.com/Sophox/sophox)")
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

    /// The answer of an API query, following its `continue`, as the list of its result pages.
    fn query(&self, params: &[(&str, &str)]) -> anyhow::Result<Vec<Value>> {
        let mut pages = Vec::new();
        let mut cont: Vec<(String, String)> = Vec::new();
        loop {
            let mut request = self.agent.get(&self.api).query("action", "query");
            request = request.query("format", "json").query("formatversion", "2");
            for (k, v) in params.iter().copied() {
                request = request.query(k, v);
            }
            for (k, v) in &cont {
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
            cont = json
                .get("continue")
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            pages.push(json);
            if cont.is_empty() {
                return Ok(pages);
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

    /// The entities that changed (or were deleted or moved) since `since`, and the time of the newest change.
    fn changes(&self, since: Option<&str>) -> anyhow::Result<(BTreeSet<String>, Option<String>)> {
        let ns = format!("{ITEM_NS}|{PROPERTY_NS}");
        let mut params = vec![
            ("list", "recentchanges"),
            ("rcnamespace", ns.as_str()),
            ("rcprop", "title|timestamp"),
            ("rctype", "edit|new|log"),
            ("rclimit", "500"),
        ];
        if let Some(since) = since {
            params.extend([("rcdir", "newer"), ("rcstart", since)]);
        }
        let (mut ids, mut newest) = (BTreeSet::new(), since.map(str::to_owned));
        for answer in self.query(&params)? {
            for change in answer["query"]["recentchanges"]
                .as_array()
                .into_iter()
                .flatten()
            {
                ids.extend(change["title"].as_str().and_then(entity_id));
                let time = change["timestamp"].as_str().map(str::to_owned);
                newest = newest.max(time);
            }
        }
        Ok((ids, newest))
    }

    /// The time of the newest change of the wiki, if any (a start for `changes`).
    fn newest_change(&self) -> anyhow::Result<Option<String>> {
        let ns = format!("{ITEM_NS}|{PROPERTY_NS}");
        let params = [
            ("list", "recentchanges"),
            ("rcnamespace", ns.as_str()),
            ("rcprop", "timestamp"),
            ("rclimit", "1"),
        ];
        let answers = self.query(&params[..])?;
        Ok(answers[0]["query"]["recentchanges"][0]["timestamp"]
            .as_str()
            .map(str::to_owned))
    }

    /// The Turtle of an entity, rewritten, or none if the wiki no longer has it.
    fn entity(&self, id: &str) -> anyhow::Result<Option<String>> {
        let mut response = self
            .agent
            .get(&self.index)
            .query("title", format!("Special:EntityData/{id}.ttl"))
            .call()
            .with_context(|| format!("downloading {id}"))?;
        match response.status().as_u16() {
            200 => {}
            404 | 410 => return Ok(None),
            status => bail!("the wiki answered {status} for {id}"),
        }
        let ttl = rewrite(&response.body_mut().read_to_string()?);
        // A redirect (a merged item) answers with the target's data
        Ok(ttl.contains(&format!("data:{id} ")).then_some(ttl))
    }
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

/// A change of the cache: the entity and its new Turtle, none if it is gone.
type Change = (String, Option<String>);

/// Downloads `ids` in parallel. Those that could not be downloaded are counted in the error.
fn download(wiki: &Wiki, ids: &[String]) -> (Vec<Change>, usize) {
    let (next, done, failed) = (
        AtomicUsize::new(0),
        Mutex::new(Vec::new()),
        AtomicUsize::new(0),
    );
    thread::scope(|scope| {
        for _ in 0..THREADS.min(ids.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(id) = ids.get(i) else { return };
                    match wiki.entity(id) {
                        Ok(ttl) => done.lock().unwrap().push((id.clone(), ttl)),
                        Err(error) => {
                            warn!("wiki: {error:#}");
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort();
    (done, failed.into_inner())
}

/// Brings the cache to the wiki's list of pages, and returns what changed. A download that failed is an error after
/// the rest is in the cache.
fn sync(wiki: &Wiki, cache: &Cache) -> anyhow::Result<Vec<Change>> {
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
    let (changes, failed) = apply_to_cache(wiki, cache, &todo)?;
    if failed > 0 {
        bail!("{failed} entities could not be downloaded; run it again");
    }
    Ok(changes)
}

/// Downloads `ids`, puts the results in the cache, and writes `wiki.ttl` if anything changed.
fn apply_to_cache(
    wiki: &Wiki,
    cache: &Cache,
    ids: &[String],
) -> anyhow::Result<(Vec<Change>, usize)> {
    let (changes, failed) = download(wiki, ids);
    for (id, ttl) in &changes {
        cache.put(id, ttl.as_deref())?;
    }
    if !changes.is_empty() || !cache.dir.join("wiki.ttl").exists() {
        cache.assemble()?;
    }
    Ok((changes, failed))
}

/// The SPARQL UPDATE that replaces the entities of `changes` in QLever.
pub fn update_request(changes: &[Change]) -> String {
    let mut request = String::new();
    for (id, _) in changes {
        let owned = format!("FILTER(STRSTARTS(STR(?st), \"{STATEMENT}{id}-\"))");
        let item = format!("<{ENTITY}{id}> ?pp ?st . {owned}");
        let other =
            format!("?s2 <{DERIVED}> ?r . FILTER(!STRSTARTS(STR(?s2), \"{STATEMENT}{id}-\"))");
        let in_value = format!("FILTER(STRSTARTS(STR(?v), \"{VALUE}\"))");
        // Values of the statements and qualifiers that no one else (but a reference) has
        let _ = writeln!(
            request,
            "DELETE {{ ?v ?p ?o }} WHERE {{ {item} ?st ?q ?v . {in_value} ?v ?p ?o . \
             FILTER NOT EXISTS {{ ?x ?y ?v . FILTER(!STRSTARTS(STR(?x), \"{STATEMENT}{id}-\")) }} }} ;"
        );
        // Values of the references that no other entity uses, the references, the statements, the item, its pages
        let _ = writeln!(
            request,
            "DELETE {{ ?v ?p ?o }} WHERE {{ {item} ?st <{DERIVED}> ?r . ?r ?q ?v . {in_value} ?v ?p ?o . \
             FILTER NOT EXISTS {{ {other} }} FILTER NOT EXISTS {{ ?x ?y ?v . FILTER(?x != ?r) }} }} ;"
        );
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
    ) -> anyhow::Result<String> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", content_type)
            .header("Accept", accept);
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

    fn update(&self, changes: &[Change]) -> anyhow::Result<()> {
        self.post(
            "application/sparql-update",
            "*/*",
            &update_request(changes),
            true,
        )
        .map(drop)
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
    for batch in changes.chunks(BATCH) {
        qlever.update(batch)?;
    }
    Ok(changes.len())
}

/// The state of `follow`.
struct Follower {
    wiki: Wiki,
    cache: Cache,
    qlever: Qlever,
    /// The time of the newest change that has been applied to the cache; none before the first listing.
    since: Option<String>,
    /// Polls until the next reconcile, and until the next full listing.
    reconcile_in: u32,
    full_sync_in: u32,
}

impl Follower {
    /// One poll: the cache, then QLever. Failures set what makes the next one repair them.
    fn poll(&mut self) -> anyhow::Result<usize> {
        let changes = if self.since.is_none() || self.full_sync_in == 0 {
            // The newest change before the listing, so that nothing between the two is missed
            let newest = self.wiki.newest_change()?;
            let changes = sync(&self.wiki, &self.cache)?;
            self.since = newest;
            self.full_sync_in = FULL_SYNC_EVERY;
            changes
        } else {
            let (ids, newest) = self.wiki.changes(self.since.as_deref())?;
            let ids: Vec<String> = ids.into_iter().collect();
            let (changes, failed) = apply_to_cache(&self.wiki, &self.cache, &ids)?;
            if failed > 0 {
                bail!("{failed} entities could not be downloaded");
            }
            self.since = newest;
            changes
        };
        self.full_sync_in = self.full_sync_in.saturating_sub(1);
        if self.reconcile_in == 0 {
            self.reconcile_in = RECONCILE_EVERY;
            let n = reconcile(&self.cache, &self.qlever)?;
            info!("wiki: QLever compared with the cache, {n} entities replaced or deleted");
        } else {
            for batch in changes.chunks(BATCH) {
                self.qlever.update(batch)?;
            }
            self.reconcile_in -= 1;
        }
        Ok(changes.len())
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
        reconcile_in: 0,
        full_sync_in: 0,
    };
    info!("wiki: following {api}");
    loop {
        let started = Instant::now();
        match follower.poll() {
            Ok(0) => {}
            Ok(n) => info!("wiki: {n} entities changed"),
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
        changes: Mutex<Vec<(String, String)>>,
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
            changes: Mutex::new(vec![("Item:Q3".into(), "2026-01-01T00:00:00Z".into())]),
            downloads: AtomicUsize::new(0),
        });
        let f = Arc::clone(&fixture);
        let url = serve(move |_, target, _| {
            if target.contains("list=recentchanges") {
                let changes: Vec<Value> = f
                    .changes
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(t, ts)| serde_json::json!({"title": t, "timestamp": ts}))
                    .collect();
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
        let changes = sync(&wiki, &cache).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(cache.revisions().unwrap().len(), 3);
        let all = fs::read_to_string(dir.path().join("wiki.ttl")).unwrap();
        assert_eq!(all.matches("@prefix wd:").count(), 1);
        assert!(all.contains("@prefix wd: <http://wiki.openstreetmap.org/entity/> ."));
        assert_eq!(all.matches("a schema:Dataset").count(), 3);

        // Nothing changed: nothing is downloaded
        assert!(sync(&wiki, &cache).unwrap().is_empty());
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
            reconcile_in: RECONCILE_EVERY,
            full_sync_in: 0,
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
            changes.push(("Item:Q2".into(), "2026-01-02T00:00:00Z".into()));
            changes.push(("Item:Q3".into(), "2026-01-02T00:00:01Z".into()));
        }
        assert_eq!(follower.poll().unwrap(), 2);
        let revisions = follower.cache.revisions().unwrap();
        assert_eq!(revisions.get("Q2"), Some(&11));
        assert!(!revisions.contains_key("Q3"));
        assert!(!follower.cache.file("Q2", 10).exists());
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

        // Applied again, the same request
        seen.lock().unwrap().clear();
        let (_, again) = (
            0,
            update_request(&[
                ("Q2".into(), Some(rewrite(&turtle("Q2", 11, "new")))),
                ("Q3".into(), None),
            ]),
        );
        assert_eq!(&again, request);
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
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(
            request.contains("INSERT DATA")
                && request.contains("wd:Q2")
                && request.contains("wd:Q3")
        );
        assert!(
            !request
                .split("INSERT DATA")
                .nth(1)
                .unwrap()
                .contains("wd:Q1")
        );
        assert!(request.contains(&format!("DELETE {{ <{ENTITY}Q9> ?p ?o }}")));
        assert!(!request.contains(&format!("DELETE {{ <{ENTITY}Q1> ?p ?o }}")));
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
            reconcile_in: 0,
            full_sync_in: 0,
        };
        assert!(follower.poll().is_err());
        assert_eq!(api_url(Some("off")), None);
        assert_eq!(api_url(Some("")), None);
    }
}
