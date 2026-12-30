//! The sync engine: Ringtome sync protocol v1 over iroh streams.
//!
//! One connection performs a **symmetric exchange**:
//!
//! ```text
//! requester -> responder:  Hello(root, my frontiers)
//! responder -> requester:  Hello(root, its frontiers), entries I lack, Done
//! requester -> responder:  entries it lacks, Done
//! ```
//!
//! Entries always stream **identity chains first** (service 0 sorts first), so the authority
//! context precedes the content it validates. Every arriving entry passes the **validation
//! gate** before storage - strict decode, signature, chain contiguity, key-tree membership,
//! revocation ceilings - because sync is the trust boundary: a row in `entries` is believed by
//! everything downstream, so nothing gets a row without earning it (PROJECT_PLAN, Iroh Protocol
//! Mapping: "gate here!").

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{anyhow, bail, Context, Result};
use iroh::endpoint::{Connection, SendStream};
use iroh::EndpointAddr;
use ringtome_proto::crown::KeyStatus;
use ringtome_proto::registry::{entry_type, service};
use ringtome_proto::sync::{Crowd, Frontier, MemberProof, SyncMessage};
use ringtome_proto::{validate_next, Ceiling, Crown, SignedEntry, ZERO_HASH};

use crate::clock::now_ms;
use crate::db::Db;
use crate::net::p2p::{read_frame, write_frame};
use crate::pubkey;
use crate::AppState;

/// Outcome of one exchange, for logs and API responses.
#[derive(Debug, Default, serde::Serialize)]
pub struct ExchangeStats {
    pub received: u64,
    pub rejected: u64,
    /// Entries that arrived already held (`IngestOutcome::duplicates`).
    pub duplicates: u64,
    pub sent: u64,
    /// Document bodies fetched from this peer after the entry exchange (headers ride sync;
    /// bodies ride iroh-blobs - see `documents::fetch_missing_bodies`).
    pub bodies_fetched: u64,
    /// The exchange ended short of the peer's frontier - a budget cut on either side, or
    /// the peer simply held more than one pass carries. A mark, never a fault: the next
    /// pass continues from the frontier (PROJECT_PLAN's Peeks, ruling 2).
    pub behind: bool,
    /// How far apart the two were when it began, both ways (`syncstatus::gap`) - whole exchanges.
    #[serde(skip)]
    pub gap: Option<(u64, u64)>,
    /// No exchange ran: a pull of the same thing from the same computer was already waiting
    /// (`syncstatus::begin_pull`), and will carry what this one wanted. Nothing failed, but the
    /// computer hasn't answered either, so a caller that asks "who answered?" must look here
    /// (`idface::race`).
    #[serde(skip)]
    pub skipped: bool,
}

/// Services that never cross the identity boundary: synced only between an identity's own
/// (member-proven) nodes. Everything about them is withheld from strangers - the entries, the
/// frontiers, even the count of chains (the *timing and volume* of private activity is itself
/// private metadata; PROJECT_PLAN, Chains).
pub fn is_private_service(svc: u32) -> bool {
    svc == service::IDENTITY_PRIVATE
        || svc == service::GENERAL_PRIVATE
        || svc == service::DOCUMENTS_PRIVATE
        || svc == service::DOC_META_PRIVATE
        || svc == service::INBOX_TRUSTED
        || svc == service::INBOX_STRANGER
        || svc == service::INBOX_MURMURS
}

/// Services whose chains may be admitted as a SUFFIX - starting above seq 0, or jumping past a
/// gap - because their holders prune by policy: the inbox tiers (PROJECT_PLAN, Tiered inbox
/// chains: retention is count-based, and "nobody plays deep archive for inbox chains") and room
/// chains (CHAT.md, ruling 6: each speaker's chain is pruned beneath the room's budget).
///
/// The narrowness is the security argument. Identity chains are authority and MUST linearize
/// from genesis (a truncated lineage is the forgery the usurper stamp exists to catch); content
/// chains generally still promise "the prefix you are missing exists and is committed to"
/// (Shallow Sync's lazy backfill). An inbox chain promises neither: its prefix is
/// *deliberately destroyed*, the entries are the persona's own nodes talking to each other
/// behind the member-proof gate, and the worst a gap can hide is a notice nobody kept. A room
/// chain is pruned the same way on the nodes that only cache the room, but the gate drops held
/// history for one only there: a hosted speaker's lane stays full-fat and the room's archivist
/// keeps it whole (`ingest_batch_in`, POLISH_AUDIT item 6). Widening this list is a design act,
/// not a convenience.
pub fn service_allows_suffix(svc: u32) -> bool {
    svc == service::INBOX_TRUSTED || svc == service::INBOX_STRANGER || svc == service::CHAT
}

/// The services a room-scoped exchange carries (CHAT.md, rulings 4 and 9): the room chain,
/// and the identity and profile at headers depth that its readers need to verify and name
/// the speaker - nothing else of theirs.
pub const ROOM_SCOPE: &[u32] = &[service::IDENTITY_PUBLIC, service::PROFILE_PUBLIC, service::CHAT];

// A persona held here ONLY for a room (security pass, 2026-10-21). The room lane is how a
// newcomer's chain reaches the room's node, so it takes personas nobody here has heard of -
// and it took them at a follow's budget, from any fresh key that named an open room, into a
// new database each: the one way left to fill a node's disk without an account. A room-only
// persona is now small, few, and gone when it says nothing.

/// One room-only exchange's read: a newcomer's identity, profile and lines in one room fit
/// many times over; a longer history arrives over passes, as any cut one does.
const ROOM_ONLY_ENTRIES: u64 = 500;
const ROOM_ONLY_BYTES: u64 = 2 * 1024 * 1024;
/// Past this on disk, a room-only persona's pushes are read no further.
const ROOM_ONLY_MAX_BYTES: i64 = 16 * 1024 * 1024;
/// New room-only personas an hour, for one room and across the node. Between them and the
/// eviction sweep's hour of quiet (`eviction`), they bound what strangers can make here.
const ROOM_NEWCOMERS_PER_ROOM: u32 = 20;
const ROOM_NEWCOMERS_PER_NODE: u32 = 100;
const HOUR_MS: i64 = 60 * 60 * 1000;

/// The content chains a FOLLOW may hold as a suffix (PROJECT_PLAN's Peeks, ruling 8, the design act the
/// suffix list's own comment named): the posts chain, on a persona this node does not host.
/// The oldest held entry's `prev_hash` commits to the whole prefix, so everything held
/// verifies as authored and a backfill must hash-match the commitment or be refused. A
/// hosted persona's own chains are never shallow - agenting stays full-fat - which is why
/// this is asked beside "is this a foreign gate" and never alone.
pub const CEILING_SERVICES: &[u32] = &[service::POSTS];

/// What one exchange asks for beyond its scope (PROJECT_PLAN's Peeks, slice 5): the Hello's depth slot.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask {
    pub ceiling: u64,
    pub below: u64,
}

// `service::REBROADCASTS` is deliberately in NEITHER list above: it is public (a rebroadcast is
// a public act - the whole point is that other people see what you shared) and it is whole, not
// suffixed (the pointers are small, and a reader who holds only the tail of your shares would
// silently mis-fold a retraction whose original share fell off the front).

/// A frontier list narrowed to a Hello's scope - empty scope means everything, unchanged.
fn scoped_frontiers(
    frontiers: Vec<Frontier>,
    wanted: &[u32],
    instances: &[[u8; 16]],
    member: bool,
) -> Vec<Frontier> {
    frontiers
        .into_iter()
        .filter(|f| wanted.is_empty() || wanted.contains(&f.service))
        .filter(|f| instance_in_scope(f.service, f.instance, instances, member))
        .collect()
}

/// A per-instance chain travels on an exchange that names its instance (CHAT.md, ruling 4 -
/// a room's lane, never a follower's pull of a persona's every room) - and, whatever the
/// scope, between a persona's OWN computers: a proven member replicates all of the persona's
/// chains, rooms included, as it always has (found 2026-09-18, when a message said on one
/// computer never reached the persona's other one). A chain with no instance is in every
/// scope. A public group's public lane (plans/PUBLIC_GROUPS.md) travels as a chain with no
/// instance does, on every exchange - so a follower of a member learns the groups they're in, and
/// a node outside a public group, which the group's door never names an instance to, is still
/// served its roster.
fn instance_in_scope(
    service: u32,
    instance: Option<[u8; 16]>,
    instances: &[[u8; 16]],
    member: bool,
) -> bool {
    match instance {
        None => true,
        Some(_) if service == ringtome_proto::registry::service::GROUP_PUBLIC => true,
        Some(i) => member || instances.contains(&i),
    }
}

/// This identity's held ranges, one per stored chain. Private chains appear only when the peer
/// has proven membership.
///
/// **Served from the chain-heads memo** (2026-08-10). This used to `GROUP BY` the whole entries
/// table with a correlated subquery per group, on a table that grows with the identity's entire
/// history - and it is one of the hottest reads in the node: both sides of every sync exchange,
/// the live-cache stream stamp, and `resync::eager_root`, whose tick is one SECOND. Profiling an
/// idle dev network put 399 of 400 samples inside exactly this query. The memo answers the same
/// question by primary-key prefix, is fed by every writer at the moment it holds the fact, and
/// is verified against the log once per persona per process at database open; `frontier::
/// memo_chains` carries the full "lags but never leads" argument. The scan survives as the
/// fallback for handles with no memo attached - bare test databases, and `node.db` itself.
pub async fn local_frontiers(db: &Db, include_private: bool) -> Result<Vec<Frontier>> {
    let rows: Vec<crate::net::frontier::MemoChain> = match (db.memo(), db.root()) {
        (Some(memo), Some(root)) => crate::net::frontier::memo_chains(memo, root).await?,
        _ => chain_ranges(db).await?,
    };

    rows.into_iter()
        .filter(|(_, svc, _, _, _, _)| include_private || !is_private_service(*svc))
        .map(|(author_hex, svc, instance, floor, head, head_hash)| {
            let author = pubkey::decode(&author_hex)
                .ok_or_else(|| anyhow!("corrupt author pubkey in a chain record"))?;
            Ok(Frontier { author, service: svc, instance, floor, head, head_hash })
        })
        .collect()
}

/// Every chain this identity stores, as `(author_hex, service, instance, floor, head,
/// head_hash)` - the chain-heads memo's reconciliation read
/// (`net::frontier::reconcile_from_entries`). Lives here because `entries` is this module's
/// table; the memo is fed at write time and this is the recovery path that re-derives it
/// after a crash between the dual writes.
pub async fn chain_ranges(db: &Db) -> Result<Vec<crate::net::frontier::MemoChain>> {
    // A seek per chain, never a pass over the log. The correlated head-hash subquery inside a
    // GROUP BY ran once per ENTRY rather than once per chain - quadratic, 1.9 s for 7 chains on
    // a 700-post persona and the whole of an 86-second first load after a reboot, since this
    // runs at every database's first open (2026-10-01); its replacement, one GROUP BY scan, was
    // still a read of every entry held (the 2026-10-07 plan audit). Now the chains are found a
    // seek apiece (`imaol::chain_keys`), and each one's floor and head are a seek from each end.
    let mut out = Vec::new();
    for (author_hex, svc, instance) in crate::record::imaol::chain_keys(db).await? {
        let key = (author_hex.as_str(), svc, instance.clone());
        let (floor,): (i64,) = db
            .fetch_one(crate::record::imaol::CHAIN_FLOOR, key.clone())
            .await
            .context("reading a chain's floor")?;
        let (head, hash): (i64, Vec<u8>) = db
            .fetch_one(crate::record::imaol::CHAIN_HEAD, key)
            .await
            .context("reading a chain's head")?;
        let hash: [u8; 32] =
            hash.try_into().map_err(|_| anyhow!("corrupt entry_hash in entries table"))?;
        out.push((
            author_hex,
            svc as u32,
            crate::db::instance_of(&instance),
            floor as u64,
            head as u64,
            hash,
        ));
    }
    Ok(out)
}

/// Entries read (and held) at once while streaming one chain to a peer. The send path used to
/// materialize the WHOLE transfer before writing a byte - a first sync of a big identity (a
/// 50k-contact ledger is ~200k entries) meant tens of megabytes resident on the sender and
/// again on the receiver, on exactly the hardware the adoption ceremony targets. Paging makes
/// the sender's residency this constant instead of the history's size.
const SEND_PAGE_ENTRIES: usize = 512;

/// Stream every stored entry the peer's frontiers say it lacks, identity chains first (service
/// ascending puts service 0 at the front), each chain in seq order, a page at a time. Returns
/// entries sent. Private chains are streamed only to member-proven peers.
#[allow(clippy::too_many_arguments)]
async fn send_missing(
    db: &Db,
    peer_frontiers: &[Frontier],
    send: &mut SendStream,
    include_private: bool,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
    budget: &mut crate::net::admission::Budget,
) -> Result<(u64, bool)> {
    let mut sent = 0u64;
    let mut missing =
        MissingEntries::plan(db, peer_frontiers, include_private, wanted, instances, ask).await?;
    // Which chains this send was, from where and how many (plans/SYNC_STATUS.md, piece 7): an
    // exchange that sends a full budget the peer then drops says, in one debug line, what it was.
    let mut by_chain: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let summarise = tracing::enabled!(tracing::Level::DEBUG);
    let mut cut = false;
    while let Some(bytes) = missing.next().await? {
        // The send budget (PROJECT_PLAN's Peeks, ruling 2): short of the peer's need is a pass, not a
        // failure - they will see they are still behind and come back.
        if !budget.take(bytes.len()) {
            cut = true;
            break;
        }
        if summarise {
            if let Ok(e) = SignedEntry::decode(&bytes) {
                let chain = e.entry().chain;
                let key = format!(
                    "{}:{}{}",
                    chain.service,
                    &hex::encode(chain.author)[..8],
                    chain
                        .instance
                        .map(|i| format!(":{}", &hex::encode(i)[..8]))
                        .unwrap_or_default()
                );
                let (from, count) = by_chain.entry(key).or_insert((e.entry().seq, 0));
                *from = (*from).min(e.entry().seq);
                *count += 1;
            }
        }
        write_frame(send, &SyncMessage::Entry(bytes)).await?;
        sent += 1;
    }
    if summarise && !by_chain.is_empty() {
        let chains: Vec<String> =
            by_chain.iter().map(|(k, (from, n))| format!("{k} from {from} x{n}")).collect();
        tracing::debug!(root = db.root().unwrap_or("?"), sent, cut, chains = %chains.join(", "),
            "sent by chain");
    }
    Ok((sent, cut))
}

/// One chain, whole: `(author, service, instance)` - the key every gate, planner and memo
/// groups by since the third element (CHAT.md slice 0, 2026-09-18).
type ChainKey = ([u8; 32], u32, Option<[u8; 16]>);

/// A backfill in flight: `(author_hex, service, instance, lowest, next)`.
type Backfill = (String, u32, Option<[u8; 16]>, u64, u64);

/// One chain a peer is behind on: where its ordinary entries resume, plus the fork proof to
/// put in front of them when there is one.
struct ChainSend {
    author_hex: String,
    service: u32,
    /// The chain's instance (`ChainId::instance`), none for a one-chain-per-key service.
    instance: Option<[u8; 16]>,
    /// The EQUIVOCATION window's one entry: our own entry at the peer's claimed head, when
    /// our hash there differs from theirs. See `missing_plan`.
    evidence: Option<Vec<u8>>,
    /// The first seq the peer lacks.
    from_seq: u64,
    /// A range BENEATH the peer's floor to send first (PROJECT_PLAN's Peeks, slice 5, scrollback's
    /// backfill): `(from, to)` inclusive.
    backfill: Option<(u64, u64)>,
    /// The last seq to send: this node's head when the plan was made, and so - for a responder,
    /// which plans just after its Hello - the head it claimed. An entry appended later waits for
    /// the next exchange. Sent past it, it reached the requester above the head this node had
    /// claimed, and the requester sent it straight back as something this node lacked: under
    /// an upload, 1,704 resends of 3,048 sent in an hour, every one a duplicate check
    /// (2026-10-13). Read from the table, not the memo, which may lag it.
    upto: Option<u64>,
}

/// The chain a send is draining: author, service, instance, next page's first seq, last seq to
/// send (`ChainSend::upto`).
type Draining = (String, u32, Option<[u8; 16]>, u64, Option<u64>);

/// A peer's missing entries, yielded one at a time and read a page at a time - the whole
/// point being that nothing here ever holds a transfer. At most one page (plus a fork proof)
/// is resident, whatever the history's size.
///
/// One walk, two sinks: `send_missing` writes each entry to the wire, and the gate tests
/// collect them (`missing_for_peer`). Keeping the paging arithmetic in `next` rather than in
/// each sink is what lets a test of the collector be a test of what the wire does - the
/// alternative, one loop per sink, is two copies whose seam bugs only one of them proves.
pub(crate) struct MissingEntries<'a> {
    db: &'a Db,
    chains: std::vec::IntoIter<ChainSend>,
    /// The chain being drained: `(author_hex, service, instance, next page's first seq, last
    /// seq to send)`.
    current: Option<Draining>,
    /// The bounded range beneath the peer's floor still to send, `(lowest, next)` inclusive,
    /// walked downward from `next`.
    backfill: Option<Backfill>,
    /// Read and not yet yielded: at most one page, plus a leading fork proof.
    page: VecDeque<Vec<u8>>,
    /// Whether the current chain may have more pages (the last one came back full).
    more: bool,
}

impl<'a> MissingEntries<'a> {
    /// Plan what this peer lacks; read nothing yet.
    async fn plan(
        db: &'a Db,
        peer_frontiers: &[Frontier],
        include_private: bool,
        wanted: &[u32],
        instances: &[[u8; 16]],
        ask: Ask,
    ) -> Result<MissingEntries<'a>> {
        Ok(MissingEntries {
            db,
            chains: missing_plan(db, peer_frontiers, include_private, wanted, instances, ask)
                .await?
                .into_iter(),
            current: None,
            backfill: None,
            page: VecDeque::new(),
            more: false,
        })
    }

    /// The next entry the peer lacks, or `None` at the end of every chain.
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(bytes) = self.page.pop_front() {
                return Ok(Some(bytes));
            }
            // The backfill beneath the peer's floor goes first, walked DOWNWARD from the
            // floor: a budget cut then leaves a run that still joins the floor's commitment,
            // where a cut of an upward walk would leave the genesis and no join at all.
            if let Some((author_hex, service, instance, lowest, next)) = self.backfill.clone() {
                let rows =
                    chain_page_down(self.db, &author_hex, service, instance, next, lowest).await?;
                match rows.last() {
                    Some((last_seq, _)) if *last_seq > lowest => {
                        self.backfill = Some((author_hex, service, instance, lowest, last_seq - 1));
                    }
                    _ => self.backfill = None,
                }
                self.page.extend(rows.into_iter().map(|(_, bytes)| bytes));
                continue;
            }
            // The current chain may have more: read one page. A short page (or none) means
            // this chain is finished, and the next loop turn moves on.
            if self.more {
                if let Some((author_hex, service, instance, from_seq, upto)) = self.current.clone()
                {
                    let mut rows =
                        chain_page(self.db, &author_hex, service, instance, from_seq).await?;
                    self.more = rows.len() == SEND_PAGE_ENTRIES;
                    if let Some(upto) = upto {
                        // Nothing past the head this node held when it planned (`ChainSend::upto`).
                        if rows.iter().any(|(seq, _)| *seq >= upto) {
                            self.more = false;
                        }
                        rows.retain(|(seq, _)| *seq <= upto);
                    }
                    if let Some((last_seq, _)) = rows.last() {
                        // Advance by the seq actually read, never by a count: a shallow-held
                        // chain's floor is not zero, and its seqs are dense only within what
                        // is held.
                        self.current = Some((author_hex, service, instance, last_seq + 1, upto));
                    }
                    self.page.extend(rows.into_iter().map(|(_, bytes)| bytes));
                    continue;
                }
            }
            match self.chains.next() {
                Some(chain) => {
                    self.page.extend(chain.evidence);
                    self.backfill = chain.backfill.map(|(from, to)| {
                        (chain.author_hex.clone(), chain.service, chain.instance, from, to)
                    });
                    self.more = chain.upto.is_none_or(|upto| chain.from_seq <= upto);
                    self.current = Some((
                        chain.author_hex,
                        chain.service,
                        chain.instance,
                        chain.from_seq,
                        chain.upto,
                    ));
                }
                None => return Ok(None),
            }
        }
    }
}

/// What a peer with these frontiers is missing, as a PLAN rather than a payload: which chains,
/// from which seq, and any fork proof to lead with. Bytes come from `chain_page`, so neither
/// this nor its caller ever holds a whole transfer - and the selection stays testable against
/// raw databases, which is what this function was split out for in the first place.
///
/// The ordinary rule: start just past their head. The exception is the EQUIVOCATION window:
/// a peer whose frontier matches ours in height but not in `head_hash` holds a different
/// chain than we do - "a peer comparing ranges alone sees agreement where there is a
/// divergence" (proto::sync::Frontier). Range arithmetic would send nothing forever, each
/// side concluding the other lacks nothing while their fingerprints disagree. So we send our
/// head entry anyway: one entry, and the receiver now holds two valid signatures at the same
/// (chain, seq) - portable, self-proving evidence of a fork ("forks are self-proving" -
/// PROJECT_PLAN, IM-AOL), which its gate records rather than stores. The check runs at the
/// peer's claimed head, whatever our own height - so unequal-length forks are caught too,
/// from whichever side holds an entry at the other's head; what nobody finds is the exact
/// fork POINT (that bisect is unnecessary for condemnation - one proven double-sign is
/// enough).
async fn missing_plan(
    db: &Db,
    peer_frontiers: &[Frontier],
    include_private: bool,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
) -> Result<Vec<ChainSend>> {
    let peer: HashMap<ChainKey, (u64, [u8; 32])> = peer_frontiers
        .iter()
        .map(|f| ((f.author, f.service, f.instance), (f.head, f.head_hash)))
        .collect();
    let peer_floor: HashMap<ChainKey, u64> =
        peer_frontiers.iter().map(|f| ((f.author, f.service, f.instance), f.floor)).collect();

    // Which chains do we hold? From the MEMO (2026-08-10, the full-chain audit) - this was a
    // `SELECT DISTINCT author_pubkey, service FROM entries`, a full scan of the log per sync
    // exchange to learn a list `chain_heads` already keeps.
    //
    // The trust argument is gentler here than the one `local_frontiers` carries, because this
    // list decides what we SEND rather than what we claim to hold. A memo that named a chain
    // we lack costs an empty page and nothing else; a memo that missed one delays that chain
    // to the next exchange, and the memo is reconciled against the log at every database open
    // and healed by the frontier sweep. Neither direction can lose history.
    type Chain = (String, i64, Option<[u8; 16]>, Option<u64>);
    let mut chains: Vec<Chain> = match (db.memo(), db.root()) {
        (Some(memo), Some(root)) => crate::net::frontier::memo_chains(memo, root)
            .await?
            .into_iter()
            .map(|(author_hex, svc, instance, _, head, _)| {
                (author_hex, i64::from(svc), instance, Some(head))
            })
            .collect(),
        _ => crate::record::imaol::chain_keys(db)
            .await
            .context("listing chains")?
            .into_iter()
            .map(|(a, s, i)| (a, s, crate::db::instance_of(&i), None))
            .collect(),
    };
    // **Identity chains strictly first** - the module's own promise, and the reason this is
    // sorted rather than taken in whatever order a table hands back: the authority context has
    // to precede the content it validates, and IDENTITY_PUBLIC is service 0. The old query got
    // this from an `ORDER BY service, author_pubkey`; losing it here would break the receiving
    // gate in a way that only shows up on a first sync.
    chains.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)).then_with(|| a.2.cmp(&b.2)));

    let mut plan = Vec::new();
    for (author_hex, svc, instance, memo_head) in chains {
        if !include_private && is_private_service(svc as u32) {
            continue;
        }
        // The scope (proto::sync Hello `wanted`, empty = everything): a chain outside a
        // scoped exchange is not sent - and this filter is load-bearing in BOTH directions,
        // because a chain the peer's scoped frontiers never mentioned would otherwise read
        // as "peer lacks everything" and ship whole.
        if !wanted.is_empty() && !wanted.contains(&(svc as u32)) {
            continue;
        }
        // A room's chain travels on the room's lane, or between the persona's own computers
        // (CHAT.md, ruling 4; `include_private` is the member-proven flag).
        if !instance_in_scope(svc as u32, instance, instances, include_private) {
            continue;
        }
        let author = pubkey::decode(&author_hex)
            .ok_or_else(|| anyhow!("corrupt author pubkey in entries table"))?;
        let claimed = peer.get(&(author, svc as u32, instance));
        // The head is the peer's claim, any u64: at the top it is nothing more to send, never an
        // overflow (a panic in a debug build, and in a release one a wrap to 0 that sent the whole
        // chain; POLISH_AUDIT, 2026-12-19).
        let mut from_seq = claimed.map(|(head, _)| head.saturating_add(1)).unwrap_or(0);
        let mut backfill = None;
        // A room chain backfills beneath its floor on the room's lane too (CHAT.md, ruling
        // 6: the full-sync pull walks the archive's whole history down from the reader's
        // floor, page by page, the way scrollback walks a posts chain).
        let backfills = CEILING_SERVICES.contains(&(svc as u32))
            || (svc as u32 == service::CHAT && instance.is_some());
        if backfills {
            // The follow ceiling (PROJECT_PLAN's Peeks, slice 5): a peer holding nothing of this chain and
            // asking for a ceiling gets its newest `ceiling` entries - a suffix; a peer
            // holding a suffix and asking for `below` gets that many beneath its floor.
            if claimed.is_none() && ask.ceiling > 0 {
                let head = match memo_head {
                    Some(h) => Some(h),
                    None => db
                        .fetch_optional::<(i64,)>(
                            "SELECT MAX(seq) FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3",
                            (author_hex.as_str(), svc, crate::db::instance_blob(instance)),
                        )
                        .await
                        .context("reading a chain's head for the ceiling")?
                        .map(|(h,)| h as u64),
                };
                if let Some(head) = head {
                    from_seq = from_seq.max((head + 1).saturating_sub(ask.ceiling));
                }
            }
            if let (Some(floor), true) =
                (peer_floor.get(&(author, svc as u32, instance)), ask.below > 0)
            {
                if *floor > 0 {
                    backfill = Some((floor.saturating_sub(ask.below), floor - 1));
                }
            }
        }
        let mut evidence = None;
        if let Some((peer_head, peer_hash)) = claimed {
            let ours: Option<(Vec<u8>, Vec<u8>)> = db
                .fetch_optional(
                    "SELECT entry_hash, bytes FROM entries INDEXED BY sqlite_autoindex_entries_1
                     WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq = ?4",
                    (
                        author_hex.as_str(),
                        svc,
                        crate::db::instance_blob(instance),
                        *peer_head as i64,
                    ),
                )
                .await
                .context("reading our entry at the peer's claimed head")?;
            if let Some((hash, bytes)) = ours {
                if hash.as_slice() != peer_hash.as_slice() {
                    evidence = Some(bytes);
                }
            }
        }
        // A diverged IDENTITY chain ships whole instead. One head entry convicts a content
        // chain's key, but the crown has to see both branches from the fork point up to pick
        // the winner, and the receiver can only swap a held loser for a winner it was sent.
        // Identity chains are short (authorizations and revokes, under `identity_ceiling`).
        // Found 2026-12-17 (plans/POLISH_AUDIT.md, item 4): two nodes that met a fork's
        // branches in different orders kept different identity chains for good.
        if svc as u32 == service::IDENTITY_PUBLIC && evidence.is_some() {
            evidence = None;
            from_seq = 0;
        }

        // The table's head now, not the memo's: the memo may lag the table, and a cap below the
        // table would hold the chain's tail back until it healed (`ChainSend::upto`).
        let upto: Option<u64> = db
            .fetch_optional::<(i64, Vec<u8>)>(
                crate::record::imaol::CHAIN_HEAD,
                (author_hex.as_str(), svc, crate::db::instance_blob(instance)),
            )
            .await
            .context("reading a chain's head for the send")?
            .map(|(seq, _)| seq as u64);
        plan.push(ChainSend {
            author_hex,
            service: svc as u32,
            instance,
            evidence,
            from_seq,
            backfill,
            upto,
        });
    }
    Ok(plan)
}

