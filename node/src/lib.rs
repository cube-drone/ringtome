//! Ringtome connector node - the library.
//!
//! The composition root: load config, open the databases and keystore, bind the iroh endpoint,
//! pick the discovery directory, mount the HTTP routers, and start the background loops. The
//! systems live in their own modules; this file's job is wiring them together.
//!
//! It lives in a LIBRARY rather than in the binary (DESKTOP.md, Stage 1) because a node that
//! cannot be linked can only be run: the desktop shell embeds it in its own process, mobile
//! and any Godot client want the same, and `tests/*.rs` can `use` a library where they could
//! never reach into a binary. Two thin entry points over one boot sequence - `src/main.rs` for
//! the operator's `ringtome`, the shell for the app - and exactly one place that assembles the
//! node, because a shell that reimplemented the assembly would drift from what `just ci` tests.

use std::net::SocketAddr;

use axum::{extract::State, routing::get, Json, Router};
use tower_http::trace::TraceLayer;
use tracing::info_span;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

// The module tree is public because this crate is the workspace's own, and every item in it
// was written as a binary's innards, where `pub` meant nothing. What an embedder actually
// calls is four names - `run`, `Config`, `init_tracing`, `inspect` - and a reader asking
// "what may I call from outside" should read those rather than the tree.
pub mod accounts;
pub mod amp;
pub mod annotations;
pub mod attention;
pub mod auth;
pub mod backup;
pub mod bank;
pub mod books;
pub mod budget;
pub mod builtin;
pub mod census;
pub mod chat;
pub mod clock;
pub mod commodities;
pub mod config;
pub mod crawl;
pub mod crowd;
pub mod db;
pub mod domains;
pub mod domainsite;
pub mod downloads;
pub mod drawing;
pub mod drawing_paint;
pub mod edgegraph;
pub mod epub;
pub mod error;
pub mod eviction;
pub mod export;
pub mod fanout;
pub mod feedreader;
pub mod files;
pub mod fold;
pub mod fragments;
pub mod frontdoor;
pub mod frontmatter;
pub mod groups;
pub mod heartbeat;
pub mod identity;
pub mod idface;
pub mod import;
pub mod inbox;
pub mod ingest;
pub mod inspect;
pub mod intro;
pub mod keyprefetch;
pub mod keystore;
pub mod leaving;
pub mod loops;
pub mod machines;
pub mod made_with;
pub mod mcp;
pub mod media;
pub mod message;
pub mod migrations;
pub mod moderation;
pub mod net;
pub mod nodeface;
pub mod nodeshelf;
pub mod notifications;
pub mod oauth;
pub mod outbox;
pub mod personacopy;
pub mod postkeys;
pub mod prints;
pub mod profiles;
pub mod pubkey;
pub mod publication;
pub mod publinks;
pub mod publish;
pub mod publishing;
pub mod quarantine;
pub mod random;
pub mod ranged;
pub mod rate_limit;
pub mod reading;
pub mod reaper;
pub mod rebroadcast;
pub mod record;
pub mod registration;
pub mod replies;
pub mod reports;
pub mod request_context;
pub mod revalidate;
pub mod rights;
pub mod roster;
pub mod rss;
pub mod scheduled;
pub mod score;
pub mod seal;
pub mod search;
pub mod selectivity;
pub mod semver;
pub mod shell;
pub mod sketches;
pub mod slugs;
pub mod speakable;
pub mod speculative;
pub mod stack;
pub mod starters;
pub mod storage;
pub mod store;
pub mod syncstatus;
pub mod test_endpoints;
pub mod trash;
pub mod ui;
pub mod uploadlink;
pub mod wake;
pub mod webpath;
pub mod webpush;

/// The architecture cop (tests/conventions.rs, kept outside `src/` so it doesn't read itself),
/// built into these unit tests: see Cargo.toml's `autotests`.
#[cfg(test)]
#[path = "../tests/conventions.rs"]
mod conventions;

use config::{Config, PublicConfig};
use error::AppError;

/// Shared, cheaply-cloneable application state. Services (identity, p2p, ...) will hang off this
/// as they are built.
#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    /// The node-level database (`node.db`): node config, known peers, replication state.
    pub node_db: db::Db,
    /// Opens/migrates/caches the per-identity databases.
    pub user_dbs: db::UserDbManager,
    /// Per-node in-memory rate limiter (disabled in local-test mode).
    pub rate_limiter: rate_limit::RateLimiter,
    /// Envelope encryption for private keys at rest.
    pub keystore: keystore::Keystore,
    /// The node's iroh endpoint: transport identity + p2p connections (cheaply cloneable).
    pub endpoint: iroh::Endpoint,
    /// Discovery: publish/resolve serving + endpoint records (off / local stub / mainline DHT).
    pub directory: net::discovery::Directory,
    /// The file layer: the node's one global blob store (encrypted bodies, later public media).
    pub files: std::sync::Arc<files::FileStore>,
    /// Media ingest: quarantine + enqueue handle for the async transcode pipeline.
    pub ingest: ingest::Ingest,
    /// In-memory eager-push debounce state (which identities changed, when last pushed).
    /// Rebuilt empty each boot: roots re-seed dirty and re-push once, cheaply.
    pub resync: net::resync::ResyncTracker,
    /// What's syncing right now, and what last did (plans/SYNC_STATUS.md, piece 2).
    pub sync_ledger: syncstatus::Ledger,
    /// The turbolink unfurl engine: outbound OpenGraph fetches, guarded and cached.
    pub unfurl: net::unfurl::Unfurler,
    /// Per-root view-freshness counter for changes chain frontiers can't see - today, body
    /// blobs arriving by backfill (headers travel ahead of bodies; a body landing changes
    /// what resolution and the search index can say without moving any frontier). Mixed into
    /// the live-cache stream cursor so open browsers hear about it. In-memory: a boot resets
    /// it, which just makes returning cursors doubt themselves into a full snapshot - the
    /// design's own answer.
    pub view_epochs: ViewEpochs,
    /// Foreign personas being re-fetched right now, so a member reloading someone's page ten
    /// times dials their node once rather than ten times (idface's stale-while-revalidate).
    /// In-memory and per-process: a boot clears it, which at worst costs one extra exchange.
    pub refreshing: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// The people this node's public posts link to (publinks.rs): a stranger is admitted to
    /// them as a member's visit is. Rebuilt by the public-link pass; a boot runs it at once.
    pub publicly_linked: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// How the place looks to a stranger, where the administrator chose (frontdoor.rs): the
    /// colourway, the CRT screen, the snow. Kept here because every page's head says it, and a
    /// page is rendered without a database read. Read at boot, and written beside the row
    /// whenever it is set.
    pub front_look: std::sync::Arc<std::sync::Mutex<frontdoor::Look>>,
    /// The tick sweeps' stat-before-open marks (loops::FreshnessMarks): a backstop sweep
    /// skips every root whose files haven't moved since it last folded them.
    pub sweep_marks: loops::FreshnessMarks,
    /// Which accounts are actively using this node right now (see [`ActivityMarks`]).
    pub activity: ActivityMarks,
    /// The test-only transport gate: which ALPNs this node is refusing, in which direction. Armed
    /// only through `/test/unplug`, which is not mounted outside local-test mode, and refuses to
    /// arm outside it regardless. Empty - refusing nothing - on every real node, forever.
    /// See [`net::p2p::Unplugged`] for the whole argument.
    pub unplugged: net::p2p::Unplugged,
    /// The gate at accept (PROJECT_PLAN's Peeks, ruling 14): connection ceilings and the exchange budgets.
    pub admission: net::admission::Admission,
    /// Personas whose last exchange ended short of the peer's frontier (PROJECT_PLAN's Peeks, ruling 2).
    pub behind: net::admission::Behind,
    /// Personas this node fetched at PEEK depth and has not fetched whole since (PROJECT_PLAN's Peeks
    /// ruling 7): what a dial promotes, and what the wake pass treats as stale. In memory -
    /// after a boot the relationships decide the depth of the next fetch anyway.
    pub peeked: net::admission::Behind,
    /// The rooms' live lane (CHAT.md, ruling 5): iroh-gossip on the node's endpoint, one
    /// topic per room a hosted persona has open.
    pub gossip: iroh_gossip::Gossip,
    /// The topics this node is in right now, with their presence: in memory, since a live
    /// space is exactly what a boot loses.
    pub live: chat::Live,
    /// The badges' moments, said out loud for an embedder (attention.rs): the desktop app
    /// subscribes through [`Bound::attention`] and turns each into a notification.
    pub attention: attention::Attention,
    /// The Web Push sender's key and client (webpush.rs).
    pub webpush: webpush::WebPush,
    /// Backup tickets: the one running and the last few finished (backup.rs).
    pub backups: backup::Backups,
    /// Each persona's export, queued or running, and the permit that runs them in turn (export.rs).
    pub exports: export::Exports,
    /// Each persona's last import, and what it said (import.rs).
    pub imports: import::Imports,
    /// The upload links open now (uploadlink.rs): an AI agent's way to send a picture.
    pub upload_links: uploadlink::Links,
    /// What the node asks of a desktop shell around it (shell.rs): restart listening elsewhere,
    /// show a file. The shell subscribes through [`Bound::shell_requests`].
    pub shell: shell::Shell,
}

