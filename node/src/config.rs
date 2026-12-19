//! Node configuration, loaded from environment variables with sane defaults.
//!
//! `Config` is the full internal configuration; `PublicConfig` is the subset safe to hand to a
//! browser client. The `RINGTOME_` prefix namespaces our vars.

use std::env;
use std::path::PathBuf;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    Dev,
    Prod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tenancy {
    /// Hosted node: many accounts, each gated behind its own login.
    Multi,
    /// Personal desktop app: one implicit account, login is a formality (the OS user is the tenant).
    Single,
}

/// The intended administrator's address (`RINGTOME_ADMIN_PERSONA_ID`): a speakable address
/// whose words check out, or a bare hex root; anything else is None.
pub fn parse_admin_persona(raw: &str) -> Option<[u8; 32]> {
    match crate::speakable::parse(raw.trim()) {
        Some(crate::speakable::Parsed::Ok(root)) => Some(root),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub app_version: String,
    /// Address the HTTP server binds to. Hosted nodes bind publicly (`0.0.0.0`); desktop mode
    /// binds `127.0.0.1`.
    pub bind_address: String,
    pub port: u16,
    /// The UDP port iroh's QUIC listens on (`RINGTOME_P2P_PORT`). Unset - the default - lets the
    /// OS pick a free one at boot, which is right for a laptop and wrong for a container or a
    /// firewall, where the port has to be known ahead of time to be published or opened
    /// (2026-09-25). A malformed value reads as unset; the port actually bound is logged at
    /// boot ("iroh endpoint online"), so a typo shows in the first lines.
    pub p2p_port: Option<u16>,
    /// Where per-user databases, key files, and other node state live.
    pub data_directory: PathBuf,
    /// Where backups are written (`RINGTOME_BACKUP_DIRECTORY`, backup.rs): one
    /// `backup_<UTC time>.tar.gz` per run. Default `<data directory>/backups`, which the backup
    /// itself leaves out. It holds the node's keys as well as its data - as private as the data
    /// directory, and ideally on another disk.
    pub backup_directory: PathBuf,
    /// Where uploaded media sits, in the clear, between arrival and transcode - deliberately
    /// disposable (defaults under the system temp dir). If a reboot wipes it mid-queue the
    /// affected uploads just fail and the user re-uploads; nothing durable is ever staged here.
    /// The plaintext only exists on this trusted, key-holding node; relaying nodes see only the
    /// encrypted AVIF. Overridable with `RINGTOME_QUARANTINE_DIRECTORY`.
    pub quarantine_directory: PathBuf,
    pub environment: Environment,
    /// The shell's per-launch secret (DESKTOP.md, Stage 3), when this node is embedded in one.
    ///
    /// Never at rest and never in a URL: the desktop shell mints it in memory at launch, sets it
    /// here, and injects it into its own webview before any page script runs. The node then takes
    /// it as proof - which is what makes "no login screen" safe, because a cookie can be carried
    /// by any caller that reaches loopback (another account on a family computer, a page in the
    /// user's browser navigating itself at a door) and a header cannot: a navigation has no way
    /// to set one, and a cross-site `fetch` that does is preflighted into a refusal.
    ///
    /// `RINGTOME_LAUNCH_TOKEN` fills it in LOCAL-TEST MODE ONLY, where there is no shell to mint
    /// one - the same posture as the SQL passthrough, and for the same reason: a real node must
    /// not take its house key from the environment, where `ps` can read it.
    pub launch_token: Option<String>,
    /// Whether this node serves many accounts (hosted) or one (desktop). See the `Session`
    /// extractor, which branches on it.
    pub tenancy: Tenancy,
    /// DANGEROUS. Enables an extremely compromised mode intended ONLY for local integration
    /// testing: it exposes a raw SQL passthrough endpoint over HTTP, disables rate limiting,
    /// skips the first-account admin bootstrap, and hashes passwords with minimal Argon2
    /// parameters (fast, weak). Never enable on a node that is reachable by anyone but the
    /// developer running its tests.
    pub local_test: bool,
    /// How this node publishes/resolves discovery records (`RINGTOME_DISCOVERY`): `off`,
    /// `local:<path>` (shared-folder simulation), or `mainline` (real DHT + relays). Default:
    /// `mainline` in a release build, `off` in a debug one (DiscoveryMode::from_env).
    /// Also selects the iroh preset: mainline gets `N0`, everything else `Minimal`.
    pub discovery: crate::net::discovery::DiscoveryMode,
    /// The pre-crunch upload ceiling: the largest RAW media a client may POST before transcode
    /// (scoped to the binary-upload routes). This is NOT the distribution size - ingest crushes
    /// media to a far smaller canonical artifact, and the ~10MB *output* cap is enforced in the
    /// transcode. This is purely "how big a raw upload will this node spend disk+CPU on". A public
    /// (multi-tenant) node is a DoS surface, so it defaults far lower than a single-tenant desktop;
    /// override with `RINGTOME_MAX_UPLOAD_BYTES`.
    pub max_upload_bytes: usize,
    /// The largest text/marquee document body a client may POST (scoped to the JSON doc routes).
    /// Unlike media, text isn't crushed - its upload size IS its stored-and-distributed size - so
    /// this is the *distribution* ceiling: the same ~10MB "nothing bigger moves on the network"
    /// bound that the transcode enforces on media output. A legitimate note is always kilobytes;
    /// this only caps a novel-stuffer. Override with `RINGTOME_MAX_DOCUMENT_BYTES`.
    pub max_document_bytes: usize,
    /// Admission (PROJECT_PLAN's Peeks, ruling 14, `net::admission`): incoming connections held at once,
    /// how many of those may still be unproven, and how many one peer may hold - a known one
    /// (this node has dialed it and been answered) or a stranger. `admit_reserved` of the
    /// connections are for known peers alone, so a flood of strangers can't shut them out. Over
    /// any of them a connection is closed at accept. `RINGTOME_ADMIT_MAX_CONNECTIONS`,
    /// `RINGTOME_ADMIT_MAX_UNPROVEN`, `RINGTOME_ADMIT_MAX_PER_PEER`,
    /// `RINGTOME_ADMIT_MAX_PER_STRANGER`, `RINGTOME_ADMIT_RESERVED`.
    pub admit_max_connections: usize,
    pub admit_max_unproven: usize,
    pub admit_max_per_peer: usize,
    pub admit_max_per_stranger: usize,
    pub admit_reserved: usize,
    /// The exchange budgets (PROJECT_PLAN's Peeks, ruling 2): entries and bytes one direction of one
    /// exchange may carry before it ends short and the requester is marked behind.
    /// `RINGTOME_SYNC_BUDGET_ENTRIES`, `RINGTOME_SYNC_BUDGET_BYTES`.
    pub sync_budget_entries: u64,
    pub sync_budget_bytes: u64,
    /// The serve side's first-frame deadline and both sides' whole-exchange wall clock, in
    /// milliseconds. `RINGTOME_SYNC_FIRST_FRAME_MS`, `RINGTOME_SYNC_EXCHANGE_MAX_MS`.
    pub sync_first_frame_ms: u64,
    pub sync_exchange_max_ms: u64,
    /// The identity-chain ceiling (PROJECT_PLAN's Peeks, ruling 3): a persona this node does not host whose
    /// identity entries would exceed it is refused at the gate. `RINGTOME_IDENTITY_CHAIN_CEILING`.
    pub identity_chain_ceiling: usize,
    /// The peek's footprint (PROJECT_PLAN's Peeks, ruling 6): bytes one peek may hold (fragments and their
    /// blobs) before it stops fetching; bytes all peeks may hold before the least recently
    /// looked at is evicted; and how long an unlooked-at peek lives. `RINGTOME_PEEK_MAX_BYTES`,
    /// `RINGTOME_PEEK_TOTAL_BYTES`, `RINGTOME_PEEK_EXPIRY_MS`.
    pub peek_max_bytes: u64,
    pub peek_total_bytes: u64,
    pub peek_expiry_ms: i64,
    /// The follow ceiling (PROJECT_PLAN's Peeks, ruling 8): how many newest POSTS entries a follow of a
    /// persona this node does not host fetches at first - a suffix whose oldest entry
    /// commits to the prefix; scrollback backfills beneath it on demand. Zero is whole.
    /// `RINGTOME_FOLLOW_POSTS_CEILING`.
    pub follow_posts_ceiling: u64,
    /// Whether this node serves the personas it follows to strangers, and says so to their
    /// authors (plans/CROWD.md, ruling 9). Off, a node answers strangers only about the
    /// personas it hosts - for a metered link, or an operator who would rather not.
    /// `RINGTOME_SERVE_CROWD` (default on; `0` or `false` turns it off).
    pub serve_crowd: bool,
    /// Whether this node serves the custom domains its personas claim and prove
    /// (plans/CUSTOM_DOMAINS.md, ruling 3). It costs nothing until a domain points here.
    /// `RINGTOME_CUSTOM_DOMAINS` (default on; `off`, `0` or `false` turns it off).
    pub custom_domains: bool,
    /// `RINGTOME_DOMAINS_TARGET`: the hostname a person points their domain at - behind Bunny, the
    /// pull zone's `*.b-cdn.net` name - which the settings page tells them to CNAME to. Unset,
    /// the page names no record to point with.
    pub domains_target: Option<String>,
    /// How long a changed identity must sit quiet before its peers get an eager push - batches
    /// a burst of writes into one exchange. Local writes ring the eager loop's doorbell
    /// (`Db::nudge_sync`) so the debounce clock starts at the write itself; the ~1s tick then
    /// finds the debounce open, making the write-to-peer floor ~debounce rounded up to a tick
    /// (a save is on its peers in roughly a second at defaults). The UI's own autosave
    /// debounce (~10s) is what batches a typing burst into one save, so this stays short.
    /// Override with `RINGTOME_SYNC_DEBOUNCE_MS`.
    pub sync_debounce_ms: i64,
    /// What this node's delivery door charges a stranger to knock, in leading zero bits
    /// (`ringtome_proto::pow`). Override with `RINGTOME_POW_REQUESTED_BITS`; zero turns the
    /// price off entirely.
    ///
    /// **Fixed at boot, never adjusted at runtime.** There is no flood detector and no dial:
    /// the price is what the operator set, and it stays there. The number exists so that it can
    /// be *re-set* - a default calibrated to tens of milliseconds on 2026 hardware is a
    /// rounding error on 2035 hardware, and an operator should be able to keep it honest
    /// without waiting for a release.
    ///
    /// An operator who sets this above what other nodes will pay has not raised a drawbridge -
    /// they have obliquely closed their own inbox to strangers, which is a legitimate thing to
    /// want and an illegitimate thing to do by accident. Hence the log line at boot.
    pub pow_requested_bits: u32,
    /// The most this node will spend to deliver one notice, in the same units. Override with
    /// `RINGTOME_POW_WILLING_BITS`.
    ///
    /// Separate from the price we *charge* because they answer different questions, and the gap
    /// between them is what stops a hostile door from farming our CPU: failing to deliver a
    /// notice is nearly free (the statement is already published; the subject learns it the
    /// moment they ever sync us), so this is a judgment about what the message is worth, not
    /// about what we are capable of.
    pub pow_willing_bits: u32,
    /// How many per-user databases stay open at once (the handle cache's size). A miss is a
    /// PER-FILE act - key unseal, decrypt, migration check, journal attach - so the cache is
    /// what keeps a node with many personas from paying it constantly; a node holding more
    /// personas than this thrashes, which is exactly what the 3-node test-data run found
    /// (150 databases per node against a cache of 128, 2026-08-08).
    ///
    /// It is a FILE DESCRIPTOR budget in disguise: roughly four per open database (main, WAL,
    /// shm, journal), so the default 128 is about 512 descriptors. Stock limits vary wildly -
    /// old macOS defaults to 256 soft, Linux commonly 1024, a tuned machine may allow a
    /// million - and a userspace p2p node gets whatever the host hands it, so this is a knob
    /// rather than a constant. Leave headroom: sockets (iroh, HTTP, blobs) come out of the
    /// same budget. Override with `RINGTOME_MAX_OPEN_DATABASES`.
    pub max_open_databases: u64,
    /// The unfurl endpoint's global outbound budget, in fetches per minute - also the burst
    /// capacity (one minute's allowance up front). This exists so a node can't be aimed at a
    /// foreign server as a load test; it is sized per NODE, not per user, so a single-user
    /// node is generous at the default 30 and a many-user node raises it to taste. Override
    /// with `RINGTOME_UNFURL_RATE_PER_MIN`.
    pub unfurl_rate_per_min: f64,
    /// Anti-entropy cadence: every interval, each identity with peers runs a full exchange with
    /// up to 3 randomly chosen peers, dirty or not (PROJECT_PLAN, sync discipline: random
    /// selection keeps the sync graph well-connected). Also the boot catch-up - the first pass
    /// fires immediately. Override with `RINGTOME_RESYNC_INTERVAL_SECS`.
    pub resync_interval_secs: u64,
    /// This node's human name - what a key hosted here is labeled with in its identity's
    /// device names (PROJECT_PLAN, Device Names). A desktop node defaults to the machine's
    /// hostname; a public operator sets the domain (`RINGTOME_NODE_NAME=ringtome.example`).
    /// Purely a label, conferring no authority anywhere. Since 2026-10-17 it is also what every
    /// Hello announces, for the other side's machine table (plans/NETWORK.md, ruling 1) - unless
    /// the operator renamed the machine on the Network page, which wins (`machines::node_name`).
    pub node_name: String,
    /// `RINGTOME_ADMIN_PERSONA_ID`: the persona the operator means to administer this node,
    /// by its speakable address (`serve-gush-7hyc…`). When set, the account that comes to
    /// host that persona - by minting it here, adopting it, or being re-homed with it - is
    /// made `node_admin` the moment it does, and the first account created on the node is
    /// NOT made an administrator by default. When unset, the first account is (the old rule).
    /// A value that is not a ringtome address refuses to boot: a typo must not quietly hand
    /// the node to whoever signs up first.
    pub admin_persona: Option<[u8; 32]>,
    /// Starter contacts (starters.rs, 2026-09-28): the people every persona created here begins
    /// knowing. The three built in on a prod node outside the test rig; `RINGTOME_STARTER_CONTACTS`
    /// replaces them (`none` empties the list). A list that will not parse refuses to boot.
    pub starter_contacts: Vec<crate::starters::Starter>,
    /// `RINGTOME_PUBLIC_URL`: the base URL this node is publicly reachable at
    /// (`https://my-node.ca`), declared by the operator - the node cannot verify its own
    /// reachability, so this is an assertion, not a discovery. When set, minted identity
    /// addresses carry it as the origin (Addressing: the origin slot is provenance and
    /// preferred first contact); when absent, addresses mint in the origin-free path form,
    /// which is the honest shape for a node the web cannot reach. `window.location` is
    /// deliberately NOT the fallback: the origin a browser happens to use (localhost, a LAN
    /// name, a tailnet alias) proves nothing about what the world can dial.
    pub public_url: Option<String>,
    /// `RINGTOME_PROXY_HOPS`: how many reverse proxies stand between the internet and this
    /// node, each adding one address to `X-Forwarded-For` (`RequestContext::client_ip`).
    /// Default 1 - the one Caddy or nginx on the same machine that SERVER.md describes. A CDN
    /// in front of that proxy is one more; a gateway that forwards to it is one more again.
    /// `0` ignores the header entirely (no proxy at all). Too low and every visitor shares the
    /// innermost proxy's address - one rate-limit bucket for everyone; too high and the
    /// visitor's own header picks their address - no rate limit at all. The header is only
    /// read from a loopback or private-network peer, so a node reached directly is never
    /// fooled by it, whatever this says.
    pub proxy_hops: usize,
}

/// The subset of configuration safe to expose to a browser client.
#[derive(Debug, Clone, Serialize)]
pub struct PublicConfig {
    pub app_version: String,
    pub environment: Environment,
    /// The node's publicly reachable base URL, if the operator declared one - see
    /// `Config::public_url`. The client mints shareable identity addresses with this as the
    /// origin; absent, it mints the origin-free path form.
    pub public_url: Option<String>,
}

impl Config {
    pub fn from_env() -> Self {
        let app_version = env!("CARGO_PKG_VERSION").to_string();

        let bind_address =
            env::var("RINGTOME_BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1".to_string());

        let port =
            env::var("RINGTOME_PORT").ok().and_then(|s| s.parse::<u16>().ok()).unwrap_or(5281);

        let p2p_port = env::var("RINGTOME_P2P_PORT")
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|p| *p != 0);

        let data_directory: PathBuf =
            env::var("RINGTOME_DATA_DIRECTORY").unwrap_or_else(|_| "./data".to_string()).into();

        let backup_directory: PathBuf = env::var("RINGTOME_BACKUP_DIRECTORY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_directory.join("backups"));

        let quarantine_directory = env::var("RINGTOME_QUARANTINE_DIRECTORY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::temp_dir().join("ringtome-upload-quarantine"));

        // A RELEASE build is a prod node unless told otherwise (2026-09-25, packaging server
        // nodes): a dev node serves its UI from a path on the machine that compiled it, which
        // exists nowhere else, so a downloaded binary left at the old default served a broken
        // page. A debug build - `just start`, the rig - keeps dev, which is what hot reload is.
        let environment = match env::var("RINGTOME_ENVIRONMENT").as_deref() {
            Ok("prod") => Environment::Prod,
            Ok("dev") => Environment::Dev,
            _ if cfg!(debug_assertions) => Environment::Dev,
            _ => Environment::Prod,
        };

        let tenancy = match env::var("RINGTOME_TENANCY").as_deref() {
            Ok("single") => Tenancy::Single,
            _ => Tenancy::Multi,
        };

        let local_test = matches!(env::var("RINGTOME_LOCAL_TEST").as_deref(), Ok("1") | Ok("true"));

        let launch_token = if local_test {
            env::var("RINGTOME_LAUNCH_TOKEN").ok().filter(|t| !t.trim().is_empty())
        } else {
            None
        };

        let discovery = crate::net::discovery::DiscoveryMode::from_env();

        // Pre-crunch upload ceiling. Default by role: a desktop node ingests its own phone media,
        // so it's generous; a public node accepts uploads from strangers, so it defaults FAR lower
        // (a stranger POSTing 1GB to fail-transcode is an attack). "Public should be much lower"
        // is baked in as the default rather than left to the operator to remember - secure by
        // default - but any operator can override it either way with RINGTOME_MAX_UPLOAD_BYTES.
        let upload_default = match tenancy {
            Tenancy::Single => 1024 * 1024 * 1024, // 1 GiB: your own device, your own media
            Tenancy::Multi => 128 * 1024 * 1024,   // 128 MiB: a public node is a DoS surface
        };
        let max_upload_bytes = env::var("RINGTOME_MAX_UPLOAD_BYTES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(upload_default);

        // The distribution ceiling for a text document, same on every node (text is stored as
        // uploaded - no crush - so this bound is what actually crosses the wire). 10 MiB ~= a few
        // novels; real notes are kilobytes.
        let max_document_bytes = env::var("RINGTOME_MAX_DOCUMENT_BYTES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(10 * 1024 * 1024);

        // Admission and exchange dials (PROJECT_PLAN's Peeks, slice 1). Every one refuses rather than
        // queues; the defaults are sized for a small multi-tenant node.
        let dial = |name: &str, default: u64| -> u64 {
            env::var(name).ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(default)
        };
        // Sized for fleets, not for one visitor: a peer NODE carries every persona it fronts,
        // so one peer legitimately holds dozens of connections at once (the five-node rig
        // found a cap of eight refusing a quarter of a million fragment asks, 2026-09-05).
        let admit_max_connections = dial("RINGTOME_ADMIT_MAX_CONNECTIONS", 512) as usize;
        let admit_max_unproven = dial("RINGTOME_ADMIT_MAX_UNPROVEN", 256) as usize;
        let admit_max_per_peer = dial("RINGTOME_ADMIT_MAX_PER_PEER", 128) as usize;
        // The same as a known peer's by default (2026-10-21): a peek alone opens a fragment
        // connection per post, 41 at once, and a node of many readers can be several peeks
        // from one key. 16 refused honest reading; the dial is for an operator who'd trade it.
        let admit_max_per_stranger = dial("RINGTOME_ADMIT_MAX_PER_STRANGER", 128) as usize;
        let admit_reserved = dial("RINGTOME_ADMIT_RESERVED", 64) as usize;
        let sync_budget_entries = dial("RINGTOME_SYNC_BUDGET_ENTRIES", 5_000);
        let sync_budget_bytes = dial("RINGTOME_SYNC_BUDGET_BYTES", 64 * 1024 * 1024);
        let sync_first_frame_ms = dial("RINGTOME_SYNC_FIRST_FRAME_MS", 10_000);
        let sync_exchange_max_ms = dial("RINGTOME_SYNC_EXCHANGE_MAX_MS", 10 * 60 * 1000);
        let identity_chain_ceiling = dial("RINGTOME_IDENTITY_CHAIN_CEILING", 10_000) as usize;
        let peek_max_bytes = dial("RINGTOME_PEEK_MAX_BYTES", 64 * 1024 * 1024);
        let peek_total_bytes = dial("RINGTOME_PEEK_TOTAL_BYTES", 2 * 1024 * 1024 * 1024);
        let peek_expiry_ms = dial("RINGTOME_PEEK_EXPIRY_MS", 7 * 24 * 60 * 60 * 1000) as i64;
        let follow_posts_ceiling = dial("RINGTOME_FOLLOW_POSTS_CEILING", 5_000);
        let serve_crowd =
            !matches!(env::var("RINGTOME_SERVE_CROWD").as_deref(), Ok("0") | Ok("false"));
        let custom_domains = !matches!(
            env::var("RINGTOME_CUSTOM_DOMAINS").as_deref(),
            Ok("off") | Ok("0") | Ok("false")
        );
        let domains_target = env::var("RINGTOME_DOMAINS_TARGET")
            .ok()
            .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        // Floored at 8: a cache too small to hold the handles one request touches would
        // thrash on a single operation, which is worse than any descriptor it saves.
        let max_open_databases = env::var("RINGTOME_MAX_OPEN_DATABASES")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(128)
            .max(8);

        // The delivery price, both halves. Read here rather than at the door so that "what does
        // this node charge" is answerable by reading one struct, and so a bad value fails at
        // boot instead of on the first stranger's knock.
        let bits = |name: &str| {
            env::var(name)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(ringtome_proto::pow::DEFAULT_BITS)
        };
        let pow_requested_bits = bits("RINGTOME_POW_REQUESTED_BITS");
        let pow_willing_bits = bits("RINGTOME_POW_WILLING_BITS");

        let sync_debounce_ms = env::var("RINGTOME_SYNC_DEBOUNCE_MS")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(750);

        let resync_interval_secs = env::var("RINGTOME_RESYNC_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(300);

        let unfurl_rate_per_min = env::var("RINGTOME_UNFURL_RATE_PER_MIN")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(30.0);

        // Env wins; otherwise the machine's hostname - the name a person already calls this
        // computer. An unresolvable hostname falls back to a constant rather than failing boot:
        // the name is a label, and labels must never be load-bearing. Clamped once here to the
        // device-name cap (at a char boundary), so every downstream write is a valid label.
        let node_name = {
            let raw = env::var("RINGTOME_NODE_NAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    let host = gethostname::gethostname().to_string_lossy().into_owned();
                    if host.trim().is_empty() {
                        "unnamed-node".to_string()
                    } else {
                        host
                    }
                });
            let mut end = raw.len().min(crate::record::store::Devices::MAX_NAME_BYTES);
            while !raw.is_char_boundary(end) {
                end -= 1;
            }
            raw[..end].to_string()
        };

        // Trailing slashes trimmed once here so every consumer can append `/id/...` blindly;
        // a blank or whitespace value is the same as unset.
        let public_url = env::var("RINGTOME_PUBLIC_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let proxy_hops = env::var("RINGTOME_PROXY_HOPS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(1);
        let admin_persona = match env::var("RINGTOME_ADMIN_PERSONA_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            None => None,
            Some(raw) => match parse_admin_persona(&raw) {
                Some(root) => Some(root),
                None => {
                    eprintln!("RINGTOME_ADMIN_PERSONA_ID is not a ringtome address: {raw:?} - refusing to boot rather than guess who administers this node");
                    std::process::exit(2);
                }
            },
        };

        let starter_contacts = match crate::starters::configured(
            env::var("RINGTOME_STARTER_CONTACTS").ok().as_deref(),
            environment == Environment::Prod,
            local_test,
        ) {
            Ok(list) => list,
            Err(e) => {
                eprintln!("RINGTOME_STARTER_CONTACTS: {e} - refusing to boot rather than seed the wrong people");
                std::process::exit(2);
            }
        };

        Self {
            app_version,
            bind_address,
            port,
            p2p_port,
            data_directory,
            backup_directory,
            quarantine_directory,
            environment,
            launch_token,
            tenancy,
            local_test,
            discovery,
            max_upload_bytes,
            max_document_bytes,
            admit_max_connections,
            admit_max_unproven,
            admit_max_per_peer,
            admit_max_per_stranger,
            admit_reserved,
            sync_budget_entries,
            sync_budget_bytes,
            sync_first_frame_ms,
            sync_exchange_max_ms,
            identity_chain_ceiling,
            peek_max_bytes,
            peek_total_bytes,
            peek_expiry_ms,
            follow_posts_ceiling,
            serve_crowd,
            custom_domains,
            domains_target,
            max_open_databases,
            sync_debounce_ms,
            pow_requested_bits,
            pow_willing_bits,
            resync_interval_secs,
            unfurl_rate_per_min,
            node_name,
            public_url,
            proxy_hops,
            admin_persona,
            starter_contacts,
        }
    }

    pub fn is_dev(&self) -> bool {
        self.environment == Environment::Dev
    }

    /// The minimum password length, derived from reachability rather than tenancy: a node
    /// bound to loopback can only be reached by someone already at the machine, so a short
    /// PIN is an honest posture there ("breaching physical access is the rare case") - while
    /// any non-loopback bind faces the network and keeps the 8-character floor, regardless of
    /// how many accounts it holds. An unparseable bind address (e.g. `localhost`) fails
    /// closed to the strict floor; use `127.0.0.1` to get the relaxed one.
    ///
    /// Asked per request (security pass, 2026-10-21): a loopback bind behind a reverse proxy -
    /// what SERVER.md recommends - is the whole internet arriving on loopback, and it gave
    /// strangers 1-character passwords. Only a request that is itself from the machine
    /// (`RequestContext::is_direct_loopback`) gets the relaxed floor.
    pub fn password_min_len(&self, ctx: &crate::request_context::RequestContext) -> usize {
        let loopback = self
            .bind_address
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
        if loopback && ctx.is_direct_loopback() {
            1
        } else {
            8
        }
    }

    pub fn public(&self) -> PublicConfig {
        PublicConfig {
            app_version: self.app_version.clone(),
            environment: self.environment,
            public_url: self.public_url.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_intended_administrator_is_an_address_or_nothing() {
        let root = [7u8; 32];
        let speak = crate::speakable::speakable(&root);
        assert_eq!(parse_admin_persona(&speak), Some(root), "a speakable address");
        assert_eq!(parse_admin_persona(&format!("  {speak} ")), Some(root), "whitespace forgiven");
        assert_eq!(parse_admin_persona(&hex::encode(root)), Some(root), "the hex spelling");
        assert_eq!(parse_admin_persona("serve-gush-notakey"), None);
        assert_eq!(parse_admin_persona(""), None);
    }
}