/// A page of a chain within `[lowest, from_seq]` in DESCENDING seq - the backfill's walk
/// down from the floor.
async fn chain_page_down(
    db: &Db,
    author_hex: &str,
    service: u32,
    instance: Option<[u8; 16]>,
    from_seq: u64,
    lowest: u64,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let rows: Vec<(i64, Vec<u8>)> = db
        .fetch_all(
            "SELECT seq, bytes FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq <= ?4 AND seq >= ?5
             ORDER BY seq DESC LIMIT ?6",
            (
                author_hex,
                i64::from(service),
                crate::db::instance_blob(instance),
                from_seq as i64,
                lowest as i64,
                SEND_PAGE_ENTRIES as i64,
            ),
        )
        .await
        .context("reading a page of entries to backfill")?;
    Ok(rows.into_iter().map(|(s, b)| (s as u64, b)).collect())
}

/// One page of a chain's entries from `from_seq` up, as `(seq, bytes)` in seq order. The seq
/// rides along so the caller advances by what it actually read rather than by a count, which
/// keeps paging correct over a shallow-held chain whose floor is not zero.
async fn chain_page(
    db: &Db,
    author_hex: &str,
    service: u32,
    instance: Option<[u8; 16]>,
    from_seq: u64,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let rows: Vec<(i64, Vec<u8>)> = db
        .fetch_all(
            "SELECT seq, bytes FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq >= ?4
             ORDER BY seq LIMIT ?5",
            (
                author_hex,
                i64::from(service),
                crate::db::instance_blob(instance),
                from_seq as i64,
                SEND_PAGE_ENTRIES as i64,
            ),
        )
        .await
        .context("reading a page of entries to send")?;
    Ok(rows.into_iter().map(|(seq, bytes)| (seq as u64, bytes)).collect())
}

/// The whole selection, collected - the shape the gate tests assert against, drained through
/// the very walk the wire uses. Test-only by design: production streams (`send_missing`), and
/// a helper that materializes an entire transfer must not sit one call away from the send
/// path where somebody could reach for it.
#[cfg(test)]
pub(crate) async fn missing_for_peer(
    db: &Db,
    peer_frontiers: &[Frontier],
    include_private: bool,
    wanted: &[u32],
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut missing =
        MissingEntries::plan(db, peer_frontiers, include_private, wanted, &[], Ask::default())
            .await?;
    while let Some(bytes) = missing.next().await? {
        out.push(bytes);
    }
    Ok(out)
}

/// What one gate pass admitted: the counts the exchange log wants, and the one
/// routing-relevant fact callers act on - whether the persona's own LEDGER chain moved
/// (a general-private entry stored), so the subscription memo's post-ingest refresh runs
/// only when a contact dial could actually have arrived, not on every batch of posts.
#[derive(Default)]
pub(crate) struct IngestOutcome {
    pub received: u64,
    pub rejected: u64,
    /// Entries at or below a head this computer already holds: resends, stored by nobody and
    /// counted here so an exchange that moves only these says so (plans/SYNC_STATUS.md, piece 7).
    pub duplicates: u64,
    pub ledger_moved: bool,
    /// The read budget ran out before the peer's Done: what follows was never read.
    pub cut: bool,
    /// The persona's identity chain would exceed the ceiling (PROJECT_PLAN's Peeks, ruling 3): the batch
    /// was refused whole and the exchange must end.
    pub over_ceiling: bool,
}

impl IngestOutcome {
    /// Fold one batch's verdict into a stream's running total (`ingest_stream`).
    fn absorb(&mut self, batch: IngestOutcome) {
        self.received += batch.received;
        self.rejected += batch.rejected;
        self.duplicates += batch.duplicates;
        self.ledger_moved |= batch.ledger_moved;
        self.cut |= batch.cut;
        self.over_ceiling |= batch.over_ceiling;
    }
}

/// Entries buffered before the gate runs. This buffer is fed by whoever is on the other end
/// of the wire, and it fills BEFORE anything is validated - so an unbounded one let any node
/// that speaks our ALPN stream frames until the process died (QUIC flow control does not
/// help: the reader consumes eagerly). Flushing every page bounds that to this constant, and
/// shortens the per-identity ingest lock from "the whole transfer" to "one batch" as a
/// bonus. Batching is safe against the gate's cross-batch judgments because the first branch
/// of a fork is STORED by the time the second arrives, so `Crown::build`'s `stored ∪ arriving`
/// input still sees both, and a revocation landing in a later batch still evicts what earlier
/// ones admitted (`evict_disproven_chains` is that path, and already exists for exactly this
/// race). The one honest cost: content whose authorizing identity entry lands in a LATER
/// batch is rejected rather than admitted - which is a re-send on the next exchange, never a
/// wrong admission, and honest peers send identity chains first (service ascending).
const INGEST_BATCH_ENTRIES: usize = 2048;

/// Read the peer's half of an exchange, ingesting in bounded batches (see
/// `INGEST_BATCH_ENTRIES`). Ends at the peer's `Done` or a clean end of stream.
#[allow(clippy::too_many_arguments)]
async fn ingest_stream(
    db: &Db,
    root: [u8; 32],
    recv: &mut iroh::endpoint::RecvStream,
    peer_proven: bool,
    identity_ceiling: Option<usize>,
    allowed: Option<&[u32]>,
    rooms: Option<&[[u8; 16]]>,
    budget: &mut crate::net::admission::Budget,
) -> Result<IngestOutcome> {
    let mut total = IngestOutcome::default();
    let mut batch: Vec<Vec<u8>> = Vec::new();
    loop {
        match read_frame(recv).await? {
            Some(SyncMessage::Entry(bytes)) => {
                // The read budget (PROJECT_PLAN's Peeks, ruling 2): the guard against a peer that never
                // says Done. Stop the stream so the sender hears it, ingest what arrived,
                // and let the caller mark us behind.
                if !budget.take(bytes.len()) {
                    total.cut = true;
                    let _ = recv.stop(0u8.into());
                    break;
                }
                batch.push(bytes);
                if batch.len() >= INGEST_BATCH_ENTRIES {
                    let full = std::mem::take(&mut batch);
                    total.absorb(
                        ingest_whole(db, root, full, peer_proven, identity_ceiling, allowed, rooms)
                            .await?,
                    );
                    if total.over_ceiling {
                        let _ = recv.stop(1u8.into());
                        return Ok(total);
                    }
                }
            }
            Some(SyncMessage::Done) | None => break,
            Some(other) => bail!("unexpected frame mid-stream: {other:?}"),
        }
    }
    if !batch.is_empty() {
        total.absorb(
            ingest_whole(db, root, batch, peer_proven, identity_ceiling, allowed, rooms).await?,
        );
    }
    Ok(total)
}

/// One batch through the gate, run to its end whatever becomes of the exchange that read it. An
/// entry's row and its chain-heads memo note are two writes in two databases (`store_entry`), and
/// the wall clock cancels an exchange wherever it stands: a cut between them left the memo
/// claiming less than the entries held, and the next peer resent what this computer already had
/// (plans/SYNC_STATUS.md, piece 7). Spawned, the batch finishes even when the exchange is dropped.
async fn ingest_whole(
    db: &Db,
    root: [u8; 32],
    raw: Vec<Vec<u8>>,
    peer_proven: bool,
    identity_ceiling: Option<usize>,
    allowed: Option<&[u32]>,
    rooms: Option<&[[u8; 16]]>,
) -> Result<IngestOutcome> {
    let db = db.clone();
    let allowed = allowed.map(<[u32]>::to_vec);
    let rooms = rooms.map(<[[u8; 16]]>::to_vec);
    tokio::spawn(async move {
        ingest_batch_in(
            &db,
            root,
            raw,
            peer_proven,
            identity_ceiling,
            allowed.as_deref(),
            rooms.as_deref(),
        )
        .await
    })
    .await
    .map_err(|e| anyhow!("an ingest batch stopped: {e}"))?
}

/// The validation gate: admit a batch of arrived entries into the store, or reject them.
///
/// Identity entries are admitted only if they chain contiguously from what we hold *and* their
/// author lands in the resolved key tree; content entries additionally require an Active author.
/// Chains under a revocation ceiling get neither of those paths: they are admitted only as the
/// exact **sealed prefix** the revocation's anchor pins (`admit_ceilinged_chain`), because a
/// revoked key is still attacker-held and can sign fresh under-ceiling history at will - the
/// anchor's hash, not its seq, is what separates grandfathered truth from fabrication.
/// Rejections are counted, logged, and never stored - a rejected entry simply does not exist as
/// far as this node's views are concerned.
///
/// `peer_proven`: whether the sending peer proved membership. Private-chain entries from an
/// unproven peer are rejected outright - an honest stranger never sends them (we withheld those
/// frontiers), so their arrival is either a bug or a probe, and either way the answer is no.
///
/// Also the raw-entry journal's replay path (`record::journal::rebuild_from_journal`): the
/// journal is just what sync would send, written down, so rebuild enters through this same gate
/// rather than growing a second insert path.
pub(crate) async fn ingest_batch(
    db: &Db,
    root: [u8; 32],
    raw: Vec<Vec<u8>>,
    peer_proven: bool,
    identity_ceiling: Option<usize>,
    allowed: Option<&[u32]>,
) -> Result<IngestOutcome> {
    ingest_batch_in(db, root, raw, peer_proven, identity_ceiling, allowed, None).await
}

/// `ingest_batch`, held to `rooms` as well: when named, a room chain is admitted only for one
/// of them. A room-only exchange names its room, and once named any room's lines came through
/// it (security pass, 2026-10-21).
pub(crate) async fn ingest_batch_in(
    db: &Db,
    root: [u8; 32],
    raw: Vec<Vec<u8>>,
    peer_proven: bool,
    identity_ceiling: Option<usize>,
    allowed: Option<&[u32]>,
    rooms: Option<&[[u8; 16]]>,
) -> Result<IngestOutcome> {
    // One batch at a time per identity: concurrent exchanges (eager push makes simultaneous
    // bidirectional syncs routine) would race between head-read and insert and die on the
    // entry_hash UNIQUE constraint instead of duplicate-skipping. See Db::lock_ingest.
    let _gate = db.lock_ingest().await;
    // A persona this node's moderation refuses is never stored, whichever door it came by.
    if crate::moderation::refuses_persona(&hex::encode(root)) {
        return Ok(IngestOutcome::default());
    }

    let mut rejected = 0u64;
    let mut received = 0u64;
    let mut duplicates = 0u64;
    // Each chain's highest resent seq: a resend above what the memo says this computer holds is
    // the memo behind its own entries (`heal_memo`).
    let mut resent_tops: HashMap<ChainKey, u64> = HashMap::new();
    let mut evicted_rows = 0u64;
    // Which SERVICES lost rows: the view-drop below is scoped to the lanes an eviction
    // actually invalidated, so a forged posts chain no longer forces the private registers to
    // refold from genesis.
    let mut evicted_services: BTreeSet<u32> = BTreeSet::new();
    let mut ledger_moved = false;

    // Strict decode + signature check; split identity vs content.
    let mut identity_candidates: Vec<SignedEntry> = Vec::new();
    let mut content_candidates: Vec<SignedEntry> = Vec::new();
    for bytes in raw {
        match SignedEntry::decode(&bytes) {
            Ok(e) if e.verify().is_ok() => {
                // The depth's scope (PROJECT_PLAN's Peeks, ruling 1): what this node holds a persona at is
                // decided here, and nothing the peer offers past it is admitted. Private
                // chains from an unproven peer are refused on the same line, for the reason
                // the docs above give.
                let svc = e.entry().chain.service;
                let other_room = svc == service::CHAT
                    && rooms
                        .is_some_and(|r| e.entry().chain.instance.is_none_or(|i| !r.contains(&i)));
                if allowed.is_some_and(|a| !a.contains(&svc))
                    || (!peer_proven && is_private_service(svc))
                    || other_room
                {
                    rejected += 1;
                } else if e.entry().chain.service == service::IDENTITY_PUBLIC {
                    identity_candidates.push(e);
                } else {
                    content_candidates.push(e);
                }
            }
            _ => rejected += 1,
        }
    }

    // Phase 1: resolve the key tree over stored ∪ *every* arriving identity entry. No
    // structural prefilter: the crown linearizes by hash links and resolves forks itself, and
    // it must see both branches of a fork to convict the forker and pick the convergent winner.
    // Resolution is not admission - storage is decided below, against the resolved tree.
    let stored_identity = load_identity_entries(db).await?;
    // The identity-chain ceiling (PROJECT_PLAN's Peeks, ruling 3): authority context is never shallow, so
    // the only defence against a staggering one is a number. Over it, nothing of this batch
    // is admitted and the exchange ends; a hosted persona (`None`) trusts its own devices.
    if let Some(ceiling) = identity_ceiling {
        if stored_identity.len() + identity_candidates.len() > ceiling {
            tracing::warn!(
                root = %hex::encode(root),
                held = stored_identity.len(),
                arriving = identity_candidates.len(),
                ceiling,
                "identity chain over the ceiling - refused as malformed"
            );
            return Ok(IngestOutcome {
                rejected: (identity_candidates.len() + content_candidates.len()) as u64,
                over_ceiling: true,
                ..Default::default()
            });
        }
    }
    let mut tree_input = stored_identity.clone();
    tree_input.extend(identity_candidates.iter().cloned());
    let tree = Crown::build(root, &tree_input)
        .map_err(|e| anyhow!("key tree resolution during ingest: {e}"))?;

    // Phase 2: eviction. A just-arrived revocation may disprove chains we already stored (the
    // attacker raced its forged prefix in ahead of the revoke) or quarantine chains it never
    // anchored (a genesis-cut repudiation anchors nothing on purpose); sweep the store against
    // the resolved tree before deciding admissions.
    let (swept_rows, swept_services) = evict_disproven_chains(db, &tree).await?;
    evicted_rows += swept_rows;
    evicted_services.extend(swept_services);

    // Phase 3: identity entries, per author in seq order.
    identity_candidates.sort_by_key(|e| (e.entry().chain.author, e.entry().seq));
    let mut identity_by_author: BTreeMap<[u8; 32], Vec<SignedEntry>> = BTreeMap::new();
    for e in identity_candidates {
        identity_by_author.entry(e.entry().chain.author).or_default().push(e);
    }
    for (author, entries) in identity_by_author {
        if let Some(c) = tree.ceiling(&author, service::IDENTITY_PUBLIC) {
            let (stored_now, refused, evicted) = admit_ceilinged_chain(
                db,
                &author,
                service::IDENTITY_PUBLIC,
                None,
                &c,
                tree.revocation_of(&author),
                &entries,
            )
            .await?;
            received += stored_now.len() as u64;
            rejected += refused;
            evicted_rows += evicted;
            if evicted > 0 {
                evicted_services.insert(service::IDENTITY_PUBLIC);
            }
            continue;
        }
        match tree.status(&author) {
            KeyStatus::Active => {
                let mut prev =
                    stored_chain_head(db, &author, service::IDENTITY_PUBLIC, None).await?;
                for e in entries {
                    // Already held? (Peer resent below our head.) Counted, not stored - unless
                    // it is the other branch of a fork the crown settled in its favour: then the
                    // held branch goes from that seq up and this one takes its place, or two
                    // nodes that met the branches in different orders never agree (POLISH_AUDIT
                    // item 4). Either way a differing entry is fork evidence.
                    if let Some(p) = &prev {
                        if e.entry().seq <= p.entry().seq {
                            note_if_equivocation(db, &e).await?;
                            let wins = tree.forks().iter().any(|f| {
                                f.author == author
                                    && f.seq == e.entry().seq
                                    && f.winner == *e.hash()
                            });
                            let held = stored_hash_at(db, &author, e.entry().seq).await?;
                            if !wins || held.as_ref() == Some(e.hash()) {
                                duplicates += 1;
                                note_resend(&mut resent_tops, &e);
                                continue;
                            }
                            evicted_rows +=
                                drop_identity_chain_from(db, &author, e.entry().seq).await?;
                            evicted_services.insert(service::IDENTITY_PUBLIC);
                            prev = stored_chain_head(db, &author, service::IDENTITY_PUBLIC, None)
                                .await?;
                        }
                    }
                    match validate_next(prev.as_ref(), &e) {
                        Ok(()) => {
                            store_entry(db, &e).await?;
                            received += 1;
                            prev = Some(e);
                        }
                        Err(_) => rejected += 1,
                    }
                }
            }
            // Unknown: a stranger's self-consistent chain is still a stranger's chain.
            // Invalid: structurally void - nothing it signs can earn a row. Retired/Repudiated
            // *without* an identity ceiling: the revocation anchored no identity chain, so an
            // identity chain from that key has no proven standing - seal-or-nothing, same as
            // content. One exception: the credited *self*-revocation as the chain's first
            // entry. A key that retired before ever writing identity history had nothing to
            // anchor - the revoke IS the whole chain - and refusing it forgets the retirement.
            _ => {
                let origin = tree.revocation_of(&author);
                for e in entries {
                    let is_founding_self_revoke = Some(*e.hash()) == origin
                        && e.entry().seq == 0
                        && e.entry().prev_hash == ZERO_HASH;
                    if is_founding_self_revoke {
                        if stored_chain_head(db, &author, service::IDENTITY_PUBLIC, None)
                            .await?
                            .is_none()
                        {
                            store_entry(db, &e).await?;
                            received += 1;
                        }
                    } else {
                        rejected += 1;
                    }
                }
            }
        }
    }

    // Phase 4: content entries, gated by the resolved tree: Active authors extend their chains
    // contiguously; ceilinged chains are admitted only as their sealed prefix; everyone else -
    // strangers, the structurally void, and revoked keys on chains the revocation never
    // anchored - is refused.
    content_candidates.sort_by_key(|e| {
        (e.entry().chain.author, e.entry().chain.service, e.entry().chain.instance, e.entry().seq)
    });
    let mut content_by_chain: BTreeMap<ChainKey, Vec<SignedEntry>> = BTreeMap::new();
    for e in content_candidates {
        content_by_chain
            .entry((e.entry().chain.author, e.entry().chain.service, e.entry().chain.instance))
            .or_default()
            .push(e);
    }
    for ((author, svc, instance), entries) in content_by_chain {
        if matches!(tree.status(&author), KeyStatus::Invalid | KeyStatus::Unknown) {
            rejected += entries.len() as u64;
            continue;
        }
        if let Some(c) = tree.ceiling_of(&author, svc, instance) {
            let (stored_now, refused, evicted) =
                admit_ceilinged_chain(db, &author, svc, instance, &c, None, &entries).await?;
            for e in &stored_now {
                apply_content_views(db, e).await?;
            }
            if svc == service::GENERAL_PRIVATE && !stored_now.is_empty() {
                ledger_moved = true;
            }
            received += stored_now.len() as u64;
            rejected += refused;
            evicted_rows += evicted;
            if evicted > 0 {
                evicted_services.insert(svc);
            }
            continue;
        }
        match tree.status(&author) {
            KeyStatus::Active => {
                let mut prev = stored_chain_head(db, &author, svc, instance).await?;
                // The follow ceiling (PROJECT_PLAN's Peeks, ruling 8): on a FOREIGN gate the posts chain may
                // be held as a suffix - adopted from nothing at a seq above zero, or extended
                // BENEATH its floor by a backfill whose top entry must hash-match the floor's
                // own `prev_hash`, the commitment the suffix carried all along.
                let suffix_ok = service_allows_suffix(svc)
                    || (identity_ceiling.is_some() && CEILING_SERVICES.contains(&svc));
                let floor_entry = if suffix_ok {
                    stored_chain_floor(db, &author, svc, instance).await?
                } else {
                    None
                };
                let floor_seq = floor_entry.as_ref().map(|f| f.entry().seq);
                let mut backfill: Vec<SignedEntry> = Vec::new();
                let mut entries = entries;
                entries.sort_by_key(|e| e.entry().seq);
                for e in entries {
                    // Beneath our floor: a backfill candidate, verified as a chain on its own
                    // and joined to the floor below, never mixed with the forward walk.
                    if let (Some(fs), true) = (floor_seq, suffix_ok) {
                        if e.entry().seq < fs {
                            let link_ok = match backfill.last() {
                                Some(last) => validate_next(Some(last), &e).is_ok(),
                                None => e.verify().is_ok(),
                            };
                            if link_ok {
                                backfill.push(e);
                            } else {
                                rejected += 1;
                            }
                            continue;
                        }
                    }
                    if let Some(p) = &prev {
                        if e.entry().seq <= p.entry().seq {
                            // At or below our head: usually a duplicate resend - but a valid
                            // signature at a position we hold, with a DIFFERENT hash, is the
                            // single-writer key contradicting itself. Record the proof; never
                            // store the second branch (neither branch is "the" chain now,
                            // and displacing stored history on a live fork would let the
                            // equivocator steer every replica it dials).
                            note_if_equivocation(db, &e).await?;
                            duplicates += 1;
                            note_resend(&mut resent_tops, &e);
                            continue;
                        }
                    }
                    match validate_next(prev.as_ref(), &e) {
                        Ok(()) => {
                            store_entry(db, &e).await?;
                            apply_content_views(db, &e).await?;
                            if svc == service::GENERAL_PRIVATE {
                                ledger_moved = true;
                            }
                            received += 1;
                            prev = Some(e);
                        }
                        Err(_) => {
                            // The one failure that is not a failure: a GAP on a chain whose
                            // holders prune by policy. A peer that retained [floor..head]
                            // cannot offer the prefix we lack - it destroyed it, as designed -
                            // so on the inbox services we ADOPT the suffix: verify the entry
                            // stands on its own, discard whatever stale prefix we hold (we
                            // were never going to keep it either), and chain forward from
                            // there. Everything else about the entry was already vetted (the
                            // signer is Active in the tree; the signature is checked here).
                            // Any other failure shape - bad signature, wrong chain, a link
                            // mismatch at the height we hold - stays a rejection.
                            let gap = match &prev {
                                Some(p) => e.entry().seq > p.entry().seq + 1,
                                None => e.entry().seq > 0,
                            };
                            // A room chain is only a cache to trim on a node that holds the
                            // speaker as a guest and isn't the room's archivist: a hosted
                            // persona's own lanes stay full-fat, and the archivist keeps the
                            // room whole (CHAT.md, ruling 6). There a gap is refused, and the
                            // middle comes from someone who has it. Found 2026-12-17
                            // (plans/POLISH_AUDIT.md, item 6): any peer holding a suffix could
                            // empty those.
                            let may_drop_prefix = svc != service::CHAT
                                || (identity_ceiling.is_some()
                                    && match (instance, db.memo()) {
                                        (Some(room), Some(node_db)) => {
                                            !crate::chat::kept_whole_here(node_db, &room).await
                                        }
                                        _ => false,
                                    });
                            if gap && suffix_ok && may_drop_prefix && e.verify().is_ok() {
                                // Contiguity is an invariant of the holdings, not just the
                                // wire: drop the stale prefix so [floor..head] stays a range
                                // rather than a range with a hole the pager would mis-serve.
                                let dropped = db.execute(
                                    "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1
                                     WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq < ?4",
                                    (
                                        hex::encode(author).as_str(),
                                        i64::from(svc),
                                        crate::db::instance_blob(instance),
                                        e.entry().seq as i64,
                                    ),
                                )
                                .await
                                .context("discarding a stale prefix under an adopted suffix")?;
                                // What those rows fed is refolded with the rest of the batch's
                                // evictions.
                                if dropped > 0 {
                                    evicted_rows += dropped;
                                    evicted_services.insert(svc);
                                }
                                store_entry(db, &e).await?;
                                apply_content_views(db, &e).await?;
                                received += 1;
                                prev = Some(e);
                            } else {
                                rejected += 1;
                            }
                        }
                    }
                }
                // The backfill's join: its top entry must be exactly what the floor's
                // `prev_hash` committed to, and its run must end right beneath the floor.
                // Anything else is refused whole - a prefix that does not hash-match the
                // commitment in hand is the forgery shallow holding must never admit.
                if let (Some(floor), false) = (&floor_entry, backfill.is_empty()) {
                    let top = backfill.last().expect("non-empty");
                    let joins = top.entry().seq + 1 == floor.entry().seq
                        && *top.hash() == floor.entry().prev_hash;
                    if joins {
                        for e in &backfill {
                            store_entry(db, e).await?;
                            apply_content_views(db, e).await?;
                            received += 1;
                        }
                        // The lane folds past a watermark; these landed beneath it. Lower
                        // it to the backfill's lowest seq so the next catch-up folds them.
                        let lowest = backfill.first().map(|e| e.entry().seq as i64).unwrap_or(0);
                        crate::record::imaol::lower_watermark(
                            db,
                            &hex::encode(author),
                            svc,
                            lowest - 1,
                        )
                        .await
                        .map_err(|e| {
                            anyhow!("lowering the view watermark after a backfill: {e}")
                        })?;
                    } else {
                        tracing::warn!(author = %hex::encode(author), service = svc,
                            "a backfill did not hash-match the floor's commitment - refused");
                        rejected += backfill.len() as u64;
                    }
                }
            }
            // Retired/repudiated, and the revocation anchored no ceiling for this chain: the
            // revoker never vouched for it, so nothing on it is honored history.
            _ => rejected += entries.len() as u64,
        }
    }

    // Evicted rows may have been folded into materialized views before they were disproven -
    // so drop the views those chains fed and let each refold itself. Deliberately NOT
    // `rebuild_views`: that re-validates every entry in the log, which on this peer-facing
    // edge would let a stranger's revocation buy a whole-log signature replay (the 2026-08-10
    // full-chain audit). See `imaol::refold_after_eviction`.
    if evicted_rows > 0 {
        crate::record::imaol::refold_after_eviction(db, &evicted_services)
            .await
            .map_err(|e| anyhow!("refolding views after forgery eviction: {e}"))?;
    }

    // Equivocation evidence is the quarantine's clock and the crown is its judge: the moment
    // a key with recorded evidence stops being Active (a revocation arrived - possibly in
    // this very batch, possibly the empty sweep a local revoke runs), the anchored-prefix
    // machinery decides what is honored history, and the quarantine has nothing left to hold.
    clear_adjudicated_equivocations(db, &tree).await?;

    if !resent_tops.is_empty() {
        heal_memo(db, &resent_tops).await;
    }

    Ok(IngestOutcome { received, rejected, duplicates, ledger_moved, ..Default::default() })
}