/// Who has touched this node lately: account id -> last authenticated request, in memory.
/// Stamped by the session extractor, read by the follow-refresh sweep so a node hosting many
/// accounts spends its wake-up syncs on the humans actually present. Boot-reset by design -
/// the first request back repopulates it, and "nobody is active yet" just means the sweep
/// falls back to eagerness order.
#[derive(Clone, Default)]
pub struct ActivityMarks(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, i64>>>);

impl ActivityMarks {
    pub fn stamp(&self, account_id: &str) {
        self.0
            .lock()
            .expect("activity marks poisoned")
            .insert(account_id.to_string(), crate::clock::now_ms());
    }

    /// Accounts seen within the window, as a set for joining against identities.
    pub fn active_within(&self, window_ms: i64) -> std::collections::HashSet<String> {
        let cutoff = crate::clock::now_ms() - window_ms;
        self.0
            .lock()
            .expect("activity marks poisoned")
            .iter()
            .filter(|(_, at)| **at >= cutoff)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// See [`AppState::view_epochs`].
#[derive(Clone, Default)]
pub struct ViewEpochs(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>);

impl ViewEpochs {
    pub fn bump(&self, root: &str) {
        let mut map = self.0.lock().expect("view epochs poisoned");
        *map.entry(root.to_string()).or_insert(0) += 1;
    }

    pub fn get(&self, root: &str) -> u64 {
        self.0.lock().expect("view epochs poisoned").get(root).copied().unwrap_or(0)
    }
}

#[derive(serde::Serialize)]
struct Health {
    status: &'static str,
    version: String,
}

/// Liveness check. Verifies the node database is actually reachable, not just that HTTP responds -
/// a node whose database is wedged is not healthy.
async fn health(
    State(state): State<AppState>,
) -> Result<impl axum::response::IntoResponse, AppError> {
    // fetch, not execute: turso's execute refuses statements that return rows.
    state.node_db.fetch_one::<(i64,)>("SELECT 1", ()).await.map_err(AppError::Internal)?;

    // Kept by nobody (2026-10-18: BunnyCDN kept it thirty days): an answer about now, which a
    // monitor asking through a CDN must get from the node, not from yesterday.
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(Health { status: "ok", version: state.config.app_version.clone() }),
    ))
}

async fn get_config(State(state): State<AppState>) -> Result<Json<PublicConfig>, AppError> {
    Ok(Json(state.config.public()))
}

#[derive(serde::Serialize)]
struct NodeInfo {
    /// The node's iroh endpoint id (its transport identity - NOT an identity key).
    endpoint_id: String,
    /// Locally bound UDP sockets. With `presets::Minimal` these are the only reachability.
    bound_sockets: Vec<String>,
}

/// The node's p2p coordinates, for assembling add-a-node codes. Session-gated: only this node's
/// own users compose codes.
async fn node_info(_session: auth::Session, State(state): State<AppState>) -> Json<NodeInfo> {
    Json(NodeInfo {
        endpoint_id: state.endpoint.id().to_string(),
        bound_sockets: state.endpoint.bound_sockets().into_iter().map(|s| s.to_string()).collect(),
    })
}

#[derive(serde::Deserialize)]
struct UnfurlQuery {
    url: String,
    /// The public post the link sits in, as `<author>/<doc>` - a stranger's proof that the link
    /// is on this node (`linked_publicly`). A session needs none.
    #[serde(rename = "in")]
    in_post: Option<String>,
}

/// Fetch a link's OpenGraph card on the browser's behalf (net::unfurl - CORS forbids the
/// browser doing it). `null` is an honest "that page has no card" (or a transient fetch
/// failure) - the turbolink falls to its plain form.
///
/// This node's own users may ask about anything. A stranger may too (Curtis, 2026-10-08: the
/// front page's links to newspaper articles sat there as plain links for anyone signed out),
/// but only about a link a public post on this node points to - "if something is on our node
/// it's because someone we trust put it there" - named by `in`, and checked against that
/// post's public words. Anything else is refused, so the node is no general-purpose fetcher
/// for the internet. Either way the fetch spends the one outbound budget and lands in the one
/// day-long cache, so a front page's cards are fetched about once a day however many look.
async fn unfurl_handler(
    session: Option<auth::Session>,
    ctx: request_context::RequestContext,
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<UnfurlQuery>,
) -> Result<Json<Option<net::unfurl::Summary>>, AppError> {
    if session.is_none() {
        let Some(place) = q.in_post.as_deref() else {
            return Err(AppError::Unauthorized(crate::msg!(
                "lib.unfurl-needs-a-session-or-a-post",
                "sign in, or say which public post the link is in"
            )));
        };
        if !linked_publicly(&state, place, &q.url).await {
            return Err(AppError::Forbidden(crate::msg!(
                "lib.unfurl-not-on-this-node",
                "no public post here links there"
            )));
        }
    }
    // Whose share a fetch spends (net::unfurl): the account, or a signed-out visitor's address.
    let asker = match &session {
        Some(s) => format!("account:{}", s.account.id),
        None => format!("visitor:{}", ctx.client_ip(state.config.proxy_hops)),
    };
    match state.unfurl.unfurl(&q.url, &asker).await {
        Ok(summary) => Ok(Json(summary)),
        Err(net::unfurl::Refusal::BadTarget(m)) => Err(AppError::BadRequest(m)),
        Err(net::unfurl::Refusal::RateLimited) => Err(AppError::TooManyRequests(crate::msg!(
            "lib.the-nodes-unfurl-budget-is",
            "link previews are paused for now"
        ))),
    }
}

/// GET `/api/web-address?url=<url>[&in=<author/doc>]` - what another node's `@name` address names
/// (plans/WEB_ADDRESSES.md, slice 3, "the way back"; Curtis, 2026-10-11: "I want people to be able
/// to pull links from horsedrawingtycoon and comment on them from their own apps"): the persona,
/// the post or folder, and the node's key to reach them by - asked of that node's own
/// `/api/node/at/...`, or answered here for this node's own. Who may ask is the unfurler's rule, as
/// the fetch is the same kind of thing: this node's own users about anything, a stranger only about
/// a link a public post here holds.
async fn web_address_handler(
    session: Option<auth::Session>,
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<UnfurlQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    if session.is_none() {
        let Some(place) = q.in_post.as_deref() else {
            return Err(AppError::Unauthorized(crate::msg!(
                "lib.unfurl-needs-a-session-or-a-post",
                "sign in, or say which public post the link is in"
            )));
        };
        if !linked_publicly(&state, place, &q.url).await {
            return Err(AppError::Forbidden(crate::msg!(
                "lib.unfurl-not-on-this-node",
                "no public post here links there"
            )));
        }
    }
    match webpath::web_address(&state, &q.url).await {
        Some(answer) => Ok(Json(answer)),
        None => Err(AppError::NotFound(crate::msg!(
            "lib.web-address-names-nothing",
            "that address names nothing this node could find"
        ))),
    }
}