fn note_resend(tops: &mut HashMap<ChainKey, u64>, e: &SignedEntry) {
    let chain = e.entry().chain;
    let top = tops.entry((chain.author, chain.service, chain.instance)).or_default();
    *top = (*top).max(e.entry().seq);
}

/// A resend is the peer telling this computer something about itself: it was sent that entry
/// because this computer claimed less (plans/SYNC_STATUS.md, piece 7). When the claim came from a
/// memo behind the entries table - a cut between `store_entry`'s two writes, or any other way -
/// the same claim would bring the same resend every exchange, forever, since an entry already
/// held never notes the memo again. So a resend above the memo's head reconciles the memo from
/// the entries, there and then: one wasted exchange, not a loop.
async fn heal_memo(db: &Db, resent_tops: &HashMap<ChainKey, u64>) {
    let (Some(memo), Some(root)) = (db.memo(), db.root()) else { return };
    let Ok(chains) = crate::net::frontier::memo_chains(memo, root).await else { return };
    let heads: HashMap<ChainKey, u64> = chains
        .into_iter()
        .filter_map(|(author, svc, instance, _, head, _)| {
            pubkey::decode(&author).map(|a| ((a, svc, instance), head))
        })
        .collect();
    let behind =
        resent_tops.iter().filter(|(k, top)| heads.get(*k).is_none_or(|h| h < *top)).count();
    if behind == 0 {
        return;
    }
    tracing::info!(root = %root, chains = behind,
        "a peer resent entries above what the memo claims - reconciling it from the entries");
    if let Err(e) = crate::net::frontier::reconcile_rows(memo, db, root).await {
        tracing::warn!(root = %root, error = ?e, "reconciling the memo after a resend failed");
    }
}

/// Record proof that a single-writer key signed two different entries at one (service, seq),
/// if this arrival is one. Called for every at-or-below-head arrival in the Active path: the
/// common case (an identical resend) returns after one indexed hash compare; the fork case
/// stores BOTH signed envelopes - portable, checkable proof regardless of what later becomes
/// of the entries table. While evidence stands on a public content chain, the persona's
/// shelf presents nothing (documents::public_docs) - neither branch is uncomplicated truth.
async fn note_if_equivocation(db: &Db, arrived: &SignedEntry) -> Result<()> {
    let entry = arrived.entry();
    let author_hex = hex::encode(entry.chain.author);
    let held: Option<(Vec<u8>, Vec<u8>)> = db
        .fetch_optional(
            "SELECT entry_hash, bytes FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq = ?4",
            (
                author_hex.as_str(),
                i64::from(entry.chain.service),
                crate::db::instance_blob(entry.chain.instance),
                entry.seq as i64,
            ),
        )
        .await
        .context("reading the held entry at a duplicate's position")?;
    let Some((held_hash, held_bytes)) = held else {
        return Ok(()); // a hole below our head is a store gap, not a contradiction
    };
    if held_hash.as_slice() == arrived.hash().as_slice() {
        return Ok(()); // the ordinary duplicate resend
    }
    tracing::warn!(
        author = %author_hex,
        service = entry.chain.service,
        seq = entry.seq,
        "equivocation proven: two valid signatures at one chain position - quarantining"
    );
    db.execute(
        "INSERT OR IGNORE INTO equivocations
           (author_pubkey, service, instance, seq, held_hash, other_hash, held_bytes, other_bytes, noted_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        (
            author_hex.as_str(),
            i64::from(entry.chain.service),
            crate::db::instance_blob(entry.chain.instance),
            entry.seq as i64,
            held_hash,
            arrived.hash().to_vec(),
            held_bytes,
            arrived.bytes().to_vec(),
            crate::clock::now_ms(),
        ),
    )
    .await
    .context("recording equivocation evidence")?;
    Ok(())
}

/// Does this persona's store hold unresolved fork evidence on any PUBLIC content chain? The
/// quarantine read: while true, the public shelf presents nothing. Identity-chain forks are
/// excluded - the crown convicts on its own, and the gate keeps the branch it picks - and
/// private-chain evidence is a matter between the persona's own devices, not a
/// public-presentation fact.
pub async fn has_public_equivocation(db: &Db) -> Result<bool> {
    // Asked on every public shelf read - an anonymous page view, a feed's fan-out - and the answer
    // moves only with `equivocations` (plans/CACHE.md, Stage 4): kept per database while its
    // write count stands.
    type Kept = HashMap<String, (u64, bool)>;
    static KEPT: std::sync::LazyLock<std::sync::Mutex<Kept>> =
        std::sync::LazyLock::new(Default::default);
    let key = db.writes_key().to_string();
    let at = crate::db::writes_to(&key, "equivocations");
    if let Some((kept_at, answer)) = KEPT.lock().expect("equivocation memo poisoned").get(&key) {
        if *kept_at == at {
            return Ok(*answer);
        }
    }
    let rows: Vec<(i64,)> = db
        .fetch_all("SELECT DISTINCT service FROM equivocations", ())
        .await
        .context("reading equivocation services")?;
    let answer = rows.iter().any(|(s,)| {
        let svc = *s as u32;
        !is_private_service(svc) && svc != service::IDENTITY_PUBLIC
    });
    KEPT.lock().expect("equivocation memo poisoned").insert(key, (at, answer));
    Ok(answer)
}

/// Drop evidence for every no-longer-Active author: the revocation's anchors now govern what
/// is honored history, which is the resolution the quarantine existed to wait for. Replays of
/// the losing branch after this are the ceiling machinery's problem (seal-or-nothing), and
/// re-recording is impossible - evidence is only noted on the Active path.
async fn clear_adjudicated_equivocations(db: &Db, tree: &Crown) -> Result<()> {
    let rows: Vec<(String,)> = db
        .fetch_all("SELECT DISTINCT author_pubkey FROM equivocations", ())
        .await
        .context("listing equivocating authors")?;
    for (author_hex,) in rows {
        let Some(author) = pubkey::decode(&author_hex) else {
            continue;
        };
        if !matches!(tree.status(&author), KeyStatus::Active) {
            db.execute(
                "DELETE FROM equivocations WHERE author_pubkey = ?1",
                (author_hex.as_str(),),
            )
            .await
            .context("clearing adjudicated equivocation evidence")?;
            tracing::info!(author = %author_hex, "equivocation adjudicated by the crown - quarantine lifted");
        }
    }
    Ok(())
}

/// The eviction's delete: one chain's entries past a seq, but the head kept. `INDEXED BY` holds it
/// to the primary key - every column of which it pins - because Turso, left alone, planned it on
/// `entries_by_service_type (service=?)` and walked the whole service (0.7 and 0.8.2 alike, the
/// 2026-10-07 plan audit). Named so the plan test pins it.
const EVICT_PAST_SEQ: &str = "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1
     WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq > ?4 AND entry_hash != ?5";

/// Proven-forgery eviction (PROJECT_PLAN, Anchored Revocations). For every ceiling the resolved
/// tree knows, check the *stored* chain against the anchor: a stored entry at `final_seq` whose
/// hash is not `head_hash` proves the stored chain is a fabrication - the attacker delivered a
/// forged prefix before the revocation reached us - and every row of it is deleted. The whole
/// chain goes, not just the rows at or below the seal: rows above `final_seq` hash-link through
/// the disproven entry (they are the same fabrication), and a dangling suffix would wedge
/// frontier-driven resync (peers send from our head onward, so the sealed prefix would never
/// re-arrive).
///
/// This does not violate monotonic memory. That promise protects *honest* history - a relying
/// party never forgets a revocation or downgrades to weaker authority it has seen. These rows
/// are cryptographically proven fabrications: the revoker's signed anchor and the stored entry's
/// own signature cannot both be honest at one (seq, chain), and the anchor is the senior word.
/// Incomplete-but-consistent stored prefixes are left alone - nothing is proven against them,
/// they may yet complete honestly on a later sync, and the seal-or-nothing gate keeps them from
/// being over-trusted meanwhile.
async fn evict_disproven_chains(db: &Db, tree: &Crown) -> Result<(u64, BTreeSet<u32>)> {
    let mut evicted = 0u64;
    // The lanes that lost rows, so the caller drops only the views they fed.
    let mut services: BTreeSet<u32> = BTreeSet::new();

    // Sweep one: content chains of the quarantined that no revocation anchored. The gate
    // refuses these as arrivals ("revoked keys on chains the revocation never anchored"), so
    // stored rows are pre-revocation leftovers with no proven standing - and for a
    // genesis-cut repudiation ("it was never me", zero anchors) they are the entire point:
    // nothing the key ever signed is credited, so nothing it signed keeps a row. Repudiated
    // and Invalid (the killed subtree) alike; Retired keys keep their rows - friendly
    // straggler tolerance - and identity chains stay everywhere, as evidence the crown reads.
    for (key, status) in tree.members() {
        if !matches!(status, KeyStatus::Repudiated | KeyStatus::Invalid) {
            continue;
        }
        let author_hex = hex::encode(key);
        let chains: Vec<(i64, Vec<u8>)> = db
            .fetch_all(
                "SELECT DISTINCT service, instance FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1",
                (author_hex.as_str(),),
            )
            .await
            .context("listing a quarantined key's stored chains")?;
        for (svc, instance) in chains {
            let svc = svc as u32;
            let instance = crate::db::instance_of(&instance);
            if svc == service::IDENTITY_PUBLIC || tree.ceiling_of(key, svc, instance).is_some() {
                continue;
            }
            let rows_affected = db
                .execute(
                    "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3",
                    (author_hex.as_str(), i64::from(svc), crate::db::instance_blob(instance)),
                )
                .await
                .context("evicting a quarantined key's unanchored chain")?;
            evicted += rows_affected;
            services.insert(svc);
            // The evicted chain's memo row is a lie now; the memo forgets with it.
            if let (Some(memo), Some(root)) = (db.memo(), db.root()) {
                let _ = crate::net::frontier::forget_chain(memo, root, &author_hex, svc, instance)
                    .await;
            }
            tracing::warn!(
                author = %author_hex,
                service = svc,
                rows = rows_affected,
                "quarantined key's chain has no anchoring revocation; evicted uncredited rows"
            );
        }
    }

    // Sweep two: anchored chains whose stored prefix contradicts the anchor.
    for ((key, svc, instance), c) in tree.ceilings() {
        // A final_seq beyond i64 can have no stored row at all; nothing to disprove.
        let Ok(final_seq) = i64::try_from(c.final_seq) else {
            continue;
        };
        let author_hex = hex::encode(key);
        let instance_blob = crate::db::instance_blob(*instance);
        let row: Option<(Vec<u8>,)> = db
            .fetch_optional(
                "SELECT entry_hash FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq = ?4",
                (author_hex.as_str(), i64::from(*svc), instance_blob.clone(), final_seq),
            )
            .await
            .context("checking stored chain against revocation anchor")?;
        let Some((hash,)) = row else {
            continue; // incomplete: unproven either way, leave it
        };
        if hash.as_slice() == c.head_hash {
            // Sealed - but a seal bounds the PAST. Rows beyond the cut are exactly the future
            // the revocation distrusts, stored here only because they raced in while the key
            // still looked Active (the revoker's own store can't hold any - its anchors ARE
            // its heads - but a peer that had synced further can). The one lawful survivor is
            // the credited self-revocation, which can only live one seq past its own seal.
            let origin: Vec<u8> = tree.revocation_of(key).map(|h| h.to_vec()).unwrap_or_default();
            let rows_affected = db
                .execute(
                    EVICT_PAST_SEQ,
                    (
                        author_hex.as_str(),
                        i64::from(*svc),
                        instance_blob.clone(),
                        final_seq,
                        origin,
                    ),
                )
                .await
                .context("evicting rows beyond a revocation ceiling")?;
            if rows_affected > 0 {
                evicted += rows_affected;
                services.insert(*svc);
                tracing::warn!(
                    author = %author_hex,
                    service = *svc,
                    final_seq = c.final_seq,
                    rows = rows_affected,
                    "stored rows beyond the revocation cut; evicted distrusted suffix"
                );
            }
            continue;
        }
        if let (Some(memo), Some(root)) = (db.memo(), db.root()) {
            let _ =
                crate::net::frontier::forget_chain(memo, root, &author_hex, *svc, *instance).await;
        }
        let rows_affected = db
            .execute(
                "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3",
                (author_hex.as_str(), i64::from(*svc), instance_blob),
            )
            .await
            .context("evicting disproven chain")?;
        evicted += rows_affected;
        services.insert(*svc);
        tracing::warn!(
            author = %author_hex,
            service = *svc,
            final_seq = c.final_seq,
            rows = rows_affected,
            "stored chain contradicts its revocation anchor; evicted proven-forged rows"
        );
    }
    Ok((evicted, services))
}

/// Seal-or-nothing admission for a chain under a revocation ceiling. Under-ceiling entries are
/// admitted only as the complete **sealed prefix**: stored ∪ incoming must reach `final_seq`,
/// and the prefix is assembled by walking hash links *down from the anchor's own hash*, so every
/// admitted entry is transitively pinned by the revoker's seal. Anything else is refused: a
/// partial prefix (provisional acceptance is exactly the hole a still-held revoked key forks
/// into), an under-ceiling entry off the anchored chain (a forgery wearing an old seq), or an
/// entry beyond the seal. Refusal is retriable, and honest sync converges: an honest revoker's
/// nodes hold the sealed prefix whole, so some later exchange ships it whole.
///
/// A stored row displaced by the assembled prefix (same seq, different hash) is a proven
/// forgery - only one branch of that fork carries the revoker's seal - and is deleted before the
/// sealed entry is stored, the same monotonic-memory-compatible eviction as
/// [`evict_disproven_chains`].
///
/// Returns (entries newly stored, incoming refused, stored rows evicted).
#[allow(clippy::too_many_arguments)]
async fn admit_ceilinged_chain(
    db: &Db,
    author: &[u8; 32],
    svc: u32,
    instance: Option<[u8; 16]>,
    ceiling: &Ceiling,
    // The credited revocation's entry hash (`Crown::revocation_of`), passed only for the
    // author's identity chain - the one chain a self-revocation can live on.
    origin: Option<[u8; 32]>,
    incoming: &[SignedEntry],
) -> Result<(Vec<SignedEntry>, u64, u64)> {
    let stored = stored_chain(db, author, svc, instance).await?;
    let mut by_hash: HashMap<[u8; 32], &SignedEntry> = HashMap::new();
    for e in stored.iter().chain(incoming.iter()) {
        if e.entry().seq <= ceiling.final_seq {
            by_hash.insert(*e.hash(), e);
        }
    }

    let prefix: Option<Vec<&SignedEntry>> =
        usize::try_from(ceiling.final_seq).ok().and_then(|final_seq| {
            if by_hash.len() <= final_seq {
                return None; // cannot possibly hold seqs 0..=final_seq
            }
            let mut want = ceiling.head_hash;
            let mut out: Vec<&SignedEntry> = Vec::with_capacity(final_seq + 1);
            for seq in (0..=final_seq).rev() {
                let e = *by_hash.get(&want)?;
                if e.entry().seq != seq as u64 {
                    return None;
                }
                want = e.entry().prev_hash;
                out.push(e);
            }
            (want == ZERO_HASH).then(|| {
                out.reverse();
                out
            })
        });
    let Some(prefix) = prefix else {
        // No sealed prefix assemblable yet: admit nothing, keep what we hold. Fail closed.
        return Ok((Vec::new(), incoming.len() as u64, 0));
    };

    let stored_by_seq: BTreeMap<u64, &SignedEntry> =
        stored.iter().map(|e| (e.entry().seq, e)).collect();
    let mut stored_now: Vec<SignedEntry> = Vec::new();
    let mut evicted = 0u64;
    for e in &prefix {
        match stored_by_seq.get(&e.entry().seq) {
            Some(held) if held.hash() == e.hash() => {} // already held
            Some(_) => {
                db.execute(
                    "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq = ?4",
                    (hex::encode(author), i64::from(svc), crate::db::instance_blob(instance), e.entry().seq as i64),
                )
                .await
                .context("evicting row displaced by the sealed prefix")?;
                evicted += 1;
                tracing::warn!(
                    author = %hex::encode(author),
                    service = svc,
                    seq = e.entry().seq,
                    "stored row displaced by the sealed prefix; evicted proven-forged row"
                );
                store_entry(db, e).await?;
                stored_now.push((*e).clone());
            }
            None => {
                store_entry(db, e).await?;
                stored_now.push((*e).clone());
            }
        }
    }

    // The one entry allowed beyond the seal: the revoke that *created* this ceiling. A revoke
    // can never anchor itself, so a self-retirement's revoke sits one seq past its own sealed
    // prefix - refuse it and this store forgets the retirement ever happened, then re-admits
    // fresh writes from a dumpster-dived key. The hash pins the exact entry the resolved tree
    // credited (competing forks already settled), and a senior-issued revoke lives on the
    // senior's unceilinged chain, so it never lands in this author's batch.
    if let Some(origin) = origin {
        if !stored.iter().any(|e| e.hash() == &origin) {
            if let Some(e) = incoming.iter().find(|e| *e.hash() == origin) {
                store_entry(db, e).await?;
                stored_now.push(e.clone());
            }
        }
    }

    let on_prefix: HashSet<[u8; 32]> = prefix.iter().map(|e| *e.hash()).collect();
    let refused = incoming
        .iter()
        .filter(|e| !on_prefix.contains(e.hash()) && Some(*e.hash()) != origin)
        .count() as u64;
    Ok((stored_now, refused, evicted))
}

/// Every stored entry of one chain, in seq order.
async fn stored_chain(
    db: &Db,
    author: &[u8; 32],
    svc: u32,
    instance: Option<[u8; 16]>,
) -> Result<Vec<SignedEntry>> {
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 ORDER BY seq",
            (hex::encode(author), i64::from(svc), crate::db::instance_blob(instance)),
        )
        .await
        .context("reading stored chain")?;
    rows.into_iter()
        .map(|(b,)| SignedEntry::decode(&b).map_err(|e| anyhow!("stored entry fails decode: {e}")))
        .collect()
}

async fn load_identity_entries(db: &Db) -> Result<Vec<SignedEntry>> {
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries WHERE service = ?1 ORDER BY author_pubkey, seq",
            (i64::from(service::IDENTITY_PUBLIC),),
        )
        .await
        .context("loading identity chains")?;
    rows.into_iter()
        .map(|(b,)| SignedEntry::decode(&b).map_err(|e| anyhow!("stored entry fails decode: {e}")))
        .collect()
}

async fn stored_chain_head(
    db: &Db,
    author: &[u8; 32],
    svc: u32,
    instance: Option<[u8; 16]>,
) -> Result<Option<SignedEntry>> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT bytes FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3
         ORDER BY seq DESC LIMIT 1",
            (hex::encode(author), i64::from(svc), crate::db::instance_blob(instance)),
        )
        .await
        .context("reading stored chain head")?;
    row.map(|(b,)| SignedEntry::decode(&b).map_err(|e| anyhow!("stored entry fails decode: {e}")))
        .transpose()
}

/// The hash of the identity entry we hold for `author` at `seq`, if any.
async fn stored_hash_at(db: &Db, author: &[u8; 32], seq: u64) -> Result<Option<[u8; 32]>> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT entry_hash FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq = ?4",
            (
                hex::encode(author),
                i64::from(service::IDENTITY_PUBLIC),
                crate::db::instance_blob(None),
                seq as i64,
            ),
        )
        .await
        .context("reading a held identity entry's hash")?;
    Ok(row.and_then(|(h,)| <[u8; 32]>::try_from(h.as_slice()).ok()))
}

/// Drop a key's held identity chain from `seq` up: the losing branch of a fork the crown
/// settled the other way. The memo forgets the chain too; the winner's `store_entry` notes it
/// again. Returns the rows dropped.
async fn drop_identity_chain_from(db: &Db, author: &[u8; 32], seq: u64) -> Result<u64> {
    let author_hex = hex::encode(author);
    let rows = db
        .execute(
            "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq >= ?4",
            (
                author_hex.as_str(),
                i64::from(service::IDENTITY_PUBLIC),
                crate::db::instance_blob(None),
                seq as i64,
            ),
        )
        .await
        .context("dropping a fork's losing identity branch")?;
    if let (Some(memo), Some(root)) = (db.memo(), db.root()) {
        let _ = crate::net::frontier::forget_chain(
            memo,
            root,
            &author_hex,
            service::IDENTITY_PUBLIC,
            None,
        )
        .await;
    }
    tracing::warn!(author = %author_hex, seq, rows, "identity fork settled against the held branch; dropped it");
    Ok(rows)
}

/// The oldest entry we hold of a chain - the floor a suffix commits from.
async fn stored_chain_floor(
    db: &Db,
    author: &[u8; 32],
    svc: u32,
    instance: Option<[u8; 16]>,
) -> Result<Option<SignedEntry>> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT bytes FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3
         ORDER BY seq ASC LIMIT 1",
            (hex::encode(author), i64::from(svc), crate::db::instance_blob(instance)),
        )
        .await
        .context("reading stored chain floor")?;
    row.map(|(b,)| SignedEntry::decode(&b).map_err(|e| anyhow!("stored entry fails decode: {e}")))
        .transpose()
}

async fn store_entry(db: &Db, e: &SignedEntry) -> Result<()> {
    let entry_meta = (
        hex::encode(e.entry().chain.author),
        e.entry().chain.service,
        e.entry().chain.instance,
        e.entry().seq,
        *e.hash(),
    );
    // Write-ahead: the journal frame lands (fsynced) before the row does, so journal ⊇ database
    // survives a crash between the two (record::journal). Ephemeral chains skip it entirely -
    // and unlike the local-append path, they need no checkpoint either: these are SIBLING
    // chains we merely hold, we never append to them, so losing our copy risks no re-genesis;
    // the sibling re-supplies its suffix on the next sync.
    if !service_allows_suffix(e.entry().chain.service) {
        // (The inbox tiers alone: a posts suffix under the follow ceiling is journaled like
        // any held chain - it is what a rebuild replays.)
        db.journal_append(e.bytes()).context("journaling synced entry")?;
    }
    db.insert_entry(
        e.entry().chain.service,
        "INSERT INTO entries
           (author_pubkey, service, instance, seq, entry_hash, prev_hash, entry_type, timestamp_ms,
            received_at_ms, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        (
            hex::encode(e.entry().chain.author),
            i64::from(e.entry().chain.service),
            crate::db::instance_blob(e.entry().chain.instance),
            e.entry().seq as i64,
            e.hash().as_slice(),
            e.entry().prev_hash.as_slice(),
            i64::from(e.entry().entry_type),
            e.entry().timestamp_ms,
            now_ms(),
            e.bytes(),
        ),
    )
    .await
    .context("storing synced entry")?;

    // The memo, fed at the source (see imaol::append's twin): an ingested entry is a tip too.
    if let (Some(memo), Some(root)) = (db.memo(), db.root()) {
        let (author_hex, service, instance, seq, hash) = &entry_meta;
        if let Err(err) =
            crate::net::frontier::note_head(memo, root, author_hex, *service, *instance, *seq, hash)
                .await
        {
            tracing::debug!(error = ?err, "noting an ingested chain head failed (sweep reconciles)");
        }
    }
    Ok(())
}

/// Fold a freshly-admitted content entry into the materialized views.
async fn apply_content_views(db: &Db, e: &SignedEntry) -> Result<()> {
    if e.entry().chain.service == service::PROFILE_PUBLIC
        && e.entry().entry_type == entry_type::PROFILE_SET
    {
        crate::record::imaol::apply_profile_set(db, e)
            .await
            .map_err(|err| anyhow!("applying profile view: {err}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Membership proofs (the private-chain gate's identity check)

/// Our member proof for this connection, if this node agents the identity: the leaf key signs
/// (root, our endpoint, their endpoint), so the proof is bound to this exact channel and
/// worthless anywhere else.
async fn our_member_proof(
    state: &AppState,
    root: [u8; 32],
    our_endpoint: &[u8; 32],
    peer_endpoint: &[u8; 32],
) -> Option<MemberProof> {
    let root_hex = hex::encode(root);
    match crate::identity::load_node_leaf_key(&state.node_db, &state.keystore, &root_hex).await {
        Ok(Some(leaf)) => Some(MemberProof::create(&root, our_endpoint, peer_endpoint, &leaf)),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(root = %root_hex, "could not load leaf key for member proof: {e}");
            None
        }
    }
}

/// The sync door's crowd rule for a persona held here but not hosted (crowd.rs): answer when
/// strangers may be answered, when the peer is household, or when it proves itself one of
/// the persona's own nodes. Cheapest question first; the member proof opens the mirror.
async fn answers_for_held(
    state: &crate::AppState,
    root: [u8; 32],
    proof: &Option<MemberProof>,
    peer_id: &[u8; 32],
    our_id: &[u8; 32],
) -> bool {
    let root_hex = hex::encode(root);
    if crate::crowd::answers_strangers(state, &root_hex).await {
        return true;
    }
    let peer_name = iroh::PublicKey::from_bytes(peer_id)
        .map(|ep| ep.to_string())
        .unwrap_or_else(|_| hex::encode(peer_id));
    if crate::crowd::is_household(state, &peer_name).await {
        return true;
    }
    // A holder we were referred to for this persona, relaying a move (ruling 5): the persona's
    // own node told us it holds them, and told it nothing about us; it pushes here because we
    // asked it, so answering says only what our asking already did.
    if crate::crowd::is_holder(&state.node_db, &root_hex, &hex::encode(peer_id)).await {
        return true;
    }
    if proof.is_none() {
        return false;
    }
    match state.user_dbs.get(&root_hex).await {
        Ok(Some(db)) => peer_is_member(&db, root, proof, peer_id, our_id).await,
        _ => false,
    }
}

/// Verify a peer's member proof: channel-bound signature *and* the leaf is Active in our own
/// resolved tree. The transport authenticates the endpoints; the tree makes it authorization.
/// Everything fails toward "stranger."
async fn peer_is_member(
    db: &Db,
    root: [u8; 32],
    proof: &Option<MemberProof>,
    prover_endpoint: &[u8; 32],
    verifier_endpoint: &[u8; 32],
) -> bool {
    let Some(p) = proof else {
        return false;
    };
    if p.verify(&root, prover_endpoint, verifier_endpoint).is_err() {
        return false;
    }
    match crate::record::imaol::load_key_tree(db, &hex::encode(root)).await {
        Ok(tree) => tree.status(&p.leaf) == KeyStatus::Active,
        Err(e) => {
            tracing::warn!("key tree unavailable while checking member proof: {e}");
            false
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Roles

/// Requester role: connect to a peer and run the full symmetric exchange for one identity.
///
/// Verify-then-reveal: our first Hello carries our proof, and private frontiers only for a
/// computer this persona has ALREADY proven its own - a peer row bound to a leaf
/// (`proven_sibling`) - since frontier metadata (which private chains exist, how active they
/// are) is itself private, and anyone else is unverified until its Hello arrives. To anyone
/// else, public frontiers only. Before 2026-10-07 it was public frontiers to everyone, and the
/// cost was written off as "a proven responder re-offers private entries we already hold;
/// ingest's duplicate-skip absorbs that at this scale" - until the per-exchange budget (Peeks,
/// 2026-09-05) met a persona with more private history than one budget: every exchange
/// between its two computers resent the private chains from seq 0, the budget ran out on
/// entries the dialler held, and the tail it lacked never came (plans/SYNC_STATUS.md, piece 7).
pub async fn sync_with_peer(
    state: &AppState,
    root_hex: &str,
    addr: EndpointAddr,
) -> Result<ExchangeStats> {
    sync_with_peer_scoped(state, root_hex, addr, &[]).await
}

/// The scoped form (2026-08-25, PROJECT_PLAN's Discovery's headers depth): `wanted` names the services
/// this exchange is about - empty is the ordinary full sync. The scope governs the WHOLE
/// exchange, both directions: our Hello claims only scoped frontiers, both sides send only
/// scoped chains, and the chase-verdict bookkeeping is skipped outright (a partial view is
/// not a comparison - an unscoped fingerprint judged against scoped claims would read as
/// Unresolvable forever).
pub async fn sync_with_peer_scoped(
    state: &AppState,
    root_hex: &str,
    addr: EndpointAddr,
    wanted: &[u32],
) -> Result<ExchangeStats> {
    // The ordinary follow asks at the follow ceiling (PROJECT_PLAN's Peeks, ruling 8); a scoped exchange
    // that excludes the posts chain is unaffected by it.
    let ask = Ask { ceiling: state.config.follow_posts_ceiling, below: 0 };
    sync_with_peer_asking(state, root_hex, addr, wanted, &[], ask).await
}

/// A room-scoped exchange (CHAT.md, ruling 4): one persona's chain for ONE room, with the
/// identity and profile its readers need, and nothing else of theirs. Whole, never
/// ceilinged - the room's budget is what bounds it (ruling 6).
///
/// With whichever of `endpoints` answers first (Curtis, 2026-10-30): their
/// connects race, staggered (`net::race`), in the order given, and the exchange runs on the
/// winner's connection alone. One whose exchange then fails is set aside and the rest race again,
/// as a walk down the list moved on to the next; a connect that failed isn't tried twice. The
/// endpoint that served, and what the exchange moved.
pub async fn sync_room_with_first(
    state: &AppState,
    root_hex: &str,
    endpoints: &[String],
    room: [u8; 16],
) -> Result<(String, ExchangeStats)> {
    sync_room_with_first_asking(state, root_hex, endpoints, room, Ask::default()).await
}

/// `sync_room_with_first` asking for `ask` - the archive's walk down a chain, a budget below its
/// floor at a time.
pub async fn sync_room_with_first_asking(
    state: &AppState,
    root_hex: &str,
    endpoints: &[String],
    room: [u8; 16],
    ask: Ask,
) -> Result<(String, ExchangeStats)> {
    let mut left: Vec<String> = endpoints.to_vec();
    let mut last = anyhow!("none of {} computers answered", endpoints.len());
    while let Some((ep, addr, conn)) =
        connect_first(state, &mut left, ringtome_proto::sync::SYNC_ALPN).await
    {
        match sync_with_peer_on(state, root_hex, addr, Some(conn), ROOM_SCOPE, &[room], ask).await {
            Ok(stats) => return Ok((ep, stats)),
            Err(e) => {
                tracing::debug!(endpoint = %ep, error = ?e, "room exchange failed");
                last = e;
            }
        }
    }
    Err(last)
}

/// The first of `left` to connect for `alpn` (Curtis, 2026-10-30): the connects race, staggered
/// (`net::race`), in the order given. The winner leaves `left`, and so does every endpoint whose
/// connect failed by then; one still connecting when the race was won is detached and stays, for
/// another round if the caller's work on the winner falls short. `None` when nobody connected.
///
/// For work that must run on one computer alone - an exchange, a body download - where racing the
/// whole of it would move the same bytes from everyone: race the connect, then work the winner,
/// and come back for the next if it wasn't enough.
pub async fn connect_first(
    state: &AppState,
    left: &mut Vec<String>,
    alpn: &'static [u8],
) -> Option<(String, EndpointAddr, Connection)> {
    if left.is_empty() {
        return None;
    }
    let unreached = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let won = crate::net::race::first(left.clone(), crate::net::race::STAGGER, |ep| {
        let unreached = unreached.clone();
        let state = state.clone();
        async move {
            let dialled = match dial_addr(&state, &ep).await {
                Ok(addr) => {
                    crate::net::p2p::dial(&state.unplugged, &state.endpoint, addr.clone(), alpn)
                        .await
                        .map(|conn| (addr, conn))
                }
                Err(e) => Err(e),
            };
            match dialled {
                Ok(won) => Some(won),
                Err(e) => {
                    tracing::debug!(endpoint = %ep, error = ?e, "connect failed");
                    if let Ok(mut u) = unreached.lock() {
                        u.push(ep);
                    }
                    None
                }
            }
        }
    })
    .await;
    let unreached = unreached.lock().map(|u| u.clone()).unwrap_or_default();
    left.retain(|ep| !unreached.contains(ep));
    let (ep, (addr, conn)) = won?;
    left.retain(|e| *e != ep);
    Some((ep, addr, conn))
}

/// What an exchange asks for, as the sync ledger tells one from another (step 7): the chains, the
/// rooms and the depth, from the Hello the asker sends - so both ends name it alike.
fn ledger_scope(wanted: &[u32], instances: &[[u8; 16]], ask: Ask) -> String {
    let rooms: Vec<String> = instances.iter().map(hex::encode).collect();
    format!("{wanted:?} {rooms:?} {}/{}", ask.ceiling, ask.below)
}

/// What a peer's Hello said of its machine, for the machine table (plans/NETWORK.md).
fn note_peer_name(
    peer_id: &[u8; 32],
    name: &str,
    version: &str,
    about: &ringtome_proto::sync::About,
) {
    if let Ok(ep) = iroh::PublicKey::from_bytes(peer_id) {
        crate::machines::announced(&ep.to_string(), name, version, about);
    }
}

/// What a peer's Hello says about the build it runs (the version slot, 2026-09-23). A fact,
/// never a switch: nothing branches on it. It is logged so that the first time two releases
/// disagree about an exchange, the log says which two - and loudly when the peer is AHEAD,
/// because that is the one direction where the fix is on this end (the app updates itself,
/// DESKTOP.md Stage 6). A peer that predates the slot says nothing, and is noted as such.
fn note_peer_version(state: &AppState, peer_id: &[u8; 32], theirs: &str) {
    let ours = state.config.app_version.as_str();
    if let Ok(ep) = iroh::PublicKey::from_bytes(peer_id) {
        state.sync_ledger.saw_version(&ep.to_string(), theirs);
    }
    let peer = hex::encode(peer_id);
    if theirs.is_empty() {
        tracing::debug!(%peer, %ours, "peer's build predates the version slot");
        return;
    }
    let newer = match (
        crate::semver::semver_to_comparable_integer(theirs),
        crate::semver::semver_to_comparable_integer(ours),
    ) {
        (Ok(t), Ok(o)) => t > o,
        _ => false,
    };
    if newer {
        tracing::info!(%peer, %theirs, %ours, "peer runs a newer Ringtome than this node");
    } else {
        tracing::debug!(%peer, %theirs, %ours, "peer version");
    }
}

/// `sync_with_peer_scoped` with the depth named (PROJECT_PLAN's Peeks, slice 5): `below` asks the peer for
/// entries beneath the posts chain's floor - scrollback's backfill.
pub async fn sync_with_peer_asking(
    state: &AppState,
    root_hex: &str,
    addr: EndpointAddr,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
) -> Result<ExchangeStats> {
    sync_with_peer_on(state, root_hex, addr, None, wanted, instances, ask).await
}

/// `sync_with_peer_asking`, on a connection already open when there is one (a race's winner,
/// `sync_room_with_first`) - else it dials.
pub(crate) async fn sync_with_peer_on(
    state: &AppState,
    root_hex: &str,
    addr: EndpointAddr,
    conn: Option<Connection>,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
) -> Result<ExchangeStats> {
    let root = pubkey::decode(root_hex).ok_or_else(|| anyhow!("bad root pubkey"))?;
    // A persona this node's moderation refuses is never pulled (moderation.rs).
    if crate::moderation::refuses_persona(root_hex) {
        return Ok(ExchangeStats::default());
    }
    // On the sync ledger (crate::syncstatus) for as long as it runs: the persona's own when this
    // node hosts it and the peer is one of its computers, the network's otherwise.
    let peer = addr.id.to_string();
    let personal = crate::identity::is_agented(&state.node_db, root_hex).await.unwrap_or(false)
        && peers_for(&state.node_db, root_hex).await.unwrap_or_default().contains(&peer);
    // One pull per persona and computer at a time (step 7): behind one already running, this
    // one waits its turn; behind one already waiting, it has nothing to add - that one will carry
    // whatever asked for this - so nothing moved, and no failure either, so no loop backs off.
    let Some(_on_the_books) = state
        .sync_ledger
        .begin_pull(root_hex, &peer, &ledger_scope(wanted, instances, ask), personal)
        .await
    else {
        tracing::debug!(root = %root_hex, %peer, "a pull from that computer is already waiting");
        return Ok(ExchangeStats { skipped: true, ..ExchangeStats::default() });
    };
    let entries_at_start = crate::db::writes_to(root_hex, "entries");
    let started_ms = now_ms();
    let result =
        sync_with_peer_dialled(state, root_hex, root, addr, conn, wanted, instances, ask).await;
    if personal {
        let moved = crate::db::writes_to(root_hex, "entries").saturating_sub(entries_at_start);
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        state.sync_ledger.ended(root_hex, &peer, moved, error.clone());
        let stats = result.as_ref().ok();
        let gap = stats.and_then(|s| s.gap);
        state.sync_ledger.note(
            root_hex,
            &peer,
            crate::syncstatus::ExchangeNote {
                at_ms: now_ms(),
                way: crate::syncstatus::Way::Pull,
                took_ms: now_ms() - started_ms,
                sent: stats.map_or(0, |s| s.sent),
                // What arrived, by the entries this persona stored meanwhile: a cut exchange's
                // stats are lost with it, and this count is not.
                received: stats.map_or(moved, |s| s.received),
                duplicates: stats.map_or(0, |s| s.duplicates),
                rejected: stats.map_or(0, |s| s.rejected),
                theirs_ahead: gap.map(|g| g.0),
                ours_ahead: gap.map(|g| g.1),
                error,
            },
        );
    }
    result
}

/// `sync_with_peer_asking`'s dial (unless it was handed a connection) and exchange, under its
/// wall clock.
#[allow(clippy::too_many_arguments)]
async fn sync_with_peer_dialled(
    state: &AppState,
    root_hex: &str,
    root: [u8; 32],
    addr: EndpointAddr,
    conn: Option<Connection>,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
) -> Result<ExchangeStats> {
    let conn = match conn {
        Some(conn) => conn,
        None => crate::net::p2p::dial(
            &state.unplugged,
            &state.endpoint,
            addr.clone(),
            ringtome_proto::sync::SYNC_ALPN,
        )
        .await
        .map_err(|e| anyhow!("connecting to peer: {e}"))?,
    };
    // The whole-exchange wall clock (PROJECT_PLAN's Peeks, ruling 14): the callers' pass timeout bounds
    // their WAIT and detaches the work; this bounds the work. Over it, the connection is
    // closed - a trickle is not an exchange.
    let wall = state.admission.limits().exchange_wall_clock;
    let result = match tokio::time::timeout(
        wall,
        exchange_on(state, root_hex, &conn, addr, wanted, instances, ask, root),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            conn.close(2u8.into(), b"wall clock");
            bail!("exchange for {root_hex} exceeded the wall clock ({}s)", wall.as_secs())
        }
    };
    // Refused as busy: say so as a [`Busy`], with whatever the refusal referred (plans/CROWD.md,
    // ruling 3), for the fetch ladder to take or leave.
    if result.is_err() {
        if let Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = conn.close_reason()
        {
            if let Some(referrals) = ringtome_proto::sync::decode_busy(&close.reason) {
                return Err(anyhow::Error::new(Busy { referrals }));
            }
        }
    }
    result
}

/// A dial the peer refused as busy - its admission ceiling, or a serve of the same persona to
/// this computer already running - with the holders the refusal named (plans/CROWD.md, ruling
/// 3; empty from a node older than the busy referral, or with nobody to name).
#[derive(Debug)]
pub struct Busy {
    pub referrals: Vec<ringtome_proto::sync::BusyReferral>,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the peer is busy (referring {} personas)", self.referrals.len())
    }
}

impl std::error::Error for Busy {}

/// The exchange proper, on an open connection - see `sync_with_peer_scoped`, which owns the
/// dial and the wall clock around this.
#[allow(clippy::too_many_arguments)]
async fn exchange_on(
    state: &AppState,
    root_hex: &str,
    conn: &Connection,
    addr: EndpointAddr,
    wanted: &[u32],
    instances: &[[u8; 16]],
    ask: Ask,
    root: [u8; 32],
) -> Result<ExchangeStats> {
    // EXISTS, not create - yet. The requester dials to FETCH, and a first fetch is exactly
    // the case where this node holds nothing of theirs (idface::fetch_foreign is the caller) -
    // but the wake pass chases followed strangers on a beat, and minting the shelf on the ASK
    // wrote every unreachable contact an empty database - key, WAL, journal - per attempt,
    // the same mistake `stored_tree_leaves` shed 2026-08-08. Surviving the dial is not
    // evidence either (2026-08-15, found by the cohort rung: a sibling answers the ALPN and
    // politely serves an empty exchange for a persona nobody there holds). The shelf is
    // minted below, when the peer CLAIMS something to put on it.
    let held = state.user_dbs.get(root_hex).await?;
    let (mut send, mut recv) = conn.open_bi().await.context("opening sync stream")?;
    let our_id: [u8; 32] = *state.endpoint.id().as_bytes();
    let peer_id: [u8; 32] = *conn.remote_id().as_bytes();

    // Private frontiers, rooms included, for a computer already proven this persona's own (see
    // `sync_with_peer`); public ones for anyone else.
    let reveal =
        held.is_some() && proven_sibling(&state.node_db, root_hex, &addr.id.to_string()).await;
    let frontiers = match &held {
        Some(db) => local_frontiers(db, reveal).await?,
        None => Vec::new(),
    };
    let frontiers = scoped_frontiers(frontiers, wanted, instances, reveal);
    write_frame(
        &mut send,
        &SyncMessage::Hello {
            root,
            frontiers,
            proof: our_member_proof(state, root, &our_id, &peer_id).await,
            wanted: wanted.to_vec(),
            ceiling: ask.ceiling,
            below: ask.below,
            instances: instances.to_vec(),
            // The key answers the sealed room's door (CHAT.md; Curtis, 2026-09-20): a proof
            // for every room named whose key this node holds, so an onward room's chains
            // come to whoever can read them rather than only to the creator's own circle.
            key_proofs: crate::chat::key_proofs_for(state, instances, &our_id, &peer_id).await,
            version: state.config.app_version.clone(),
            name: crate::machines::node_name(&state.config.node_name),
            about: crate::machines::about_us(state).await,
            // Our crowd word (plans/CROWD.md, ruling 2): whether we serve this persona to
            // strangers too, so its own node may send others our way.
            crowd: Crowd { holds: crate::crowd::holds(state, root_hex).await, holders: vec![] },
        },
    )
    .await?;

    // Responder: Hello, entries we lack, Done.
    let (peer_frontiers, peer_proof, referred) = match read_frame(&mut recv).await? {
        Some(SyncMessage::Hello {
            root: peer_root,
            frontiers,
            proof,
            version,
            crowd,
            name,
            about,
            // (the responder echoes our scope and zeros for depth; our own `wanted` and
            // `ask` are authoritative)
            ..
        }) => {
            if peer_root != root {
                bail!("peer answered for a different identity");
            }
            note_peer_version(state, &peer_id, &version);
            note_peer_name(&peer_id, &name, &version, &about);
            (frontiers, proof, crowd.holders)
        }
        other => bail!("expected Hello from peer, got {other:?}"),
    };
    // What they claim, before we act on it: the same digest we compute over our own holdings,
    // so the two are comparable (net::frontier). Best-effort - a bookkeeping failure must not
    // fail an exchange that is otherwise working. Recorded BEFORE the drain because reading
    // and ingesting are now interleaved (`ingest_stream`), and this is a note about what they
    // said, which must not be coloured by what we did with it.
    let claimed = crate::net::frontier::claimed_fingerprint(&peer_frontiers);
    let peer_hex = hex::encode(peer_id);
    // How far apart the two are, chain by chain, before anything moves (the sync ledger's
    // "Laptop has 8,560 entries this computer doesn't", plans/SYNC_STATUS.md piece 4). Whole
    // exchanges only: a scoped one's frontiers are a deliberate partial view.
    let mut gap = None;
    if wanted.is_empty() {
        if let Some(db) = &held {
            if let Ok(ours) = local_frontiers(db, true).await {
                let (theirs_ahead, ours_ahead) = crate::syncstatus::gap(&peer_frontiers, &ours);
                state.sync_ledger.gap(root_hex, &peer_hex, theirs_ahead, ours_ahead);
                gap = Some((theirs_ahead, ours_ahead));
            }
        }
        if reveal {
            state.sync_ledger.claimed(
                root_hex,
                &addr.id.to_string(),
                claimed_chains(&peer_frontiers),
            );
        }
    }
    // A scoped exchange records no claim and (below) no verdict: the peer's scoped
    // frontier list is a deliberate partial view, and fingerprints only compare whole.
    if wanted.is_empty() {
        if let Err(e) =
            crate::net::frontier::record_claim(&state.node_db, root_hex, &peer_hex, claimed).await
        {
            tracing::debug!(error = ?e, "recording a peer frontier claim failed");
        }
    }

    // The empty handshake ends here, shelf unminted: we hold nothing and they claim nothing,
    // so no entry can move in either direction - finish the protocol politely and go. This
    // is every wake-pass attempt at a stranger whose people are all dark or all ignorant,
    // which the cohort rung made the common case of a quiet mesh.
    let db = match held {
        Some(db) => db,
        None if peer_frontiers.is_empty() => {
            write_frame(&mut send, &SyncMessage::Done).await?;
            send.finish().ok();
            conn.closed().await;
            return Ok(ExchangeStats::default());
        }
        None => state.user_dbs.create(root_hex).await?,
    };

    let peer_proven = peer_is_member(&db, root, &peer_proof, &peer_id, &our_id).await;
    // A proven member is a sibling worth remembering: healing on any contact, and the proof
    // names the leaf, which binds the row for revocation cleanup. HOSTED personas only
    // (2026-08-07): identity_peers is the device-mesh worklist (roots_with_peers drives
    // eager sync + anti-entropy), and enrolling a merely-mirrored persona there because its
    // device dialed us gave every follower node an unpaced, unfollow-blind background sync
    // of everyone it follows - the wake pass (idface::refresh_followed_pass) is that job,
    // done with presence priority, the eagerness dial, and a cap.
    if peer_proven && crate::identity::is_agented(&state.node_db, root_hex).await.unwrap_or(false) {
        if let (Some(p), Ok(ep)) = (&peer_proof, iroh::PublicKey::from_bytes(&peer_id)) {
            if let Err(e) = add_peer_with_leaf(
                &state.node_db,
                root_hex,
                &ep.to_string(),
                Some(&hex::encode(p.leaf)),
            )
            .await
            {
                tracing::debug!(error = ?e, "recording a proven peer failed");
            }
        }
    }

    let agented = crate::identity::is_agented(&state.node_db, root_hex).await.unwrap_or(false);
    let ceiling = if agented { None } else { Some(state.config.identity_chain_ceiling) };
    let mut read_budget = state.admission.budget();
    let mut send_budget = state.admission.budget();
    let allowed = if wanted.is_empty() { None } else { Some(wanted) };
    let outcome =
        ingest_stream(&db, root, &mut recv, peer_proven, ceiling, allowed, None, &mut read_budget)
            .await?;
    if outcome.over_ceiling {
        conn.close(3u8.into(), b"identity chain over the ceiling");
        bail!("{root_hex}: identity chain over the ceiling - refused");
    }
    let (received, rejected) = (outcome.received, outcome.rejected);

    // Now send what the peer lacks - private chains only to a proven member.
    let (sent, _cut_send) = send_missing(
        &db,
        &peer_frontiers,
        &mut send,
        peer_proven,
        wanted,
        instances,
        Ask::default(),
        &mut send_budget,
    )
    .await?;
    // The stale-serve instrument (2026-08-24, REFACTOR's storage dig): when this node sends
    // NOTHING for a persona, record what its own read of the entries table held - the next
    // occurrence of "a host served sent=0 for minutes after a 200-OK write" then shows
    // directly whether the serve's connection saw the write (a diff/claim question) or did
    // not (a read-freshness question). One line, only on the empty-send path.
    if sent == 0 && wanted.is_empty() {
        let our_heads: Vec<String> = local_frontiers(&db, peer_proven)
            .await
            .unwrap_or_default()
            .iter()
            .map(|f| format!("{}:{}", f.service, f.head))
            .collect();
        let claimed_heads: Vec<String> =
            peer_frontiers.iter().map(|f| format!("{}:{}", f.service, f.head)).collect();
        tracing::debug!(root = %root_hex, claimed = %claimed_heads.join(","),
            ours = %our_heads.join(","), "served nothing - our heads at serve time");
    }
    write_frame(&mut send, &SyncMessage::Done).await?;
    send.finish().ok();
    conn.closed().await; // responder closes once it has ingested our stream

    // Behind (PROJECT_PLAN's Peeks, ruling 2): our read was cut, or the peer's claimed heads still sit
    // above what we hold now - either way the next pass continues from the frontier. The
    // mark is what the wake pass reads; clearing it is what a caught-up exchange says.
    let behind = outcome.cut || {
        let ours = local_frontiers(&db, peer_proven).await.unwrap_or_default();
        peer_frontiers.iter().any(|pf| {
            ours.iter()
                .find(|f| f.author == pf.author && f.service == pf.service)
                .is_none_or(|f| f.head < pf.head)
        })
    };
    if behind {
        state.behind.mark(root_hex);
    } else {
        state.behind.clear(root_hex);
    }
    // A backfill moved the FLOOR, which no head move notices: reconcile the memo from the
    // entries so the next Hello claims the deeper range and the pager knows how far back
    // this node now reaches.
    if ask.below > 0 && received > 0 {
        if let Err(e) = crate::net::frontier::reconcile_from_entries(state, root_hex).await {
            tracing::debug!(root = %root_hex, error = ?e, "floor reconcile after a backfill failed");
        }
    }

    // And what came of the claim. The order matters: our own frontier is recomputed AFTER the
    // ingest, so "do we still disagree" is asked of what we now hold, not what we held when
    // they spoke. A claim that delivered nothing and still differs is the only fault - and it
    // is the one that must not be chased again until it moves.
    // Arrival hands the root to the fold lane (fold.rs): the ingest bumps the generation
    // and one serialized worker per root runs the whole derived-state chain - the moved
    // verdict no longer decides who fires hooks, which was the 2026-08 flake family's
    // engine (the true-getter folded its own snapshot; every racer stayed silent). The
    // exchange never waits on a fold. `ledger_moved` keeps its old meaning as the memo
    // leg's cost gate, now a nudge flavor.
    if received > 0 || outcome.ledger_moved {
        if outcome.ledger_moved {
            crate::fold::nudge_ledger(state, root_hex);
        } else {
            crate::fold::nudge(state, root_hex);
        }
    }
    // The holders it referred us to (plans/CROWD.md, ruling 2) - believed only from one of the
    // persona's own nodes, and checked HERE, after the ingest, because a first fetch holds no
    // key tree to check a member proof against until the identity chain has arrived.
    if !referred.is_empty() && peer_is_member(&db, root, &peer_proof, &peer_id, &our_id).await {
        if let Err(e) = crate::crowd::remember_holders(&state.node_db, root_hex, &referred).await {
            tracing::debug!(error = ?e, "remembering referred holders failed");
        }
    }
    let verdict = if received > 0 {
        crate::net::frontier::Verdict::Ahead
    } else {
        let ours = crate::net::frontier::persona_fingerprint(
            &crate::net::frontier::held(&state.node_db, root_hex).await.unwrap_or_default(),
        );
        if ours == claimed {
            crate::net::frontier::Verdict::Behind
        } else {
            crate::net::frontier::Verdict::Unresolvable
        }
    };
    if let Err(e) =
        crate::net::frontier::record_verdict(&state.node_db, root_hex, &peer_hex, claimed, verdict)
            .await
    {
        tracing::debug!(error = ?e, "recording a chase verdict failed");
    }

    // Entries landed; now the bodies they reference. Best-effort, never fails the exchange.
    let bodies_fetched =
        crate::record::documents::fetch_missing_bodies(state, root_hex, addr).await;

    // Derived state may have been waiting on the bytes. The nodes that asked are told by the
    // walk itself (`fanout::bodies_landed`).
    if bodies_fetched > 0 {
        crate::fold::nudge(state, root_hex);
    }

    Ok(ExchangeStats {
        received,
        rejected,
        duplicates: outcome.duplicates,
        sent,
        bodies_fetched,
        behind,
        gap,
        skipped: false,
    })
}

/// A Hello's frontiers as the sync ledger keeps them for the report.
fn claimed_chains(frontiers: &[Frontier]) -> Vec<crate::syncstatus::ClaimedChain> {
    frontiers.iter().map(|f| (f.service, f.author, f.instance, f.head)).collect()
}

/// A serve's note on the sync ledger (piece 7), filled in as the serve goes and recorded when it
/// is dropped - which the wall clock's cancellation does too, leaving the "cut" it starts with.
struct NoteOnDrop {
    ledger: Option<(crate::syncstatus::Ledger, String, String)>,
    started_ms: i64,
    note: crate::syncstatus::ExchangeNote,
}

impl NoteOnDrop {
    fn new(state: &AppState, root: &str, peer: &str, personal: bool) -> Self {
        NoteOnDrop {
            ledger: personal
                .then(|| (state.sync_ledger.clone(), root.to_string(), peer.to_string())),
            started_ms: now_ms(),
            note: crate::syncstatus::ExchangeNote {
                way: crate::syncstatus::Way::Serve,
                error: Some("cut before it finished".into()),
                ..Default::default()
            },
        }
    }
}

impl Drop for NoteOnDrop {
    fn drop(&mut self) {
        if let Some((ledger, root, peer)) = self.ledger.take() {
            let mut note = std::mem::take(&mut self.note);
            note.at_ms = now_ms();
            note.took_ms = note.at_ms - self.started_ms;
            ledger.note(&root, &peer, note);
        }
    }
}

/// Responder role: called from the accept loop with an established connection.
pub async fn serve(
    conn: Connection,
    state: AppState,
    permit: &mut crate::net::admission::Permit,
) -> Result<()> {
    // The whole-exchange wall clock (PROJECT_PLAN's Peeks, ruling 14), the responder's side: over it the
    // connection is CLOSED, which is what bounds a detached task's life.
    let wall = state.admission.limits().exchange_wall_clock;
    match tokio::time::timeout(wall, serve_on(&conn, state, permit)).await {
        Ok(result) => result,
        Err(_) => {
            conn.close(2u8.into(), b"wall clock");
            bail!("served exchange exceeded the wall clock ({}s)", wall.as_secs())
        }
    }
}

async fn serve_on(
    conn: &Connection,
    state: AppState,
    permit: &mut crate::net::admission::Permit,
) -> Result<()> {
    // The first-frame deadline (PROJECT_PLAN's Peeks, ruling 14): a connection that opens and says nothing
    // is holding an unproven seat for nothing.
    let first_frame = state.admission.limits().first_frame;
    let (mut send, mut recv, hello) = match tokio::time::timeout(first_frame, async {
        let (send, mut recv) = conn.accept_bi().await.context("accepting sync stream")?;
        let hello = read_frame(&mut recv).await?;
        Ok::<_, anyhow::Error>((send, recv, hello))
    })
    .await
    {
        Ok(opened) => opened?,
        Err(_) => {
            conn.close(1u8.into(), b"first frame deadline");
            bail!("no first frame within {}ms", first_frame.as_millis());
        }
    };
    // The test gate again, at the first frame (crowd.cjs, CI 2026-10-18): a connection accepted
    // a moment before `/test/unplug` armed passed the accept-time check, and the exchange it
    // opened after carried a post published past the partition. Refusing here closes that
    // window; a default gate refuses nothing, so a real node never takes this branch.
    if state.unplugged.refuses_inbound(conn.alpn()) {
        conn.close(0u32.into(), b"unplugged");
        bail!("unplugged: refusing an exchange opened before the gate armed");
    }
    let our_id: [u8; 32] = *state.endpoint.id().as_bytes();
    let peer_id: [u8; 32] = *conn.remote_id().as_bytes();

    // `scope` is the requester's service scope (Hello `wanted`, empty = everything) -
    // distinct from the serve-consent `wanted` gate below, which answers a different
    // question ("do we serve this persona at all").
    let (root, peer_frontiers, peer_proof, scope, ask, instances, key_proofs, peer_holds) =
        match hello {
            Some(SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                name,
                about,
            }) => {
                note_peer_version(&state, &peer_id, &version);
                note_peer_name(&peer_id, &name, &version, &about);
                (
                    root,
                    frontiers,
                    proof,
                    wanted,
                    Ask { ceiling, below },
                    instances,
                    key_proofs,
                    crowd.holds,
                )
            }
            other => bail!("expected Hello, got {other:?}"),
        };
    let root_hex = hex::encode(root);
    // A room-scoped exchange (CHAT.md, ruling 4): a persona nobody here follows still has a
    // lane here when the room named is one this node is in - a hosted persona's room, or
    // one a hosted persona entered. That is how a participant's chain reaches the creator's
    // node, and how a reader pulls each participant's chain from it.
    let room_ok = !instances.is_empty() && crate::chat::rooms_here(&state, &instances).await;
    // ...and its sibling for groups (plans/GROUPS.md, section 2): a group this node holds.
    let group_ok = !instances.is_empty() && crate::roster::groups_here(&state, &instances).await;

    // Serve identities this node agents - and ACCEPT exchanges for personas someone here
    // WANTS: a followed or previously-fetched persona's updates are welcome, which is how a
    // push from their node reaches ours without us asking first. Anything else still gets the
    // polite empty exchange (uniform behavior - we don't confirm what we do or don't hold).
    //
    // A held persona is answered only to a peer the answer tells nothing new (crowd.rs,
    // plans/CROWD.md ruling 1, 2026-10-11): anyone, when the follow here is published or the
    // node is crowded enough to hide it; the household; and the persona's own nodes, by member
    // proof - their push is the follow working. This used to answer everyone, on the argument
    // that it disclosed "only the interest our own fetch already disclosed" - to the author's
    // node, which a prober naming a root at a household node is not.
    let agented = crate::identity::is_agented(&state.node_db, &root_hex)
        .await
        .map_err(|e| anyhow!("checking identity: {e}"))?;
    let followers = crate::net::subscriptions::followers_of(&state.node_db, &root_hex).await?;
    let held =
        !followers.is_empty() || crate::idface::has_fetched(&state.node_db, &root_hex).await?;
    // A persona this node's moderation refuses gets the polite empty exchange, like anyone
    // not held here (moderation.rs).
    let wanted = !crate::moderation::refuses_persona(&root_hex)
        && (agented
            || room_ok
            || group_ok
            || (held && answers_for_held(&state, root, &peer_proof, &peer_id, &our_id).await));
    if !wanted {
        write_frame(
            &mut send,
            &SyncMessage::Hello {
                root,
                frontiers: vec![],
                proof: None,
                wanted: scope.clone(),
                ceiling: 0,
                below: 0,
                instances: Vec::new(),
                key_proofs: Vec::new(),
                version: state.config.app_version.clone(),
                crowd: Crowd::default(),
                name: crate::machines::node_name(&state.config.node_name),
                about: crate::machines::about_us(&state).await,
            },
        )
        .await?;
        write_frame(&mut send, &SyncMessage::Done).await?;
        send.finish().ok();
        // Close as soon as the requester has said its last - its own Done, or its stream's end.
        // Waiting for the CONNECTION to close instead was a standoff: a requester holding
        // nothing writes its Done and waits for us to close, as it does with any responder
        // (`exchange_on`), so every look-up of a persona this node doesn't carry cost the
        // whole timeout - five seconds of a page waiting on a node that had already said
        // "nothing here" (2026-10-02). The timeout stays the bound on a requester that never
        // finishes: this seat is UNPROVEN, and one that lingered (or was detached and
        // forgotten) held it for the whole wall clock, which is how the rig drained the pool
        // (2026-09-05).
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Ok(Some(frame)) = read_frame(&mut recv).await {
                if matches!(frame, SyncMessage::Done) {
                    break;
                }
            }
        })
        .await;
        conn.close(0u8.into(), b"not served here");
        return Ok(());
    }

    // Named a persona this node serves: out of the unproven pool (PROJECT_PLAN's Peeks, ruling 14).
    permit.prove();

    // Depth (PROJECT_PLAN's Peeks, ruling 1): a persona nobody here follows is held as a PEEK, whatever the
    // pusher offers - the exchange narrows to the peek's chains in both directions, and the
    // gate refuses anything past them.
    let peek = crate::idface::peek_held(&state, &root_hex).await;
    // A persona held here ONLY for a room (room_ok, neither hosted nor followed) is held at
    // the room's depth (CHAT.md, ruling 9): its identity and profile at headers depth, and
    // the room chain - the room scope, whatever the peer offers.
    // A group's member held here only for the group is held at the group's depth the same way.
    let lane_only: Option<&[u32]> = if agented || !followers.is_empty() {
        None
    } else if room_ok {
        Some(ROOM_SCOPE)
    } else if group_ok {
        Some(crate::roster::GROUP_SCOPE)
    } else {
        None
    };
    let scope: Vec<u32> = if let Some(lane) = lane_only {
        if scope.is_empty() {
            lane.to_vec()
        } else {
            scope.into_iter().filter(|s| lane.contains(s)).collect()
        }
    } else if peek {
        if scope.is_empty() {
            PEEK_SCOPE.to_vec()
        } else {
            scope.into_iter().filter(|s| PEEK_SCOPE.contains(s)).collect()
        }
    } else {
        scope
    };
    let allowed: Option<&[u32]> = if lane_only.is_some() {
        lane_only
    } else if peek {
        Some(PEEK_SCOPE)
    } else {
        None
    };
    // The room's door at the lane (CHAT.md, ruling 4): a sealed room's chains go only to a
    // dialer serving a persona the seal admits; the instances it may not hold leave the
    // scope, so neither side claims nor sends them.
    // A group's lanes go through the group's door instead, below, once the dialer's proof is
    // checked: the door opens to a dialer proven to speak for someone on the roster.
    let mut groups: Vec<[u8; 16]> = Vec::new();
    let mut rooms: Vec<[u8; 16]> = Vec::new();
    for i in &instances {
        if crate::roster::is_group(&state, i).await {
            groups.push(*i);
        } else {
            rooms.push(*i);
        }
    }

    // create, and rightly: the `wanted` gate above is this door's Pull-Not-Push enforcement,
    // so we reach here only for a persona this node hosts, has fetched, or whose followers
    // live here - or one that named a room this node is in, held to the room-only limits
    // above. The one branch that actually MINTS is the third - somebody here follows
    // them and their content has never arrived - and a mirror appearing then is the doctrine
    // working, not being dodged: "Follow is the demand signal: when a node's own users follow
    // an identity, the node fronts it." A local human asked; this is the asking arriving.
    // Held here for nothing but a room (above): the newcomer limits, before a database is
    // made for them, and the rooms named here are the only rooms their push may write to.
    let room_only = !agented && followers.is_empty() && room_ok;
    let mut rooms_named_here: Vec<[u8; 16]> = Vec::new();
    if room_only {
        for i in &rooms {
            if crate::chat::rooms_here(&state, &[*i]).await {
                rooms_named_here.push(*i);
            }
        }
    }
    // Asked of the file, not by opening it (the conventions test counts every open).
    let newcomer = room_only && state.user_dbs.db_mtime_ms(&root_hex).is_none();
    if newcomer {
        let room = hex::encode(rooms_named_here.first().copied().unwrap_or_default());
        let limits = &state.rate_limiter;
        if limits.check("room-newcomer", &room, ROOM_NEWCOMERS_PER_ROOM, HOUR_MS).await.is_err()
            || limits
                .check("room-newcomer", "node", ROOM_NEWCOMERS_PER_NODE, HOUR_MS)
                .await
                .is_err()
        {
            tracing::info!(root = %root_hex, %room, "room lane: refusing a newcomer over the hour's limit");
            conn.close(4u8.into(), b"too many newcomers to this room; try later");
            return Ok(());
        }
    }
    let db = state.user_dbs.create(&root_hex).await?;
    let peer_proven = peer_is_member(&db, root, &peer_proof, &peer_id, &our_id).await;
    let instances = crate::chat::instances_dialer_may_hold(
        &state,
        &rooms,
        &key_proofs,
        &hex::encode(peer_id),
        &our_id,
        peer_proven.then_some(root_hex.as_str()),
    )
    .await;
    let instances: Vec<[u8; 16]> = if groups.is_empty() {
        instances
    } else {
        let dialer = endpoint_to_id(&hex::encode(peer_id));
        let proven = peer_proven.then_some(root_hex.as_str());
        let mut all = instances;
        all.extend(crate::roster::dialer_may_hold(&state, &groups, &dialer, proven).await);
        all
    };

    // They dialed us and named this persona: that is a demand edge, recorded whatever the
    // exchange goes on to transfer, because the asking is the fact. Deliberately AFTER the
    // `wanted` gate above - a node we don't serve gets a uniform empty answer, and writing a
    // row for it would make our silence measurable. Not for the persona's own node pushing a
    // persona we only hold (plans/CROWD.md, ruling 5): that is the author, not an asker, and
    // a holder's relay would otherwise push every move straight back to the node the crowd
    // exists to spare.
    if agented || !peer_proven {
        if let Err(e) = crate::net::demand::record_ask(
            &state.node_db,
            &root_hex,
            &hex::encode(peer_id),
            peer_holds,
        )
        .await
        {
            tracing::debug!(error = ?e, "recording a demand edge failed");
        }
    }
    // On the sync ledger (crate::syncstatus) until this exchange ends: serving one of the
    // persona's own computers, or the network.
    // Named as the peer table names it (`add_peer_with_leaf` below), so its record matches.
    let peer_name = iroh::PublicKey::from_bytes(&peer_id)
        .map(|ep| ep.to_string())
        .unwrap_or_else(|_| hex::encode(peer_id));
    // One serve per persona and computer at a time (step 7): asked for a second while one runs,
    // say busy, as the admission ceiling does. Our own pull from that computer is no reason - eager
    // push has both ends dial at once.
    let Some(_on_the_books) = state.sync_ledger.try_begin(
        &root_hex,
        &peer_name,
        &ledger_scope(&scope, &instances, ask),
        crate::syncstatus::Way::Serve,
        agented && peer_proven,
    ) else {
        tracing::debug!(root = %root_hex, peer = %peer_name, "already serving that computer; declining a second");
        conn.close(1u8.into(), b"busy");
        return Ok(());
    };
    // Noted on the ledger however it ends (piece 7): the wall clock drops this future mid-way,
    // and a serve cut that way is exactly the one the page most needs to hear about.
    let personal = agented && peer_proven;
    let mut noted = NoteOnDrop::new(&state, &root_hex, &peer_name, personal);
    // The dialer proved membership: remember it as a peer, leaf-bound (healing on any
    // contact - a sibling that found US, by whatever path, is one we can find again).
    // Hosted personas only - same conflation guard as the initiator side: a follower node
    // must not enroll the personas it mirrors into its device-mesh worklist.
    if peer_proven && agented {
        if let (Some(p), Ok(ep)) = (&peer_proof, iroh::PublicKey::from_bytes(&peer_id)) {
            if let Err(e) = add_peer_with_leaf(
                &state.node_db,
                &root_hex,
                &ep.to_string(),
                Some(&hex::encode(p.leaf)),
            )
            .await
            {
                tracing::debug!(error = ?e, "recording a proven dialer failed");
            }
        }
    }

    // Somewhere else to ask (plans/CROWD.md, ruling 2): for a persona this node AGENTS, the
    // nodes that said they hold it lately - never the asker, and never for a proven member,
    // which is this persona's own and needs no crowd. A mirror refers nobody: the author's
    // word on who holds is the only one a requester keeps.
    let referrals = if agented && !peer_proven {
        crate::net::demand::holders_of(
            &state.node_db,
            &root_hex,
            &hex::encode(peer_id),
            ringtome_proto::sync::MAX_HOLDERS as i64,
        )
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Our Hello carries our own proof (so the requester will send *us* private entries) and our
    // frontiers - private ones included only for a proven member.
    write_frame(
        &mut send,
        &SyncMessage::Hello {
            root,
            // Scoped to the requester's ask: a scoped exchange discloses no frontier
            // metadata beyond the services it named.
            frontiers: scoped_frontiers(
                local_frontiers(&db, peer_proven).await?,
                &scope,
                &instances,
                peer_proven,
            ),
            proof: our_member_proof(&state, root, &our_id, &peer_id).await,
            wanted: scope.clone(),
            ceiling: 0,
            below: 0,
            instances: instances.clone(),
            key_proofs: Vec::new(),
            version: state.config.app_version.clone(),
            crowd: Crowd { holds: false, holders: referrals },
            name: crate::machines::node_name(&state.config.node_name),
            about: crate::machines::about_us(&state).await,
        },
    )
    .await?;
    if personal && scope.is_empty() {
        if let Ok(ours) = local_frontiers(&db, true).await {
            let (theirs_ahead, ours_ahead) = crate::syncstatus::gap(&peer_frontiers, &ours);
            noted.note.theirs_ahead = Some(theirs_ahead);
            noted.note.ours_ahead = Some(ours_ahead);
        }
        state.sync_ledger.claimed(&root_hex, &peer_name, claimed_chains(&peer_frontiers));
    }
    let mut send_budget = state.admission.budget();
    let (sent, _cut_send) = send_missing(
        &db,
        &peer_frontiers,
        &mut send,
        peer_proven,
        &scope,
        &instances,
        ask,
        &mut send_budget,
    )
    .await?;
    noted.note.sent = sent;
    // The stale-serve instrument (2026-08-24, REFACTOR's storage dig): when this node sends
    // NOTHING for a persona, record what its own read of the entries table held - the next
    // occurrence of "a host served sent=0 for minutes after a 200-OK write" then shows
    // directly whether the serve's connection saw the write (a diff/claim question) or did
    // not (a read-freshness question). One line, only on the empty-send path.
    if sent == 0 && scope.is_empty() {
        let our_heads: Vec<String> = local_frontiers(&db, peer_proven)
            .await
            .unwrap_or_default()
            .iter()
            .map(|f| format!("{}:{}", f.service, f.head))
            .collect();
        let claimed_heads: Vec<String> =
            peer_frontiers.iter().map(|f| format!("{}:{}", f.service, f.head)).collect();
        tracing::debug!(root = %root_hex, claimed = %claimed_heads.join(","),
            ours = %our_heads.join(","), "served nothing - our heads at serve time");
    }
    write_frame(&mut send, &SyncMessage::Done).await?;

    // Then ingest the requester's half of the exchange, in bounded batches - this side takes
    // connections from anyone who speaks the ALPN, so this is the buffer a stranger drives.
    let ceiling = if agented { None } else { Some(state.config.identity_chain_ceiling) };
    let mut read_budget = state.admission.budget();
    let rooms_filter = if room_only {
        // A room-only persona's read is small, and nothing once it is large here.
        let limits = state.admission.limits();
        read_budget = if state.user_dbs.disk_bytes(&root_hex) > ROOM_ONLY_MAX_BYTES {
            crate::net::admission::Budget::new(0, 0)
        } else {
            crate::net::admission::Budget::new(
                ROOM_ONLY_ENTRIES.min(limits.budget_entries),
                ROOM_ONLY_BYTES.min(limits.budget_bytes),
            )
        };
        Some(rooms_named_here.as_slice())
    } else {
        None
    };
    let outcome = ingest_stream(
        &db,
        root,
        &mut recv,
        peer_proven,
        ceiling,
        allowed,
        rooms_filter,
        &mut read_budget,
    )
    .await?;
    // A newcomer whose push put not one line in a room named here was never a participant:
    // its database goes now, not after the eviction sweep's hour.
    if newcomer && !spoke_in(&db, &rooms_named_here).await {
        tracing::info!(root = %root_hex, "room lane: a newcomer said nothing in the room; forgotten");
        if let Err(e) = crate::eviction::evict_one(&state, &root_hex).await {
            tracing::warn!(root = %root_hex, "could not forget a silent newcomer: {e:#}");
        }
        return Ok(());
    }
    if outcome.over_ceiling {
        conn.close(3u8.into(), b"identity chain over the ceiling");
        bail!("{root_hex}: identity chain over the ceiling - refused");
    }
    if outcome.cut {
        // A push we could not take whole: we are behind this persona, and the wake pass
        // continues from the frontier (PROJECT_PLAN's Peeks, ruling 2).
        state.behind.mark(&root_hex);
    }
    let (received, rejected, duplicates) = (outcome.received, outcome.rejected, outcome.duplicates);
    noted.note.received = received;
    noted.note.rejected = rejected;
    noted.note.duplicates = duplicates;
    noted.note.error = None;
    tracing::info!(
        root = %root_hex,
        remote = %conn.remote_id(),
        peer_proven,
        sent, received, duplicates, rejected,
        "served sync exchange"
    );
    // A push just landed something. The frontier map's edge is what fan-out hangs off, and the
    // 30s sweep would find this eventually - but "eventually" is the wrong latency for the one
    // moment we KNOW something arrived, so ask directly.
    if received > 0 {
        // The fold lane owns everything derived from this arrival (fold.rs; see the
        // requester side's twin comment). The serve path stops running folds inline
        // entirely - the hung-exchange family's other half.
        if outcome.ledger_moved {
            crate::fold::nudge_ledger(&state, &root_hex);
        } else {
            crate::fold::nudge(&state, &root_hex);
        }
        // A delivered push IS freshness for a mirrored persona - stamp it so the
        // follow-refresh sweep stays quiet while the push machinery is working.
        if !crate::identity::is_agented(&state.node_db, &root_hex).await.unwrap_or(true) {
            if let Err(e) =
                crate::idface::touch_foreign_fetch(&state.node_db, &root_hex, peer_proven).await
            {
                tracing::debug!(error = ?e, "freshness touch failed");
            }
        }
    }
    conn.close(0u8.into(), b"done");

    // The responder's half of the body lane: the peer that dialed us is online RIGHT NOW -
    // dial back by endpoint id and fetch any referenced blobs we lack, instead of sitting
    // bodiless until our own next initiated sync (eager push makes the WRITER the initiator,
    // so "catch up next time" meant an editor on this node could stare at a null body for a
    // whole anti-entropy interval). Spawned: never blocks or fails the exchange.
    //
    // UNGATED on `received` (2026-08-06): this used to run only when entries landed, which
    // left a follower that lost the multi-hop body race (header pushed onward before its body
    // arrived at the pusher) bodiless until the author's NEXT post - the only exchanges such
    // a node ever sees are inbound pushes. Now every inbound exchange is a chance to finish;
    // the walk exits at one query when nothing is missing. Bodies arriving here may be the
    // bytes a node further downstream is waiting on, and the walk tells it (`bodies_landed`).
    {
        let state = state.clone();
        let remote = conn.remote_id();
        tokio::spawn(async move {
            let addr = EndpointAddr::new(remote);
            let fetched =
                crate::record::documents::fetch_missing_bodies(&state, &root_hex, addr).await;
            if fetched > 0 {
                tracing::info!(root = %root_hex, fetched, "backfilled bodies after serving sync");
                crate::fold::nudge(&state, &root_hex);
            }
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Peer bookkeeping (node.db)

/// Remember a peer for an identity. Endpoint ids only - addresses are the discovery layer's
/// problem, resolved at dial time (hints are keys, never addresses).
pub async fn add_peer(node_db: &Db, root_hex: &str, endpoint_id: &str) -> Result<()> {
    add_peer_with_leaf(node_db, root_hex, endpoint_id, None).await
}

/// Remember a peer AND which identity leaf answers at it, when known - the leaf is what lets
/// revocation reach routing (the derive sweep deletes rows whose leaf the crown no longer
/// credits). Ceremony call sites know the joiner's leaf from the codes; the responder learns a
/// dialer's leaf from its member proof; the derive sweep learns it from the serving record.
/// Upsert semantics: a later, better-informed sighting fills in a leaf the first sighting
/// lacked, and never un-learns one.
pub async fn add_peer_with_leaf(
    node_db: &Db,
    root_hex: &str,
    endpoint_id: &str,
    leaf_hex: Option<&str>,
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO identity_peers (root_pubkey, endpoint_id, leaf_pubkey, added_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (root_pubkey, endpoint_id) DO UPDATE SET
                 leaf_pubkey = COALESCE(excluded.leaf_pubkey, identity_peers.leaf_pubkey)",
            (root_hex, endpoint_id, leaf_hex, now_ms()),
        )
        .await
        .context("recording peer")?;
    Ok(())
}

/// Derive one hosted identity's peer set from the truth: Active leaves out of the crown, each
/// resolved through its signed serving record ("the chain frontier is the peer list" -
/// PROJECT_PLAN, finally honored by the implementation; the ceremony rows the table
/// accumulated are the seed, not the ceiling). Three moves:
///
///   * every Active leaf with a fresh serving record naming OUR root upserts a row
///     (leaf-bound, `last_resolved_ms` stamped - freshness feeds hint minting);
///   * rows bound to a leaf the crown no longer credits are DELETED - the revocation finally
///     reaching routing (before this, a repudiated device's row lived forever and the eager
///     loop kept dialing the attacker's machine);
///   * leaf-less rows (ceremony-era, proof never seen) are left alone - they are the fallback
///     for siblings whose publish is failing, and the proof-upsert backfills them over time.
///
/// Infallible-logging: the sweep and the adoption edge both call this, and neither may fail
/// on a dark directory or an unreadable tree.
pub async fn derive_peers_for(state: &crate::AppState, root_hex: &str) {
    let result: Result<()> = async {
        let db = state.user_dbs.held(root_hex).await?;
        let tree = crate::record::imaol::load_key_tree(&db, root_hex).await?;
        let our_endpoint = state.endpoint.id().to_string();
        let mut active: Vec<String> = Vec::new();
        for (leaf, status) in tree.members() {
            if status != KeyStatus::Active {
                continue;
            }
            let leaf_hex = hex::encode(leaf);
            active.push(leaf_hex.clone());
            let record = match state.directory.resolve_serving(leaf).await {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(e) => {
                    tracing::debug!(leaf = %leaf_hex, "serving resolution failed: {e:#}");
                    continue;
                }
            };
            let rec = record.record();
            if hex::encode(rec.root) != root_hex {
                continue; // a leaf serving some other root is not this persona's peer
            }
            let endpoint_hex = iroh::PublicKey::from_bytes(&rec.endpoint_id).map(|k| k.to_string());
            let Ok(endpoint_id) = endpoint_hex else {
                continue;
            };
            if endpoint_id == our_endpoint {
                continue; // we are not our own peer
            }
            state
                .node_db
                .execute(
                    "INSERT INTO identity_peers
                       (root_pubkey, endpoint_id, leaf_pubkey, last_resolved_ms, added_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?4)
                     ON CONFLICT (root_pubkey, endpoint_id) DO UPDATE SET
                         leaf_pubkey = excluded.leaf_pubkey,
                         last_resolved_ms = excluded.last_resolved_ms",
                    (root_hex, endpoint_id.as_str(), leaf_hex.as_str(), now_ms()),
                )
                .await
                .context("recording a derived peer")?;
        }
        // Revocation reaches routing: leaf-bound rows the crown no longer credits die here.
        let quoted: Vec<String> = active
            .iter()
            .filter(|l| l.len() == 64 && l.chars().all(|c| c.is_ascii_hexdigit()))
            .map(|l| format!("'{l}'"))
            .collect();
        state
            .node_db
            .execute(
                &format!(
                    "DELETE FROM identity_peers WHERE root_pubkey = ?1
                     AND leaf_pubkey IS NOT NULL AND leaf_pubkey NOT IN ({})",
                    if quoted.is_empty() { "''".into() } else { quoted.join(",") }
                ),
                (root_hex,),
            )
            .await
            .context("dropping peers whose leaf the crown no longer credits")?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::debug!(root = %root_hex, "peer derivation skipped: {e:#}");
    }
}

/// The derive sweep: every hosted identity's peer set, re-derived from tree x directory.
/// Recovery-paced - the event edges (adoption, member-proven dials, the eager loop's
/// zero-reached retry) keep the set fresh in the common case; this pass is what heals a dead
/// introducer's partition, enforces revocation-to-routing on a beat, and forgets the dead.
pub async fn derive_peers(state: crate::AppState) -> Result<()> {
    for root in crate::identity::hosted_roots(&state.node_db).await? {
        derive_peers_for(&state, &root).await;
    }
    match prune_forgotten_peers(&state.node_db, now_ms()).await {
        Ok(n) if n > 0 => tracing::info!(rows = n, "forgot peers dark on both clocks"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = ?e, "peer pruning failed"),
    }
    match crate::net::demand::prune_quiet_askers(&state.node_db, now_ms()).await {
        Ok(n) if n > 0 => tracing::info!(rows = n, "pruned quiet demand rows"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = ?e, "demand pruning failed"),
    }
    match crate::crowd::prune_holders(&state.node_db, now_ms()).await {
        Ok(n) if n > 0 => tracing::info!(rows = n, "pruned old crowd referrals"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = ?e, "referral pruning failed"),
    }
    Ok(())
}

/// A week of silence on BOTH clocks and a row is forgotten. Safe only because rows became
/// cache entries over a derivable truth (2026-08-07): the leaf set lives in the tree, the
/// endpoint in the serving record, revocation memory in the chains - a forgotten node that
/// returns re-enters within a beat, and the only thing lost was a dial target that wasn't
/// answering anyway. Before derivation existed, hoarding was rational (a lost row took a
/// re-ceremony to restore) - which is how dial lists accumulated dead hardware forever.
///
/// Two-sided on purpose: `last_synced_ms` stale alone would evict NAT-bound devices that
/// can't take our inbound dial but are alive and publishing - their fresh serving record
/// (`last_resolved_ms`, the derive sweep's stamp) is the tell that keeps them. Dead hardware
/// fails both clocks. The `added_at_ms` grace spares newborns their first quiet week, and
/// the pass is GLOBAL - proven-dialer rows for personas this node merely mirrors age out by
/// the same rule, though no derive refreshes them.
const PEER_FORGET_MS: i64 = 7 * 24 * 3600 * 1000;

pub(crate) async fn prune_forgotten_peers(node_db: &Db, now: i64) -> Result<u64> {
    let cutoff = now - PEER_FORGET_MS;
    let n = node_db
        .execute(
            "DELETE FROM identity_peers
             WHERE (last_synced_ms IS NULL OR last_synced_ms < ?1)
               AND (last_resolved_ms IS NULL OR last_resolved_ms < ?1)
               AND added_at_ms < ?1",
            (cutoff,),
        )
        .await
        .context("forgetting long-dark peers")?;
    Ok(n)
}

/// Does this endpoint serve ANY of these identities, by the peer ledger (signed serving
/// records and member proofs feed it)? The key-release check's question (PROJECT_PLAN's Post visibility
/// slice 2b): "is the dialing node one that a trusted person's own chain names".
pub async fn endpoint_serves_any(
    node_db: &Db,
    roots: &[String],
    endpoint_id: &str,
) -> Result<bool> {
    if roots.is_empty() {
        return Ok(false);
    }
    let list: Vec<String> = roots
        .iter()
        .filter(|r| r.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|r| format!("'{r}'"))
        .collect();
    if list.is_empty() {
        return Ok(false);
    }
    let row: Option<(i64,)> = node_db
        .fetch_optional(
            &format!(
                "SELECT 1 FROM identity_peers WHERE endpoint_id = ?1 AND root_pubkey IN ({})",
                list.join(",")
            ),
            (endpoint_id,),
        )
        .await
        .context("checking an endpoint against the peer ledger")?;
    Ok(row.is_some())
}

/// The personas one endpoint serves, per the peer ledger - the inverse of `peers_for`,
/// for a gate that has the dialer in hand and asks who it speaks for (the room lane's
/// sealed-room door, CHAT.md ruling 4).
pub async fn roots_served_by(node_db: &Db, endpoint_id: &str) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all("SELECT root_pubkey FROM identity_peers WHERE endpoint_id = ?1", (endpoint_id,))
        .await
        .context("listing the personas an endpoint serves")?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
}

/// An endpoint id as the ledger spells it, from the hex form a connection hands over.
pub fn endpoint_to_id(peer_hex: &str) -> String {
    hex::decode(peer_hex)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .and_then(|b| iroh::PublicKey::from_bytes(&b).ok())
        .map(|k| k.to_string())
        .unwrap_or_default()
}

/// Every endpoint serving a persona this node holds, touched since `since_ms` - synced with,
/// resolved by the derive sweep (which keeps followed authors' rows fresh), or newly learned -
/// "the nodes it has communicated with recently", the census's gossip partners (census.rs,
/// 2026-09-29). Freshest first.
pub async fn recently_synced_endpoints(node_db: &Db, since_ms: i64) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT endpoint_id FROM identity_peers
             GROUP BY endpoint_id
             HAVING MAX(MAX(COALESCE(last_synced_ms, 0), COALESCE(last_resolved_ms, 0), added_at_ms)) >= ?1
             ORDER BY MAX(MAX(COALESCE(last_synced_ms, 0), COALESCE(last_resolved_ms, 0), added_at_ms)) DESC",
            (since_ms,),
        )
        .await
        .context("listing recently touched endpoints")?;
    Ok(rows.into_iter().map(|(e,)| e).collect())
}

/// Whether this endpoint is one of this persona's own computers, proven so: a peer row bound to a
/// leaf - by a member proof, a signed serving record or the adoption ceremony - which the derive
/// sweep deletes once the crown stops crediting the leaf. What a dial may reveal private
/// frontiers to (`sync_with_peer`). A persona this node only mirrors has no siblings here.
pub async fn proven_sibling(node_db: &Db, root_hex: &str, endpoint_id: &str) -> bool {
    if !crate::identity::is_agented(node_db, root_hex).await.unwrap_or(false) {
        return false;
    }
    node_db
        .fetch_optional::<(i64,)>(
            "SELECT 1 FROM identity_peers
             WHERE root_pubkey = ?1 AND endpoint_id = ?2 AND leaf_pubkey IS NOT NULL",
            (root_hex, endpoint_id),
        )
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Known peer endpoint ids for an identity.
pub async fn peers_for(node_db: &Db, root_hex: &str) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all("SELECT endpoint_id FROM identity_peers WHERE root_pubkey = ?1", (root_hex,))
        .await
        .context("listing peers")?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// One persona's computers as the peer table knows them: `(endpoint, leaf, last synced)` - the leaf
/// is how a page names it (its device name rides the persona's key tree), when known.
pub async fn peer_leaves(
    node_db: &Db,
    root_hex: &str,
) -> Result<Vec<(String, Option<String>, Option<i64>)>> {
    node_db
        .fetch_all(
            "SELECT endpoint_id, leaf_pubkey, last_synced_ms FROM identity_peers WHERE root_pubkey = ?1",
            (root_hex,),
        )
        .await
        .context("listing a persona's computers")
}

/// The same peers ordered by how recently a sync actually reached them - the "biased toward
/// nodes online at production time" signal minted addresses want for their `?via=` hints
/// (Addressing). Never-synced peers sort last (recorded at adoption but unproven); ties by
/// most recently added.
pub async fn liveliest_peers(node_db: &Db, root_hex: &str, cap: u32) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT endpoint_id FROM identity_peers WHERE root_pubkey = ?1
             ORDER BY last_synced_ms IS NULL, last_synced_ms DESC, added_at_ms DESC
             LIMIT ?2",
            (root_hex, cap),
        )
        .await
        .context("listing liveliest peers")?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// The persona's liveliest LEAVES - the preferred via-hint form ("hints become leaves",
/// 2026-08-07): identity-layer keys that resolve through signed serving records with a root
/// binding, where an endpoint id is a transport key with no identity semantics until dial.
/// Ranked by serving-record freshness (`last_resolved_ms` is the derive sweep's stamp), so a
/// minted address leads with the devices most recently seen alive.
pub async fn liveliest_leaves(node_db: &Db, root_hex: &str, cap: u32) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT leaf_pubkey FROM identity_peers
             WHERE root_pubkey = ?1 AND leaf_pubkey IS NOT NULL
             ORDER BY last_resolved_ms IS NULL, last_resolved_ms DESC,
                      last_synced_ms IS NULL, last_synced_ms DESC
             LIMIT ?2",
            (root_hex, cap),
        )
        .await
        .context("listing liveliest leaves")?;
    Ok(rows.into_iter().map(|(l,)| l).collect())
}

/// The COHORT: every sibling endpoint of every persona this node hosts, liveliest first,
/// self excluded - the last rung of every candidate walk (the follow-refresh ladder, the
/// fragment walk, blob healing, the reap; one consistent order, decided 2026-08-15).
///
/// The insight this list carries is that a persona's own devices hold each other's followed
/// world: a node that slept through an author's posts can catch up from its 24x7 sibling,
/// because the sync door already answers for any persona somebody at the answering node
/// follows (`serve`'s `wanted` gate). Nothing here creates a relationship - these rows exist
/// because a ceremony or a member-proven dial already bound the machines to one persona -
/// and asking a housemate discloses nothing a stranger could see.
///
/// LAST rung on purpose: the persona's own machinery (author, origin, sharers, serving
/// records) carries fresher authority and spreads load across the network; the cohort is
/// the household fallback for when the world outside has gone dark.
pub async fn cohort_endpoints(state: &crate::AppState) -> Result<Vec<String>> {
    let ours = state.endpoint.id().to_string();
    // Through the owner's door: `identities` belongs to identity.rs, so the hosted set comes
    // from its reader and lands here as a quoted IN-list (the belt-and-braces idiom: a root
    // that is not 64 hex chars cannot name a row, so the list can carry nothing but roots).
    let hosted = crate::identity::hosted_roots(&state.node_db).await.map_err(|e| anyhow!("{e}"))?;
    let quoted: Vec<String> = hosted
        .iter()
        .filter(|r| r.len() == 64 && r.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|r| format!("'{r}'"))
        .collect();
    if quoted.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String,)> = state
        .node_db
        .fetch_all(
            &format!(
                "SELECT endpoint_id FROM identity_peers
                 WHERE root_pubkey IN ({})
                 GROUP BY endpoint_id
                 ORDER BY MAX(COALESCE(last_synced_ms, 0)) DESC, MAX(added_at_ms) DESC",
                quoted.join(",")
            ),
            (),
        )
        .await
        .context("listing the cohort")?;
    Ok(rows.into_iter().map(|(id,)| id).filter(|id| *id != ours).collect())
}

/// Distinct roots that have at least one known peer - the background sync worklist.
pub async fn roots_with_peers(node_db: &Db) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all("SELECT DISTINCT root_pubkey FROM identity_peers", ())
        .await
        .context("listing roots with peers")?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
}