/// The words a public post on this node shows a stranger, the same door `/id/.../body` is, hold
/// `url`. A stranger's read: what this node would hand anyone (a sealed post's words are
/// ciphertext here, so its links never match), and nothing it would not (a post not held here is
/// a 404). The words are capped well past any document's size; a bigger body is media, not words.
async fn linked_publicly(state: &AppState, place: &str, url: &str) -> bool {
    const MAX_WORDS: usize = 1024 * 1024;
    let url = url.trim();
    let Some((author, doc)) = place.split_once('/') else { return false };
    if url.is_empty() {
        return false;
    }
    let Ok(resp) = idface::public_doc_bytes(state, &None, author, doc, false, None, None).await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    match axum::body::to_bytes(resp.into_body(), MAX_WORDS).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).contains(url),
        Err(_) => false,
    }
}

/// A node built, its router assembled and its listener BOUND - everything but the serving.
///
/// The desktop shell needs exactly this shape (DESKTOP.md's architecture): it must know the
/// address before it can point a window at it, and "poll the health endpoint until it answers"
/// is the readiness race that running in-process exists to not have. Binding is also what makes
/// a port collision an error the caller can answer - pick another, write it down, try again -
/// rather than a crash at boot.
pub struct Bound {
    listener: tokio::net::TcpListener,
    service: axum::extract::connect_info::IntoMakeServiceWithConnectInfo<Router, SocketAddr>,
    addr: SocketAddr,
    attention: attention::Attention,
    shell: shell::Shell,
    waking: wake::Waking,
}

impl Bound {
    /// Where this node is listening, as the OS agreed it - which is the real port even when the
    /// caller asked for `0` and let the OS choose.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Listen for the moments a badge lights (attention.rs) - the desktop app's notifications.
    /// Subscribe before [`serve`] consumes the `Bound`; the receiver outlives it.
    pub fn attention(&self) -> tokio::sync::broadcast::Receiver<attention::Alert> {
        self.attention.watch_window();
        self.attention.subscribe()
    }

    /// Listen for what the node asks of its shell (shell.rs). Subscribe before [`serve`].
    pub fn shell_requests(&self) -> tokio::sync::broadcast::Receiver<shell::ShellRequest> {
        self.shell.subscribe()
    }

    /// The handle a phone's shell tells of suspension and return (wake.rs). Take it before
    /// [`serve`]; it outlives the `Bound`.
    pub fn waking(&self) -> wake::Waking {
        self.waking.clone()
    }
}

/// Build this node and serve it: the one boot sequence, called by both entry points - the
/// `ringtome` binary an operator runs, and the desktop shell that embeds the node in its own
/// process (DESKTOP.md's architecture). The caller owns `Config` and the tracing subscriber,
/// because those are the two things an embedder legitimately wants to decide for itself.
pub async fn run(config: Config) -> anyhow::Result<()> {
    serve(bind(config).await?).await
}

/// Serve a bound node until it stops. The other half of [`run`], split out for the embedder
/// that had to know the address first.
pub async fn serve(bound: Bound) -> anyhow::Result<()> {
    tracing::info!("listening on http://{}", bound.addr);
    // A listener that can be bound again on its own address (wake.rs): a phone's system may take
    // it back while the app is suspended.
    // The tap does nothing to a connection: it is what has axum hand the peer's `SocketAddr` to
    // `ConnectInfo` for a listener of ours - axum implements that for its own TcpListener and for
    // any listener under `tap_io`, and the orphan rule keeps us from implementing it here.
    let listener = axum::serve::ListenerExt::tap_io(
        wake::WakingListener::new(bound.listener, &bound.waking)?,
        |_: &mut tokio::net::TcpStream| {},
    );
    axum::serve(listener, bound.service).await?;
    Ok(())
}