/// Outcome of one peer's exchange within a multi-peer sync, shaped for logs and the sync route's
/// JSON response.
#[derive(Debug, serde::Serialize)]
pub struct PeerSyncResult {
    pub peer: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<ExchangeStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Ceiling on how long one peer may hold a multi-peer pass hostage. Found 2026-08-21 by red
/// cascade feeds: this walk is sequential and had no bound, so ONE asker whose handshake
/// hung (a half-dead connection - QUIC's own idle reaper takes minutes) wedged every push
/// for that root behind it, pass after pass, while the healthy askers a line below never
/// got dialed. Thirty seconds is generous for a live peer on any network the eager path
/// cares about; a genuinely slow one still converges by anti-entropy.
const PEER_PASS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// A peek's scope (PROJECT_PLAN's Peeks, ruling 4): the chains a persona nobody here follows is held at -
/// identity (authority), profile, the published follow and trust edges (small, and what
/// "trust reveals" reads: a peeking node must learn it was trusted), the annotations lane
/// (small, and wrong as a suffix), and the moderation list (small, whole, and what a reader
/// who trusts this persona to moderate takes - plans/MODERATION.md). The posts never come off
/// the posts chain; they come through the fragment door.
pub const PEEK_SCOPE: &[u32] = &[
    service::IDENTITY_PUBLIC,
    service::PROFILE_PUBLIC,
    service::FOLLOWS_PUBLIC,
    service::ANNOTATIONS_PUBLIC,
    service::MODERATION_PUBLIC,
];

/// How many budgeted exchanges one wake may chain while still behind (PROJECT_PLAN's Peeks, ruling 2).
/// The rest is the mark's job.
pub(crate) const CONTINUATIONS_PER_WAKE: usize = 8;

/// Full exchange with the given peers of one identity: dial, sync, mark synced. Per-peer
/// failures land in the results, never in `Err` - an unreachable peer is a normal day on a p2p
/// network. Callers choose the peer set (the sync route and eager push: all known peers;
/// anti-entropy: a random sample).
pub async fn sync_peers(
    state: &AppState,
    root_hex: &str,
    peers: &[String],
) -> Result<Vec<PeerSyncResult>> {
    // A few peers at once (net::race::each, 2026-10-31): each waited out its PEER_PASS_TIMEOUT in
    // turn, so one dark peer held up every one after it. The results in the peers' order.
    let indexed: Vec<(usize, String)> = peers.iter().cloned().enumerate().collect();
    let root = root_hex.to_string();
    let mut answered =
        crate::net::race::each(indexed, crate::net::race::AT_ONCE, |(_, peer_id)| {
            let (state, root, peer_id) = (state.clone(), root.clone(), peer_id.clone());
            async move { sync_one_peer(&state, &root, &peer_id).await }
        })
        .await;
    answered.sort_by_key(|((i, _), _)| *i);
    answered.into_iter().map(|(_, r)| r).collect()
}

/// One peer of `sync_peers`, within PEER_PASS_TIMEOUT.
async fn sync_one_peer(state: &AppState, root_hex: &str, peer_id: &str) -> Result<PeerSyncResult> {
    // Resolve at dial time: id -> addresses via the directory (or iroh's own discovery).
    // The exchange rides its own task so the deadline DETACHES rather than cancels it -
    // an abort mid-exchange leaves zombie connection state for the next dial to trip
    // over, which is how the unbounded version's hangs were minted in the first place.
    let task_state = state.clone();
    let task_root = root_hex.to_string();
    let task_peer = peer_id.to_string();
    let mut attempt = tokio::spawn(async move {
        let addr = dial_addr(&task_state, &task_peer).await?;
        // Continue while behind (PROJECT_PLAN's Peeks, ruling 2), a bounded number of passes per
        // wake: each pass is one budgeted connection, and the mark carries the rest
        // to the next beat.
        let mut passes = 0;
        loop {
            let stats = sync_with_peer(&task_state, &task_root, addr.clone()).await?;
            passes += 1;
            if !stats.behind || passes >= CONTINUATIONS_PER_WAKE {
                break Ok::<_, anyhow::Error>(stats);
            }
        }
    });
    let failed = |error: String| PeerSyncResult {
        peer: peer_id.to_string(),
        ok: false,
        stats: None,
        error: Some(error),
    };
    Ok(match tokio::time::timeout(PEER_PASS_TIMEOUT, &mut attempt).await {
        Ok(Ok(Ok(stats))) => {
            mark_synced(&state.node_db, root_hex, peer_id).await?;
            PeerSyncResult { peer: peer_id.to_string(), ok: true, stats: Some(stats), error: None }
        }
        Ok(Ok(Err(e))) => failed(format!("{e:#}")),
        Ok(Err(join_error)) => failed(format!("exchange task died: {join_error}")),
        Err(_) => failed(format!(
            "no answer within {}s - detached, moving to the next peer",
            PEER_PASS_TIMEOUT.as_secs()
        )),
    })
}

/// Build a dialable address for a peer: the endpoint id, plus whatever addresses the directory
/// knows. In mainline mode the address set is usually empty and iroh's own discovery fills it
/// in; in local mode the stub's endpoint record supplies it; in Off mode a bare id only works if
/// iroh has the peer cached from a previous connection.
pub async fn dial_addr(state: &AppState, endpoint_id: &str) -> Result<EndpointAddr> {
    let id: iroh::PublicKey = endpoint_id.parse().map_err(|_| anyhow!("bad endpoint id"))?;
    let mut ea = EndpointAddr::new(id);
    if let Some(addrs) = state.directory.resolve_endpoint(endpoint_id).await? {
        for a in &addrs {
            let sock: std::net::SocketAddr = a.parse().context("bad socket address")?;
            ea = ea.with_ip_addr(sock);
        }
    }
    Ok(ea)
}

/// Build a connectable address from an endpoint id and socket-address strings.
pub fn endpoint_addr(endpoint_id: &str, addrs: &[String]) -> Result<EndpointAddr> {
    let id: iroh::PublicKey = endpoint_id.parse().map_err(|_| anyhow!("bad endpoint id"))?;
    let mut ea = EndpointAddr::new(id);
    for a in addrs {
        let sock: std::net::SocketAddr = a.parse().context("bad socket address")?;
        ea = ea.with_ip_addr(sock);
    }
    Ok(ea)
}

/// Has this persona a line on any of `rooms`' chains here?
async fn spoke_in(db: &Db, rooms: &[[u8; 16]]) -> bool {
    for room in rooms {
        let row: Option<(i64,)> = db
            .fetch_optional(
                "SELECT 1 FROM entries WHERE service = ?1 AND instance = ?2 LIMIT 1",
                (i64::from(service::CHAT), crate::db::instance_blob(Some(*room))),
            )
            .await
            .unwrap_or(None);
        if row.is_some() {
            return true;
        }
    }
    false
}

pub async fn mark_synced(node_db: &Db, root_hex: &str, endpoint_id: &str) -> Result<()> {
    node_db
        .execute(
            "UPDATE identity_peers SET last_synced_ms = ?1 WHERE root_pubkey = ?2 AND endpoint_id = ?3",
            (now_ms(), root_hex, endpoint_id),
        )
        .await
        .context("marking peer synced")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The gate under attack. The scenario throughout: root authorizes leaf K; K writes an
    //! honest chain; K is compromised and root repudiates it, anchoring K's real heads. The
    //! attacker still *holds* K, so it can sign an alternative under-ceiling history with
    //! perfectly valid signatures - the seal's hash, not its seq, is the only thing that
    //! separates the two. These tests drive `ingest_batch` directly (the sync framing above it
    //! adds nothing to the trust decisions).

    use super::*;
    use ringtome_proto::{
        Anchor, Authorize, ChainId, Disposition, Entry, Payload, Revoke, SigningKey, ENTRY_VERSION,
    };

    async fn test_db() -> Db {
        crate::db::test_user_db().await
    }

    /// One (key, service) chain under construction - dense seqs, real hash links.
    struct Chain {
        sk: SigningKey,
        svc: u32,
        seq: u64,
        prev: [u8; 32],
    }

    impl Chain {
        fn new(seed: u8, svc: u32) -> Self {
            Self { sk: SigningKey::from_bytes(&[seed; 32]), svc, seq: 0, prev: ZERO_HASH }
        }

        /// A second pen at the same position: clone the chain state so the SAME key can sign
        /// two different continuations of one prefix - the equivocator's move.
        fn fork(&self) -> Chain {
            Chain { sk: self.sk.clone(), svc: self.svc, seq: self.seq, prev: self.prev }
        }

        fn pk(&self) -> [u8; 32] {
            self.sk.verifying_key().to_bytes()
        }

        fn append(&mut self, type_id: u32, payload: Vec<u8>) -> SignedEntry {
            let entry = Entry {
                v: ENTRY_VERSION,
                entry_type: type_id,
                chain: ChainId { author: self.pk(), service: self.svc, instance: None },
                seq: self.seq,
                prev_hash: self.prev,
                timestamp_ms: 1_700_000_000_000 + self.seq as i64,
                payload: Payload::Inline(payload),
            };
            let signed = SignedEntry::create(&entry, &self.sk).unwrap();
            self.seq += 1;
            self.prev = *signed.hash();
            signed
        }
    }

    struct Scenario {
        root: [u8; 32],
        k: [u8; 32],
        /// Root's identity chain, entry 0: authorize K.
        authorize: SignedEntry,
        /// Root's identity chain, entry 1: repudiate K, anchoring the honest posts head.
        revoke: SignedEntry,
        /// K's honest posts chain, seqs 0..=2 - the anchored history.
        honest: Vec<SignedEntry>,
        /// The attacker's alternative posts chain, same key, same seqs, valid signatures.
        forged: Vec<SignedEntry>,
    }

    fn scenario() -> Scenario {
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_posts = Chain::new(2, service::POSTS);
        let k = k_posts.pk();

        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let honest: Vec<SignedEntry> =
            (0..3u8).map(|n| k_posts.append(entry_type::POST, vec![0xa0, n])).collect();
        let mut forged_posts = Chain::new(2, service::POSTS);
        let forged: Vec<SignedEntry> =
            (0..3u8).map(|n| forged_posts.append(entry_type::POST, vec![0xbb, n])).collect();
        let revoke = root_chain.append(
            entry_type::REVOKE,
            Revoke {
                target: k,
                disposition: Disposition::Repudiation,
                anchors: vec![Anchor {
                    service: service::POSTS,
                    instance: None,
                    seq: 2,
                    head_hash: *honest[2].hash(),
                }],
            }
            .encode()
            .unwrap(),
        );

        Scenario { root: root_chain.pk(), k, authorize, revoke, honest, forged }
    }

    async fn ingest(db: &Db, root: [u8; 32], entries: &[SignedEntry]) -> (u64, u64) {
        let raw = entries.iter().map(|e| e.bytes().to_vec()).collect();
        let outcome = ingest_batch(db, root, raw, false, None, None).await.unwrap();
        (outcome.received, outcome.rejected)
    }

    /// PROJECT_PLAN's Peeks, ruling 8: on a FOREIGN gate the posts chain may be held as a suffix - adopted
    /// from nothing at a seq above zero - and extended beneath its floor only by a backfill
    /// whose top entry hash-matches the floor's own `prev_hash`. A hosted gate (no identity
    /// ceiling) admits no such thing.
    #[tokio::test]
    async fn a_foreign_posts_suffix_is_adopted_and_a_backfill_must_match_the_floor() {
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_posts = Chain::new(2, service::POSTS);
        let k = k_posts.pk();
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let posts: Vec<SignedEntry> =
            (0..6u8).map(|n| k_posts.append(entry_type::POST, vec![0xa0, n])).collect();
        let raw = |entries: &[SignedEntry]| -> Vec<Vec<u8>> {
            entries.iter().map(|e| e.bytes().to_vec()).collect()
        };
        let root = root_chain.pk();
        let foreign = Some(10_000usize);

        // A suffix from nothing: seqs 3..=5 land on a foreign gate, floor 3.
        let db = test_db().await;
        ingest_batch(&db, root, raw(std::slice::from_ref(&authorize)), false, foreign, None)
            .await
            .unwrap();
        let got = ingest_batch(&db, root, raw(&posts[3..]), false, foreign, None).await.unwrap();
        assert_eq!((got.received, got.rejected), (3, 0), "the suffix is adopted");
        assert_eq!(stored_hashes(&db, &k, service::POSTS).await, hashes(&posts[3..]));

        // A forged backfill: the same key, the same seqs 1..=2, different words - its top
        // hash is not what post 3's prev_hash committed to. Refused whole.
        let mut forged = Chain::new(2, service::POSTS);
        let fake: Vec<SignedEntry> =
            (0..3u8).map(|n| forged.append(entry_type::POST, vec![0xbb, n])).collect();
        let bad = ingest_batch(&db, root, raw(&fake[1..]), false, foreign, None).await.unwrap();
        assert_eq!(
            (bad.received, bad.rejected),
            (0, 2),
            "a backfill that does not match the commitment is refused"
        );
        assert_eq!(
            stored_hashes(&db, &k, service::POSTS).await,
            hashes(&posts[3..]),
            "nothing of it stored"
        );

        // The honest backfill: seqs 1..=2 join post 3 by hash. Admitted; the floor lowers.
        let good = ingest_batch(&db, root, raw(&posts[1..3]), false, foreign, None).await.unwrap();
        assert_eq!((good.received, good.rejected), (2, 0));
        assert_eq!(
            stored_hashes(&db, &k, service::POSTS).await,
            hashes(&posts[1..]),
            "the chain now runs from 1"
        );

        // A hosted gate (no ceiling) admits no suffix at all: from nothing, seq 3 is a gap.
        let hosted = test_db().await;
        ingest_batch(&hosted, root, raw(std::slice::from_ref(&authorize)), false, None, None)
            .await
            .unwrap();
        let refused =
            ingest_batch(&hosted, root, raw(&posts[3..]), false, None, None).await.unwrap();
        assert_eq!(refused.received, 0, "a hosted persona's chains are never shallow");
    }

    /// PROJECT_PLAN's Peeks, ruling 3: an identity chain that would exceed the ceiling is refused whole,
    /// at the gate, and nothing past the ceiling is stored - while a hosted persona (no
    /// ceiling) admits the same entries.
    #[tokio::test]
    async fn an_identity_chain_over_the_ceiling_is_refused_at_the_gate() {
        let s = scenario();
        let raw = |entries: &[SignedEntry]| -> Vec<Vec<u8>> {
            entries.iter().map(|e| e.bytes().to_vec()).collect()
        };
        // Ceiling 1: the first identity entry fits, the second would make two.
        let db = test_db().await;
        let first = ingest_batch(
            &db,
            s.root,
            raw(std::slice::from_ref(&s.authorize)),
            false,
            Some(1),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            (first.received, first.over_ceiling),
            (1, false),
            "one entry sits under a ceiling of one"
        );
        let second =
            ingest_batch(&db, s.root, raw(std::slice::from_ref(&s.revoke)), false, Some(1), None)
                .await
                .unwrap();
        assert!(second.over_ceiling, "the second would exceed the ceiling");
        assert_eq!(second.received, 0, "and nothing of it is admitted");
        assert_eq!(
            stored_hashes(&db, &s.root, service::IDENTITY_PUBLIC).await,
            vec![*s.authorize.hash()],
            "the chain stands at the ceiling, not past it"
        );
        // A batch carrying content beside the over-ceiling identity entries is refused whole.
        let db2 = test_db().await;
        let mixed = ingest_batch(
            &db2,
            s.root,
            raw(&[s.authorize.clone(), s.revoke.clone(), s.honest[0].clone()]),
            false,
            Some(1),
            None,
        )
        .await
        .unwrap();
        assert!(mixed.over_ceiling);
        assert_eq!((mixed.received, mixed.rejected), (0, 3), "the whole batch, content included");
        assert!(stored_hashes(&db2, &s.root, service::IDENTITY_PUBLIC).await.is_empty());
        // No ceiling (a hosted persona): the same two entries are admitted.
        let db3 = test_db().await;
        let hosted = ingest_batch(
            &db3,
            s.root,
            raw(&[s.authorize.clone(), s.revoke.clone()]),
            false,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!((hosted.received, hosted.over_ceiling), (2, false));
    }

    /// A room chain (CHAT.md, ruling 4): sent on the room's lane, or to a proven member -
    /// never to a follower's unscoped pull (2026-09-18).
    #[tokio::test]
    async fn a_room_chain_travels_on_its_lane_or_between_own_computers() {
        let db = crate::db::test_user_db().await;
        let sk = SigningKey::from_bytes(&[21u8; 32]);
        let room = [7u8; 16];
        let msg = ringtome_proto::registry::ChatMessage {
            room_author: [9u8; 32],
            body: b"hi".to_vec(),
            sealed: false,
            refs: Vec::new(),
            mentions: Vec::new(),
            reacts_to: None,
            retracts: None,
            edits: None,
            notice: None,
            made_with: None,
        };
        crate::record::imaol::append_on(
            &db,
            &sk,
            service::CHAT,
            Some(room),
            entry_type::CHAT_MESSAGE,
            Payload::Inline(msg.encode().unwrap()),
        )
        .await
        .unwrap();
        let unscoped = missing_plan(&db, &[], false, &[], &[], Ask::default()).await.unwrap();
        assert!(unscoped.is_empty(), "a follower's unscoped pull carries no room chain");
        let lane =
            missing_plan(&db, &[], false, ROOM_SCOPE, &[room], Ask::default()).await.unwrap();
        assert_eq!(lane.len(), 1, "the room's lane carries it");
        assert_eq!(lane[0].instance, Some(room));
        let other =
            missing_plan(&db, &[], false, ROOM_SCOPE, &[[8u8; 16]], Ask::default()).await.unwrap();
        assert!(other.is_empty(), "another room's lane does not");
        let mesh = missing_plan(&db, &[], true, &[], &[], Ask::default()).await.unwrap();
        assert_eq!(mesh.len(), 1, "the persona's own computers carry it, whatever the scope");
    }

    /// The 2026-10-21 hole: a room-only exchange named room A and wrote room B. Held to the
    /// rooms it named, only A's line is admitted; unheld, both are, as before.
    #[tokio::test]
    async fn a_room_only_push_writes_only_the_rooms_it_named() {
        let source = crate::db::test_user_db().await;
        let sk = SigningKey::from_bytes(&[22u8; 32]);
        let root = sk.verifying_key().to_bytes();
        let (named, other) = ([7u8; 16], [8u8; 16]);
        for room in [named, other] {
            let msg = ringtome_proto::registry::ChatMessage {
                room_author: [9u8; 32],
                body: b"hi".to_vec(),
                sealed: false,
                refs: Vec::new(),
                mentions: Vec::new(),
                reacts_to: None,
                retracts: None,
                edits: None,
                notice: None,
                made_with: None,
            };
            crate::record::imaol::append_on(
                &source,
                &sk,
                service::CHAT,
                Some(room),
                entry_type::CHAT_MESSAGE,
                Payload::Inline(msg.encode().unwrap()),
            )
            .await
            .unwrap();
        }
        let mut raw = Vec::new();
        for room in [named, other] {
            for e in stored_chain(&source, &root, service::CHAT, Some(room)).await.unwrap() {
                raw.push(e.bytes().to_vec());
            }
        }
        assert_eq!(raw.len(), 2);

        let held = crate::db::test_user_db().await;
        let outcome = ingest_batch_in(
            &held,
            root,
            raw.clone(),
            false,
            None,
            Some(ROOM_SCOPE),
            Some(&[named]),
        )
        .await
        .unwrap();
        assert_eq!((outcome.received, outcome.rejected), (1, 1), "only the named room's line");
        assert!(spoke_in(&held, &[named]).await);
        assert!(!spoke_in(&held, &[other]).await, "the other room was never written");

        let unheld = crate::db::test_user_db().await;
        let outcome =
            ingest_batch(&unheld, root, raw, false, None, Some(ROOM_SCOPE)).await.unwrap();
        assert_eq!(outcome.received, 2, "a lane not held to rooms takes both, as before");
    }

    /// POLISH_AUDIT item 6 (2026-12-17): a gap on a room chain adopts the suffix and drops the
    /// held prefix only where the room is a cache - a guest speaker, on a node that isn't the
    /// room's archivist. A hosted speaker's lane and an archivist's copy keep what they hold.
    #[tokio::test]
    async fn a_room_chain_gap_drops_held_history_only_on_a_cache() {
        let node_db = crate::db::test_node_db().await;
        let sk = SigningKey::from_bytes(&[23u8; 32]);
        let root = sk.verifying_key().to_bytes();
        let room = [6u8; 16];
        let room_author = hex::encode([9u8; 32]);
        crate::chat::open_room(&node_db, &hex::encode([5u8; 32]), &room_author, &hex::encode(room))
            .await
            .unwrap();
        let source = crate::db::test_user_db().await;
        for _ in 0..5 {
            let msg = ringtome_proto::registry::ChatMessage {
                room_author: [9u8; 32],
                body: b"hi".to_vec(),
                sealed: false,
                refs: Vec::new(),
                mentions: Vec::new(),
                reacts_to: None,
                retracts: None,
                edits: None,
                notice: None,
                made_with: None,
            };
            crate::record::imaol::append_on(
                &source,
                &sk,
                service::CHAT,
                Some(room),
                entry_type::CHAT_MESSAGE,
                Payload::Inline(msg.encode().unwrap()),
            )
            .await
            .unwrap();
        }
        let chain = stored_chain(&source, &root, service::CHAT, Some(room)).await.unwrap();
        let raw = |range: std::ops::Range<usize>| -> Vec<Vec<u8>> {
            chain[range].iter().map(|e| e.bytes().to_vec()).collect()
        };
        let held_seqs = |db: Db| async move {
            stored_chain(&db, &root, service::CHAT, Some(room))
                .await
                .unwrap()
                .iter()
                .map(|e| e.entry().seq)
                .collect::<Vec<_>>()
        };
        let holder = || async {
            crate::db::test_user_db()
                .await
                .with_memo(std::sync::Arc::new(node_db.clone()))
                .with_root(hex::encode(root))
        };

        // A guest speaker on a node that only caches the room: the suffix is adopted.
        let cache = holder().await;
        ingest_batch(&cache, root, raw(0..2), false, Some(1000), None).await.unwrap();
        ingest_batch(&cache, root, raw(4..5), false, Some(1000), None).await.unwrap();
        assert_eq!(held_seqs(cache).await, vec![4]);

        // The same speaker hosted here: the gap is refused.
        let hosted = holder().await;
        ingest_batch(&hosted, root, raw(0..2), false, None, None).await.unwrap();
        let outcome = ingest_batch(&hosted, root, raw(4..5), false, None, None).await.unwrap();
        assert_eq!(outcome.rejected, 1);
        assert_eq!(held_seqs(hosted).await, vec![0, 1]);

        // A guest speaker in a room this node keeps whole (full-sync): refused too.
        crate::chat::set_archived(&node_db, &room_author, &hex::encode(room), true).await.unwrap();
        let archive = holder().await;
        ingest_batch(&archive, root, raw(0..2), false, Some(1000), None).await.unwrap();
        ingest_batch(&archive, root, raw(4..5), false, Some(1000), None).await.unwrap();
        assert_eq!(held_seqs(archive).await, vec![0, 1]);
    }

    async fn stored_hashes(db: &Db, author: &[u8; 32], svc: u32) -> Vec<[u8; 32]> {
        stored_chain(db, author, svc, None).await.unwrap().iter().map(|e| *e.hash()).collect()
    }

    fn hashes(entries: &[SignedEntry]) -> Vec<[u8; 32]> {
        entries.iter().map(|e| *e.hash()).collect()
    }

    /// A send stops at the head this node held when it planned: entries appended while it drains
    /// wait for the next exchange. Sent past the head a responder had claimed in its Hello, they
    /// reached the requester above that claim and came straight back as things this node lacked
    /// (2026-10-13: 1,704 resends of 3,048 sent in an hour under an upload).
    #[tokio::test]
    async fn a_send_stops_at_the_head_it_planned() {
        let db = test_db().await;
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut posts = Chain::new(2, service::POSTS);
        let k = posts.pk();
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let before: Vec<SignedEntry> = (0..SEND_PAGE_ENTRIES + 3)
            .map(|n| posts.append(entry_type::POST, vec![n as u8]))
            .collect();
        ingest(&db, root_chain.pk(), std::slice::from_ref(&authorize)).await;
        ingest(&db, root_chain.pk(), &before).await;

        let mut missing =
            MissingEntries::plan(&db, &[], false, &[], &[], Ask::default()).await.unwrap();
        let mut sent = vec![missing.next().await.unwrap().unwrap()];
        // The upload goes on while the send drains.
        let during: Vec<SignedEntry> =
            (0..5).map(|n| posts.append(entry_type::POST, vec![0xee, n])).collect();
        assert_eq!(ingest(&db, root_chain.pk(), &during).await.0, 5);
        while let Some(bytes) = missing.next().await.unwrap() {
            sent.push(bytes);
        }
        assert_eq!(sent.len(), 1 + before.len(), "everything planned, nothing appended after");
        assert!(!sent.iter().any(|b| during.iter().any(|e| e.bytes() == b.as_slice())));
        // The next exchange carries them.
        let caught_up = local_frontiers(&db, false).await.unwrap();
        let peer: Vec<Frontier> = caught_up
            .into_iter()
            .map(|mut f| {
                if f.service == service::POSTS {
                    f.head = before.len() as u64 - 1;
                    f.head_hash = *before.last().unwrap().hash();
                }
                f
            })
            .collect();
        let next = missing_for_peer(&db, &peer, false, &[]).await.unwrap();
        assert_eq!(next.len(), 5, "the next exchange sends what arrived during this one");
    }

    /// A chain longer than one send page comes back whole, in order, once. The send path
    /// pages now (nothing holds a whole transfer), so the boundary arithmetic - advance to
    /// `last_seq + 1`, stop on a short page - is what a lost or doubled entry would ride in
    /// on, and neither shows up in a single-page test.
    #[tokio::test]
    async fn a_chain_longer_than_a_page_streams_whole_and_in_order() {
        let db = test_db().await;
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut posts = Chain::new(2, service::POSTS);
        let k = posts.pk();
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        // Deliberately astride the boundary: one full page, then a short one.
        let count = SEND_PAGE_ENTRIES + 3;
        let written: Vec<SignedEntry> = (0..count)
            .map(|n| posts.append(entry_type::POST, vec![0xa0, (n >> 8) as u8, n as u8]))
            .collect();
        assert_eq!(ingest(&db, root_chain.pk(), std::slice::from_ref(&authorize)).await, (1, 0));
        assert_eq!(ingest(&db, root_chain.pk(), &written).await.0, count as u64);

        // A peer holding nothing lacks everything: the identity chain first, then every post.
        let sent = missing_for_peer(&db, &[], false, &[]).await.unwrap();
        let mut expected = vec![authorize.bytes().to_vec()];
        expected.extend(written.iter().map(|e| e.bytes().to_vec()));
        assert_eq!(sent.len(), expected.len(), "no entry lost or doubled at the page seam");
        assert_eq!(sent, expected, "and seq order survives paging");

        // Resuming mid-chain pages from the right place too (the ordinary catch-up).
        let caught_up = local_frontiers(&db, false).await.unwrap();
        assert!(
            missing_for_peer(&db, &caught_up, false, &[]).await.unwrap().is_empty(),
            "a peer at our head lacks nothing"
        );
    }

    /// The scoped Hello's serve half (2026-08-25, PROJECT_PLAN's Discovery's headers depth): a plan built
    /// under a scope sends ONLY the named services - and the case that makes the filter
    /// load-bearing is a chain the peer never claimed at all, which an unscoped plan reads
    /// as "peer lacks everything" and ships whole.
    #[tokio::test]
    async fn a_scoped_plan_sends_only_the_named_services() {
        let db = test_db().await;
        let mut root_chain = Chain::new(41, service::IDENTITY_PUBLIC);
        let mut posts = Chain::new(42, service::POSTS);
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: posts.pk(), usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let written: Vec<SignedEntry> =
            (0..3).map(|n| posts.append(entry_type::POST, vec![0xa0, n as u8])).collect();
        assert_eq!(ingest(&db, root_chain.pk(), std::slice::from_ref(&authorize)).await, (1, 0));
        assert_eq!(ingest(&db, root_chain.pk(), &written).await.0, 3);

        // Scoped to identity: the posts chain - "lacked entirely" by this empty-handed
        // peer - stays home.
        let sent = missing_for_peer(&db, &[], false, &[service::IDENTITY_PUBLIC]).await.unwrap();
        assert_eq!(
            sent,
            vec![authorize.bytes().to_vec()],
            "the identity chain alone crosses a headers-scoped exchange"
        );

        // The empty scope is the unscoped exchange, unchanged.
        let all = missing_for_peer(&db, &[], false, &[]).await.unwrap();
        assert_eq!(all.len(), 4, "no scope, whole shelf");
    }

    /// The property the receiver's bounded batching rests on: for well-ordered input, the
    /// gate's verdict does not depend on where the batch boundaries fall. `ingest_stream`
    /// flushes every INGEST_BATCH_ENTRIES rather than at Done, and this is what says that is
    /// a memory bound rather than a semantic change. (The cross-batch FORK case is pinned
    /// separately, by the equivocation test below: it stores one branch, then ingests the
    /// other in a second call - which is exactly a batch boundary between the two.)
    #[tokio::test]
    async fn the_gate_is_batch_invariant_for_well_ordered_input() {
        let mut root_chain = Chain::new(3, service::IDENTITY_PUBLIC);
        let mut posts = Chain::new(4, service::POSTS);
        let k = posts.pk();
        let root = root_chain.pk();
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let written: Vec<SignedEntry> =
            (0..5).map(|n| posts.append(entry_type::POST, vec![0xa0, n])).collect();
        let mut all = vec![authorize];
        all.extend(written);

        let whole = test_db().await;
        let (received_whole, rejected_whole) = ingest(&whole, root, &all).await;

        // The same stream, cut into batches at three arbitrary points.
        let split = test_db().await;
        let mut received_split = 0;
        let mut rejected_split = 0;
        for chunk in all.chunks(2) {
            let (r, x) = ingest(&split, root, chunk).await;
            received_split += r;
            rejected_split += x;
        }

        assert_eq!(
            (received_split, rejected_split),
            (received_whole, rejected_whole),
            "batching changes no verdict"
        );
        assert_eq!(
            stored_hashes(&split, &k, service::POSTS).await,
            stored_hashes(&whole, &k, service::POSTS).await,
            "and stores exactly the same chain"
        );
    }

    #[tokio::test]
    async fn a_forged_prefix_under_a_known_ceiling_is_refused() {
        // The attack verbatim: a fresh store that knows the ceiling but holds none of K's
        // chain is offered the attacker's under-ceiling history - every seq within the seal,
        // every signature valid. Without the hash check this batch walks straight in.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, &[s.authorize, s.revoke]).await, (2, 0));

        let (received, rejected) = ingest(&db, s.root, &s.forged).await;
        assert_eq!((received, rejected), (0, 3), "the forged prefix is refused whole");
        assert!(stored_hashes(&db, &s.k, service::POSTS).await.is_empty());
    }

    #[tokio::test]
    async fn the_honest_sealed_prefix_is_accepted() {
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, &[s.authorize, s.revoke]).await, (2, 0));

        let (received, rejected) = ingest(&db, s.root, &s.honest).await;
        assert_eq!((received, rejected), (3, 0));
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            hashes(&s.honest),
            "the anchored history lands intact"
        );
    }

    #[tokio::test]
    async fn a_partial_prefix_is_refused_until_it_completes() {
        // No provisional acceptance: an honest-but-partial under-ceiling batch is refused
        // (that is the hole an attacker forks into), and a later batch shipping the sealed
        // prefix whole is accepted - honest peers hold it whole, so honest sync converges.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, &[s.authorize, s.revoke]).await, (2, 0));

        assert_eq!(ingest(&db, s.root, &s.honest[..2]).await, (0, 2));
        assert!(stored_hashes(&db, &s.k, service::POSTS).await.is_empty());

        assert_eq!(ingest(&db, s.root, &s.honest).await, (3, 0));
        assert_eq!(stored_hashes(&db, &s.k, service::POSTS).await, hashes(&s.honest));
    }

    #[tokio::test]
    async fn a_stored_consistent_prefix_completes_across_the_ceiling() {
        // The other half of seal-or-nothing: entries stored *before* the revocation arrived
        // are honest-but-incomplete, not disproven - they stay, and the seal completes from
        // the combined stored ∪ incoming set.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, std::slice::from_ref(&s.authorize)).await, (1, 0));
        assert_eq!(ingest(&db, s.root, &s.honest[..2]).await, (2, 0));

        // The revocation arrives; the stored prefix is consistent with the anchor, so nothing
        // is evicted.
        assert_eq!(ingest(&db, s.root, &[s.revoke]).await, (1, 0));
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            hashes(&s.honest[..2]),
            "incomplete-but-consistent history is left in place"
        );

        // The final anchored entry completes the seal against what is already stored.
        assert_eq!(ingest(&db, s.root, &s.honest[2..]).await, (1, 0));
        assert_eq!(stored_hashes(&db, &s.k, service::POSTS).await, hashes(&s.honest));
    }

    #[tokio::test]
    async fn a_self_retirement_is_stored_and_outlives_its_own_seal() {
        // A revoke can never anchor itself, so a self-retirement lands one seq beyond its own
        // seal. Regression: the gate used to admit only the sealed prefix, so the retirement
        // never persisted here - and on the next resolve from storage the dumpster-dived key
        // was Active again. The `origin` carve-out keeps exactly that one entry, nothing after.
        let db = test_db().await;
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_ident = Chain::new(2, service::IDENTITY_PUBLIC);
        let k = k_ident.pk();

        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let grandchild = Chain::new(3, service::IDENTITY_PUBLIC);
        let g_auth = k_ident.append(
            entry_type::AUTHORIZE,
            Authorize {
                child: grandchild.pk(),
                usurpers: vec![root_chain.pk(), k],
                enc_pubkey: None,
            }
            .encode()
            .unwrap(),
        );
        let retire = k_ident.append(
            entry_type::REVOKE,
            Revoke {
                target: k,
                disposition: Disposition::Retirement,
                anchors: vec![Anchor {
                    service: service::IDENTITY_PUBLIC,
                    instance: None,
                    seq: 0,
                    head_hash: *g_auth.hash(),
                }],
            }
            .encode()
            .unwrap(),
        );

        let batch = [authorize, g_auth.clone(), retire.clone()];
        let (received, rejected) = ingest(&db, root_chain.pk(), &batch).await;
        assert_eq!((received, rejected), (3, 0), "the retirement itself lands");
        assert_eq!(
            stored_hashes(&db, &k, service::IDENTITY_PUBLIC).await,
            vec![*g_auth.hash(), *retire.hash()],
            "sealed prefix plus the origin revoke, in place"
        );

        // The dumpster-diver continuation: the retired key mints a phantom child beyond its
        // seal. The *stored* set alone must still know the retirement and refuse it.
        let phantom = Chain::new(9, service::IDENTITY_PUBLIC);
        let phantom_auth = k_ident.append(
            entry_type::AUTHORIZE,
            Authorize { child: phantom.pk(), usurpers: vec![root_chain.pk(), k], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let (received, rejected) = ingest(&db, root_chain.pk(), &[phantom_auth]).await;
        assert_eq!((received, rejected), (0, 1), "post-seal mints stay refused");
    }

    #[tokio::test]
    async fn stored_rows_beyond_the_cut_are_evicted_when_the_revocation_arrives() {
        // The racing peer: this node had synced MORE of K than the revoker ever saw, so the
        // revocation's anchor falls below our stored head. The rows beyond the cut are the
        // future the revocation distrusts - accepted honestly while K looked Active, and
        // swept the moment the revocation lands.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, std::slice::from_ref(&s.authorize)).await, (1, 0));
        assert_eq!(ingest(&db, s.root, &s.honest).await, (3, 0)); // seqs 0..=2 stored

        // Root repudiates K anchoring seq 1 - it never saw seq 2.
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let _reauthorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: s.k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let revoke = root_chain.append(
            entry_type::REVOKE,
            Revoke {
                target: s.k,
                disposition: Disposition::Repudiation,
                anchors: vec![Anchor {
                    service: service::POSTS,
                    instance: None,
                    seq: 1,
                    head_hash: *s.honest[1].hash(),
                }],
            }
            .encode()
            .unwrap(),
        );

        let (received, _rejected) = ingest(&db, s.root, &[revoke]).await;
        assert_eq!(received, 1, "the revocation lands");
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            hashes(&s.honest[..2]),
            "the sealed prefix stands; the row beyond the cut is swept"
        );
    }

    #[tokio::test]
    async fn a_genesis_repudiation_evicts_everything_the_key_signed() {
        // "It was never me": a repudiation with zero anchors credits no history, so stored
        // content the key signed before the revocation arrived - accepted honestly while it
        // looked Active - is swept. Contrast the anchored ("it was me until now") cut, whose
        // sealed prefix stays: that case is a_stored_consistent_prefix_completes_across_the_
        // ceiling, above.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, std::slice::from_ref(&s.authorize)).await, (1, 0));
        assert_eq!(ingest(&db, s.root, &s.honest).await, (3, 0));

        // Root repudiates K anchoring NOTHING - built directly, since scenario()'s revoke is
        // the anchored kind. Root's chain already holds the authorize at seq 0.
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let _reauthorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: s.k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let genesis_revoke = root_chain.append(
            entry_type::REVOKE,
            Revoke { target: s.k, disposition: Disposition::Repudiation, anchors: vec![] }
                .encode()
                .unwrap(),
        );

        let (received, _rejected) = ingest(&db, s.root, &[genesis_revoke]).await;
        assert_eq!(received, 1, "the revocation itself lands");
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            Vec::<[u8; 32]>::new(),
            "no anchor, no credit: the posts are gone"
        );
    }

    #[tokio::test]
    async fn an_anchorless_self_retirement_is_stored_and_remembered() {
        // The adopted-leaf shape: a key that never wrote identity history retires itself, so
        // the revoke is its chain's FIRST entry and the revocation anchors no identity chain
        // at all. Seal-or-nothing would refuse the whole chain - and forget the retirement.
        let db = test_db().await;
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_ident = Chain::new(2, service::IDENTITY_PUBLIC);
        let k = k_ident.pk();

        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let retire = k_ident.append(
            entry_type::REVOKE,
            Revoke { target: k, disposition: Disposition::Retirement, anchors: vec![] }
                .encode()
                .unwrap(),
        );

        let (received, rejected) = ingest(&db, root_chain.pk(), &[authorize, retire.clone()]).await;
        assert_eq!((received, rejected), (2, 0), "the founding self-revoke lands");
        assert_eq!(
            stored_hashes(&db, &k, service::IDENTITY_PUBLIC).await,
            vec![*retire.hash()],
            "the revoke is the whole stored chain"
        );

        // The dumpster-diver continuation must bounce off the stored set alone.
        let phantom = Chain::new(9, service::IDENTITY_PUBLIC);
        let phantom_auth = k_ident.append(
            entry_type::AUTHORIZE,
            Authorize { child: phantom.pk(), usurpers: vec![root_chain.pk(), k], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let (received, rejected) = ingest(&db, root_chain.pk(), &[phantom_auth]).await;
        assert_eq!((received, rejected), (0, 1), "post-retirement mints stay refused");
    }

    #[tokio::test]
    async fn a_raced_in_forgery_is_evicted_when_the_revocation_arrives() {
        // The race: the attacker delivers the forged chain BEFORE the revoke reaches this
        // node - K still looks Active, the chain is contiguous, and the gate rightly accepts
        // it. The arriving revocation then proves those rows forged (the anchor and the stored
        // entry cannot both be honest at one seq), they are evicted, and the honest prefix is
        // accepted afterward. Deleting them does not violate monotonic memory: that protects
        // honest history, not cryptographically-proven fabrications.
        let db = test_db().await;
        let s = scenario();
        assert_eq!(ingest(&db, s.root, std::slice::from_ref(&s.authorize)).await, (1, 0));
        assert_eq!(ingest(&db, s.root, &s.forged).await, (3, 0));
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            hashes(&s.forged),
            "pre-revocation, the forgery is indistinguishable and lands"
        );

        assert_eq!(ingest(&db, s.root, &[s.revoke]).await, (1, 0));
        assert!(
            stored_hashes(&db, &s.k, service::POSTS).await.is_empty(),
            "the revocation's anchor convicts the stored rows; they are gone"
        );

        assert_eq!(ingest(&db, s.root, &s.honest).await, (3, 0));
        assert_eq!(
            stored_hashes(&db, &s.k, service::POSTS).await,
            hashes(&s.honest),
            "the sealed history replaces the fabrication"
        );
    }

    #[tokio::test]
    async fn a_forged_identity_prefix_never_mints_members() {
        // The identity-chain variant: K's forged identity chain authorizes a phantom child.
        // Under a seq-only ceiling the phantom's authorization is "within" the seal; the hash
        // check refuses the row entirely, and the honest identity prefix is accepted later.
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_id = Chain::new(2, service::IDENTITY_PUBLIC);
        let k = k_id.pk();
        let child = Chain::new(3, service::IDENTITY_PUBLIC);
        let phantom = Chain::new(9, service::IDENTITY_PUBLIC);

        let authorize_k = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let honest_auth = k_id.append(
            entry_type::AUTHORIZE,
            Authorize { child: child.pk(), usurpers: vec![root_chain.pk(), k], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let mut forged_k = Chain::new(2, service::IDENTITY_PUBLIC);
        let forged_auth = forged_k.append(
            entry_type::AUTHORIZE,
            Authorize { child: phantom.pk(), usurpers: vec![root_chain.pk(), k], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let revoke = root_chain.append(
            entry_type::REVOKE,
            Revoke {
                target: k,
                disposition: Disposition::Repudiation,
                anchors: vec![Anchor {
                    service: service::IDENTITY_PUBLIC,
                    instance: None,
                    seq: 0,
                    head_hash: *honest_auth.hash(),
                }],
            }
            .encode()
            .unwrap(),
        );
        let root = root_chain.pk();

        let db = test_db().await;
        assert_eq!(ingest(&db, root, &[authorize_k, revoke]).await, (2, 0));
        assert_eq!(
            ingest(&db, root, &[forged_auth]).await,
            (0, 1),
            "the phantom authorization is refused, not merely uncredited"
        );
        assert!(stored_hashes(&db, &k, service::IDENTITY_PUBLIC).await.is_empty());

        assert_eq!(ingest(&db, root, std::slice::from_ref(&honest_auth)).await, (1, 0));
        assert_eq!(
            stored_hashes(&db, &k, service::IDENTITY_PUBLIC).await,
            vec![*honest_auth.hash()]
        );
    }

    #[tokio::test]
    async fn roots_with_peers_lists_each_root_once() {
        let node_db = crate::db::test_node_db().await;
        add_peer(&node_db, "aa11", "endpoint-one").await.unwrap();
        add_peer(&node_db, "aa11", "endpoint-two").await.unwrap();
        add_peer(&node_db, "bb22", "endpoint-one").await.unwrap();

        let mut roots = roots_with_peers(&node_db).await.unwrap();
        roots.sort();
        assert_eq!(roots, vec!["aa11".to_string(), "bb22".to_string()]);
    }

    /// POLISH_AUDIT item 4 (2026-12-17): the root forks its identity chain - two different
    /// pairs of authorizations after one common entry - and two nodes meet the branches in
    /// opposite orders. The fork sits below both heads, so the one-entry head proof cannot link
    /// to anything held. After one exchange each way both hold the crown's winner and nothing
    /// of the loser.
    #[tokio::test]
    async fn identity_forks_converge_on_the_crowns_winner() {
        let pk = |seed: u8| SigningKey::from_bytes(&[seed; 32]).verifying_key().to_bytes();
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let root = root_chain.pk();
        let common = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: pk(2), usurpers: vec![root], enc_pubkey: None }.encode().unwrap(),
        );
        let branch = |pen: &mut Chain, seeds: [u8; 2]| -> Vec<SignedEntry> {
            let mut out = vec![common.clone()];
            let mut usurpers = vec![root, pk(2)];
            for seed in seeds {
                out.push(
                    pen.append(
                        entry_type::AUTHORIZE,
                        Authorize { child: pk(seed), usurpers: usurpers.clone(), enc_pubkey: None }
                            .encode()
                            .unwrap(),
                    ),
                );
                usurpers.push(pk(seed));
            }
            out
        };
        let mut other_pen = root_chain.fork();
        let one = branch(&mut root_chain, [3, 6]);
        let two = branch(&mut other_pen, [4, 5]);
        let union: Vec<SignedEntry> = one.iter().chain(two.iter().skip(1)).cloned().collect();
        let tree = Crown::build(root, &union).unwrap();
        assert_eq!(tree.forks().len(), 1);
        let winner = if tree.forks()[0].winner == *one[1].hash() { &one } else { &two };

        let b = test_db().await;
        let c = test_db().await;
        ingest(&b, root, &one).await;
        ingest(&c, root, &two).await;
        let decode = |raw: Vec<Vec<u8>>| -> Vec<SignedEntry> {
            raw.iter().map(|r| SignedEntry::decode(r).unwrap()).collect()
        };
        let b_frontiers = local_frontiers(&b, false).await.unwrap();
        let c_frontiers = local_frontiers(&c, false).await.unwrap();
        let b_sends = missing_for_peer(&b, &c_frontiers, false, &[]).await.unwrap();
        let c_sends = missing_for_peer(&c, &b_frontiers, false, &[]).await.unwrap();
        ingest(&b, root, &decode(c_sends)).await;
        ingest(&c, root, &decode(b_sends)).await;

        let want = hashes(winner);
        assert_eq!(stored_hashes(&b, &root, service::IDENTITY_PUBLIC).await, want);
        assert_eq!(stored_hashes(&c, &root, service::IDENTITY_PUBLIC).await, want);
    }

    /// ChatGPT's third pitched test (2026-08-06): equal-height public equivocation must be
    /// detected, contained, and resolvable. The wire carries head_hash precisely because two
    /// forked chains at one height agree by range arithmetic - this drives the whole arc:
    /// the proof entry crossing the wire, the gate recording rather than storing it, the
    /// shelf going dark while the contradiction stands, and the crown's anchors resolving it.
    #[tokio::test]
    async fn equal_height_public_fork_is_quarantined_then_resolved_by_anchor() {
        use ringtome_proto::DocHeaderPlain;
        fn post(chain: &mut Chain, id: u8, title: &str) -> SignedEntry {
            let header = DocHeaderPlain {
                im: false,
                dated_ms: None,
                animation: false,
                part_of: None,
                trusted_only: false,
                settled: false,
                doc_id: [id; 16],
                parents: vec![],
                file_hash: [id; 32],
                body_hash: [id; 32],
                title: title.into(),
                format: None,
                width: None,
                height: None,
                duration_ms: None,
                thumb_hash: None,
                preview_hash: None,
                refs: Vec::new(),
                genesis_ms: None,
                reply_to: None,
                thread_root: None,
                sealed_title: None,
                seal_of: None,
                onward: false,
                prints: Default::default(),
            };
            chain.append(entry_type::DOC_HEADER, header.encode().unwrap())
        }
        let shelf = |docs: Vec<crate::record::documents::PublicDoc>| -> Vec<String> {
            let mut titles: Vec<String> = docs.into_iter().map(|d| d.title).collect();
            titles.sort();
            titles
        };

        // Root authorizes K; K posts a common prefix, then the same key signs two different
        // entries at seq 1: `left` and `right`, both valid, different hashes.
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut posts = Chain::new(2, service::POSTS);
        let k = posts.pk();
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k, usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let common = post(&mut posts, 0x0a, "common");
        let mut other_pen = posts.fork();
        let left = post(&mut posts, 0x0b, "left");
        let right = post(&mut other_pen, 0x0c, "right");
        assert_eq!(left.entry().seq, right.entry().seq, "the fork is at one height");
        assert_ne!(left.hash(), right.hash());

        // Node B holds the left branch; node C holds the right.
        let b = test_db().await;
        let c = test_db().await;
        let root = root_chain.pk();
        assert_eq!(
            ingest(&b, root, &[authorize.clone(), common.clone(), left.clone()]).await,
            (3, 0)
        );
        assert_eq!(
            ingest(&c, root, &[authorize.clone(), common.clone(), right.clone()]).await,
            (3, 0)
        );

        // CONTAINMENT, wire half: range arithmetic sees agreement (equal heads), but the
        // head-hash mismatch makes each side send its head entry - the proof crosses.
        let b_frontiers = local_frontiers(&b, false).await.unwrap();
        let c_frontiers = local_frontiers(&c, false).await.unwrap();
        let b_sends = missing_for_peer(&b, &c_frontiers, false, &[]).await.unwrap();
        let c_sends = missing_for_peer(&c, &b_frontiers, false, &[]).await.unwrap();
        assert_eq!(b_sends, vec![left.bytes().to_vec()], "B offers its head as proof");
        assert_eq!(c_sends, vec![right.bytes().to_vec()], "C offers its head as proof");

        // CONTAINMENT, gate half: the proof arrives; neither branch overwrites the other,
        // the second branch is NOT a second post, and the evidence is on the record.
        assert_eq!(
            ingest(&b, root, std::slice::from_ref(&right)).await,
            (0, 0),
            "recorded, not stored"
        );
        assert_eq!(ingest(&c, root, std::slice::from_ref(&left)).await, (0, 0));
        assert_eq!(
            stored_hashes(&b, &k, service::POSTS).await,
            vec![*common.hash(), *left.hash()],
            "B's chain is exactly what it was"
        );
        assert_eq!(
            stored_hashes(&c, &k, service::POSTS).await,
            vec![*common.hash(), *right.hash()]
        );
        assert!(has_public_equivocation(&b).await.unwrap(), "the contradiction is on record");
        assert!(has_public_equivocation(&c).await.unwrap());

        // CONTAINMENT, presentation half: while the fork stands, the shelf presents nothing -
        // not the disputed head, not even the common prefix. Neither branch is truth yet.
        assert_eq!(
            shelf(crate::record::documents::public_docs(&b, None, 10).await.unwrap()),
            Vec::<String>::new(),
            "B's shelf is dark under quarantine"
        );
        assert_eq!(
            shelf(crate::record::documents::public_docs(&c, None, 10).await.unwrap()),
            Vec::<String>::new()
        );

        // Idempotence: the same proof arriving again (anti-entropy re-sends) changes nothing.
        assert_eq!(ingest(&b, root, std::slice::from_ref(&right)).await, (0, 0));
        assert!(has_public_equivocation(&b).await.unwrap());

        // RESOLUTION: the senior repudiates K, anchoring the exact prefix ending in `left`.
        let revoke = root_chain.append(
            entry_type::REVOKE,
            Revoke {
                target: k,
                disposition: Disposition::Repudiation,
                anchors: vec![Anchor {
                    service: service::POSTS,
                    instance: None,
                    seq: left.entry().seq,
                    head_hash: *left.hash(),
                }],
            }
            .encode()
            .unwrap(),
        );

        // C holds the losing branch: the ceiling evicts it, the sealed prefix ships whole
        // (the revoker's nodes hold it - here, the same batch), and the quarantine lifts.
        ingest(&c, root, &[revoke.clone(), common.clone(), left.clone()]).await;
        assert_eq!(
            stored_hashes(&c, &k, service::POSTS).await,
            vec![*common.hash(), *left.hash()],
            "C converged on the anchored prefix - right is gone"
        );
        assert!(!has_public_equivocation(&c).await.unwrap(), "the crown adjudicated");
        assert_eq!(
            shelf(crate::record::documents::public_docs(&c, None, 10).await.unwrap()),
            vec!["common".to_string(), "left".to_string()],
            "the shelf returns with the honored history, and only it"
        );

        // B held the winning branch all along: the revocation alone lifts its quarantine.
        ingest(&b, root, std::slice::from_ref(&revoke)).await;
        assert_eq!(stored_hashes(&b, &k, service::POSTS).await, vec![*common.hash(), *left.hash()]);
        assert!(!has_public_equivocation(&b).await.unwrap());
        assert_eq!(
            shelf(crate::record::documents::public_docs(&b, None, 10).await.unwrap()),
            vec!["common".to_string(), "left".to_string()]
        );

        // Replaying the losing branch after adjudication: refused by the ceiling (the sealed
        // prefix is the only admissible history), and the quarantine does NOT re-arm - the
        // evidence path only runs for Active keys.
        assert_eq!(ingest(&c, root, std::slice::from_ref(&right)).await, (0, 1));
        assert_eq!(stored_hashes(&c, &k, service::POSTS).await, vec![*common.hash(), *left.hash()]);
        assert!(!has_public_equivocation(&c).await.unwrap());
    }

    /// The forget rule, all four quadrants: dark-on-both-clocks dies; either clock fresh
    /// survives; newborns get their grace week.
    #[tokio::test]
    async fn peers_dark_on_both_clocks_are_forgotten() {
        let db = crate::db::test_node_db().await;
        let now = 100 * 24 * 3600 * 1000i64;
        let old = now - PEER_FORGET_MS - 1;
        let fresh = now - 1000;
        let plant = |ep: &'static str, synced: Option<i64>, resolved: Option<i64>, added: i64| {
            let db = db.clone();
            async move {
                db.execute(
                    "INSERT INTO identity_peers
                       (root_pubkey, endpoint_id, last_synced_ms, last_resolved_ms, added_at_ms)
                     VALUES ('aa11', ?1, ?2, ?3, ?4)",
                    (ep, synced, resolved, added),
                )
                .await
                .unwrap();
            }
        };
        plant("dead-hardware", Some(old), Some(old), old).await;
        plant("never-heard", None, None, old).await;
        plant("nat-bound-but-publishing", Some(old), Some(fresh), old).await;
        plant("answering-but-unpublished", Some(fresh), None, old).await;
        plant("newborn", None, None, fresh).await;

        let n = prune_forgotten_peers(&db, now).await.unwrap();
        assert_eq!(n, 2, "exactly the two dark-on-both-clocks rows");
        let survivors: Vec<(String,)> = db
            .fetch_all("SELECT endpoint_id FROM identity_peers ORDER BY endpoint_id", ())
            .await
            .unwrap();
        assert_eq!(
            survivors,
            vec![
                ("answering-but-unpublished".to_string(),),
                ("nat-bound-but-publishing".to_string(),),
                ("newborn".to_string(),),
            ]
        );
    }

    // -----------------------------------------------------------------------------------------
    // Suffix admission: the retention feature's one change to the gate. An inbox chain's
    // holders prune by policy, so a peer may honestly offer [floor..head] with floor > 0 -
    // and the gate must take it, for exactly those services and no others.

    /// A member-proven ingest: inbox chains are private, so the unproven path never sees them.
    async fn ingest_proven(db: &Db, root: [u8; 32], entries: &[SignedEntry]) -> (u64, u64) {
        let raw = entries.iter().map(|e| e.bytes().to_vec()).collect();
        let outcome = ingest_batch(db, root, raw, true, None, None).await.unwrap();
        (outcome.received, outcome.rejected)
    }

    /// Root authorizes K; K writes `len` inbox-notice entries on the stranger tier. Returns
    /// the authorize entry (the authority context) and K's full chain.
    fn inbox_scenario(len: u8) -> ([u8; 32], SignedEntry, Vec<SignedEntry>) {
        let mut root_chain = Chain::new(1, service::IDENTITY_PUBLIC);
        let mut k_inbox = Chain::new(2, service::INBOX_STRANGER);
        let authorize = root_chain.append(
            entry_type::AUTHORIZE,
            Authorize { child: k_inbox.pk(), usurpers: vec![root_chain.pk()], enc_pubkey: None }
                .encode()
                .unwrap(),
        );
        let entries: Vec<SignedEntry> =
            (0..len).map(|n| k_inbox.append(entry_type::INBOX_NOTICE, vec![0xcc, n])).collect();
        (root_chain.pk(), authorize, entries)
    }

    #[tokio::test]
    async fn memo_served_frontiers_match_the_scan_they_replaced() {
        // The swap's whole correctness claim, pinned: what the memo puts on the wire is what
        // the full-table scan would have said. Any drift between the two - a writer that
        // forgets to note a head, an eviction that leaves a phantom row - shows up here.
        let node_db = crate::db::test_node_db().await;
        let (root_pk, authorize, entries) = inbox_scenario(4);
        let root = hex::encode(root_pk);
        let user_db = crate::db::test_user_db()
            .await
            .with_memo(std::sync::Arc::new(node_db.clone()))
            .with_root(root.clone());
        let raw: Vec<Vec<u8>> =
            [vec![authorize], entries].concat().iter().map(|e| e.bytes().to_vec()).collect();
        let outcome = ingest_batch(&user_db, root_pk, raw, true, None, None).await.unwrap();
        assert_eq!(outcome.rejected, 0, "the fixture's own chains are admissible");

        let scanned = chain_ranges(&user_db).await.unwrap();
        let memoed = crate::net::frontier::memo_chains(&node_db, &root).await.unwrap();
        let key = |v: &Vec<crate::net::frontier::MemoChain>| {
            let mut out = v.clone();
            out.sort_by_key(|row| (row.0.clone(), row.1, row.2));
            out
        };
        assert!(!memoed.is_empty(), "the memo learned about the ingested chains");
        assert_eq!(
            key(&memoed),
            key(&scanned),
            "the memo and the log agree on every chain, floor, head and hash"
        );
    }

    #[tokio::test]
    async fn the_send_plan_matches_the_scan_and_leads_with_identity() {
        // Two databases holding identical logs: one with the memo attached (the production
        // shape, which `missing_plan` now reads) and one bare (which still scans). The plans
        // must agree - and both must put the identity chain first, because the receiving gate
        // validates content against an authority context it has to have already been sent.
        let (root_pk, authorize, entries) = inbox_scenario(3);
        let root = hex::encode(root_pk);
        let raw: Vec<Vec<u8>> =
            [vec![authorize], entries].concat().iter().map(|e| e.bytes().to_vec()).collect();

        let node_db = crate::db::test_node_db().await;
        let memoed = crate::db::test_user_db()
            .await
            .with_memo(std::sync::Arc::new(node_db.clone()))
            .with_root(root.clone());
        ingest_batch(&memoed, root_pk, raw.clone(), true, None, None).await.unwrap();

        let bare = crate::db::test_user_db().await;
        ingest_batch(&bare, root_pk, raw, true, None, None).await.unwrap();

        let shape = |plan: &[ChainSend]| -> Vec<(String, u32, u64)> {
            plan.iter().map(|c| (c.author_hex.clone(), c.service, c.from_seq)).collect()
        };
        let from_memo = missing_plan(&memoed, &[], true, &[], &[], Ask::default()).await.unwrap();
        let from_scan = missing_plan(&bare, &[], true, &[], &[], Ask::default()).await.unwrap();

        assert!(!from_memo.is_empty(), "the memo knows which chains we hold");
        assert_eq!(
            shape(&from_memo),
            shape(&from_scan),
            "the memo plans exactly what the scan planned"
        );
        assert_eq!(
            from_memo[0].service,
            service::IDENTITY_PUBLIC,
            "identity chains strictly first - the authority context precedes what it validates"
        );
        assert!(
            from_memo.iter().any(|c| c.service == service::INBOX_STRANGER),
            "and the content chain is in the plan too"
        );
    }

    #[tokio::test]
    async fn a_pruned_inbox_chain_is_admitted_from_its_floor() {
        // The adopt-after-prune shape: a fresh node holds nothing, and the peer's chain
        // starts at seq 3 because everything below aged off the floor.
        let db = test_db().await;
        let (root, authorize, entries) = inbox_scenario(6);
        let (received, rejected) =
            ingest_proven(&db, root, &[vec![authorize], entries[3..].to_vec()].concat()).await;
        assert_eq!(rejected, 0, "a suffix on an inbox chain is not a defect");
        assert_eq!(received, 4, "the authorize plus the three held entries");
        let held =
            stored_chain(&db, &entries[3].entry().chain.author, service::INBOX_STRANGER, None)
                .await
                .unwrap();
        assert_eq!(held.first().unwrap().entry().seq, 3, "held from the peer's floor");
        assert_eq!(held.last().unwrap().entry().seq, 5);
    }

    #[tokio::test]
    async fn a_gap_jump_discards_the_stale_prefix() {
        // We hold [0..1]; the peer pruned to [4..5]. Adoption takes their suffix and drops
        // ours - holdings stay a contiguous range, never a range with a hole.
        let db = test_db().await;
        let (root, authorize, entries) = inbox_scenario(6);
        let author = entries[0].entry().chain.author;
        ingest_proven(&db, root, &[vec![authorize], entries[..2].to_vec()].concat()).await;

        let (received, rejected) = ingest_proven(&db, root, &entries[4..]).await;
        assert_eq!((received, rejected), (2, 0));
        let held = stored_chain(&db, &author, service::INBOX_STRANGER, None).await.unwrap();
        assert_eq!(
            held.iter().map(|e| e.entry().seq).collect::<Vec<_>>(),
            vec![4, 5],
            "the stale prefix is gone; what remains is contiguous"
        );
    }

    #[tokio::test]
    async fn a_gap_on_an_ordinary_chain_is_still_a_defect() {
        // The scope IS the security: posts (and everything else) still demand continuity, so
        // a sender cannot use the suffix door to make history vanish from a chain whose
        // holders never prune.
        let db = test_db().await;
        let s = scenario();
        let (_, rejected) =
            ingest(&db, s.root, &[vec![s.authorize.clone()], s.honest[2..].to_vec()].concat())
                .await;
        assert_eq!(rejected, 1, "a posts chain starting at seq 2 is refused");
        assert!(
            stored_chain(&db, &s.k, service::POSTS, None).await.unwrap().is_empty(),
            "nothing of the gapped chain was stored"
        );
    }

    #[tokio::test]
    async fn an_interior_gap_within_one_batch_is_adopted_forward() {
        // [0..1] then [4..5] arriving in ONE batch: the walk stores 0-1, hits the gap, adopts
        // forward, and the final holding is the newest contiguous run. (The just-stored 0-1
        // are the "stale prefix" the adoption discards - odd-looking, but it is exactly what
        // retention would have done moments later.)
        let db = test_db().await;
        let (root, authorize, entries) = inbox_scenario(6);
        let author = entries[0].entry().chain.author;
        let batch = [vec![authorize], entries[..2].to_vec(), entries[4..].to_vec()].concat();
        let (received, rejected) = ingest_proven(&db, root, &batch).await;
        assert_eq!(rejected, 0);
        assert_eq!(received, 5, "authorize + two early + two adopted");
        let held = stored_chain(&db, &author, service::INBOX_STRANGER, None).await.unwrap();
        assert_eq!(held.iter().map(|e| e.entry().seq).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[tokio::test]
    async fn suffix_admission_still_demands_a_valid_signature_and_an_active_key() {
        let db = test_db().await;
        let (root, authorize, entries) = inbox_scenario(6);
        // Tamper with the suffix's first entry: flip a payload byte inside the envelope.
        let mut bytes = entries[3].bytes().to_vec();
        let i = bytes.len() - 70; // inside the body, ahead of the signature
        bytes[i] ^= 0xFF;
        let mut raw: Vec<Vec<u8>> = vec![authorize.bytes().to_vec()];
        raw.push(bytes);
        let outcome = ingest_batch(&db, root, raw, true, None, None).await.unwrap();
        assert_eq!(outcome.received, 1, "only the authorize landed");
        assert_eq!(outcome.rejected, 1, "a tampered suffix head is refused");

        // And a key the tree never authorized gets nowhere, gap or not.
        let mut stranger_chain = Chain::new(9, service::INBOX_STRANGER);
        let orphan: Vec<SignedEntry> =
            (0..2u8).map(|n| stranger_chain.append(entry_type::INBOX_NOTICE, vec![n])).collect();
        let (received, rejected) = ingest_proven(&db, root, &orphan[1..]).await;
        assert_eq!((received, rejected), (0, 1), "unknown keys stay unknown");
    }

    /// The eviction's delete seeks the primary key to its `seq>?` bound, never the service.
    #[tokio::test]
    async fn the_eviction_delete_seeks_its_chain() {
        let db = test_db().await;
        let rows: Vec<(i64, i64, i64, String)> = db
            .fetch_all(
                &format!("EXPLAIN QUERY PLAN {EVICT_PAST_SEQ}"),
                ("a", 1i64, Vec::<u8>::new(), 0i64, vec![0u8]),
            )
            .await
            .unwrap();
        let plan = rows.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
        assert!(
            plan.contains(
                "sqlite_autoindex_entries_1 (author_pubkey=? AND service=? AND instance=? AND seq>?)"
            ),
            "the chain's own key, from its bound, got: {plan}"
        );
    }
}