/// Everything [`run`] does except the last line: the whole assembly, and the listener bound.
pub async fn bind(config: Config) -> anyhow::Result<Bound> {
    // How much the caches may hold, said once (plans/CACHE.md, Stage 5) - here, which the
    // desktop and Android shells call too, rather than in `run`, which only the binary does.
    budget::init();
    // The listener comes FIRST - before the banner, before a byte of state - and the order is
    // the design (2026-09-21): the loops are registered with clones of the state as it is
    // built, so a bind that failed after that would leave a half-dead node's background tasks
    // running in the caller's process. The binary hardly noticed, since a failed bind exits;
    // an embedder means to answer a taken port by picking another, and it can only do that if
    // the failure costs nothing and says nothing.
    let listener =
        tokio::net::TcpListener::bind(format!("{}:{}", config.bind_address, config.port)).await?;
    let addr = listener.local_addr()?;

    tracing::info!(
        version = %config.app_version,
        environment = ?config.environment,
        "starting ringtome node"
    );

    // The delivery price, said out loud at boot. Both halves, because the failure they cause is
    // silent: charge more than other nodes pay and strangers stop reaching you; offer less than
    // other nodes charge and your notices stop landing. Neither raises an error anywhere - the
    // symptom is an inbox that is quietly emptier than it should be - so the numbers belong in
    // the log where an operator can find them without reading the source.
    tracing::info!(
        requested_bits = config.pow_requested_bits,
        willing_bits = config.pow_willing_bits,
        "delivery proof-of-work price (fixed at boot; no runtime adjustment)"
    );
    if config.pow_willing_bits < config.pow_requested_bits {
        tracing::warn!(
            requested_bits = config.pow_requested_bits,
            willing_bits = config.pow_willing_bits,
            "this node charges strangers more than it is willing to pay itself - deliberate \
             asymmetry is legitimate, but a node like this one could not deliver to a node \
             like this one"
        );
    }

    std::fs::create_dir_all(&config.data_directory)?;

    // Where a boot's time goes, stage by stage (2026-11-26, for the phone: iOS kills an app
    // slow to show its first frame, and the simulator is a Mac's CPU and disk, so its numbers
    // are a floor - but the split between stages carries over). Milliseconds since `bind` began.
    let boot = std::time::Instant::now();
    let lap = |stage: &str| tracing::info!(stage, ms = boot.elapsed().as_millis() as u64, "boot");

    // The keystore comes first: the databases need it for their at-rest encryption keys.
    let keystore = keystore::Keystore::load(&config.data_directory)?;
    lap("keystore");

    let node_db = db::open_node_db(&config.data_directory, &keystore).await?;
    db::record_boot(&node_db, &config.app_version).await?;
    lap("node database");
    tracing::info!(data_dir = %config.data_directory.display(), "opened node database");

    // Bound on simultaneously-open per-user DB handles. A placeholder default for now; will move to
    // config when it matters (many-user nodes tuning against file-handle limits).
    let user_dbs =
        db::UserDbManager::new(&config.data_directory, keystore.clone(), config.max_open_databases);
    // Every per-user handle carries node.db for chain-heads memo co-writes (Db::memo): the
    // entry writers feed the memo at the moment they hold the tip in hand.
    user_dbs.attach_memo(node_db.clone());

    let local_test = config.local_test;
    let body_limits = identity::BodyLimits {
        upload: config.max_upload_bytes,
        document: config.max_document_bytes,
    };
    // Rate limiting is off in local-test mode so integration tests don't trip it.
    let rate_limiter = rate_limit::RateLimiter::new(!local_test, config.proxy_hops);
    let endpoint = net::p2p::build_endpoint(&keystore, &config.discovery, config.p2p_port).await?;
    let directory = net::discovery::Directory::build(&config.discovery)?;
    let waking = wake::Waking::new(endpoint.clone());
    lap("p2p endpoint");
    // The blob-layer size invariant tracks the document cap (plus a little AEAD/framing headroom),
    // so "nothing over ~10MB moves on the network" is enforced where bytes actually cross between
    // nodes - not just at our own HTTP door.
    let max_blob_bytes = config.max_document_bytes as u64 + 64 * 1024;
    // One gate, two holders: the accept loop and `p2p::dial` read it off AppState, and the blob
    // store carries its own clone because it opens its own connections (net::p2p::Unplugged).
    let unplugged = net::p2p::Unplugged::default();
    // How often the blob reaper's rounds run. Half an hour: blobs are disk-cheap and the
    // reaper's job is drift, not urgency - a takedown's SERVING stops the moment the fragment
    // dies; this only decides how long the unreferenced bytes sit before collection. The
    // harness shortens it to watch a reap inside a test.
    let gc_interval = if config.local_test {
        std::env::var("RINGTOME_TEST_REAP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(30 * 60))
    } else {
        std::time::Duration::from_secs(30 * 60)
    };
    let files = std::sync::Arc::new(
        files::FileStore::fs(config.data_directory.join("blobs"), gc_interval)
            .await?
            .with_max_blob_bytes(max_blob_bytes)
            .with_unplugged(unplugged.clone()),
    );
    lap("blob store");
    let ingest = ingest::Ingest::new(config.quarantine_directory.clone());
    ingest.ensure_dir()?;
    // Reconcile any jobs left in flight by a previous run before the worker starts claiming.
    ingest::reconcile_on_boot(&node_db).await?;
    let unfurl = net::unfurl::Unfurler::new(config.unfurl_rate_per_min);
    let admission = net::admission::Admission::from_config(&config);
    // A gossip frame is one signed message (16KB at most) or a presence beacon; the cap
    // leaves headroom and refuses the rest at the door.
    let gossip = iroh_gossip::Gossip::builder().max_message_size(32 * 1024).spawn(endpoint.clone());
    // Read before `config` moves into the state: the recorder is a local-test fixture, and so is
    // a push endpoint over plain http (the rig's fake push service).
    let record_attention = config.local_test;
    let webpush = webpush::WebPush::load(&keystore, config.local_test)
        .map_err(|e| e.context("loading the Web Push key"))?;
    let state = AppState {
        config,
        node_db,
        user_dbs,
        rate_limiter,
        keystore,
        endpoint: endpoint.clone(),
        directory,
        files,
        ingest,
        resync: net::resync::ResyncTracker::default(),
        sync_ledger: syncstatus::Ledger::default(),
        unfurl,
        view_epochs: ViewEpochs::default(),
        refreshing: Default::default(),
        publicly_linked: Default::default(),
        front_look: Default::default(),
        sweep_marks: Default::default(),
        activity: Default::default(),
        unplugged,
        admission,
        behind: net::admission::Behind::default(),
        peeked: net::admission::Behind::default(),
        gossip,
        live: chat::Live::default(),
        attention: attention::Attention::new(record_attention),
        webpush,
        backups: backup::Backups::default(),
        exports: export::Exports::default(),
        imports: import::Imports::default(),
        upload_links: uploadlink::Links::default(),
        shell: shell::Shell::new(record_attention),
    };
    // The machine table (plans/NETWORK.md) before the first connection either way, so what a
    // restart remembers - names, reliability, who was dark - is there for the first dial.
    if let Err(e) = machines::load(&state.node_db).await {
        tracing::warn!(error = ?e, "the machine table didn't load; it starts empty");
    }
    // How the place looks to a stranger (frontdoor.rs), before the first page is served.
    if let Err(e) = frontdoor::load(&state).await {
        tracing::warn!(error = ?e, "the front door's look didn't load; strangers see the app's own");
    }
    // What the operator quarantined is sealed before any peer can ask for it (quarantine.rs).
    if let Err(e) = quarantine::load(&state).await {
        tracing::error!(error = ?e, "could not read the quarantine; nothing new is sealed");
    }
    // Every picture that lands is checked against the refusal list (quarantine.rs), before the
    // put or fetch that brought it returns.
    state.files.on_arrival({
        let state = state.clone();
        std::sync::Arc::new(move |hash| Box::pin(quarantine::arrived(state.clone(), hash)))
    });
    // What this node's moderation refuses, before the first exchange is answered (moderation.rs):
    // known before the accept loop starts, where it used to be worked out beside it.
    moderation::load_at_boot(&state).await;
    net::p2p::spawn_accept_loop(endpoint, state.clone());
    // Arm the blob reaper: until this line, the store's GC aborts every run. From here, each
    // round marks from the node's own reference ledgers (reaper::live_set) and sweeps the rest.
    reaper::arm(&state);

    // Background loops: every recurring process in the node, registered here by name. Modules
    // export one-pass functions; loops.rs owns the ticking, logging, and panic containment.
    let dht_ttl_pace = std::time::Duration::from_secs(15 * 60);
    loops::periodic(
        "republish-endpoint-record",
        dht_ttl_pace,
        state.clone(),
        net::discovery::republish_endpoint_pass,
    );
    loops::periodic(
        "republish-serving-records",
        dht_ttl_pace,
        state.clone(),
        identity::serving::republish_pass,
    );
    // The publication media baker (record::bake): downloads and mints external media that
    // published posts embed. Same 2s heartbeat as the ingest worker it mirrors.
    loops::periodic(
        "media-bake",
        std::time::Duration::from_secs(2),
        state.clone(),
        crate::record::bake::bake_pass,
    );
    // Its twin for a post that can't carry a public copy (a group's): a web picture saved as its
    // author's own private picture instead (record::bake `private_bake_pass`).
    loops::periodic(
        "private-bake",
        std::time::Duration::from_secs(2),
        state.clone(),
        crate::record::bake::private_bake_pass,
    );
    // The network's daily actives: sketches swapped with the nodes this one talks to (census.rs).
    loops::periodic(
        "census",
        std::time::Duration::from_secs(10 * 60),
        state.clone(),
        crate::census::pass,
    );
    // Who the machines this node talks to are, as they introduce themselves (intro.rs,
    // plans/NODE_PAGE.md): asked when first seen and about daily after, on a server.
    loops::periodic("introductions", crate::intro::PASS_EVERY, state.clone(), crate::intro::pass);
    // Sealed posts' keys, asked for while their authors' nodes are up rather than when somebody
    // reads them later (keyprefetch.rs, 2026-09-29).
    loops::periodic(
        "key-prefetch",
        std::time::Duration::from_secs(30),
        state.clone(),
        crate::keyprefetch::prefetch_pass,
    );
    // The media ingest worker: drains the transcode queue. A short cadence keeps upload latency
    // low; a pass drains everything pending, so under load it's effectively continuous.
    loops::periodic(
        "ingest-transcode",
        std::time::Duration::from_secs(2),
        state.clone(),
        ingest::worker_pass,
    );
    // Background sync (net::resync): eager push notices fresh local writes and delivers them to
    // peers after a short debounce; anti-entropy periodically exchanges with random peers dirty
    // or not - and its immediate first pass is the boot catch-up. The eager loop's doorbell is
    // rung by every locally-signed write (Db::nudge_sync via the user-DB manager), so the
    // debounce clock starts at the write, not at the next tick.
    loops::periodic_nudged(
        "sync-eager-push",
        net::resync::EAGER_TICK,
        state.user_dbs.write_nudge(),
        state.clone(),
        net::resync::eager_pass,
    );
    // The public-frontier map (net::frontier): what this node holds of each persona's public
    // lane, one fingerprint per (persona, service). EVENT-driven for correctness as well as
    // latency - local writes nudge, and both ends of a sync exchange refresh directly - so
    // the tick is pure disaster recovery: rare, and stat-guarded so an idle persona costs a
    // stat, never an open. (It was 30s and unguarded once, which meant reopening every
    // database on the node twice a minute to learn nothing - the design smell Curtis called,
    // 2026-08-05.)
    loops::periodic_nudged(
        "frontier-map",
        std::time::Duration::from_secs(600),
        state.user_dbs.write_nudge(),
        state.clone(),
        net::frontier::sweep,
    );
    // The subscription memo (net::subscriptions): who each hosted persona follows, and whom
    // they publicly trust. Nudged (a contact dial is a private-chain write) AND refreshed
    // post-ingest (a dial turned on another device arrives by sync, which never nudges) - the
    // second hook was missing while the 60s tick masked it. The tick is recovery now: rare,
    // stat-guarded.
    loops::periodic_nudged(
        "subscription-memo",
        std::time::Duration::from_secs(600),
        state.user_dbs.write_nudge(),
        state.clone(),
        net::subscriptions::sweep,
    );
    // The gravedigger's rounds (net::bodies): retry blobs the body walks noted missing, from
    // the nodes most likely to hold them. Recovery only - the event half is every exchange's
    // walk plus the fan-out re-ride - so the beat is slow, and an empty ledger costs one
    // query. LOCAL_TEST may shorten the beat so probes can watch a full round.
    let body_beat = if local_test {
        std::env::var("RINGTOME_TEST_BODY_SWEEP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(300))
    } else {
        std::time::Duration::from_secs(300)
    };
    loops::periodic("missing-bodies", body_beat, state.clone(), net::bodies::sweep);
    // Memory running short: the caches drop what they hold (plans/CACHE.md, Stage 5).
    loops::periodic(
        "memory-pressure",
        std::time::Duration::from_secs(30),
        state.clone(),
        budget::pressure_pass,
    );
    // The outbox rounds (outbox::sweep): envelopes owed to strangers who were not reachable
    // when their news was minted. Shares the body sweep's beat and its backoff discipline -
    // both are "keep knocking, politely, at machines that are mostly asleep".
    loops::periodic("outbound-notices", body_beat, state.clone(), outbox::sweep);
    // Fragment revalidation (fragments::sweep): ask each origin whether the shared documents we
    // hold are still what they serve. This is what carries a DELETION past the first hop - the
    // author tombstones, the sharer's pin sees it, and a reader only ever learns by asking
    // again. Shares the same beat and the same politeness discipline as the two above.
    loops::periodic("fragment-revalidation", body_beat, state.clone(), fragments::sweep);
    // The peer-set derive sweep (net::sync::derive_peers): every hosted identity's peer list,
    // re-derived from Active crown leaves x live serving records. The event edges (adoption,
    // member-proven dials) keep it fresh; the beat heals dead-introducer partitions and
    // enforces revocation-to-routing. LOCAL_TEST may shorten it so probes can watch a round.
    let derive_beat = if local_test {
        std::env::var("RINGTOME_TEST_PEER_DERIVE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(600))
    } else {
        std::time::Duration::from_secs(600)
    };
    loops::periodic("peer-derive", derive_beat, state.clone(), net::sync::derive_peers);
    // Follower-side anti-entropy (idface::refresh_followed_pass): the wake pass that
    // re-fetches stale followed mirrors AND re-arms this node on their push lists - one
    // exchange does both. Presence-prioritized, eagerness-ordered, capped per beat.
    let follow_beat = if local_test {
        std::env::var("RINGTOME_TEST_FOLLOW_REFRESH_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(60))
    } else {
        std::time::Duration::from_secs(60)
    };
    loops::periodic("follow-refresh", follow_beat, state.clone(), idface::refresh_followed_pass);
    // Speculative acquisition (speculative::acquire_pass): the quiet pull behind the demand
    // rollup - strangers a reader's trust admits, fetched through their introducers on a slow
    // beat at lower priority than real follows (PROJECT_PLAN's Discovery slice 1). Slow on purpose:
    // speculative content is allowed to be hours stale; that is part of what makes it cheap.
    let speculative_beat = if local_test {
        std::env::var("RINGTOME_TEST_SPECULATIVE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(300))
    } else {
        std::time::Duration::from_secs(300)
    };
    loops::periodic(
        "speculative-acquire",
        speculative_beat,
        state.clone(),
        speculative::acquire_pass,
    );
    // The history dig (fanout::fill_pass): every follow edge's feed extended backward, one
    // page per pair per beat, until the year horizon. Local reads feeding local writes - the
    // pace exists to bound shelf opens per beat and node.db growth, not network politeness,
    // because there is no network in it. LOCAL_TEST may shorten it so a test can watch a
    // whole history converge.
    let fill_beat = if local_test {
        std::env::var("RINGTOME_TEST_JOURNAL_FILL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(60))
    } else {
        std::time::Duration::from_secs(60)
    };
    loops::periodic("journal-fill", fill_beat, state.clone(), fanout::fill_pass);
    // Attention (attention.rs): idle unless somebody listens. Web Push is one listener.
    loops::supervised("attention", state.clone(), attention::watch);
    loops::supervised("webpush", state.clone(), webpush::deliver);
    // The room-sync beat (CHAT.md, slice 2): every room a hosted persona opened lately,
    // pulled from the creator's node. Slow on purpose - the beat is the honest floor,
    // and live delivery is slice 3's.
    let room_beat = if local_test {
        std::env::var("RINGTOME_TEST_ROOM_SYNC_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(20))
    } else {
        std::time::Duration::from_secs(20)
    };
    loops::periodic("room-sync", room_beat, state.clone(), chat::sync_pass);
    // The group-sync beat (plans/GROUPS.md, slice 1b): every group a hosted persona is in,
    // pushed and pulled. On the rig, an hour unless a suite asks: a claim about what a node
    // has or hasn't heard yet can't have a beat deciding it halfway through.
    let group_beat = if local_test {
        std::env::var("RINGTOME_TEST_GROUP_SYNC_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(3600))
    } else {
        std::time::Duration::from_secs(60)
    };
    loops::periodic("group-sync", group_beat, state.clone(), roster::sync_pass);
    // The machine book to node.db: what moved since the last flush.
    loops::periodic(
        "machine-flush",
        std::time::Duration::from_secs(30),
        state.clone(),
        machines::flush,
    );
    // The room pulse (Curtis, 2026-09-18): a busy room's feed time is its last word's, moved
    // periodically rather than per word.
    let pulse_beat = if local_test {
        std::env::var("RINGTOME_TEST_ROOM_PULSE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(60))
    } else {
        std::time::Duration::from_secs(60)
    };
    loops::periodic("room-pulse", pulse_beat, state.clone(), chat::pulse_pass);
    // The public text index's backlog walk (search.rs): a bounded slice per beat, so the
    // first search over a deep journal is rarely the one that pays for reading it. Its own
    // slow beat, never the journal fill's (2026-09-08): on the rig the fill beat is a
    // second, and an index walk every second beside the fill pass loaded the dig's claim
    // into the red; the test door rings the index directly when a claim wants it.
    loops::periodic(
        "search-index",
        std::time::Duration::from_secs(60),
        state.clone(),
        search::index_pass,
    );
    // Storage accounting (storage.rs): retally the personas whose files moved, a few per beat - the
    // admin's People figures; a person's own files browser retallies their persona on ask.
    loops::periodic(
        "storage-tally",
        std::time::Duration::from_secs(300),
        state.clone(),
        storage::pass,
    );
    // Scheduled publishes (PUBLISH.md slice 2): drafts whose preferred date lay in the
    // future mint when their moment comes. A minute is plenty - the date is a day at an
    // hour, never a deadline - and LOCAL_TEST may shorten it.
    let publish_beat = if local_test {
        std::env::var("RINGTOME_TEST_PUBLISH_DUE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(60))
    } else {
        std::time::Duration::from_secs(60)
    };
    loops::periodic("publish-due", publish_beat, state.clone(), scheduled::pass);
    // Book rollouts (PROJECT_PLAN's Books, slice 2): plans the Publish column wrote, carried out here.
    let rollout_beat = if local_test {
        std::env::var("RINGTOME_TEST_BOOK_ROLLOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(20))
    } else {
        std::time::Duration::from_secs(20)
    };
    loops::periodic("book-rollout", rollout_beat, state.clone(), books::pass);
    // Web addresses for what was published before them (plans/WEB_ADDRESSES.md): once per
    // persona, the first beat after it's hosted here; a cheap read of a note every beat after.
    loops::periodic(
        "web-path-backfill",
        std::time::Duration::from_secs(600),
        state.clone(),
        |state| async move { identity::backfill_paths(&state, None, false).await.map(|_| ()) },
    );
    // WAL maintenance (db::checkpoint_pass): truncate node.db's and every open user db's log
    // on a slow beat - the policy and its reasoning live beside Db::checkpoint.
    loops::periodic(
        "wal-checkpoint",
        std::time::Duration::from_secs(60),
        state.clone(),
        db::checkpoint_pass,
    );
    // Mirror eviction (eviction::evict_pass): the retention edge - a mirrored persona nobody
    // wants (not hosted, no dial, not member-fetched, no fragments, no demand) leaves, files
    // and traces. Slow on purpose: retention is not urgent, and the grace inside the pass is
    // what carries the safety.
    let evict_beat = if state.config.local_test {
        std::env::var("RINGTOME_TEST_EVICT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(3600))
    } else {
        std::time::Duration::from_secs(3600)
    };
    loops::periodic("mirror-eviction", evict_beat, state.clone(), eviction::evict_pass);
    // The people public posts link to (publinks.rs): who a stranger may follow a link to, and the
    // peek cache warmed for them. Its first pass runs at boot, so the doors know at once.
    loops::periodic(
        "public-links",
        std::time::Duration::from_secs(300),
        state.clone(),
        publinks::warm_pass,
    );
    // The feed reader (feedreader.rs): the feeds anybody here follows, each asked about every
    // three hours. The beat only finds the ones that are due; their own rows say when.
    loops::periodic(
        "feed-refresh",
        std::time::Duration::from_secs(5 * 60),
        state.clone(),
        feedreader::pass,
    );
    // Custom domains (domains.rs): each claim this node shows is asked about again about daily,
    // hourly while its lookups fail; a new claim is asked about the moment it's noted.
    loops::periodic(
        "domain-proofs",
        std::time::Duration::from_secs(3600),
        state.clone(),
        domains::pass,
    );
    loops::periodic(
        "sync-anti-entropy",
        std::time::Duration::from_secs(state.config.resync_interval_secs),
        state.clone(),
        net::resync::anti_entropy_pass,
    );

    let mut app = Router::new()
        // The internal UI lives entirely under /home (SPA shell: every /home route returns the
        // same HTML, the client router sorts out which screen). Root bounces there for now, and
        // stays free for the API and a future public face - a temporary redirect so it is never
        // cached as permanent against that day.
        // The public face arrived (PROJECT_PLAN's The node's public face, 2026-09-15): root is the app, which shows a
        // stranger the node's front page and sends a signed-in reader on to /home.
        .route("/", get(ui::homepage))
        .route("/people", get(crawl::people_page))
        // The node's public feed, since the front page became the sign-in (2026-09-28).
        .route("/feed", get(crawl::front_page))
        // Crawling (crawl.rs, plans/CRAWLING.md): what a search engine reads besides the pages.
        .route("/robots.txt", get(crawl::robots_handler))
        .route("/sitemap.xml", get(crawl::sitemap_index_handler))
        .route("/sitemap/{name}", get(crawl::sitemap_handler))
        .route("/feed.xml", get(crawl::node_feed_handler))
        .route(
            "/api/admin/search-policy",
            get(crawl::policy_handler).put(crawl::set_policy_handler),
        )
        // Whether tagged audio is published here (plans/AUDIO.md, section 8 - the fence).
        .route(
            "/api/admin/audio-policy",
            get(rights::policy_handler).put(rights::set_policy_handler),
        )
        .route("/home", get(ui::homepage))
        // The /id surface: one URL, two audiences (idface.rs). The wildcard form covers
        // deeper resource paths; the segment parser only reads the first segment for now.
        // The /ringtome surface (2026-09-28): a person, and everything beneath them, at the
        // one prefix that can only be us; the persona's head for an unfurler, the app for a
        // reader. `/id/` pages now redirect here; `/id/…/docs/…` bytes stay where they are.
        // A document's bytes at its `/ringtome/` address (2026-09-28): what a picture embeds as
        // now. Static segments beat the page wildcard, as under /id.
        .route("/ringtome/user/{seg}/doc/{doc}/body", get(idface::public_body_route))
        .route(
            "/ringtome/user/{seg}/doc/{doc}/body/{filename}",
            get(idface::public_body_named_route),
        )
        .route("/ringtome/user/{seg}/doc/{doc}/thumb", get(idface::public_thumb_route))
        // A public book as an ePub (epub.rs): a static segment, ahead of the page wildcard.
        .route("/ringtome/user/{seg}/post/{book}/epub", get(epub::book_handler))
        .route("/ringtome/user/{seg}/post/{book}/download/{kind}", get(epub::book_download_handler))
        .route("/ringtome/user/{seg}/rss.xml", get(rss::rss_handler))
        .route("/ringtome/user/{seg}", get(idface::idface))
        .route("/ringtome/user/{seg}/{*rest}", get(idface::idface_deep))
        .route("/ringtome", get(ui::homepage))
        .route("/ringtome/{*wildcard}", get(ui::homepage))
        .route("/id/{seg}", get(idface::legacy_id))
        // Public document bytes: static segments beat the page wildcard below, so these
        // resolve first (matchit's specificity, relied on deliberately).
        .route("/id/{seg}/docs/{doc}/body", get(idface::public_body_route))
        .route("/id/{seg}/docs/{doc}/body/{filename}", get(idface::public_body_named_route))
        .route("/id/{seg}/docs/{doc}/thumb", get(idface::public_thumb_route))
        .route("/id/{seg}/{*rest}", get(idface::legacy_id_deep))
        .route("/api/id/{seg}/profile", get(idface::id_profile))
        .route("/api/id/{seg}/posts", get(idface::id_posts))
        .route("/api/id/{seg}/labels", get(idface::id_labels))
        .route("/api/id/{seg}/posts/{doc}", get(idface::id_post))
        .route("/api/id/{seg}/posts/{doc}/versions", get(idface::id_post_versions))
        .route("/api/id/{seg}/posts/{doc}/excerpts", get(idface::id_book_excerpts))
        .route("/api/id/{seg}/from/{doc}", get(idface::id_from))
        .route("/api/id/{seg}/at/{*path}", get(idface::id_at))
        .route("/api/id/{seg}/posts/{doc}/replies", get(idface::id_post_replies))
        .route("/api/id/{seg}/posts/{doc}/dossier", get(idface::id_post_dossier))
        .route("/api/directory", get(idface::directory))
        .route("/home/{*wildcard}", get(ui::homepage))
        .route("/in/{*wildcard}", get(ui::homepage))
        // Versioned static assets (CDN cache-safe)
        .route("/static/{version}/app.js", get(ui::app_js))
        .route("/sw.js", get(ui::service_worker))
        .route("/favicon.ico", get(ui::favicon))
        .route("/favicon.svg", get(ui::favicon_svg))
        .route("/apple-touch-icon.png", get(ui::apple_touch_icon))
        .route("/static/{version}/app.css", get(ui::app_css))
        .route("/static/{version}/av1play.wasm", get(ui::av1play_wasm))
        // Marquee font files (embedded in binary, read from disk in dev)
        .route("/fonts/{filename}", get(ui::font))
        // Sound effects (embedded in binary)
        .route("/sounds/{filename}", get(ui::sound))
        // API routes
        .route("/health", get(health))
        .route("/api/config", get(get_config))
        .route("/api/node", get(node_info))
        // The node's public face (PROJECT_PLAN's The node's public face): a stranger's doors, no session.
        .route("/api/node/downloads", get(downloads::downloads))
        .route("/api/node/census", get(census::census_handler))
        .route("/api/identity/{root}/bank", get(bank::bank_handler))
        .route("/api/identity/{root}/storage", get(storage::persona_handler))
        .route("/api/identity/{root}/storage/overview", get(storage::overview_handler))
        .route("/api/node/storage", get(storage::node_handler))
        .route("/api/identity/{root}/bank/instruments", axum::routing::post(bank::buy_handler))
        .route("/api/identity/{root}/bank/gift", axum::routing::post(bank::gift_handler))
        .route(
            "/api/identity/{root}/bank/instruments/{id}/sell",
            axum::routing::post(bank::sell_handler),
        )
        .route(
            "/api/identity/{root}/bank/commodities",
            get(commodities::quotes_handler).post(commodities::buy_handler),
        )
        .route(
            "/api/identity/{root}/bank/commodities/{lot}/sell",
            axum::routing::post(commodities::sell_handler),
        )
        .route(
            "/api/identity/{root}/bank/unlocks",
            get(bank::unlocks_handler).post(bank::unlock_handler),
        )
        .route("/api/node/feed", get(nodeface::node_feed))
        .route("/api/node/front", get(frontdoor::front_handler))
        .route("/api/admin/front", axum::routing::put(frontdoor::set_handler))
        // The Network page (plans/NETWORK.md): the machine table, and the operator's rename.
        .route("/api/identity/{root}/machines", get(machines::machines_handler))
        .route("/api/admin/machine-name", axum::routing::put(machines::set_name_handler))
        // Whether users may import here (import.rs): off on a server until its administrator says.
        .route(
            "/api/admin/import-policy",
            axum::routing::get(import::policy_handler).put(import::set_policy_handler),
        )
        .route(
            "/api/admin/super-pins/{author}/{doc}",
            axum::routing::put(frontdoor::pin_handler).delete(frontdoor::unpin_handler),
        )
        .route("/api/node/feed/labels", get(nodeface::node_feed_labels))
        .route("/api/node/personas", get(nodeface::node_personas))
        .route("/api/node/slugs/{slug}", get(nodeface::slug_resolve))
        .route("/@{slug}", get(nodeface::slug_page))
        .route("/@{slug}/{*rest}", get(nodeface::slug_path_page))
        .route("/api/node/slug-of/{root}", get(nodeface::slug_of))
        // hrseAmp (plans/AUDIO.md): the sound in a reader's feed.
        .route("/api/identity/{root}/amp/library", get(amp::library_handler))
        .route(
            "/api/identity/{root}/amp/tapes/{taxonomy}/draft",
            axum::routing::put(amp::tape_draft_handler),
        )
        // Its trash (plans/MIXTAPES.md, section 3): other people's songs, thrown out and taken back.
        .route("/api/identity/{root}/amp/trash", axum::routing::post(trash::throw_handler))
        .route(
            "/api/identity/{root}/amp/trash/restore",
            axum::routing::post(trash::restore_handler),
        )
        // Copy to another persona of the same account (personacopy.rs): a picture, sound or video,
        // its fields, tags and notebooks with it.
        .route(
            "/api/identity/{root}/docs/{doc}/copy-to/{to}",
            axum::routing::post(personacopy::copy_handler),
        )
        // The tagged songs a draft carries, for the app's rights warning (section 8 - the sign).
        .route("/api/identity/{root}/tagged-songs", axum::routing::post(rights::tagged_handler))
        .route("/api/node/at/{slug}", get(nodeface::at_name))
        .route("/api/node/at/{slug}/{*path}", get(nodeface::at_name_path))
        .route("/api/web-address", get(web_address_handler))
        .route("/api/identity/{root}/slug", get(nodeface::slug_get).put(nodeface::slug_put))
        .route("/api/identity/{root}/domain", get(domains::domain_get).put(domains::domain_put))
        .route("/api/identity/{root}/rss", get(feedreader::feeds_get).post(feedreader::feeds_post))
        // A feed item's picture, as this node keeps it (feedreader.rs, slice 7).
        .route("/api/rss/pictures/{file}", get(feedreader::picture_get))
        .route(
            "/api/identity/{root}/rss/{feed}",
            axum::routing::put(feedreader::feed_put).delete(feedreader::feed_delete),
        )
        .route(
            "/api/identity/{root}/rss/{feed}/refresh",
            axum::routing::post(feedreader::feed_refresh),
        )
        .route("/api/identity/{root}/rss/{feed}/logo", get(feedreader::logo_get))
        .route("/api/identity/{root}/rss/{feed}/{item}/body", get(feedreader::body_get))
        .route(
            "/api/identity/{root}/rss/{feed}/{item}/tags/{tag}",
            axum::routing::put(feedreader::tag_put).delete(feedreader::tag_delete),
        )
        .route("/api/identity/{root}/domain/check", axum::routing::post(domains::domain_check))
        .route("/api/node/domains", get(domainsite::domains_handler))
        .route("/api/identity/{root}/listed", get(nodeface::listed_get).put(nodeface::listed_put))
        .route("/api/unfurl", get(unfurl_handler))
        .merge(auth::router())
        // OAuth for AI assistants (oauth.rs): how a client connects to /mcp without a pasted key.
        .merge(oauth::routes::router())
        .merge(registration::routes::router())
        // An account as a node administrator sees it (accounts.rs): its personas, its sign-in, eviction.
        .merge(accounts::router())
        .merge(leaving::router())
        .merge(frontmatter::router())
        .merge(moderation::router())
        .merge(quarantine::router())
        .merge(reports::router())
        .merge(intro::router())
        // Backups (backup.rs): the machine itself or a node administrator; tickets, not waits.
        .route("/api/admin/backup", axum::routing::post(backup::start_handler))
        .route("/api/admin/backup/{ticket}", axum::routing::get(backup::ticket_handler))
        .route("/api/admin/backups", axum::routing::get(backup::list_handler))
        .route("/api/admin/backups/{name}", axum::routing::get(backup::download_handler))
        .route("/api/admin/backups/{name}/reveal", axum::routing::post(backup::reveal_handler))
        // A file the page made, saved through the desktop app (shell.rs): the upload's own cap.
        .route("/api/shell/open-in-browser", axum::routing::post(shell::open_in_browser_handler))
        .route("/api/shell/open-link", axum::routing::post(shell::open_link_handler))
        .route(
            "/api/shell/save",
            axum::routing::post(shell::save_handler)
                .layer(axum::extract::DefaultBodyLimit::max(body_limits.upload)),
        )
        // Upload links (uploadlink.rs): minted by a signed-in caller or a key; spent by whoever
        // holds the address - the token is the authority, so no session is asked for.
        .route("/api/identity/{root}/upload-links", axum::routing::post(uploadlink::mint_handler))
        // The page's own door (js/uploadlink.js): every api() path is under /api/.
        .route(
            "/api/upload/{token}",
            get(uploadlink::describe_handler)
                .post(uploadlink::upload_handler)
                .layer(axum::extract::DefaultBodyLimit::max(body_limits.upload)),
        )
        // The address handed out: a browser GETs the page, a shell POSTs the file to it.
        .route(
            "/upload/{token}",
            get(ui::homepage)
                .post(uploadlink::upload_handler)
                .layer(axum::extract::DefaultBodyLimit::max(body_limits.upload)),
        )
        .merge(roster::router(body_limits.upload))
        .merge(identity::router(body_limits));

    // DANGEROUS: only mounted in local-test mode. The route does not exist otherwise (404), so
    // there is no path to the SQL executor on a normal node. See test_endpoints.
    if local_test {
        tracing::warn!(
            "RINGTOME_LOCAL_TEST is enabled: mounting raw SQL passthrough at /test/sql. \
             This is an extreme security hole - use only on a local test node."
        );
        app = app
            .route("/test/sql", axum::routing::post(test_endpoints::raw_sql))
            .route("/test/mark", axum::routing::post(test_endpoints::mark))
            .route("/test/intro-address", axum::routing::post(test_endpoints::intro_address))
            .route("/test/beat", axum::routing::post(test_endpoints::beat))
            .route("/test/heartbeat", axum::routing::post(test_endpoints::heartbeat))
            .route("/test/credit", axum::routing::post(test_endpoints::credit))
            .route("/test/bank-walk", axum::routing::post(test_endpoints::bank_walk))
            .route("/test/age-lot", axum::routing::post(test_endpoints::age_lot))
            .route("/test/revalidation", axum::routing::post(test_endpoints::revalidation_mode))
            .route("/test/shelf-stall", axum::routing::post(test_endpoints::shelf_stall))
            .route("/test/quiet-crowd", axum::routing::post(test_endpoints::quiet_crowd))
            .route("/test/admission-full", axum::routing::post(test_endpoints::admission_full))
            .route("/test/door-probe", axum::routing::post(test_endpoints::door_probe))
            .route(
                "/test/resolve-serving/{leaf}",
                axum::routing::get(test_endpoints::resolve_serving),
            )
            .route("/test/derive", axum::routing::post(test_endpoints::derive_pass))
            .route("/test/reap", axum::routing::post(test_endpoints::reap_pass))
            .route("/test/fresh-window", axum::routing::post(test_endpoints::fresh_window))
            .route(
                "/test/foreign-revalidate",
                axum::routing::post(test_endpoints::foreign_revalidate),
            )
            .route("/test/publish-inline", axum::routing::post(test_endpoints::publish_inline))
            .route("/test/blob/{hash}", axum::routing::get(test_endpoints::blob_present))
            // The transport gate: simulate a partition on the shared rig without killing a node.
            .route(
                "/test/unplug",
                axum::routing::post(test_endpoints::unplug).get(test_endpoints::unplug_state),
            )
            .route("/test/plug-in", axum::routing::post(test_endpoints::plug_in))
            .route("/test/dns-txt", axum::routing::post(test_endpoints::dns_txt))
            .route("/test/well-known", axum::routing::post(test_endpoints::well_known))
            .route("/test/attention", axum::routing::get(test_endpoints::attention))
            .route("/test/attention-primed", axum::routing::get(test_endpoints::attention_primed))
            .route("/test/group-partners", axum::routing::get(test_endpoints::group_partners))
            .route("/test/group-pass", axum::routing::post(test_endpoints::group_pass))
            .route("/test/backup-verify", axum::routing::post(test_endpoints::backup_verify))
            .route("/test/score-check", axum::routing::post(test_endpoints::score_check))
            .route("/test/shell", axum::routing::get(test_endpoints::shell_requests))
            .route("/test/window", axum::routing::get(test_endpoints::window_account));
    }

    let attention = state.attention.clone();
    let shell = state.shell.clone();
    let app = app
        // Sliding sessions (2026-10-01): a renewed session's cookie goes out again on the response.
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::renew_cookie))
        // Outside the renewal, so it sees the cookie that renewal sets (crawl.rs).
        .layer(axum::middleware::from_fn(crawl::label_caching))
        // Each request's time in the database, waiting and working (db.rs, 2026-10-03).
        .layer(axum::middleware::from_fn(db::tally_requests))
        .with_state(state.clone());
    // The Model Context Protocol (mcp.rs): mounted on the finished router, which its tools
    // dispatch to, so it sits outside the layers above and inside the trace below.
    let app = mcp::mount(app, state.clone());
    // A person's own domain (domainsite.rs): its paths become their address before anything routes
    // them - which a router's own layer can't do, since it runs once the route is chosen - so the
    // finished router is wrapped, as a service, inside one that routes nothing itself.
    let app = Router::new()
        .fallback_service(tower::Layer::layer(
            &axum::middleware::from_fn_with_state(state, domainsite::route),
            app,
        ))
        // The serving headers (ui.rs): outermost but the trace, so a person's domain and the MCP
        // door carry them too.
        .layer(axum::middleware::from_fn(ui::security_headers))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|req: &axum::http::Request<_>| {
                    info_span!(
                        "req",
                        method = %req.method(),
                        uri = %request_context::loggable_uri(req.uri()),
                        c_id = tracing::field::Empty,
                        remote_ip = tracing::field::Empty,
                        forwarded_for = tracing::field::Empty,
                    )
                })
                // No "started processing request" (2026-10-03): it was half of every request's
                // lines and said nothing the "finished" line - same span, plus latency and
                // status - doesn't.
                .on_request(()),
        )
        .into_make_service_with_connect_info::<SocketAddr>();

    lap("bound");
    Ok(Bound { listener, service: app, addr, attention, shell, waking })
}

/// The tracing subscriber, built HERE rather than in the binary (DESKTOP.md's quiet Stage 1
/// hazard): tracing targets follow the module path, so everything this crate logs is
/// `ringtome_node::*`, and a filter assembled in the binary from its own crate name would
/// match nothing at all - no error, just silence.
pub fn init_tracing(config: &Config) {
    init_tracing_with(config, &[])
}

/// ...and the same subscriber for an embedder that logs under its own crate name. The default
/// filter is built from THIS crate's name, so a shell's own lines land under a target nothing
/// in the filter mentions and vanish - which is the Stage 1 hazard again, one floor up, and it
/// cost a smoke test's "the remembered port is taken" warning before it was noticed
/// (2026-09-21). `RUST_LOG`, when set, still wins outright.
pub fn init_tracing_with(config: &Config, also: &[&str]) {
    let mut default = format!("{}=debug,tower_http=debug", env!("CARGO_CRATE_NAME"));
    for target in also {
        default.push_str(&format!(",{target}=debug"));
    }
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| default.into()),
    );
    #[cfg(not(target_os = "ios"))]
    let subscriber = subscriber.with(
        tracing_subscriber::fmt::layer()
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .with_ansi(config.is_dev()),
    );
    // On an iPhone the node logs to Apple's unified log instead, under the bundle identifier as
    // subsystem, where `log show`, Console.app and a TestFlight diagnostic find it (2026-11-26).
    // Instead, not as well: Tauri pipes an iOS app's stdout into the same log (`log_stdout`, from
    // `mobile_entry_point`), category `app` - but only in a debug build, whose `Logger` is on;
    // a release build reads the pipe and drops it. And what it does forward is 4 KB reads, not
    // lines, every level as one, colour codes kept: the first simulator run had each line twice,
    // once that way and once this.
    #[cfg(target_os = "ios")]
    let subscriber = {
        let _ = config;
        subscriber.with(tracing_oslog::OsLogger::new("net.lassam.ringtome", "node"))
    };
    subscriber.init();
    // And a panic's message, which Rust writes to stderr - dropped in a release build, the same
    // pipe: logged first, so the reason a phone's app died is in the same log as everything
    // before it.
    #[cfg(target_os = "ios")]
    {
        let then = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!("panic: {info}");
            then(info);
        }));
    }
}
