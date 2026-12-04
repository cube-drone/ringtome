//! The node's IM-AOL storage: appending signed entries to per-identity chains and materializing
//! views from them.
//!
//! The `entries` table in each per-user DB is the local copy of the signed log - the author's
//! exact bytes, one row per entry. Everything else in that DB is a *view*: rebuildable at any
//! time by replaying and re-validating the log (`rebuild_views`), which is the disposability
//! promise the per-user databases are built on. In M3 the entries table is also exactly what
//! replicates between nodes; nothing in this module may trust a row without re-validating it.

use crate::db::Db;
use crate::error::AppError;
use crate::pubkey;
use anyhow::{anyhow, Context};
use ringtome_proto::registry::{entry_type, service};
use ringtome_proto::{
    ChainId, Entry, Payload, ProfileSet, PublicEdge, SignedEntry, SigningKey, ENTRY_VERSION,
    ZERO_HASH,
};
use std::collections::BTreeMap;

/// The stored head of one chain: highest seq, that entry's hash, and its claimed timestamp.
async fn chain_head(
    db: &Db,
    author_hex: &str,
    service_id: u32,
    instance: Option<[u8; 16]>,
) -> Result<Option<(u64, [u8; 32], i64)>, AppError> {
    let row: Option<(i64, Vec<u8>, i64)> = db
        .fetch_optional(
            "SELECT seq, entry_hash, timestamp_ms FROM entries INDEXED BY sqlite_autoindex_entries_1
         WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3
         ORDER BY seq DESC LIMIT 1",
            (author_hex, i64::from(service_id), crate::db::instance_blob(instance)),
        )
        .await
        .context("reading chain head")
        .map_err(AppError::Internal)?;

    match row {
        None => Ok(None),
        Some((seq, hash, timestamp_ms)) => {
            let hash: [u8; 32] = hash
                .try_into()
                .map_err(|_| AppError::Internal(anyhow!("corrupt entry_hash at chain head")))?;
            Ok(Some((seq as u64, hash, timestamp_ms)))
        }
    }
}

/// The heads of the chains appended through this handle, each with its service's entries mark
/// (`db::entries_mark`) right after its insert. While that mark stands, nothing has written that
/// service's chains since - not a sync ingest, an eviction, nor another append - so the kept head
/// is the chain's head, and the next append needn't ask (2026-10-13: the asking took 330-505 ms an append on the live
/// server, against 25 us anywhere it could be reproduced, and held the persona's connection
/// while an upload appended hundreds of entries - every other request queued behind it).
#[derive(Default)]
pub(crate) struct HeadMemo {
    kept: std::collections::HashMap<Chain, (u64, Head)>,
}

/// A chain: its author (hex), service and instance.
type Chain = (String, u32, Option<[u8; 16]>);
/// A chain's head: seq, entry hash, claimed time.
type Head = (u64, [u8; 32], i64);

fn kept_head(db: &Db, chain: &Chain) -> Option<Head> {
    let at = crate::db::entries_mark(db.writes_key(), chain.1);
    let memo = db.head_memo.lock().expect("head memo poisoned");
    memo.kept.get(chain).filter(|(kept_at, _)| *kept_at == at).map(|(_, head)| *head)
}

/// Keep a chain's new head, if the insert that made it is the only thing to move its service's
/// mark since `before`; otherwise forget it, and the next append asks.
fn keep_head(db: &Db, chain: Chain, before: u64, head: Head) {
    let after = crate::db::entries_mark(db.writes_key(), chain.1);
    let mut memo = db.head_memo.lock().expect("head memo poisoned");
    if after == before + 1 {
        memo.kept.insert(chain, (after, head));
    } else {
        memo.kept.remove(&chain);
    }
}

/// Append one entry to this key's (service) chain: derive seq and prev_hash from the stored
/// head, sign, store the exact envelope bytes.
pub async fn append(
    db: &Db,
    key: &SigningKey,
    service_id: u32,
    type_id: u32,
    payload: Payload,
) -> Result<SignedEntry, AppError> {
    append_on(db, key, service_id, None, type_id, payload).await
}

/// `append`, on a per-instance chain: `(author, service, instance)` (CHAT.md slice 0 - a
/// room's lane). `None` is every service with one chain per key, which is what `append` is.
pub async fn append_on(
    db: &Db,
    key: &SigningKey,
    service_id: u32,
    instance: Option<[u8; 16]>,
    type_id: u32,
    payload: Payload,
) -> Result<SignedEntry, AppError> {
    let author = key.verifying_key().to_bytes();
    let author_hex = hex::encode(author);

    // Everything from here to the insert is one read-then-write: the seq comes from the chain
    // head, and nobody else may take that seq in between. Held for the signing too, which is
    // cheap next to the two statements it sits between and keeps the guard's scope equal to
    // the invariant's (db.rs, `lock_append`).
    let _appending = db.lock_append().await;

    // A revoked key may read its era; it may not speak. The check is the local tree's own
    // verdict about the SIGNER, at the one place every locally-authored entry passes -
    // without it, a revoked node keeps writing entries the network refuses and its own next
    // sweep evicts, a silent read-only limbo (field-found 2026-07-30; the farewell flow rides
    // this refusal). Unknown stays allowed on purpose: genesis and a just-adopted leaf both
    // write before the local tree can know them. Only an explicit revocation refuses.
    if let Some(root_hex) = db.root() {
        use ringtome_proto::crown::KeyStatus;
        let tree = load_key_tree(db, root_hex).await?;
        match tree.status(&author) {
            KeyStatus::Retired | KeyStatus::Repudiated | KeyStatus::Invalid => {
                return Err(AppError::RevokedSigner(crate::msg!(
                    "record.imaol.this-computers-key-is-no",
                    "this computer's key is no longer part of the persona"
                )));
            }
            KeyStatus::Active | KeyStatus::Unknown => {}
        }
    }

    // Ephemeral services (the inbox tiers) take a different durability deal end to end: their
    // cargo skips the journal, and the one fact that must survive a database catastrophe -
    // where this chain ENDED - lives in the flat-file checkpoint instead (record::heads).
    let ephemeral = crate::net::sync::service_allows_suffix(service_id);

    let chain = (author_hex.clone(), service_id, instance);
    let head = match kept_head(db, &chain) {
        Some(head) => Some(head),
        None => chain_head(db, &author_hex, service_id, instance).await?,
    };
    let (seq, prev_hash, head_claim_ms) = match head {
        Some((head_seq, head_hash, head_ts)) => (head_seq + 1, head_hash, head_ts),
        // The database has no head. For a durable chain that means genesis; for an ephemeral
        // one it might instead mean a REBUILT database (inbox chains were never journaled, so
        // replay could not restore them) - and minting a genesis then would fork this chain
        // against every sibling still holding the old one. The checkpoint remembers: continue
        // from its head, producing a chain whose missing prefix is exactly the shape suffix
        // admission already forgives. Claimed-time clamp restarts at 0, which the max(now)
        // below handles like any cold chain.
        None => match db.ephemeral_head(&author_hex, service_id, instance).filter(|_| ephemeral) {
            Some((ckpt_seq, ckpt_hash)) => (ckpt_seq + 1, ckpt_hash, 0),
            None => (0, ZERO_HASH, 0),
        },
    };

    let entry = Entry {
        v: ENTRY_VERSION,
        entry_type: type_id,
        chain: ChainId { author, service: service_id, instance },
        seq,
        prev_hash,
        // The authoring clamp: our own chain's claimed time never goes backwards, so one write
        // from a fast clock can't out-LWW every later, correctly-stamped write - equal stamps
        // fall through to seq, which is true authoring order (PROJECT_PLAN, Displayed Time vs.
        // Claimed Time).
        timestamp_ms: crate::clock::now_ms().max(head_claim_ms),
        payload,
    };
    let signed = SignedEntry::create(&entry, key)
        .map_err(|e| AppError::Internal(anyhow!("signing entry: {e}")))?;

    // Write-ahead, one of two ways. Durable chains: the journal frame lands (fsynced) before
    // the row does, so journal ⊇ database survives a crash between the two (record::journal);
    // if the seq race below then loses, the loser's frame stays behind - a dead sibling
    // replay's validation gate has to arbitrate. Ephemeral chains: the CHECKPOINT lands first
    // instead - same order, different artifact - and the crash between it and the insert
    // leaves the file ahead by one, which is the phantom-gap shape suffix admission forgives
    // (record::heads has the full asymmetry argument). The cargo itself is deliberately not
    // journaled: notices are forgettable by charter, and journaling a flood's worth of them
    // forever was the one unbounded artifact a stranger could still grow.
    if ephemeral {
        db.checkpoint_ephemeral_head(&author_hex, service_id, instance, seq, signed.hash())
            .context("checkpointing an ephemeral head")
            .map_err(AppError::Internal)?;
    } else {
        db.journal_append(signed.bytes())
            .context("journaling entry")
            .map_err(AppError::Internal)?;
    }

    // Two concurrent appends to one chain race to the same seq; the (author, service,
    // instance, seq) primary key makes the loser fail loudly instead of forking the chain.
    let before = crate::db::entries_mark(db.writes_key(), service_id);
    db.insert_entry(
        service_id,
        "INSERT INTO entries
           (author_pubkey, service, instance, seq, entry_hash, prev_hash, entry_type, timestamp_ms,
            received_at_ms, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        (
            author_hex.as_str(),
            i64::from(service_id),
            crate::db::instance_blob(instance),
            seq as i64,
            signed.hash().as_slice(),
            signed.entry().prev_hash.as_slice(),
            i64::from(type_id),
            signed.entry().timestamp_ms,
            crate::clock::now_ms(),
            signed.bytes(),
        ),
    )
    .await
    .context("storing entry")
    .map_err(AppError::Internal)?;
    keep_head(db, chain, before, (seq, *signed.hash(), signed.entry().timestamp_ms));

    // The chain-heads memo, fed at the source: this signer just became the tip of its chain,
    // and the fact is in hand - re-deriving it later means reopening this encrypted file.
    if let (Some(memo), Some(root)) = (db.memo(), db.root()) {
        if let Err(e) = crate::net::frontier::note_head(
            memo,
            root,
            &author_hex,
            service_id,
            instance,
            seq,
            signed.hash(),
        )
        .await
        {
            tracing::debug!(error = ?e, "noting a chain head failed (sweep reconciles)");
        }
    }

    // Every locally-signed write rings the eager-sync bell (this function is the one funnel:
    // only local writes sign; sync-received entries take the gate path and deliberately ride
    // the lazy tick instead - the relay damping, see net::resync).
    db.nudge_sync();

    Ok(signed)
}

/// Set one field of the identity's public profile: append a `profile-set` entry, then fold it
/// into the materialized view.
pub async fn set_profile_field(
    db: &Db,
    key: &SigningKey,
    field: &str,
    value: &str,
) -> Result<SignedEntry, AppError> {
    let payload = ProfileSet { field: field.to_string(), value: value.to_string() }
        .encode()
        .map_err(|e| {
            AppError::BadRequest(crate::msg!(
                "record.imaol.invalid-profile-field-e",
                "invalid profile field: {e}",
                e = e
            ))
        })?;

    let signed =
        append(db, key, service::PROFILE_PUBLIC, entry_type::PROFILE_SET, Payload::Inline(payload))
            .await?;
    apply_profile_set(db, &signed).await?;
    Ok(signed)
}

/// Publish one relationship's consented bands about a subject: append a `public-edge` entry to
/// this key's follows-public chain. LWW per subject makes the newest statement the published
/// relationship; a statement with no bands is the retraction. WHEN to publish or retract is
/// publish.rs's judgment - this is only the pen.
pub async fn publish_public_edge(
    db: &Db,
    key: &SigningKey,
    subject: &[u8; 32],
    trust: Option<String>,
    interest: Option<String>,
) -> Result<SignedEntry, AppError> {
    let payload = PublicEdge { subject: *subject, trust, interest }
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding public-edge: {e}")))?;
    append(db, key, service::FOLLOWS_PUBLIC, entry_type::PUBLIC_EDGE, Payload::Inline(payload))
        .await
}

/// Share (or withdraw) one document of someone else's: a signed pointer on this persona's own
/// rebroadcast chain (PROJECT_PLAN, Rebroadcast: Pointer Plus Pinned Replica).
///
/// `version` is the head the sharer saw; `None` withdraws. Nothing about the document's content
/// is copied - and there is nowhere here to put it if a caller wanted to, which is deliberate.
pub async fn publish_rebroadcast(
    db: &Db,
    key: &SigningKey,
    author: &[u8; 32],
    doc_id: &[u8; 16],
    version: Option<[u8; 32]>,
) -> Result<SignedEntry, AppError> {
    let payload =
        ringtome_proto::Rebroadcast { author: *author, doc_id: *doc_id, version }.encode();
    append(db, key, service::REBROADCASTS, entry_type::REBROADCAST, Payload::Inline(payload)).await
}

/// One subject's published relationship, as folded from the chains. Empty (both bands absent)
/// means the newest statement was a retraction - readers treat it as "nothing published".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublishedEdge {
    pub trust: Option<String>,
    pub interest: Option<String>,
}

impl PublishedEdge {
    pub fn is_empty(&self) -> bool {
        self.trust.is_none() && self.interest.is_none()
    }
}

/// The LWW stamp every fold in this codebase orders by: claimed timestamp, then seq, then
/// entry hash - the total order The Ordering Contract specifies, spelled once here because
/// `imaol` is where that contract lives (`record::private` and the folds below all use it).
pub(crate) type Stamp = (i64, u64, [u8; 32]);

/// A folded statement with this replica's arrival stamp for the winning entry - local, unsigned,
/// never synced (Displayed Time vs. Claimed Time's receipt bound). The notifications memo orders
/// by it because arrival here is what "new" honestly means on this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedRow {
    pub edge: PublishedEdge,
    /// The winning statement's claimed time: signed, so the same on every computer.
    pub timestamp_ms: i64,
    pub received_at_ms: i64,
}

/// The published relationships: the latest `public-edge` per subject across every key's
/// follows-public chain in this database, LWW on the standard stamp.
///
/// Memo-backed (2026-08-09, replacing a full-chain replay per call): the fold below advances
/// by watermark and writes the `published_edges` view, and this read never folds more than
/// what arrived since it last looked. The replay version was fine while "these chains are
/// tiny" was true, and public-by-default repealed that premise the same day it was written -
/// every dial turn while visible appends a statement, the fold's cost was O(publication
/// history) forever, and it sat on two hot paths (publish::reconcile per ledger refresh,
/// notifications::refresh_from per frontier move). The Data Layer's own rule, applied at
/// last: the fold writes a memo, and reads never fold.
pub async fn published_edges(db: &Db) -> Result<BTreeMap<String, PublishedRow>, AppError> {
    catch_up_published_edges(db).await?;
    // The whole table, kept against its own write count - the fold is its one writer
    // (plans/CACHE.md, Stage 8).
    static KEPT: crate::db::KeptByWrites<std::sync::Arc<BTreeMap<String, PublishedRow>>> =
        crate::db::KeptByWrites::new(&["published_edges"]);
    let stamp = KEPT.stamp(db);
    if let Some(kept) = KEPT.get(db, stamp) {
        return Ok(kept.as_ref().clone());
    }
    let read = read_published_edges(db).await?;
    KEPT.keep(db, stamp, std::sync::Arc::new(read.clone()));
    Ok(read)
}

async fn read_published_edges(db: &Db) -> Result<BTreeMap<String, PublishedRow>, AppError> {
    type Row = (String, Option<String>, Option<String>, i64, i64);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT subject_root, trust, interest, timestamp_ms, received_at_ms FROM published_edges",
            (),
        )
        .await
        .context("reading the published-edges view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .map(|(subject, trust, interest, timestamp_ms, received_at_ms)| {
            let edge = PublishedEdge { trust, interest };
            (subject, PublishedRow { edge, timestamp_ms, received_at_ms })
        })
        .collect())
}

/// Fold new `public-edge` entries into the view. Keyless (the chain is public), so garbage is
/// skipped and nothing ever stalls a watermark - the fold enforces nothing, because chain
/// admission is signatures and hashes only, and a future band word must not wedge anything.
/// Retractions fold to a row with both bands NULL rather than a delete: the row is the LWW
/// tombstone that keeps a resurrected older statement from winning, and readers already treat
/// an empty edge as "nothing published".
async fn catch_up_published_edges(db: &Db) -> Result<(), AppError> {
    let rows = rows_past_watermarks(db, service::FOLLOWS_PUBLIC, entry_type::PUBLIC_EDGE).await?;
    if rows.is_empty() {
        return Ok(());
    }

    let mut advance: BTreeMap<String, u64> = BTreeMap::new();
    for PastWatermark { author: author_hex, bytes, received_at_ms, seq } in
        std::sync::Arc::unwrap_or_clone(rows)
    {
        advance.insert(author_hex, seq as u64);
        let Ok(signed) = SignedEntry::decode(&bytes) else {
            continue;
        };
        let Payload::Inline(payload) = &signed.entry().payload else {
            continue;
        };
        let Ok(edge) = PublicEdge::decode(payload) else {
            continue;
        };
        // The apply_profile_set discipline: compare-and-write is one atomic statement, so
        // concurrent catch-ups and rebuild replays interleave benignly.
        db.execute(
            "INSERT INTO published_edges
               (subject_root, trust, interest, timestamp_ms, seq, entry_hash, received_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(subject_root) DO UPDATE SET
               trust = excluded.trust,
               interest = excluded.interest,
               timestamp_ms = excluded.timestamp_ms,
               seq = excluded.seq,
               entry_hash = excluded.entry_hash,
               received_at_ms = excluded.received_at_ms
             WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
                 > (published_edges.timestamp_ms, published_edges.seq, published_edges.entry_hash)",
            (
                hex::encode(edge.subject),
                edge.trust.as_deref(),
                edge.interest.as_deref(),
                signed.entry().timestamp_ms,
                signed.entry().seq as i64,
                signed.hash().as_slice(),
                received_at_ms,
            ),
        )
        .await
        .context("folding a published edge")
        .map_err(AppError::Internal)?;
    }
    for (author_hex, seq) in advance {
        advance_watermark(db, &author_hex, service::FOLLOWS_PUBLIC, seq).await?;
    }
    Ok(())
}

/// One rebroadcast as a reader sees it: a pointer, plus what it endorsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebroadcastRow {
    /// The ORIGINAL author's root, hex. Never the rebroadcaster - that is the chain's author.
    pub author_root: String,
    pub doc_id: [u8; 16],
    /// The version endorsed at share time. `None` is a folded retraction: the pointer was
    /// withdrawn, and the row survives only as the LWW tombstone.
    pub version_seen: Option<[u8; 32]>,
    /// The winning pointer's claimed time: signed, so the same on every computer.
    pub timestamp_ms: i64,
    pub received_at_ms: i64,
}

impl RebroadcastRow {
    /// A withdrawn share. Readers show nothing for these; the row exists so a resurrected older
    /// pointer cannot win the LWW comparison.
    pub fn is_retracted(&self) -> bool {
        self.version_seen.is_none()
    }
}

/// Everything this persona has rebroadcast: the latest pointer per `(author, doc_id)` across
/// every key's rebroadcast chain, LWW on the standard stamp.
///
/// Memo-backed from birth rather than after the fact - the full-chain audit's rule applied
/// before it could be broken, since a prolific rebroadcaster's chain grows without bound and
/// this read sits behind the feed.
pub async fn rebroadcasts(db: &Db) -> Result<Vec<RebroadcastRow>, AppError> {
    catch_up_rebroadcasts(db).await?;
    // The whole table, kept against its own write count - the fold is its one writer
    // (plans/CACHE.md, Stage 8).
    static KEPT: crate::db::KeptByWrites<std::sync::Arc<Vec<RebroadcastRow>>> =
        crate::db::KeptByWrites::new(&["rebroadcasts"]);
    let stamp = KEPT.stamp(db);
    if let Some(kept) = KEPT.get(db, stamp) {
        return Ok(kept.as_ref().clone());
    }
    let read = read_rebroadcasts(db).await?;
    KEPT.keep(db, stamp, std::sync::Arc::new(read.clone()));
    Ok(read)
}

async fn read_rebroadcasts(db: &Db) -> Result<Vec<RebroadcastRow>, AppError> {
    type Row = (String, Vec<u8>, Option<Vec<u8>>, i64, i64);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT author_root, doc_id, version_seen, timestamp_ms, received_at_ms FROM rebroadcasts
             ORDER BY received_at_ms DESC",
            (),
        )
        .await
        .context("reading the rebroadcasts view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(author_root, doc_id, version_seen, timestamp_ms, received_at_ms)| {
            Some(RebroadcastRow {
                author_root,
                doc_id: doc_id.try_into().ok()?,
                version_seen: match version_seen {
                    None => None,
                    Some(v) => Some(v.try_into().ok()?),
                },
                timestamp_ms,
                received_at_ms,
            })
        })
        .collect())
}

/// Fold new `rebroadcast` entries into the view. Keyless (the chain is public), so garbage is
/// skipped and nothing ever stalls a watermark - the `catch_up_published_edges` discipline, for
/// the same reason: chain admission is signatures and hashes only, and a payload this fold
/// cannot read must never wedge it.
///
/// A retraction folds to a row with `version_seen` NULL rather than a delete, so a resurrected
/// older pointer cannot win by arriving late.
async fn catch_up_rebroadcasts(db: &Db) -> Result<(), AppError> {
    let rows = rows_past_watermarks(db, service::REBROADCASTS, entry_type::REBROADCAST).await?;
    if rows.is_empty() {
        return Ok(());
    }

    let mut advance: BTreeMap<String, u64> = BTreeMap::new();
    for PastWatermark { author: author_hex, bytes, received_at_ms, seq } in
        std::sync::Arc::unwrap_or_clone(rows)
    {
        advance.insert(author_hex, seq as u64);
        let Ok(signed) = SignedEntry::decode(&bytes) else {
            continue;
        };
        let Payload::Inline(payload) = &signed.entry().payload else {
            continue;
        };
        let Ok(pointer) = ringtome_proto::Rebroadcast::decode(payload) else {
            continue;
        };
        db.execute(
            "INSERT INTO rebroadcasts
               (author_root, doc_id, version_seen, timestamp_ms, seq, entry_hash, received_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(author_root, doc_id) DO UPDATE SET
               version_seen = excluded.version_seen,
               timestamp_ms = excluded.timestamp_ms,
               seq = excluded.seq,
               entry_hash = excluded.entry_hash,
               received_at_ms = excluded.received_at_ms
             WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
                 > (rebroadcasts.timestamp_ms, rebroadcasts.seq, rebroadcasts.entry_hash)",
            (
                hex::encode(pointer.author),
                pointer.doc_id.as_slice(),
                pointer.version.as_ref().map(|v| v.as_slice()),
                signed.entry().timestamp_ms,
                signed.entry().seq as i64,
                signed.hash().as_slice(),
                received_at_ms,
            ),
        )
        .await
        .context("folding a rebroadcast")
        .map_err(AppError::Internal)?;
    }
    for (author_hex, seq) in advance {
        advance_watermark(db, &author_hex, service::REBROADCASTS, seq).await?;
    }
    Ok(())
}

/// State one public annotation (PROJECT_PLAN's Public annotations, slice 1): `target` carries `key = value`,
/// or with `present` false no longer does. LWW per (target, key, value) - restating
/// overwrites, never stacks.
pub async fn publish_annotation(
    db: &Db,
    key: &SigningKey,
    annotation: &ringtome_proto::PublicAnnotation,
) -> Result<SignedEntry, AppError> {
    let payload = annotation.encode().map_err(|_| {
        AppError::BadRequest(crate::msg!(
            "record.imaol.annotation-too-long",
            "that label is too long"
        ))
    })?;
    append(
        db,
        key,
        service::ANNOTATIONS_PUBLIC,
        entry_type::PUBLIC_ANNOTATION,
        Payload::Inline(payload),
    )
    .await
}

/// State one moderation list entry (plans/MODERATION.md): `target` is to be blocked or warned
/// about, or with `present` false no longer is. LWW per target - restating overwrites.
pub async fn publish_moderation(
    db: &Db,
    key: &SigningKey,
    entry: &ringtome_proto::ModerationEntry,
) -> Result<SignedEntry, AppError> {
    let payload = entry.encode().map_err(|_| {
        AppError::BadRequest(crate::msg!(
            "record.imaol.moderation-reason-too-long",
            "that reason is too long, because the limit is 512 bytes"
        ))
    })?;
    append(
        db,
        key,
        service::MODERATION_PUBLIC,
        entry_type::MODERATION_ENTRY,
        Payload::Inline(payload),
    )
    .await
}

/// One folded moderation entry, as a reader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModerationRow {
    pub kind: ringtome_proto::ModerationTarget,
    /// The target's key, hex.
    pub target: String,
    pub level: ringtome_proto::ModerationLevel,
    pub reason: String,
    pub present: bool,
    /// The winning statement's claimed time: signed, so the same on every computer.
    pub timestamp_ms: i64,
    /// A picture entry's PDQ fingerprint, hex.
    pub pdq: Option<String>,
}

/// This persona's moderation list, retractions as tombstones, newest first.
pub async fn moderation_entries(db: &Db) -> Result<Vec<ModerationRow>, AppError> {
    catch_up_moderation(db).await?;
    type Row = (i64, String, i64, String, i64, i64, Option<String>);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT target_kind, target, level, reason, present, timestamp_ms, pdq
             FROM moderation_entries ORDER BY timestamp_ms DESC, target",
            (),
        )
        .await
        .context("reading the moderation view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(kind, target, level, reason, present, timestamp_ms, pdq)| {
            Some(ModerationRow {
                kind: ringtome_proto::ModerationTarget::from_code(kind as u64)?,
                target,
                level: ringtome_proto::ModerationLevel::from_code(level as u64)?,
                reason,
                present: present != 0,
                timestamp_ms,
                pdq,
            })
        })
        .collect())
}

/// Fold moderation statements past the watermark - `catch_up_annotations`' twin, keyed by
/// target alone.
async fn catch_up_moderation(db: &Db) -> Result<(), AppError> {
    let rows =
        rows_past_watermarks(db, service::MODERATION_PUBLIC, entry_type::MODERATION_ENTRY).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut advance: BTreeMap<String, u64> = BTreeMap::new();
    for PastWatermark { author: author_hex, bytes, received_at_ms, seq } in
        std::sync::Arc::unwrap_or_clone(rows)
    {
        advance.insert(author_hex, seq as u64);
        let Ok(signed) = SignedEntry::decode(&bytes) else {
            continue;
        };
        let Payload::Inline(payload) = &signed.entry().payload else {
            continue;
        };
        let Ok(m) = ringtome_proto::ModerationEntry::decode(payload) else {
            continue;
        };
        db.execute(
            "INSERT INTO moderation_entries
               (target_kind, target, level, reason, present, timestamp_ms, seq, entry_hash, received_at_ms, pdq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(target_kind, target) DO UPDATE SET
               level = excluded.level,
               pdq = excluded.pdq,
               reason = excluded.reason,
               present = excluded.present,
               timestamp_ms = excluded.timestamp_ms,
               seq = excluded.seq,
               entry_hash = excluded.entry_hash,
               received_at_ms = excluded.received_at_ms
             WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
                 > (moderation_entries.timestamp_ms, moderation_entries.seq, moderation_entries.entry_hash)",
            (
                m.kind.code() as i64,
                hex::encode(m.target),
                m.level.code() as i64,
                m.reason.as_str(),
                i64::from(m.present),
                signed.entry().timestamp_ms,
                signed.entry().seq as i64,
                signed.hash().as_slice(),
                received_at_ms,
                m.pdq.map(hex::encode),
            ),
        )
        .await
        .context("folding a moderation entry")
        .map_err(AppError::Internal)?;
    }
    for (author_hex, seq) in advance {
        advance_watermark(db, &author_hex, service::MODERATION_PUBLIC, seq).await?;
    }
    Ok(())
}

/// One folded annotation statement, as a reader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationRow {
    pub target_author: String,
    pub target_doc: [u8; 16],
    pub key: String,
    pub value: String,
    pub present: bool,
    /// The winning statement's claimed time: signed, so the same on every computer.
    pub timestamp_ms: i64,
    pub received_at_ms: i64,
}

/// Every statement this speaker has folded, retractions as tombstones - the annotations
/// memo's source (PROJECT_PLAN's Public annotations, slice 2), filtered by stamp at the caller.
pub async fn public_annotations(db: &Db) -> Result<Vec<AnnotationRow>, AppError> {
    catch_up_annotations(db).await?;
    // The whole table, kept against its own write count - the fold is its one writer
    // (plans/CACHE.md, Stage 8).
    static KEPT: crate::db::KeptByWrites<std::sync::Arc<Vec<AnnotationRow>>> =
        crate::db::KeptByWrites::new(&["public_annotations"]);
    let stamp = KEPT.stamp(db);
    if let Some(kept) = KEPT.get(db, stamp) {
        return Ok(kept.as_ref().clone());
    }
    let read = read_public_annotations(db).await?;
    KEPT.keep(db, stamp, std::sync::Arc::new(read.clone()));
    Ok(read)
}

async fn read_public_annotations(db: &Db) -> Result<Vec<AnnotationRow>, AppError> {
    type Row = (String, Vec<u8>, String, String, i64, i64, i64);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT target_author, target_doc, key, value, present, timestamp_ms, received_at_ms
             FROM public_annotations ORDER BY received_at_ms, seq",
            (),
        )
        .await
        .context("reading the public annotations view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(target_author, doc, key, value, present, timestamp_ms, received_at_ms)| {
            Some(AnnotationRow {
                target_author,
                target_doc: doc.try_into().ok()?,
                key,
                value,
                present: present != 0,
                timestamp_ms,
                received_at_ms,
            })
        })
        .collect())
}

/// The signed entry behind one PRESENT statement, for serving as a proof (PROJECT_PLAN's Public annotations
/// slice 3): the stored hash resolves through the entries log, so the bytes are the
/// annotator's own, byte for byte.
pub async fn annotation_entry(
    db: &Db,
    target_author: &str,
    target_doc: &[u8; 16],
    key: &str,
    value: &str,
) -> Result<Option<SignedEntry>, AppError> {
    let row: Option<(Vec<u8>, i64)> = db
        .fetch_optional(
            "SELECT entry_hash, present FROM public_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND key = ?3 AND value = ?4",
            (target_author, target_doc.as_slice(), key, value),
        )
        .await
        .context("reading an annotation's entry hash")
        .map_err(AppError::Internal)?;
    let Some((hash, present)) = row else {
        return Ok(None);
    };
    if present == 0 {
        return Ok(None);
    }
    let Ok(hash) = <[u8; 32]>::try_from(hash.as_slice()) else {
        return Ok(None);
    };
    entry_by_hash(db, &hash).await
}

/// The speaker's PRESENT statements about one post, insertion order.
pub async fn annotations_of(
    db: &Db,
    target_author_hex: &str,
    target_doc: &[u8; 16],
) -> Result<Vec<AnnotationRow>, AppError> {
    catch_up_annotations(db).await?;
    Ok(annotation_rows(db, (target_author_hex, target_doc))
        .await?
        .into_iter()
        .filter(|r| r.present)
        .collect())
}

/// The author's PINS (PROJECT_PLAN's Peeks, ruling 11): their own present `pin` statements about
/// their own posts, most recently pinned first, capped at the strip's twenty. Only the author's
/// chain is read - anyone else's `pin` is never a placement on this author's page.
pub async fn pinned_docs(db: &Db, author_hex: &str) -> Result<Vec<[u8; 16]>, AppError> {
    Ok(pins(db).await?.into_iter().filter(|p| p.author == author_hex).map(|p| p.doc_id).collect())
}

/// One of the author's pins: the post it places, whosever it is, and when it was said.
pub struct Pin {
    /// The pinned post's author, hex: the chain's own author for their posts, someone else for
    /// a post this author passed along (Curtis, 2026-09-29: "Pin books, chats, or rebroadcasts").
    pub author: String,
    pub doc_id: [u8; 16],
}

/// Every present `pin` on the author's own chain, most recently pinned first, twenty at most -
/// the whole strip. A pin about someone else's post places it only while the author still
/// passes that post along; the page checks that, not this read.
/// The database is the author's own: every statement in it is theirs.
pub async fn pins(db: &Db) -> Result<Vec<Pin>, AppError> {
    catch_up_annotations(db).await?;
    let rows: Vec<(String, Vec<u8>)> = db
        .fetch_all(
            "SELECT target_author, target_doc FROM public_annotations
             WHERE key = 'pin' AND present = 1
             ORDER BY timestamp_ms DESC, seq DESC LIMIT 20",
            (),
        )
        .await
        .context("reading the author's pins")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(author, d)| {
            Some(Pin { author, doc_id: <[u8; 16]>::try_from(d.as_slice()).ok()? })
        })
        .collect())
}

/// The posts of the author's that hold `path` (webpath.rs), as their path now or as one they
/// were given before - a path, once said, is the author's to give again only to the same post.
/// The database is the author's own: every statement in it is theirs.
pub async fn path_holders(db: &Db, path: &str) -> Result<Vec<[u8; 16]>, AppError> {
    catch_up_annotations(db).await?;
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT DISTINCT target_doc FROM public_annotations
             WHERE key = ?1 AND value = ?2 AND present = 1",
            (crate::webpath::PATH_KEY, path),
        )
        .await
        .context("reading which posts hold a path")
        .map_err(AppError::Internal)?;
    Ok(rows.into_iter().filter_map(|(d,)| <[u8; 16]>::try_from(d.as_slice()).ok()).collect())
}

async fn annotation_rows(
    db: &Db,
    (author, doc): (&str, &[u8; 16]),
) -> Result<Vec<AnnotationRow>, AppError> {
    type Row = (String, Vec<u8>, String, String, i64, i64, i64);
    // One post's statements only, today; the whole-view read arrives with slice 2's memo
    // fold, which is its one consumer.
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT target_author, target_doc, key, value, present, timestamp_ms, received_at_ms
             FROM public_annotations WHERE target_author = ?1 AND target_doc = ?2
             ORDER BY timestamp_ms, seq",
            (author, doc.as_slice()),
        )
        .await
        .context("reading the public annotations view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(target_author, doc, key, value, present, timestamp_ms, received_at_ms)| {
            Some(AnnotationRow {
                target_author,
                target_doc: doc.try_into().ok()?,
                key,
                value,
                present: present != 0,
                timestamp_ms,
                received_at_ms,
            })
        })
        .collect())
}

/// Fold annotation statements past the watermark - `catch_up_rebroadcasts`' twin, keyed
/// four ways instead of two.
async fn catch_up_annotations(db: &Db) -> Result<(), AppError> {
    let rows = rows_past_watermarks(db, service::ANNOTATIONS_PUBLIC, entry_type::PUBLIC_ANNOTATION)
        .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut advance: BTreeMap<String, u64> = BTreeMap::new();
    for PastWatermark { author: author_hex, bytes, received_at_ms, seq } in
        std::sync::Arc::unwrap_or_clone(rows)
    {
        advance.insert(author_hex, seq as u64);
        let Ok(signed) = SignedEntry::decode(&bytes) else {
            continue;
        };
        let Payload::Inline(payload) = &signed.entry().payload else {
            continue;
        };
        let Ok(a) = ringtome_proto::PublicAnnotation::decode(payload) else {
            continue;
        };
        db.execute(
            "INSERT INTO public_annotations
               (target_author, target_doc, key, value, present, timestamp_ms, seq, entry_hash, received_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(target_author, target_doc, key, value) DO UPDATE SET
               present = excluded.present,
               timestamp_ms = excluded.timestamp_ms,
               seq = excluded.seq,
               entry_hash = excluded.entry_hash,
               received_at_ms = excluded.received_at_ms
             WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
                 > (public_annotations.timestamp_ms, public_annotations.seq, public_annotations.entry_hash)",
            (
                hex::encode(a.target_author),
                a.target_doc.as_slice(),
                a.key.as_str(),
                a.value.as_str(),
                i64::from(a.present),
                signed.entry().timestamp_ms,
                signed.entry().seq as i64,
                signed.hash().as_slice(),
                received_at_ms,
            ),
        )
        .await
        .context("folding an annotation")
        .map_err(AppError::Internal)?;
    }
    for (author_hex, seq) in advance {
        advance_watermark(db, &author_hex, service::ANNOTATIONS_PUBLIC, seq).await?;
    }
    Ok(())
}

/// Drop one chain's rows below `floor_seq` - the retention primitive (PROJECT_PLAN, Tiered
/// inbox chains: "most eviction is aging off the floor"). Returns how many rows left.
///
/// **The head must survive, structurally.** If a chain's newest entry were ever pruned, the
/// next `append` would find no head and mint a genesis at seq 0 - a fork with this chain's own
/// history, which every peer still holding it would (correctly) condemn as equivocation. So
/// the floor is clamped to the stored head: a caller asking to prune everything keeps exactly
/// the head, and a chain with no rows is untouchable. The journal deliberately keeps its dead
/// frames (`journal ⊇ database` is the recovery invariant); replay may resurrect pruned rows,
/// and the retention pass simply prunes them again - policy is idempotent where history is not.
pub async fn prune_chain_below(
    db: &Db,
    author_hex: &str,
    service_id: u32,
    instance: Option<[u8; 16]>,
    floor_seq: u64,
) -> Result<u64, AppError> {
    let Some((head_seq, _, _)) = chain_head(db, author_hex, service_id, instance).await? else {
        return Ok(0); // no rows, nothing to prune - and nothing to protect
    };
    let floor = floor_seq.min(head_seq);
    let pruned = db
        .execute(
            "DELETE FROM entries INDEXED BY sqlite_autoindex_entries_1
             WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq < ?4",
            (author_hex, i64::from(service_id), crate::db::instance_blob(instance), floor as i64),
        )
        .await
        .context("pruning a chain prefix")
        .map_err(AppError::Internal)?;
    Ok(pruned)
}

/// How many rows one chain holds. A test instrument (production retention reads
/// [`chain_spans`], one query for the whole service).
#[cfg(test)]
pub(crate) async fn chain_len(db: &Db, author_hex: &str, service_id: u32) -> Result<u64, AppError> {
    let row: Option<(i64,)> = db
        .fetch_optional(
            "SELECT COUNT(*) FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE author_pubkey = ?1 AND service = ?2",
            (author_hex, i64::from(service_id)),
        )
        .await
        .context("measuring a chain")
        .map_err(AppError::Internal)?;
    Ok(row.map(|(n,)| n as u64).unwrap_or(0))
}

/// Every chain on one service: author, instance, head seq, and held row count - the
/// retention pass's worklist, one indexed GROUP BY instead of a query per author.
pub async fn chain_spans(
    db: &Db,
    service_id: u32,
) -> Result<Vec<(String, Option<[u8; 16]>, u64, u64)>, AppError> {
    let rows: Vec<(String, Vec<u8>, i64, i64)> = db
        .fetch_all(
            "SELECT author_pubkey, instance, MAX(seq), COUNT(*) FROM entries
             WHERE service = ?1 GROUP BY author_pubkey, instance",
            (i64::from(service_id),),
        )
        .await
        .context("surveying a service's chains")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .map(|(author, instance, head, len)| {
            (author, crate::db::instance_of(&instance), head as u64, len as u64)
        })
        .collect())
}

/// Fold one `profile-set` entry into the view. Last-writer-wins on `(timestamp_ms, seq,
/// entry_hash)` - the hash makes it a total order, so every replica converges whatever the
/// replay order. The comparison stays inside the upsert's WHERE: a check-then-write has a
/// lost-update window when a rebuild replaying old entries races a live write.
pub(crate) async fn apply_profile_set(db: &Db, signed: &SignedEntry) -> Result<(), AppError> {
    let Payload::Inline(bytes) = &signed.entry().payload else {
        return Err(AppError::Internal(anyhow!("profile-set payload must be inline")));
    };
    let ps = ProfileSet::decode(bytes)
        .map_err(|e| AppError::Internal(anyhow!("undecodable profile-set payload: {e}")))?;

    db.execute(
        "INSERT INTO profile_view (field, value, updated_at_ms, seq, entry_hash)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(field) DO UPDATE SET
           value = excluded.value,
           updated_at_ms = excluded.updated_at_ms,
           seq = excluded.seq,
           entry_hash = excluded.entry_hash
         WHERE (excluded.updated_at_ms, excluded.seq, excluded.entry_hash)
             > (profile_view.updated_at_ms, profile_view.seq, profile_view.entry_hash)",
        (
            ps.field.as_str(),
            ps.value.as_str(),
            signed.entry().timestamp_ms,
            signed.entry().seq as i64,
            signed.hash().as_slice(),
        ),
    )
    .await
    .context("updating profile view")
    .map_err(AppError::Internal)?;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ProfileField {
    pub field: String,
    pub value: String,
    pub updated_at_ms: i64,
}

/// The identity's current public profile, as materialized.
pub async fn get_profile(db: &Db) -> Result<Vec<ProfileField>, AppError> {
    let rows: Vec<(String, String, i64)> = db
        .fetch_all("SELECT field, value, updated_at_ms FROM profile_view ORDER BY field", ())
        .await
        .context("reading profile view")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .map(|(field, value, updated_at_ms)| ProfileField { field, value, updated_at_ms })
        .collect())
}

/// Wipe every materialized view and rebuild it by replaying the entries log, re-validating the
/// full chain as it goes: strict decode, signature, dense seqs, hash links. Returns the number of
/// entries replayed. This is the M1 exit demo and the standing proof that the views are caches,
/// not truth.
///
/// The encrypted views (doc versions, private registers/sets) cannot be refolded here - replay
/// has no epoch keys - so for them rebuild is the *drop* half: clearing the tables and their
/// watermarks makes the next keyed read (`documents::materialize`, `private::materialize_service`)
/// refold the whole log. Drop + replay still holds everywhere; the replay is just deferred to
/// the first reader that can decrypt.
/// Every service that can feed a view - the argument that means "drop everything".
pub(crate) fn every_service() -> std::collections::BTreeSet<u32> {
    [
        service::PROFILE_PUBLIC,
        service::POSTS,
        service::FOLLOWS_PUBLIC,
        service::GENERAL_PRIVATE,
        service::DOCUMENTS_PRIVATE,
        service::DOC_META_PRIVATE,
        service::INBOX_TRUSTED,
        service::INBOX_STRANGER,
        service::REBROADCASTS,
        service::MODERATION_PUBLIC,
    ]
    .into_iter()
    .collect()
}

/// Drop the materialized views that the given services feed, and the watermarks that would
/// otherwise stop them refolding.
///
/// **Which service feeds which view** is the mapping that rots if it lives in anyone's head,
/// so it lives here, once. A service absent from this match feeds no view table (the identity
/// chains: the key tree is computed on demand, never stored).
///
/// Dropping is the whole job. Every view in this codebase refolds itself from a watermark on
/// the next read that wants it (`documents::catch_up`, `private::catch_up`,
/// `catch_up_published_edges`, `inbox::catch_up`) - the one exception is `profile_view`, whose
/// fold happens inline at ingest and therefore has to be replayed by whoever cleared it.
async fn drop_views_fed_by(
    db: &Db,
    services: &std::collections::BTreeSet<u32>,
) -> Result<(), AppError> {
    let touches = |s: u32| services.contains(&s);
    // **A view and its watermarks are dropped together, over every service that feeds it.**
    // Several views are fed by more than one lane - `doc_versions` by the public POSTS lane
    // AND the private one, the private registers by general-private AND doc-meta - and their
    // clears are whole-table. Clearing one of those while resetting only the evicted lane's
    // watermark destroys the OTHER lane's rows and then never refolds them: its watermark
    // still says "already folded", so the content is simply gone until a full rebuild.
    //
    // That is not hypothetical. It shipped in the first cut of this function on 2026-08-10,
    // survived two green CI runs, and was caught by the repudiation-reaches-feeds test, where
    // evicting a device's private chains wiped the public lane's `doc_heads` and the feed
    // retraction then swept an honest post out of its author's own feed as collateral.
    let mut dropped: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    if touches(service::PROFILE_PUBLIC) {
        db.execute("DELETE FROM profile_view", ())
            .await
            .context("clearing profile view")
            .map_err(AppError::Internal)?;
        dropped.insert(service::PROFILE_PUBLIC);
    }
    if touches(service::FOLLOWS_PUBLIC) {
        db.execute("DELETE FROM published_edges", ())
            .await
            .context("clearing the published-edges view")
            .map_err(AppError::Internal)?;
        dropped.insert(service::FOLLOWS_PUBLIC);
    }
    if touches(service::POSTS) || touches(service::DOCUMENTS_PRIVATE) {
        crate::record::documents::clear_view(db).await?;
        // Folded from the POSTS chain by the same pass that folds headers, so it drops with
        // them - the invariant this function exists to keep (a view and its watermarks go
        // together over every service that feeds them).
        db.execute("DELETE FROM public_retractions", ())
            .await
            .context("clearing the public-retractions view")
            .map_err(AppError::Internal)?;
        dropped.insert(service::POSTS);
        dropped.insert(service::DOCUMENTS_PRIVATE);
    }
    if touches(service::GENERAL_PRIVATE) || touches(service::DOC_META_PRIVATE) {
        crate::record::private::clear_view(db).await?;
        dropped.insert(service::GENERAL_PRIVATE);
        dropped.insert(service::DOC_META_PRIVATE);
    }
    if touches(service::INBOX_TRUSTED) || touches(service::INBOX_STRANGER) {
        crate::inbox::clear_view(db).await?;
        dropped.insert(service::INBOX_TRUSTED);
        dropped.insert(service::INBOX_STRANGER);
    }
    if touches(service::REBROADCASTS) {
        db.execute("DELETE FROM rebroadcasts", ())
            .await
            .context("clearing the rebroadcasts view")
            .map_err(AppError::Internal)?;
        dropped.insert(service::REBROADCASTS);
    }
    if touches(service::MODERATION_PUBLIC) {
        db.execute("DELETE FROM moderation_entries", ())
            .await
            .context("clearing the moderation view")
            .map_err(AppError::Internal)?;
        dropped.insert(service::MODERATION_PUBLIC);
    }

    // Exactly the lanes whose rows were just destroyed - so each refolds, and lanes nobody
    // touched keep their progress instead of replaying from genesis.
    for service_id in &dropped {
        db.execute("DELETE FROM view_watermarks WHERE service = ?1", (i64::from(*service_id),))
            .await
            .context("clearing view watermarks")
            .map_err(AppError::Internal)?;
        watermarks_moved(db, Some(*service_id));
    }
    Ok(())
}

/// Views are stale because entries were EVICTED under them (a proven forgery, a revocation's
/// anchored cut) - drop exactly the ones those chains fed, and restore the one view that
/// cannot refold itself.
///
/// This is the ingest path's version of `rebuild_views`, and the difference is the point.
/// `rebuild_views` re-decodes and re-VALIDATES every entry in the log - an ed25519 verification
/// each - which is the right ritual for an operator asking "prove the views are caches", and
/// exactly the wrong thing to hang off a peer-triggered edge: a stranger's revocation would
/// buy a whole-log signature replay (found in the 2026-08-10 full-chain audit). The entries
/// that survive were validated when they were admitted; nothing here needs to re-litigate them.
///
/// The profile replay is bounded by the persona's OWN profile history - a handful of entries,
/// and nothing an attacker can inflate - which is why it is safe to do eagerly.
pub(crate) async fn refold_after_eviction(
    db: &Db,
    services: &std::collections::BTreeSet<u32>,
) -> Result<(), AppError> {
    drop_views_fed_by(db, services).await?;
    if !services.contains(&service::PROFILE_PUBLIC) {
        return Ok(());
    }
    for signed in entries_of_type(db, service::PROFILE_PUBLIC, entry_type::PROFILE_SET).await? {
        apply_profile_set(db, &signed).await?;
    }
    Ok(())
}

pub async fn rebuild_views(db: &Db) -> Result<u64, AppError> {
    drop_views_fed_by(db, &every_service()).await?;

    let rows: Vec<(String, i64, Vec<u8>, Vec<u8>)> = db
        .fetch_all(
            "SELECT author_pubkey, service, instance, bytes FROM entries
             ORDER BY author_pubkey, service, instance, seq",
            (),
        )
        .await
        .context("reading entries log")
        .map_err(AppError::Internal)?;

    let mut prev: Option<SignedEntry> = None;
    let mut prev_chain: Option<(String, i64, Vec<u8>)> = None;
    let mut count = 0u64;

    for (author, svc, instance, bytes) in rows {
        let signed = SignedEntry::decode(&bytes)
            .map_err(|e| AppError::Internal(anyhow!("stored entry fails strict decode: {e}")))?;

        let chain_key = (author, svc, instance);
        let prev_link = if prev_chain.as_ref() == Some(&chain_key) { prev.as_ref() } else { None };
        // A chain STARTING above zero is legal exactly where holders prune by policy: the
        // suffix's first entry is validated standalone (signature; its prev_hash is the
        // commitment to the destroyed prefix), and the walk chains forward from it as normal.
        // Everywhere else, a missing genesis is the corruption this replay exists to catch.
        let suffix_start = prev_link.is_none()
            && signed.entry().seq > 0
            && crate::net::sync::service_allows_suffix(signed.entry().chain.service);
        if suffix_start {
            signed
                .verify()
                .map_err(|e| AppError::Internal(anyhow!("stored suffix head fails: {e}")))?;
        } else {
            ringtome_proto::validate_next(prev_link, &signed)
                .map_err(|e| AppError::Internal(anyhow!("stored chain fails validation: {e}")))?;
        }

        if signed.entry().chain.service == service::PROFILE_PUBLIC
            && signed.entry().entry_type == entry_type::PROFILE_SET
        {
            apply_profile_set(db, &signed).await?;
        }

        prev = Some(signed);
        prev_chain = Some(chain_key);
        count += 1;
    }
    Ok(count)
}

#[derive(Debug, serde::Serialize)]
pub struct StoredEntry {
    /// Which device chain wrote it. Free attribution the old whole-log dump never carried,
    /// and the paging cursor needs it anyway - chains are per key, keys are per device.
    pub author: String,
    pub service: u32,
    /// The chain's instance, hex, for a per-instance chain (CHAT.md slice 0); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub seq: u64,
    pub entry_type: u32,
    pub timestamp_ms: i64,
    /// When this replica first stored the entry - the local upper bound on when it was authored.
    pub received_at_ms: i64,
    pub hash_hex: String,
    pub bytes_hex: String,
}

/// Load and resolve the identity's key tree from its stored identity-public chains. The tree is
/// tiny (design center: 2-5 keys), so recomputing on demand beats maintaining a view.
///
/// Kept on the handle while the identity chain's mark stands (`db::entries_mark`): rebuilt, it
/// read the whole chain and checked every signature on every append, every exchange's membership
/// check and every candidate lookup (plans/CACHE.md, Stage 4). A revocation is an identity entry,
/// so it moves the mark and the next read rebuilds.
pub async fn load_key_tree(db: &Db, root_hex: &str) -> Result<ringtome_proto::Crown, AppError> {
    let at = crate::db::entries_mark(db.writes_key(), service::IDENTITY_PUBLIC);
    if let Some((root, kept_at, crown)) = &*db.crown_memo.lock().expect("crown memo poisoned") {
        if root == root_hex && *kept_at == at {
            return Ok(crown.clone());
        }
    }
    let crown = build_key_tree(db, root_hex).await?;
    *db.crown_memo.lock().expect("crown memo poisoned") =
        Some((root_hex.to_string(), at, crown.clone()));
    Ok(crown)
}

async fn build_key_tree(db: &Db, root_hex: &str) -> Result<ringtome_proto::Crown, AppError> {
    let root = pubkey::require(root_hex, "root pubkey")?;

    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries WHERE service = ?1 ORDER BY author_pubkey, seq",
            (i64::from(service::IDENTITY_PUBLIC),),
        )
        .await
        .context("reading identity chains")
        .map_err(AppError::Internal)?;

    let entries = rows
        .into_iter()
        .map(|(bytes,)| SignedEntry::decode(&bytes))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::Internal(anyhow!("stored identity entry fails decode: {e}")))?;

    ringtome_proto::Crown::build(root, &entries)
        .map_err(|e| AppError::Internal(anyhow!("key tree resolution failed: {e}")))
}

/// Every stored entry of one `(service, entry_type)`, decoded, in `(author, seq)` order - the
/// read path for chain-scanning consumers (the private-chain machinery reads `key-epoch`,
/// `authorize`, and `private-record` entries through this).
/// Services whose whole chain may be read at once, because ceremony bounds them.
///
/// This is a gate, not a hint: `entries_of_type` has no watermark and no limit, so calling it
/// on a content chain is a full replay with no tell. Every caller today is one of these two,
/// and the list is the reason that stays true - a service earns a whole-chain read by being
/// named here, never by default (the `record::private::aad_for_service` discipline).
///
/// - **identity-public**: tiny and security-critical by design, and the authority context has
///   to be read whole to be trusted at all (`Crown::build` linearizes from genesis).
/// - **profile-public**: a handful of `profile-set` entries - name, bio, avatar. Bounded by
///   the persona's OWN ceremony rather than by anything a peer can inflate, which is what
///   makes the eviction refold safe to do eagerly.
fn service_reads_whole(service_id: u32) -> bool {
    service_id == service::IDENTITY_PUBLIC || service_id == service::PROFILE_PUBLIC
}

pub async fn entries_of_type(
    db: &Db,
    service_id: u32,
    type_id: u32,
) -> Result<Vec<SignedEntry>, AppError> {
    if !service_reads_whole(service_id) {
        return Err(AppError::Internal(anyhow!(
            "service {service_id} is not read whole - it has no bound, and a content chain \
             read this way is a silent full replay (record::imaol::service_reads_whole)"
        )));
    }
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries WHERE service = ?1 AND entry_type = ?2
         ORDER BY author_pubkey, seq",
            (i64::from(service_id), i64::from(type_id)),
        )
        .await
        .context("reading entries by type")
        .map_err(AppError::Internal)?;

    rows.into_iter()
        .map(|(bytes,)| {
            SignedEntry::decode(&bytes)
                .map_err(|e| AppError::Internal(anyhow!("stored entry fails decode: {e}")))
        })
        .collect()
}

/// The fold read's two statements, named so the plan test pins the statements that run.
///
/// The next author holding entries of a `(service, entry_type)`, after `?3` - one index seek
/// per author, so finding a type's handful of authors never walks their history.
const FOLD_NEXT_AUTHOR: &str = "SELECT author_pubkey FROM entries
     WHERE service = ?1 AND entry_type = ?2 AND author_pubkey > ?3
     ORDER BY author_pubkey LIMIT 1";
/// One author's entries past a seq, in seq order. `instance = X''` is load-bearing, not a filter:
/// with the instance unpinned Turso chose the primary key `(author, service, instance, seq)`, which
/// cannot bound `seq`, and read the author's whole chain to return nothing (2026-10-06). Every
/// service folded this way has one chain per key; CHAT is the only per-instance service.
const FOLD_PAST_SEQ: &str = "SELECT bytes, received_at_ms, seq FROM entries
     WHERE service = ?1 AND entry_type = ?2 AND author_pubkey = ?3 AND instance = X'' AND seq > ?4
     ORDER BY seq";

/// Every stored entry of one `(service, entry_type)` that each author's view watermark has not
/// yet folded, decoded, in `(author, seq)` order - the catch-up-on-read fetch for the persisted
/// views (`documents::materialize`, `private::materialize_service`). A chain with no watermark row is
/// unfolded from seq 0.
///
/// Seeks, author by author, from each watermark: the cost is the authors plus what is new, never
/// the history. The single statement this replaced compared each row against its author's
/// watermark, so it walked every entry of the type ever held to find, nearly always, none - 280ms
/// a read on a long-drawing persona, once a minute from the balance poll alone (2026-10-06;
/// `fold_read_at_scale` measures both). Separate statements see separate snapshots, which the
/// folds already tolerate: a racing catch-up re-folds idempotently, and the watermark only rises.
pub(crate) async fn entries_past_watermarks(
    db: &Db,
    service_id: u32,
    type_id: u32,
) -> Result<Vec<SignedEntry>, AppError> {
    rows_past_watermarks(db, service_id, type_id)
        .await?
        .iter()
        .map(|row| {
            SignedEntry::decode(&row.bytes)
                .map_err(|e| AppError::Internal(anyhow!("stored entry fails decode: {e}")))
        })
        .collect()
}

/// One stored entry past its chain's watermark, undecoded - for the keyless folds, which skip
/// what will not decode rather than fail on it.
#[derive(Clone)]
pub(crate) struct PastWatermark {
    pub author: String,
    pub bytes: Vec<u8>,
    pub received_at_ms: i64,
    pub seq: i64,
}

/// `entries_past_watermarks`' seeks, the rows raw: every fold read goes through here (the
/// published-edges, rebroadcasts and annotations folds walked their whole history by a
/// LEFT JOIN on the watermark until the 2026-10-07 plan audit).
///
/// The answer depends on two tables only, `entries` and `view_watermarks`, so it is kept on the
/// handle stamped with their write counts (`db::writes_to`, taken before the seeks), and asked
/// again only once either has moved. The seeks cost one statement plus three an author even
/// when nothing is new, and every read pays a catch-up first: a notebook's tree read made about
/// eight of them, 129 statements for an 8-note tree, each waiting its turn on the persona's one
/// connection behind an upload's writes - 6 to 15 s a read (2026-10-13).
pub(crate) async fn rows_past_watermarks(
    db: &Db,
    service_id: u32,
    type_id: u32,
) -> Result<std::sync::Arc<Vec<PastWatermark>>, AppError> {
    let stamp = {
        let memo = db.fold_memo.lock().expect("fold memo poisoned");
        let stamp = (
            crate::db::entries_mark(db.writes_key(), service_id),
            memo.moved.get(&service_id).copied().unwrap_or(0),
        );
        if let Some((at, rows)) = memo.kept.get(&(service_id, type_id)) {
            if *at == stamp {
                return Ok(rows.clone());
            }
        }
        stamp
    };
    let rows = std::sync::Arc::new(seek_past_watermarks(db, service_id, type_id).await?);
    // A long answer is a first fold or a backlog, folded next and so not asked again unchanged;
    // only the short ones - nothing new, or the few a stall holds back - are worth keeping.
    if rows.len() <= FOLD_MEMO_ROWS {
        let mut memo = db.fold_memo.lock().expect("fold memo poisoned");
        memo.kept.insert((service_id, type_id), (stamp, rows.clone()));
    }
    Ok(rows)
}

/// The catch-up's last answers, per `(service, entry_type)`, each stamped with what it was asked
/// under: its service's entries mark (`db::entries_mark` - an upload's doc headers leave the
/// doc-meta and identity answers standing) and its service's watermark moves. Every write to
/// `view_watermarks` is in this file and says which service it moved (`watermarks_moved`), so a
/// fold in one service leaves every other service's answer standing.
#[derive(Default)]
pub(crate) struct FoldMemo {
    kept: std::collections::HashMap<(u32, u32), Kept>,
    moved: std::collections::HashMap<u32, u64>,
}

/// A service's watermarks moved: its kept catch-up answers are stale. Called after the write, so
/// a read that stamped before it can't keep what it found.
fn watermarks_moved(db: &Db, service_id: Option<u32>) {
    let mut memo = db.fold_memo.lock().expect("fold memo poisoned");
    match service_id {
        Some(service_id) => *memo.moved.entry(service_id).or_default() += 1,
        None => {
            memo.kept.clear();
            for moved in memo.moved.values_mut() {
                *moved += 1;
            }
        }
    }
}

/// What a kept answer was asked under: the service's entries mark, its watermark moves.
type FoldStamp = (u64, u64);

/// One kept answer, and what it was asked under.
type Kept = (FoldStamp, std::sync::Arc<Vec<PastWatermark>>);

/// The most rows a kept catch-up answer holds.
const FOLD_MEMO_ROWS: usize = 64;

async fn seek_past_watermarks(
    db: &Db,
    service_id: u32,
    type_id: u32,
) -> Result<Vec<PastWatermark>, AppError> {
    let (svc, ty) = (i64::from(service_id), i64::from(type_id));
    let mut out = Vec::new();
    let mut after = String::new();
    let mut held = db.hold().await;
    loop {
        let author: Option<(String,)> = held
            .fetch_optional(FOLD_NEXT_AUTHOR, (svc, ty, after.as_str()))
            .await
            .context("finding the next author past view watermarks")
            .map_err(AppError::Internal)?;
        let Some((author,)) = author else { break };
        let folded: Option<(i64,)> = held
            .fetch_optional(
                "SELECT folded_seq FROM view_watermarks WHERE author_pubkey = ?1 AND service = ?2",
                (author.as_str(), svc),
            )
            .await
            .context("reading a view watermark")
            .map_err(AppError::Internal)?;
        let rows: Vec<(Vec<u8>, i64, i64)> = held
            .fetch_all(FOLD_PAST_SEQ, (svc, ty, author.as_str(), folded.map_or(-1, |(seq,)| seq)))
            .await
            .context("reading entries past view watermarks")
            .map_err(AppError::Internal)?;
        out.extend(rows.into_iter().map(|(bytes, received_at_ms, seq)| PastWatermark {
            author: author.clone(),
            bytes,
            received_at_ms,
            seq,
        }));
        after = author;
    }
    Ok(out)
}

/// Advance one chain's view watermark, monotonically. The comparison lives inside the upsert's
/// WHERE clause (the `apply_profile_set` discipline): concurrent catch-ups may interleave
/// freely, and the row only ever moves forward - a racing fold that finished earlier can never
/// drag the watermark back.
/// Pull a view watermark DOWN so entries that arrived beneath it get folded (PROJECT_PLAN's Peeks slice
/// 5: a backfill under the follow ceiling lands older seqs than the lane has folded, and
/// "past the watermark" would never see them). The next catch-up re-folds from `below_seq`
/// up - idempotent for what was folded already, and bounded by what is held.
pub(crate) async fn lower_watermark(
    db: &Db,
    author_hex: &str,
    service_id: u32,
    below_seq: i64,
) -> Result<(), AppError> {
    db.execute(
        "UPDATE view_watermarks SET folded_seq = ?3
         WHERE author_pubkey = ?1 AND service = ?2 AND folded_seq > ?3",
        (author_hex, i64::from(service_id), below_seq),
    )
    .await
    .context("lowering view watermark")
    .map_err(AppError::Internal)?;
    watermarks_moved(db, Some(service_id));
    Ok(())
}

pub(crate) async fn advance_watermark(
    db: &Db,
    author_hex: &str,
    service_id: u32,
    folded_seq: u64,
) -> Result<(), AppError> {
    db.execute(
        "INSERT INTO view_watermarks (author_pubkey, service, folded_seq)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(author_pubkey, service) DO UPDATE SET
           folded_seq = excluded.folded_seq
         WHERE excluded.folded_seq > view_watermarks.folded_seq",
        (author_hex, i64::from(service_id), folded_seq as i64),
    )
    .await
    .context("advancing view watermark")
    .map_err(AppError::Internal)?;
    watermarks_moved(db, Some(service_id));
    Ok(())
}

/// Test-only: one chain's stored view watermark - how tests observe that a fold advanced (or
/// deliberately stalled).
#[cfg(test)]
pub(crate) async fn view_watermark(db: &Db, author_hex: &str, service_id: u32) -> Option<i64> {
    db.fetch_optional::<(i64,)>(
        "SELECT folded_seq FROM view_watermarks WHERE author_pubkey = ?1 AND service = ?2",
        (author_hex, i64::from(service_id)),
    )
    .await
    .unwrap()
    .map(|(seq,)| seq)
}

/// Test-only: forget every fold watermark while keeping the folded rows - which forces the next
/// materialize to refold entries over an already-populated view, the exact shape two concurrent
/// catch-ups produce. The idempotence tests pin that this changes nothing.
#[cfg(test)]
pub(crate) async fn reset_watermarks_for_test(db: &Db) {
    db.execute("DELETE FROM view_watermarks", ()).await.unwrap();
    watermarks_moved(db, None);
}

/// Test-only: copy every entry row of one database into another - a second replica that holds
/// the same chains, without standing up the sync path (which is exercised in `net::sync`'s own
/// tests). Raw `entries` SQL is legal here and only here: imaol owns the table.
#[cfg(test)]
pub(crate) async fn clone_entries_for_test(src: &Db, dst: &Db) {
    type Row = (String, i64, Vec<u8>, i64, Vec<u8>, Vec<u8>, i64, i64, i64, Vec<u8>);
    let rows: Vec<Row> = src
        .fetch_all(
            "SELECT author_pubkey, service, instance, seq, entry_hash, prev_hash, entry_type,
                    timestamp_ms, received_at_ms, bytes
             FROM entries",
            (),
        )
        .await
        .unwrap();
    for row in rows {
        dst.execute(
            "INSERT INTO entries
               (author_pubkey, service, instance, seq, entry_hash, prev_hash, entry_type, timestamp_ms,
                received_at_ms, bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            row,
        )
        .await
        .unwrap();
    }
}

/// One page of a service's entries across all authors, newest first by
/// `(timestamp_ms, seq, entry_hash)` - the same total order the LWW views merge by, so paging
/// is stable within one device's same-millisecond bursts and across devices. `before` excludes
/// the cursor and everything after it. Each envelope comes with its local receipt time.
///
/// Deliberately tolerant of incomplete history: nothing here assumes seq 0 is present, which is
/// the read-path posture suffix sync needs (PROJECT_PLAN, Shallow Sync).
#[allow(dead_code)] // consumer: the store's AppendLog, routed in Tier 4S (plan-in-hand)
pub async fn entries_page(
    db: &Db,
    service_id: u32,
    limit: u32,
    before: Option<(i64, u64, [u8; 32])>,
) -> Result<Vec<(SignedEntry, i64)>, AppError> {
    let rows: Vec<(Vec<u8>, i64)> = match before {
        Some((timestamp_ms, seq, hash)) => {
            db.fetch_all(
                "SELECT bytes, received_at_ms FROM entries
             WHERE service = ?1 AND (timestamp_ms, seq, entry_hash) < (?2, ?3, ?4)
             ORDER BY timestamp_ms DESC, seq DESC, entry_hash DESC LIMIT ?5",
                (i64::from(service_id), timestamp_ms, seq as i64, hash.to_vec(), i64::from(limit)),
            )
            .await
        }
        None => {
            db.fetch_all(
                "SELECT bytes, received_at_ms FROM entries
             WHERE service = ?1
             ORDER BY timestamp_ms DESC, seq DESC, entry_hash DESC LIMIT ?2",
                (i64::from(service_id), i64::from(limit)),
            )
            .await
        }
    }
    .context("paging entries")
    .map_err(AppError::Internal)?;

    rows.into_iter()
        .map(|(bytes, received_at_ms)| {
            let signed = SignedEntry::decode(&bytes)
                .map_err(|e| AppError::Internal(anyhow!("stored entry fails decode: {e}")))?;
            Ok((signed, received_at_ms))
        })
        .collect()
}

/// Every chat message this database holds (CHAT.md, slice 2): each CHAT chain, in seq
/// order - bounded by the room budget the retention pass keeps, never a whole history.
pub async fn chat_entries(db: &Db) -> Result<Vec<SignedEntry>, AppError> {
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries WHERE service = ?1 AND entry_type = ?2
             ORDER BY author_pubkey, instance, seq",
            (i64::from(service::CHAT), i64::from(entry_type::CHAT_MESSAGE)),
        )
        .await
        .context("reading the chat chains")
        .map_err(AppError::Internal)?;
    rows.into_iter()
        .map(|(bytes,)| {
            SignedEntry::decode(&bytes)
                .map_err(|e| AppError::Internal(anyhow!("stored chat entry fails decode: {e}")))
        })
        .collect()
}

/// Every entry on this database's group lanes (plans/GROUPS.md): each GROUP chain whole, in seq
/// order - its group entries and the documents posted to the group alike. Whole lanes, never a
/// suffix - the roster's anchors need the history.
pub async fn group_entries(db: &Db) -> Result<Vec<SignedEntry>, AppError> {
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(
            "SELECT bytes FROM entries WHERE service = ?1 ORDER BY author_pubkey, instance, seq",
            (i64::from(service::GROUP),),
        )
        .await
        .context("reading the group lanes")
        .map_err(AppError::Internal)?;
    rows.into_iter()
        .map(|(bytes,)| {
            SignedEntry::decode(&bytes)
                .map_err(|e| AppError::Internal(anyhow!("stored group entry fails decode: {e}")))
        })
        .collect()
}

/// The GROUP entries past what the group memo already holds (roster.rs, ONE_FEED.md slice 1):
/// `held` is each lane's last seq, by `(group id, device key)`, for lanes held unbroken from their
/// start. A chain `held` doesn't name is read whole.
pub async fn group_entries_past(
    db: &Db,
    held: &std::collections::HashMap<(Vec<u8>, Vec<u8>), i64>,
) -> Result<Vec<SignedEntry>, AppError> {
    // Both lanes of a public group (plans/PUBLIC_GROUPS.md): `held` keys a public lane by the
    // fold's name for it, `roster::lane_device`.
    let chains: Vec<(String, i64, Vec<u8>)> = db
        .fetch_all(
            "SELECT DISTINCT author_pubkey, service, instance FROM entries WHERE service IN (?1, ?2)",
            (i64::from(service::GROUP), i64::from(service::GROUP_PUBLIC)),
        )
        .await
        .context("listing the group lanes")
        .map_err(AppError::Internal)?;
    let mut out = Vec::new();
    for (author, svc, instance) in chains {
        let raw: [u8; 32] =
            hex::decode(&author).ok().and_then(|b| b.try_into().ok()).unwrap_or_default();
        let device = crate::roster::lane_device(svc as u32, &raw).to_vec();
        let past = held.get(&(instance.clone(), device)).copied().unwrap_or(-1);
        let rows: Vec<(Vec<u8>,)> = db
            .fetch_all(
                "SELECT bytes FROM entries INDEXED BY sqlite_autoindex_entries_1
                 WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq > ?4
                 ORDER BY seq",
                (author.as_str(), svc, instance, past),
            )
            .await
            .context("reading a group lane")
            .map_err(AppError::Internal)?;
        for (bytes,) in rows {
            out.push(SignedEntry::decode(&bytes).map_err(|e| {
                AppError::Internal(anyhow!("stored group entry fails decode: {e}"))
            })?);
        }
    }
    Ok(out)
}

/// The stored head of every chain a key has written: `(service, instance, seq, head_hash)` -
/// exactly the shape revocation anchors want.
pub async fn chain_heads_for_author(
    db: &Db,
    author_hex: &str,
) -> Result<Vec<(u32, Option<[u8; 16]>, u64, [u8; 32])>, AppError> {
    let rows: Vec<(i64, Vec<u8>, i64, Vec<u8>)> = db
        .fetch_all(
            "SELECT service, instance, seq, entry_hash FROM entries e INDEXED BY sqlite_autoindex_entries_1
         WHERE author_pubkey = ?1
           AND seq = (SELECT MAX(seq) FROM entries INDEXED BY sqlite_autoindex_entries_1
                      WHERE author_pubkey = e.author_pubkey AND service = e.service
                        AND instance = e.instance)",
            (author_hex,),
        )
        .await
        .context("reading chain heads")
        .map_err(AppError::Internal)?;

    rows.into_iter()
        .map(|(svc, instance, seq, hash)| {
            let head_hash: [u8; 32] =
                hash.try_into().map_err(|_| AppError::Internal(anyhow!("corrupt entry hash")))?;
            Ok((svc as u32, crate::db::instance_of(&instance), seq as u64, head_hash))
        })
        .collect()
}

/// Does this database hold any entry at all? The cheap half of what the journal-invariant
/// check used to ask `all_entry_bytes` - which read every entry's BLOB off disk on EVERY
/// database open (so every handle-cache miss) to compute one boolean, on a table that grows
/// with the whole of an identity's history. Measured 2026-08-08 while chasing the test-data
/// generator's latency curve: 150 databases through a 128-slot cache, each miss re-reading
/// the log.
pub async fn entries_are_empty(db: &Db) -> Result<bool, AppError> {
    let row: Option<(i64,)> = db
        .fetch_optional("SELECT 1 FROM entries LIMIT 1", ())
        .await
        .context("probing for stored entries")
        .map_err(AppError::Internal)?;
    Ok(row.is_none())
}

/// How many entries the journal backfill carries in memory at once.
pub const BACKFILL_BATCH: u32 = 256;

/// One page of stored envelope bytes in `(author, service, seq)` order - the primary key, so
/// the walk is an index seek - plus the cursor to continue from, or `None` at the end.
///
/// Paged since 2026-08-10 (the full-chain audit). Its caller is journal backfill, which runs
/// when a database is opened beside an empty journal; the whole-log version held every entry
/// an identity had ever written in memory at once, which is a strange amount of RAM to spend
/// on a recovery path that only ever streams its input straight back out to a file.
///
/// Ephemeral chains are excluded: "the journal never holds inbox cargo" has to be true on
/// every path, and the backfill is the one that would otherwise quietly re-import it.
/// How many entries this database holds, every chain together - the This computer tab's count
/// (plans/SYNC_STATUS.md, piece 5). A walk of the primary key: a page asked for by a person, never
/// a loop's.
pub(crate) async fn entry_count(db: &Db) -> Result<u64, AppError> {
    let (n,): (i64,) = db
        .fetch_one("SELECT COUNT(*) FROM entries", ())
        .await
        .context("counting entries")
        .map_err(AppError::Internal)?;
    Ok(n as u64)
}

/// One stored entry by its hash - the identity every entry has, globally unique because the hash
/// covers the chain id and seq (`entries_by_hash`).
///
/// Lives here because `entries` is this module's table (tests/conventions.rs). The fragment door
/// needs it to hand over a document's header exactly as its author signed it.
pub async fn entry_by_hash(db: &Db, hash: &[u8; 32]) -> Result<Option<SignedEntry>, AppError> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional("SELECT bytes FROM entries WHERE entry_hash = ?1", (hash.to_vec(),))
        .await
        .context("reading an entry by hash")
        .map_err(AppError::Internal)?;
    row.map(|(bytes,)| {
        SignedEntry::decode(&bytes)
            .map_err(|e| AppError::Internal(anyhow!("stored entry fails decode: {e}")))
    })
    .transpose()
}

/// The four seeks that continue a primary-key walk past `cursor`, in key order: later in the
/// same chain, then later chains of the same author and service, of the same author, then later
/// authors. Each pins a prefix of the key and ranges one column, which Turso seeks; the single
/// row-value comparison they replace - `(author_pubkey, service, instance, seq) > (…)` - it does
/// not (0.7 and 0.8.2 alike), so every page walked the table from its first row and paging a
/// whole log was quadratic (the 2026-10-07 plan audit). `INDEXED BY` holds each to the primary
/// key, whose order is the walk's. `{cols}` is the caller's select list.
fn pk_continuations(cols: &str) -> [(String, usize); 4] {
    let tier = |cond: &str, n: usize| {
        (
            format!(
                "SELECT {cols} FROM entries INDEXED BY sqlite_autoindex_entries_1 WHERE {cond}
                 ORDER BY author_pubkey, service, instance, seq LIMIT ?{}",
                n + 1
            ),
            n,
        )
    };
    [
        tier("author_pubkey = ?1 AND service = ?2 AND instance = ?3 AND seq > ?4", 4),
        tier("author_pubkey = ?1 AND service = ?2 AND instance > ?3", 3),
        tier("author_pubkey = ?1 AND service > ?2", 2),
        tier("author_pubkey > ?1", 1),
    ]
}

/// The first chain key, then the next chain key after `(?1, ?2, ?3)` - same author and service,
/// same author, later author - each one seek on the primary key, `LIMIT 1`. Walking chains this
/// way costs a seek per chain, where `SELECT DISTINCT … FROM entries` or a `GROUP BY` over it read
/// every entry the database holds (the 2026-10-07 plan audit).
const FIRST_CHAIN: &str = "SELECT author_pubkey, service, instance FROM entries
     INDEXED BY sqlite_autoindex_entries_1
     ORDER BY author_pubkey, service, instance, seq LIMIT 1";
const NEXT_CHAIN: [(&str, usize); 3] = [
    (
        "SELECT author_pubkey, service, instance FROM entries INDEXED BY sqlite_autoindex_entries_1
         WHERE author_pubkey = ?1 AND service = ?2 AND instance > ?3
         ORDER BY author_pubkey, service, instance, seq LIMIT 1",
        3,
    ),
    (
        "SELECT author_pubkey, service, instance FROM entries INDEXED BY sqlite_autoindex_entries_1
         WHERE author_pubkey = ?1 AND service > ?2
         ORDER BY author_pubkey, service, instance, seq LIMIT 1",
        2,
    ),
    (
        "SELECT author_pubkey, service, instance FROM entries INDEXED BY sqlite_autoindex_entries_1
         WHERE author_pubkey > ?1
         ORDER BY author_pubkey, service, instance, seq LIMIT 1",
        1,
    ),
];

/// Every chain this database holds, `(author, service, instance blob)`, in key order: a seek per
/// chain.
pub(crate) async fn chain_keys(db: &Db) -> anyhow::Result<Vec<(String, i64, Vec<u8>)>> {
    use turso::Value;
    let mut out: Vec<(String, i64, Vec<u8>)> = Vec::new();
    let mut next: Option<(String, i64, Vec<u8>)> =
        db.fetch_optional(FIRST_CHAIN, ()).await.context("finding the first chain")?;
    while let Some(chain) = next.take() {
        let key =
            [Value::Text(chain.0.clone()), Value::Integer(chain.1), Value::Blob(chain.2.clone())];
        for (sql, n) in NEXT_CHAIN {
            next = db
                .fetch_optional(sql, key[..n].to_vec())
                .await
                .context("finding the next chain")?;
            if next.is_some() {
                break;
            }
        }
        out.push(chain);
    }
    Ok(out)
}

/// One chain's floor seq, and its head's seq and hash: two seeks on the primary key, from each
/// end. Named so the plan test pins them.
pub(crate) const CHAIN_FLOOR: &str = "SELECT seq FROM entries INDEXED BY sqlite_autoindex_entries_1
     WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 ORDER BY seq LIMIT 1";
pub(crate) const CHAIN_HEAD: &str =
    "SELECT seq, entry_hash FROM entries INDEXED BY sqlite_autoindex_entries_1
     WHERE author_pubkey = ?1 AND service = ?2 AND instance = ?3 ORDER BY seq DESC LIMIT 1";

/// Up to `limit` rows of `entries` strictly after `cursor` in primary-key order, `cols` selected:
/// the continuations in turn, until the page is full.
async fn rows_after_cursor<T: crate::db::FromRow>(
    db: &Db,
    cols: &str,
    cursor: &EntryCursor,
    limit: i64,
) -> anyhow::Result<Vec<T>> {
    use turso::Value;
    let key = [
        Value::Text(cursor.author.clone()),
        Value::Integer(i64::from(cursor.service)),
        Value::Blob(cursor.instance_blob()),
        Value::Integer(cursor.seq as i64),
    ];
    let mut out: Vec<T> = Vec::new();
    for (sql, n) in pk_continuations(cols) {
        let left = limit - out.len() as i64;
        if left <= 0 {
            break;
        }
        let mut params: Vec<Value> = key[..n].to_vec();
        params.push(Value::Integer(left));
        out.extend(db.fetch_all::<T>(&sql, params).await?);
    }
    Ok(out)
}

/// `entry_bytes_page`'s select list.
const BYTES_PAGE_COLS: &str = "author_pubkey, service, instance, seq, bytes";

pub async fn entry_bytes_page(
    db: &Db,
    limit: u32,
    after: Option<&EntryCursor>,
) -> Result<(Vec<Vec<u8>>, Option<EntryCursor>), AppError> {
    type Row = (String, i64, Vec<u8>, i64, Vec<u8>);
    let rows: Vec<Row> = match after {
        Some(cursor) => rows_after_cursor(db, BYTES_PAGE_COLS, cursor, i64::from(limit)).await,
        None => {
            db.fetch_all(
                "SELECT author_pubkey, service, instance, seq, bytes FROM entries
                 ORDER BY author_pubkey, service, instance, seq LIMIT ?1",
                (i64::from(limit),),
            )
            .await
        }
    }
    .context("reading a page of entry bytes")
    .map_err(AppError::Internal)?;

    // The cursor advances by the last row READ, not the last row kept - filtering ephemeral
    // chains out of the payload must not make the walk step over them and loop forever.
    let next = (rows.len() as u32 == limit)
        .then(|| {
            rows.last().map(|(author, svc, instance, seq, _)| EntryCursor {
                author: author.clone(),
                service: *svc as u32,
                instance: crate::db::instance_of(instance).map(hex::encode),
                seq: *seq as u64,
            })
        })
        .flatten();
    Ok((
        rows.into_iter()
            .filter(|(_, svc, _, _, _)| !crate::net::sync::service_allows_suffix(*svc as u32))
            .map(|(_, _, _, _, bytes)| bytes)
            .collect(),
        next,
    ))
}

/// Row shape of the raw-log query:
/// (author_pubkey, service, instance, seq, entry_type, timestamp_ms, received_at_ms, entry_hash, bytes).
type EntryRow = (String, i64, Vec<u8>, i64, i64, i64, i64, Vec<u8>, Vec<u8>);

/// `list_entries`' select list, `EntryRow`'s shape.
const LIST_COLS: &str = "author_pubkey, service, instance, seq, entry_type, timestamp_ms, \
                         received_at_ms, entry_hash, bytes";

/// The raw log, hex-encoded - the debug/inspect surface (pipe an entry into `ringtome inspect`).
/// Where a page of the raw log stopped: the `entries` primary key, which is also the order
/// this pages in - so the walk is an index seek with no sort, and the cursor is unique by
/// construction (two devices can share a `(service, seq)`; they cannot share this).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EntryCursor {
    pub author: String,
    pub service: u32,
    /// The chain's instance, hex, for a per-instance chain; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub seq: u64,
}

impl EntryCursor {
    /// The instance as the table stores it (`db::instance_blob`).
    pub fn instance_blob(&self) -> Vec<u8> {
        self.instance.as_deref().and_then(|h| hex::decode(h).ok()).unwrap_or_default()
    }
}

/// Default and ceiling for one page of raw entries. Small, because each row carries the
/// entry's whole envelope as hex - the point of this surface is to read bytes, and a hundred
/// of them is already a big response.
pub const ENTRIES_PAGE: u32 = 100;
pub const ENTRIES_PAGE_MAX: u32 = 500;

/// One page of the raw log, in primary-key order, plus one lookahead row so the caller can
/// say whether more exists.
///
/// Paged since 2026-08-10 (the full-chain audit): this used to return the ENTIRE log, hex
/// envelopes and all, out of an HTTP handler - fine at demo scale, ruinous at the tens of
/// thousands of entries this system is built for. It is deliberately explicit about
/// truncation rather than silently capped: an inspection surface that shows the first hundred
/// of fifty thousand and says nothing is worse than one that refuses.
pub async fn list_entries(
    db: &Db,
    limit: u32,
    after: Option<&EntryCursor>,
) -> Result<(Vec<StoredEntry>, bool), AppError> {
    let want = limit.clamp(1, ENTRIES_PAGE_MAX);
    let fetch = i64::from(want) + 1; // the lookahead
    let rows: Vec<EntryRow> = match after {
        Some(cursor) => rows_after_cursor(db, LIST_COLS, cursor, fetch).await,
        None => {
            db.fetch_all(
                "SELECT author_pubkey, service, instance, seq, entry_type, timestamp_ms, received_at_ms,
                        entry_hash, bytes
                 FROM entries ORDER BY author_pubkey, service, instance, seq LIMIT ?1",
                (fetch,),
            )
            .await
        }
    }
    .context("listing entries")
    .map_err(AppError::Internal)?;

    let more = rows.len() as u32 > want;
    Ok((
        rows.into_iter()
            .take(want as usize)
            .map(|(author, svc, instance, seq, ty, ts, received, hash, bytes)| StoredEntry {
                author,
                service: svc as u32,
                instance: crate::db::instance_of(&instance).map(hex::encode),
                seq: seq as u64,
                entry_type: ty as u32,
                timestamp_ms: ts,
                received_at_ms: received,
                hash_hex: hex::encode(hash),
                bytes_hex: hex::encode(bytes),
            })
            .collect(),
        more,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> Db {
        crate::db::test_user_db().await
    }

    fn test_key() -> SigningKey {
        SigningKey::from_bytes(&[3u8; 32])
    }

    #[tokio::test]
    async fn profile_set_and_get_round_trip() {
        let db = test_db().await;
        let key = test_key();

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        set_profile_field(&db, &key, "bio", "purveyor of hats").await.unwrap();

        let profile = get_profile(&db).await.unwrap();
        assert_eq!(profile.len(), 2);
        assert_eq!(profile[1].field, "name");
        assert_eq!(profile[1].value, "Hats Ahoy");
    }

    /// A migration rung's refold (src/migrations.rs, "chains are not migrated; their views
    /// are"): a rung that changes how a view folds names the services feeding it, and the view
    /// comes back from the entries. Lives here rather than beside the ladder because the rung
    /// has to name this module's table. Here the rung wrecks `profile_view` outright - the
    /// harshest version of "the old fold is wrong" - and the refold restores it.
    #[tokio::test]
    async fn a_refold_rung_rebuilds_its_views_from_the_chains() {
        let db = crate::db::test_user_db().await;
        let key = SigningKey::from_bytes(&[5u8; 32]);
        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();

        let mut ladder = crate::migrations::USER.to_vec();
        let top = ladder.last().unwrap().version;
        ladder.push(crate::migrations::Rung {
            version: top + 1,
            name: "9999_wreck_the_profile.sql",
            sql: "DELETE FROM profile_view;",
            refold: &[service::PROFILE_PUBLIC],
        });
        crate::migrations::climb(&db, &ladder, "user").await.unwrap();

        let profile = get_profile(&db).await.unwrap();
        assert_eq!(profile.len(), 1);
        assert_eq!(profile[0].value, "Hats Ahoy");
    }

    #[tokio::test]
    async fn later_write_wins_even_within_one_millisecond() {
        let db = test_db().await;
        let key = test_key();

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        set_profile_field(&db, &key, "name", "Hat Fan").await.unwrap();

        let profile = get_profile(&db).await.unwrap();
        assert_eq!(profile.len(), 1);
        // Same-chain writes tie-break on seq, so the rename wins even if both landed in the same
        // clock millisecond (which, at test speed, they usually do).
        assert_eq!(profile[0].value, "Hat Fan");
    }

    #[tokio::test]
    async fn pruning_drops_the_prefix_and_appends_continue_unbroken() {
        let db = test_db().await;
        let key = test_key();
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        for i in 0..6 {
            append(
                &db,
                &key,
                service::INBOX_STRANGER,
                entry_type::INBOX_NOTICE,
                Payload::Inline(vec![i as u8]),
            )
            .await
            .unwrap();
        }

        let pruned =
            prune_chain_below(&db, &author_hex, service::INBOX_STRANGER, None, 4).await.unwrap();
        assert_eq!(pruned, 4);
        assert_eq!(chain_len(&db, &author_hex, service::INBOX_STRANGER).await.unwrap(), 2);

        // The chain keeps working: the head survived, so the next append links to it rather
        // than minting a fork at genesis.
        let next = append(
            &db,
            &key,
            service::INBOX_STRANGER,
            entry_type::INBOX_NOTICE,
            Payload::Inline(vec![9]),
        )
        .await
        .unwrap();
        assert_eq!(next.entry().seq, 6, "seq continues from the surviving head");
    }

    #[tokio::test]
    async fn the_published_edges_memo_folds_incrementally_and_idempotently() {
        let db = test_db().await;
        let key = test_key();
        let alice = [5u8; 32];

        publish_public_edge(&db, &key, &alice, Some("high".into()), None).await.unwrap();
        let first = published_edges(&db).await.unwrap();
        assert_eq!(first[&hex::encode(alice)].edge.trust.as_deref(), Some("high"));

        // A second read folds nothing (the watermark holds) and answers the same.
        let second = published_edges(&db).await.unwrap();
        assert_eq!(first, second, "a read past the watermark is a no-op");

        // New statements past the watermark fold in; old rows stand.
        let bob = [6u8; 32];
        publish_public_edge(&db, &key, &bob, None, Some("low".into())).await.unwrap();
        publish_public_edge(&db, &key, &alice, Some("max".into()), Some("max".into()))
            .await
            .unwrap();
        let third = published_edges(&db).await.unwrap();
        assert_eq!(third.len(), 2);
        assert_eq!(third[&hex::encode(alice)].edge.trust.as_deref(), Some("max"));
        assert_eq!(third[&hex::encode(bob)].edge.interest.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn a_whole_chain_read_is_refused_on_unbounded_services() {
        // The cop, planted and watched go red (STYLE: a cop that cannot fail is decoration).
        // `entries_of_type` has no watermark and no limit; on a content chain that is a full
        // replay with no tell, so the services it may be used on are named rather than assumed.
        let db = test_db().await;
        for allowed in [service::IDENTITY_PUBLIC, service::PROFILE_PUBLIC] {
            assert!(
                entries_of_type(&db, allowed, entry_type::PROFILE_SET).await.is_ok(),
                "ceremony-bounded chains still read whole"
            );
        }
        for refused in [
            service::POSTS,
            service::DOCUMENTS_PRIVATE,
            service::GENERAL_PRIVATE,
            service::INBOX_STRANGER,
        ] {
            assert!(
                entries_of_type(&db, refused, entry_type::DOC_HEADER).await.is_err(),
                "service {refused} grows without bound and must not be read whole"
            );
        }
    }

    #[tokio::test]
    async fn the_journal_backfill_streams_the_whole_log_in_pages() {
        // Bounded memory on the recovery path: the walk must still visit every durable entry
        // exactly once, and must NOT step over the ephemeral rows it filters out (a cursor
        // advanced by rows kept rather than rows read would loop on an inbox-heavy log).
        let db = test_db().await;
        let key = test_key();
        for i in 0..5 {
            set_profile_field(&db, &key, "name", &format!("n{i}")).await.unwrap();
            append(
                &db,
                &key,
                service::INBOX_STRANGER,
                entry_type::INBOX_NOTICE,
                Payload::Inline(vec![i as u8]),
            )
            .await
            .unwrap();
        }

        let mut streamed: Vec<Vec<u8>> = Vec::new();
        let mut cursor: Option<EntryCursor> = None;
        for _ in 0..20 {
            let (batch, next) = entry_bytes_page(&db, 2, cursor.as_ref()).await.unwrap();
            streamed.extend(batch);
            match next {
                Some(at) => cursor = Some(at),
                None => break,
            }
        }
        assert_eq!(
            streamed.len(),
            5,
            "every durable entry, exactly once - and no inbox cargo, which the journal never holds"
        );
    }

    #[tokio::test]
    async fn the_raw_log_pages_completely_and_says_when_it_stops() {
        // Two devices so the cursor's uniqueness is actually exercised: `(service, seq)` alone
        // collides across authors, and a cursor that collides either skips rows or loops.
        let db = test_db().await;
        let phone = SigningKey::from_bytes(&[3u8; 32]);
        let laptop = SigningKey::from_bytes(&[4u8; 32]);
        for i in 0..4 {
            set_profile_field(&db, &phone, "name", &format!("phone {i}")).await.unwrap();
            set_profile_field(&db, &laptop, "bio", &format!("laptop {i}")).await.unwrap();
        }

        let (whole, more) = list_entries(&db, ENTRIES_PAGE_MAX, None).await.unwrap();
        assert_eq!(whole.len(), 8);
        assert!(!more, "a page that holds everything says so");

        // Walk it three at a time and reassemble.
        let mut walked: Vec<StoredEntry> = Vec::new();
        let mut cursor: Option<EntryCursor> = None;
        for _ in 0..10 {
            let (page, more) = list_entries(&db, 3, cursor.as_ref()).await.unwrap();
            assert!(page.len() <= 3, "the limit is a limit");
            let step = page.last().map(|last| EntryCursor {
                author: last.author.clone(),
                service: last.service,
                instance: last.instance.clone(),
                seq: last.seq,
            });
            walked.extend(page);
            match (more, step) {
                (true, Some(next)) => cursor = Some(next),
                _ => break,
            }
        }
        assert_eq!(
            walked.iter().map(|e| &e.hash_hex).collect::<Vec<_>>(),
            whole.iter().map(|e| &e.hash_hex).collect::<Vec<_>>(),
            "paging visits every entry exactly once, in the same order"
        );
        assert_eq!(
            walked.iter().map(|e| &e.author).collect::<std::collections::BTreeSet<_>>().len(),
            2,
            "and both devices' chains are in there"
        );
    }

    #[tokio::test]
    async fn a_cleared_view_resets_every_lane_that_feeds_it() {
        // The invariant a real bug taught us (see `drop_views_fed_by`): `doc_versions` is fed
        // by BOTH document lanes and cleared whole, so dropping it for one lane must reset the
        // other's watermark too - or that lane's rows are destroyed and never refold, and the
        // feed retraction that follows sweeps honest posts out as collateral.
        let db = test_db().await;
        for svc in [
            service::POSTS,
            service::DOCUMENTS_PRIVATE,
            service::GENERAL_PRIVATE,
            service::DOC_META_PRIVATE,
            service::INBOX_TRUSTED,
            service::INBOX_STRANGER,
            service::PROFILE_PUBLIC,
        ] {
            advance_watermark(&db, "aa", svc, 7).await.unwrap();
        }

        // Evict the PUBLIC document lane only.
        drop_views_fed_by(&db, &[service::POSTS].into_iter().collect()).await.unwrap();

        let left: Vec<(i64,)> =
            db.fetch_all("SELECT service FROM view_watermarks ORDER BY service", ()).await.unwrap();
        let left: Vec<u32> = left.into_iter().map(|(s,)| s as u32).collect();
        assert!(
            !left.contains(&service::POSTS) && !left.contains(&service::DOCUMENTS_PRIVATE),
            "both lanes feeding doc_versions reset together, because the clear took both"
        );
        assert!(
            left.contains(&service::GENERAL_PRIVATE)
                && left.contains(&service::DOC_META_PRIVATE)
                && left.contains(&service::INBOX_TRUSTED)
                && left.contains(&service::INBOX_STRANGER)
                && left.contains(&service::PROFILE_PUBLIC),
            "and every view the eviction never touched keeps its progress: {left:?}"
        );
    }

    #[tokio::test]
    async fn an_eviction_drops_only_the_lanes_it_invalidated() {
        // The ingest path's refold, pinned on both halves: the one view that cannot refold
        // itself (profile) is replayed, and a lane the eviction never touched keeps its view
        // instead of being made to rebuild from genesis.
        let db = test_db().await;
        let key = test_key();
        let alice = [5u8; 32];

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        set_profile_field(&db, &key, "bio", "purveyor of hats").await.unwrap();
        publish_public_edge(&db, &key, &alice, Some("high".into()), None).await.unwrap();
        // Fold the edge into its view so there is something to preserve.
        assert_eq!(published_edges(&db).await.unwrap().len(), 1);

        // A profile-lane eviction: the profile view is rebuilt from the surviving entries...
        refold_after_eviction(&db, &[service::PROFILE_PUBLIC].into_iter().collect()).await.unwrap();
        let profile = get_profile(&db).await.unwrap();
        assert_eq!(profile.len(), 2, "the profile view came back");
        assert_eq!(profile[1].value, "Hats Ahoy");

        // ...and the follows lane, which lost nothing, still holds its row WITHOUT refolding.
        let held: Option<(i64,)> =
            db.fetch_optional("SELECT COUNT(*) FROM published_edges", ()).await.unwrap();
        assert_eq!(held.unwrap().0, 1, "an unrelated lane's view is not collateral damage");

        // And when the follows lane IS the evicted one, its view drops and refolds on read.
        refold_after_eviction(&db, &[service::FOLLOWS_PUBLIC].into_iter().collect()).await.unwrap();
        let after: Option<(i64,)> =
            db.fetch_optional("SELECT COUNT(*) FROM published_edges", ()).await.unwrap();
        assert_eq!(after.unwrap().0, 0, "dropped");
        assert_eq!(
            published_edges(&db).await.unwrap().len(),
            1,
            "and the watermark reset means the next read refolds it"
        );
    }

    #[tokio::test]
    async fn the_memo_survives_a_rebuild() {
        // rebuild_views drops the memo; the next read refolds it whole from the log.
        let db = test_db().await;
        let key = test_key();
        let alice = [5u8; 32];
        publish_public_edge(&db, &key, &alice, Some("medium".into()), None).await.unwrap();
        let before = published_edges(&db).await.unwrap();

        rebuild_views(&db).await.unwrap();
        let after = published_edges(&db).await.unwrap();
        assert_eq!(before, after, "the memo is a cache, and the log is the truth");
    }

    #[tokio::test]
    async fn rebuild_tolerates_a_pruned_inbox_chain() {
        // The latent trap retention left behind: replay validates every chain from genesis,
        // and a pruned inbox chain legitimately starts above zero. Found while memoizing;
        // without the suffix arm in rebuild_views, this test dies with "genesis entry must
        // have seq 0" on the first eviction that triggers a rebuild against a pruned db.
        let db = test_db().await;
        let key = test_key();
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        for i in 0..5 {
            append(
                &db,
                &key,
                service::INBOX_STRANGER,
                entry_type::INBOX_NOTICE,
                Payload::Inline(vec![i as u8]),
            )
            .await
            .unwrap();
        }
        prune_chain_below(&db, &author_hex, service::INBOX_STRANGER, None, 3).await.unwrap();

        let replayed = rebuild_views(&db).await.unwrap();
        assert!(replayed >= 2, "the pruned chain's suffix replays instead of erroring");
    }

    #[tokio::test]
    async fn a_rebuilt_database_continues_an_ephemeral_chain_instead_of_forking_it() {
        // The defused bomb. Inbox cargo is never journaled, so a database rebuild loses those
        // chains - and a device that then minted a genesis would equivocate against its own
        // siblings. The checkpoint file is what remembers; this test is the whole reason it
        // exists.
        let heads_path =
            std::env::temp_dir().join(format!("ringtome-imaol-heads-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&heads_path);
        let heads = crate::record::heads::EphemeralHeads::open(&heads_path).unwrap();

        let db = test_db().await.with_ephemeral_heads(heads.clone());
        let key = test_key();
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        let mut last_hash = [0u8; 32];
        for i in 0..3 {
            let signed = append(
                &db,
                &key,
                service::INBOX_STRANGER,
                entry_type::INBOX_NOTICE,
                Payload::Inline(vec![i as u8]),
            )
            .await
            .unwrap();
            last_hash = *signed.hash();
        }

        // The catastrophe: a fresh database (the rebuild), same checkpoint file.
        let rebuilt = test_db().await.with_ephemeral_heads(heads);
        let continued = append(
            &rebuilt,
            &key,
            service::INBOX_STRANGER,
            entry_type::INBOX_NOTICE,
            Payload::Inline(vec![9]),
        )
        .await
        .unwrap();
        assert_eq!(continued.entry().seq, 3, "continues, never re-genesises");
        assert_eq!(
            continued.entry().prev_hash,
            last_hash,
            "and links onto the exact head the old database held"
        );
        assert_eq!(
            hex::encode(continued.entry().chain.author),
            author_hex,
            "same key, one chain, no fork anywhere"
        );
        let _ = std::fs::remove_file(&heads_path);
    }

    #[tokio::test]
    async fn ephemeral_cargo_never_touches_the_journal() {
        let dir = std::env::temp_dir()
            .join(format!("ringtome-imaol-journal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let journal_path = dir.join("test.jnl");
        let journal = crate::record::journal::Journal::open(&journal_path).unwrap();
        let db = crate::db::test_user_db_with_journal(journal).await;
        let key = test_key();

        let baseline = std::fs::metadata(&journal_path).unwrap().len();
        append(
            &db,
            &key,
            service::INBOX_TRUSTED,
            entry_type::INBOX_NOTICE,
            Payload::Inline(vec![1]),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(&journal_path).unwrap().len(),
            baseline,
            "an inbox transcription writes no journal frame"
        );

        // And a durable chain still does - the exemption is the exception, not a regression.
        set_profile_field(&db, &key, "name", "Journaled").await.unwrap();
        assert!(
            std::fs::metadata(&journal_path).unwrap().len() > baseline,
            "durable writes keep their write-ahead frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pruning_can_never_take_the_head() {
        // The invariant the whole feature hangs on: an emptied chain would re-genesis at seq 0
        // and equivocate with its own history on every peer still holding it.
        let db = test_db().await;
        let key = test_key();
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        for i in 0..3 {
            append(
                &db,
                &key,
                service::INBOX_TRUSTED,
                entry_type::INBOX_NOTICE,
                Payload::Inline(vec![i as u8]),
            )
            .await
            .unwrap();
        }
        // Ask for far more than exists: the floor clamps to the head.
        prune_chain_below(&db, &author_hex, service::INBOX_TRUSTED, None, 9_999).await.unwrap();
        assert_eq!(chain_len(&db, &author_hex, service::INBOX_TRUSTED).await.unwrap(), 1);
        let next = append(
            &db,
            &key,
            service::INBOX_TRUSTED,
            entry_type::INBOX_NOTICE,
            Payload::Inline(vec![7]),
        )
        .await
        .unwrap();
        assert_eq!(next.entry().seq, 3, "no re-genesis, ever");
    }

    #[tokio::test]
    async fn rebroadcasts_fold_latest_per_document_and_keep_the_tombstone() {
        let db = test_db().await;
        let key = test_key();
        let alice = [5u8; 32];
        let doc = [1u8; 16];
        let other = [2u8; 16];

        publish_rebroadcast(&db, &key, &alice, &doc, Some([9u8; 32])).await.unwrap();
        publish_rebroadcast(&db, &key, &alice, &other, Some([8u8; 32])).await.unwrap();
        // The same document again, endorsing a newer version: an update, never a second row.
        publish_rebroadcast(&db, &key, &alice, &doc, Some([7u8; 32])).await.unwrap();

        let rows = rebroadcasts(&db).await.unwrap();
        assert_eq!(rows.len(), 2, "LWW per (author, doc_id) - shares do not stack");
        let doc_row = rows.iter().find(|r| r.doc_id == doc).unwrap();
        assert_eq!(doc_row.version_seen, Some([7u8; 32]), "the newest pointer is the share");
        assert_eq!(doc_row.author_root, hex::encode(alice));
        assert!(!doc_row.is_retracted());

        // Withdrawing keeps the row as a tombstone: a delete would let a resurrected older
        // pointer win the next time the fold saw it.
        publish_rebroadcast(&db, &key, &alice, &doc, None).await.unwrap();
        let rows = rebroadcasts(&db).await.unwrap();
        let doc_row = rows.iter().find(|r| r.doc_id == doc).unwrap();
        assert!(doc_row.is_retracted(), "a withdrawn share renders as nothing");
        assert!(
            rows.iter().any(|r| r.doc_id == other && !r.is_retracted()),
            "withdrawing one share does not touch another"
        );
    }

    /// The property the whole design rests on: a rebroadcast entry carries no content. If a
    /// pointer could ever grow a body, author control would end at the first share.
    #[tokio::test]
    async fn a_rebroadcast_entry_carries_no_content() {
        let db = test_db().await;
        let key = test_key();
        let entry =
            publish_rebroadcast(&db, &key, &[5u8; 32], &[1u8; 16], Some([9u8; 32])).await.unwrap();
        assert!(
            entry.bytes().len() < 400,
            "a pointer entry is small by construction; {} bytes suggests something got copied \
             into it",
            entry.bytes().len()
        );
    }

    #[tokio::test]
    async fn published_edges_fold_latest_per_subject_and_honor_retraction() {
        let db = test_db().await;
        let key = test_key();
        let alice = [5u8; 32];
        let bob = [6u8; 32];

        publish_public_edge(&db, &key, &alice, Some("high".into()), Some("medium".into()))
            .await
            .unwrap();
        publish_public_edge(&db, &key, &bob, None, Some("low".into())).await.unwrap();
        // Alice again: the newer statement IS the published relationship.
        publish_public_edge(&db, &key, &alice, Some("max".into()), Some("max".into()))
            .await
            .unwrap();
        // Bob retracted: folds to an empty edge, which readers treat as nothing published.
        publish_public_edge(&db, &key, &bob, None, None).await.unwrap();

        let published = published_edges(&db).await.unwrap();
        assert_eq!(published.len(), 2);
        let a = &published[&hex::encode(alice)];
        assert_eq!(a.edge.trust.as_deref(), Some("max"));
        assert_eq!(a.edge.interest.as_deref(), Some("max"));
        assert!(a.received_at_ms > 0, "the fold carries this replica's arrival stamp");
        assert!(published[&hex::encode(bob)].edge.is_empty(), "a retraction folds to empty");
    }

    #[tokio::test]
    async fn a_fast_clock_cannot_wedge_the_lww_register() {
        // The footgun the authoring clamp exists for: an entry stamped by a fast clock (here,
        // a year ahead) would out-LWW every later, correctly-stamped write until reality caught
        // up. The clamp stamps successors at max(now, chain head's claim), so the tie falls
        // through to seq - true authoring order - and the rename wins immediately.
        let db = test_db().await;
        let key = test_key();

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        let year_ahead = crate::clock::now_ms() + 365 * 24 * 60 * 60 * 1000;
        db.execute("UPDATE entries SET timestamp_ms = ?1", (year_ahead,)).await.unwrap();
        db.execute("UPDATE profile_view SET updated_at_ms = ?1", (year_ahead,)).await.unwrap();

        let renamed = set_profile_field(&db, &key, "name", "Hat Fan").await.unwrap();
        assert_eq!(
            renamed.entry().timestamp_ms,
            year_ahead,
            "the successor is clamped up to the head's claim, never below it"
        );
        let profile = get_profile(&db).await.unwrap();
        assert_eq!(profile[0].value, "Hat Fan", "the later write wins despite the fast clock");
    }

    #[tokio::test]
    async fn entries_carry_a_local_receipt_time() {
        let db = test_db().await;
        let key = test_key();

        let before = crate::clock::now_ms();
        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        let after = crate::clock::now_ms();

        let (entries, _) = list_entries(&db, ENTRIES_PAGE, None).await.unwrap();
        assert!(
            (before..=after).contains(&entries[0].received_at_ms),
            "received_at_ms is this replica's own storage moment"
        );
    }

    #[tokio::test]
    async fn chains_are_dense_and_linked() {
        let db = test_db().await;
        let key = test_key();

        let e0 = set_profile_field(&db, &key, "name", "a").await.unwrap();
        let e1 = set_profile_field(&db, &key, "name", "b").await.unwrap();

        assert_eq!(e0.entry().seq, 0);
        assert_eq!(e0.entry().prev_hash, ZERO_HASH);
        assert_eq!(e1.entry().seq, 1);
        assert_eq!(e1.entry().prev_hash, *e0.hash());
    }

    #[tokio::test]
    async fn entries_page_tolerates_a_missing_history_prefix() {
        // The suffix-sync posture at the read path: a replica holding only the tail of a chain
        // (a suffix-holding node simply never receives the early entries) pages what it holds.
        let db = test_db().await;
        let key = test_key();
        for n in 0..4u8 {
            append(&db, &key, service::POSTS, entry_type::POST, Payload::Inline(vec![0xa0, n]))
                .await
                .unwrap();
        }
        db.execute(
            "DELETE FROM entries WHERE service = ?1 AND seq < 2",
            (i64::from(service::POSTS),),
        )
        .await
        .unwrap();

        let page = entries_page(&db, service::POSTS, 10, None).await.unwrap();
        let seqs: Vec<u64> = page.iter().map(|(signed, _)| signed.entry().seq).collect();
        assert_eq!(seqs, vec![3, 2], "newest first, no complaint about the absent prefix");
    }

    #[tokio::test]
    async fn rebuild_reproduces_the_same_view() {
        let db = test_db().await;
        let key = test_key();

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();
        set_profile_field(&db, &key, "bio", "purveyor of hats").await.unwrap();
        set_profile_field(&db, &key, "name", "Hat Fan").await.unwrap();

        let before = get_profile(&db).await.unwrap();

        db.execute("UPDATE profile_view SET value = 'CLOBBERED'", ()).await.unwrap();
        let replayed = rebuild_views(&db).await.unwrap();
        assert_eq!(replayed, 3);

        let after = get_profile(&db).await.unwrap();
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(after.iter()) {
            assert_eq!((&b.field, &b.value), (&a.field, &a.value));
        }
    }

    #[tokio::test]
    async fn rebuild_detects_a_tampered_log() {
        let db = test_db().await;
        let key = test_key();

        set_profile_field(&db, &key, "name", "Hats Ahoy").await.unwrap();

        let (bytes,): (Vec<u8>,) =
            db.fetch_one("SELECT bytes FROM entries LIMIT 1", ()).await.unwrap();
        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        db.execute("UPDATE entries SET bytes = ?1", (tampered,)).await.unwrap();

        assert!(rebuild_views(&db).await.is_err());
    }

    /// The fold path's reads SEEK, never scan. `entries_of_type` (every store open, epoch keys)
    /// asks "(service, entry_type), in (author, seq) order"; `rows_past_watermarks` (every
    /// fold: private, document, inbox, edges, shares, annotations) asks for the next author, then that author's entries past a
    /// seq - against a table that grows with everything the identity ever writes. Before
    /// `entries_by_service_type` (2026-08-08) the plan was a raw `SCAN entries`, blobs and all,
    /// plus a sorter. And using the index is not enough: until 2026-10-06 the watermark read
    /// used it from the top of the type and walked every row to the end, so the seeks must
    /// START at their bound - `author_pubkey>?` and `seq>?` in the plan. A scan over test-sized
    /// data is fast, so nothing else in the suite would notice either regression. Hence plan
    /// assertions rather than timing ones: they fail on the shape, not on how slow the machine
    /// felt today (`fold_read_at_scale` is the timing, by name).
    #[tokio::test]
    async fn the_fold_path_reads_seek_and_never_scan() {
        let db = crate::db::test_user_db().await;
        let author = "aa".repeat(32);
        for (sql, bound) in [
            (
                "SELECT bytes FROM entries WHERE service = ?1 AND entry_type = ?2
                 ORDER BY author_pubkey, seq",
                None,
            ),
            (FOLD_NEXT_AUTHOR, Some("author_pubkey>?")),
            (FOLD_PAST_SEQ, Some("seq>?")),
        ] {
            let explain = format!("EXPLAIN QUERY PLAN {sql}");
            let rows: Vec<(i64, i64, i64, String)> = match bound {
                None => db.fetch_all(&explain, (5i64, 6i64)).await,
                Some("seq>?") => db.fetch_all(&explain, (5i64, 6i64, author.as_str(), 9i64)).await,
                Some(_) => db.fetch_all(&explain, (5i64, 6i64, author.as_str())).await,
            }
            .unwrap();
            let plan: String =
                rows.iter().map(|(_, _, _, d)| d.as_str()).collect::<Vec<_>>().join(" | ");
            assert!(
                plan.contains("entries_by_service_type"),
                "the fold read must use its index, got: {plan}"
            );
            assert!(
                !plan.contains("SCAN entries"),
                "and must not fall back to a table scan, got: {plan}"
            );
            assert!(
                !plan.contains("USE TEMP B-TREE FOR ORDER BY") && !plan.contains("USE SORTER"),
                "the index supplies (author, seq) order, so no sorter should appear: {plan}"
            );
            if let Some(bound) = bound {
                assert!(
                    plan.contains(bound),
                    "the seek must start at its bound ({bound}), not walk to it, got: {plan}"
                );
            }
        }
    }

    /// The timing check behind the scratch node's 280ms catch-up reads (2026-10-06): one
    /// persona's notes chain grown by doubling to 65,536 headers, ALL folded (watermark at the
    /// tip), on an encrypted on-disk database like production's - so every read returns
    /// nothing, and its cost is pure walk. Per size: the single-statement fold read this
    /// replaced (which grew linearly - 2ms at 1,024, 161ms at 65,536, debug build) beside
    /// `entries_past_watermarks` as it is now, which should hold flat. Ignored in the suite -
    /// it measures, it does not judge; run it by name.
    #[tokio::test]
    #[ignore]
    async fn fold_read_at_scale() {
        let dir = std::env::temp_dir().join(format!("ringtome-foldread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let keystore = crate::keystore::Keystore::load(&dir).unwrap();
        let db = crate::db::open_database(&dir.join("foldread.db"), &keystore).await.unwrap();
        crate::migrations::climb(&db, crate::migrations::USER, "user").await.unwrap();

        let author = "aa".repeat(32);
        let svc = i64::from(service::DOCUMENTS_PRIVATE);
        let ty = i64::from(entry_type::DOC_HEADER);
        // A header envelope's rough size; the bytes are never decoded, nothing is returned.
        db.execute(
            "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash, prev_hash,
                                  entry_type, timestamp_ms, received_at_ms, bytes)
             VALUES (?1, ?2, X'', 0, randomblob(32), zeroblob(32), ?3, 0, 0, randomblob(400))",
            (author.as_str(), svc, ty),
        )
        .await
        .unwrap();
        let replaced = "SELECT bytes FROM entries e
         WHERE service = ?1 AND entry_type = ?2
           AND seq > COALESCE((SELECT folded_seq FROM view_watermarks w
                               WHERE w.author_pubkey = e.author_pubkey
                                 AND w.service = e.service), -1)
         ORDER BY author_pubkey, seq";

        fn median(mut times: Vec<f64>) -> f64 {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        }
        for k in 0..16 {
            db.execute(
                &format!(
                    "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash,
                                          prev_hash, entry_type, timestamp_ms, received_at_ms, bytes)
                     SELECT author_pubkey, service, instance, seq + {}, randomblob(32), prev_hash,
                            entry_type, timestamp_ms, received_at_ms, randomblob(400)
                     FROM entries",
                    1_i64 << k
                ),
                (),
            )
            .await
            .unwrap();
            let held = 1_i64 << (k + 1);
            if held < 1024 {
                continue;
            }
            advance_watermark(&db, &author, service::DOCUMENTS_PRIVATE, (held - 1) as u64)
                .await
                .unwrap();
            db.checkpoint().await.unwrap();
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for _ in 0..7 {
                let t = std::time::Instant::now();
                let rows: Vec<(Vec<u8>,)> = db.fetch_all(replaced, (svc, ty)).await.unwrap();
                before.push(t.elapsed().as_secs_f64() * 1000.0);
                assert!(rows.is_empty(), "sanity: everything is folded");
                let t = std::time::Instant::now();
                let fresh = entries_past_watermarks(
                    &db,
                    service::DOCUMENTS_PRIVATE,
                    entry_type::DOC_HEADER,
                )
                .await
                .unwrap();
                after.push(t.elapsed().as_secs_f64() * 1000.0);
                assert!(fresh.is_empty(), "sanity: everything is folded");
            }
            eprintln!(
                "held {held:>6}: replaced read {:>8.2}ms | entries_past_watermarks {:>6.2}ms",
                median(before),
                median(after),
            );
        }
        drop(db);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The raw log's continuations SEEK: each pins a prefix of the primary key and starts at
    /// its range. The row-value cursor they replaced planned as a walk from the table's first
    /// row on every page (2026-10-07) - and a scan over test-sized data is fast, so the shape
    /// is asserted, not the time (`raw_log_paging_at_scale` is the timing, by name).
    #[tokio::test]
    async fn the_raw_log_continuations_seek() {
        let db = test_db().await;
        for ((sql, n), bound) in pk_continuations(BYTES_PAGE_COLS).into_iter().zip([
            "author_pubkey=? AND service=? AND instance=? AND seq>?",
            "author_pubkey=? AND service=? AND instance>?",
            "author_pubkey=? AND service>?",
            "author_pubkey>?",
        ]) {
            let mut params: Vec<turso::Value> = vec![
                turso::Value::Text("a".into()),
                turso::Value::Integer(1),
                turso::Value::Blob(vec![]),
                turso::Value::Integer(0),
            ][..n]
                .to_vec();
            params.push(turso::Value::Integer(10));
            let rows: Vec<(i64, i64, i64, String)> =
                db.fetch_all(&format!("EXPLAIN QUERY PLAN {sql}"), params).await.unwrap();
            let plan: String =
                rows.iter().map(|(_, _, _, d)| d.as_str()).collect::<Vec<_>>().join(" | ");
            assert!(
                plan.contains(&format!("sqlite_autoindex_entries_1 ({bound})")),
                "the continuation must seek from its bound ({bound}), got: {plan}"
            );
            assert!(!plan.contains("SORTER"), "the key supplies the order, got: {plan}");
        }
    }

    /// Paging the raw log by the continuations visits every row once, in primary-key order,
    /// across every kind of boundary a page can end on: within a chain, between instances,
    /// between services, between authors.
    #[tokio::test]
    async fn the_raw_log_pages_across_every_boundary() {
        let db = test_db().await;
        let mut n = 0u8;
        for author in ["aa", "bb"] {
            // A per-instance chain's instance is a room id: sixteen bytes (`db::instance_of`).
            for (svc, instances) in [(1i64, vec![vec![]]), (13, vec![vec![1u8; 16], vec![2u8; 16]])]
            {
                for instance in instances {
                    for seq in 0..3i64 {
                        n += 1;
                        db.execute(
                            "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash,
                                                  prev_hash, entry_type, timestamp_ms, received_at_ms, bytes)
                             VALUES (?1, ?2, ?3, ?4, ?5, X'', 0, 0, 0, X'00')",
                            (author, svc, instance.clone(), seq, vec![n]),
                        )
                        .await
                        .unwrap();
                    }
                }
            }
        }
        let whole: Vec<(String, i64, Vec<u8>, i64)> = db
            .fetch_all(
                "SELECT author_pubkey, service, instance, seq FROM entries
                 ORDER BY author_pubkey, service, instance, seq",
                (),
            )
            .await
            .unwrap();
        assert_eq!(whole.len(), 18);
        for page in [1u32, 2, 4, 5, 17] {
            let mut seen = Vec::new();
            let mut after: Option<EntryCursor> = None;
            loop {
                let (items, more) = list_entries(&db, page, after.as_ref()).await.unwrap();
                seen.extend(items.iter().map(|e| {
                    (
                        e.author.clone(),
                        i64::from(e.service),
                        e.instance.as_deref().map(|h| hex::decode(h).unwrap()).unwrap_or_default(),
                        e.seq as i64,
                    )
                }));
                if !more {
                    break;
                }
                let last = items.last().unwrap();
                after = Some(EntryCursor {
                    author: last.author.clone(),
                    service: last.service,
                    instance: last.instance.clone(),
                    seq: last.seq,
                });
            }
            assert_eq!(seen, whole, "pages of {page} walk the whole log once, in key order");
        }
    }

    /// The timing behind the fix (2026-10-07): one chain walked to its end in pages of
    /// `BACKFILL_BATCH` - the row-value cursor this replaced beside the continuations. Encrypted on
    /// disk, like production; `RAW_LOG_DOUBLINGS` sizes it (2^n entries, default 16). Debug build,
    /// that day: 4,096 entries 9.6 ms against 3.6; 16,384, 81 against 16; 32,768, 275 against 38;
    /// 65,536, 993 against 81 - quadratic against linear. Ignored in the suite - it measures, it
    /// does not judge; run it by name.
    #[tokio::test]
    #[ignore]
    async fn raw_log_paging_at_scale() {
        let dir = std::env::temp_dir().join(format!("ringtome-rawlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let keystore = crate::keystore::Keystore::load(&dir).unwrap();
        let db = crate::db::open_database(&dir.join("rawlog.db"), &keystore).await.unwrap();
        crate::migrations::climb(&db, crate::migrations::USER, "user").await.unwrap();
        db.execute(
            "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash, prev_hash,
                                  entry_type, timestamp_ms, received_at_ms, bytes)
             VALUES (?1, 1, X'', 0, randomblob(32), zeroblob(32), 1, 0, 0, randomblob(400))",
            ("aa".repeat(32),),
        )
        .await
        .unwrap();
        let doublings: u32 =
            std::env::var("RAW_LOG_DOUBLINGS").ok().and_then(|v| v.parse().ok()).unwrap_or(16);
        for k in 0..doublings {
            db.execute(
                &format!(
                    "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash,
                                          prev_hash, entry_type, timestamp_ms, received_at_ms, bytes)
                     SELECT author_pubkey, service, instance, seq + {}, randomblob(32), prev_hash,
                            entry_type, timestamp_ms, received_at_ms, randomblob(400)
                     FROM entries",
                    1_i64 << k
                ),
                (),
            )
            .await
            .unwrap();
        }
        db.checkpoint().await.unwrap();
        let replaced = "SELECT author_pubkey, service, instance, seq, bytes FROM entries
             WHERE (author_pubkey, service, instance, seq) > (?1, ?2, ?3, ?4)
             ORDER BY author_pubkey, service, instance, seq LIMIT ?5";
        type Row = (String, i64, Vec<u8>, i64, Vec<u8>);
        let start = EntryCursor { author: "aa".repeat(32), service: 1, instance: None, seq: 0 };
        let t = std::time::Instant::now();
        let mut cursor = start.clone();
        let mut walked = 0;
        loop {
            let rows: Vec<Row> = db
                .fetch_all(
                    replaced,
                    (
                        cursor.author.as_str(),
                        i64::from(cursor.service),
                        cursor.instance_blob(),
                        cursor.seq as i64,
                        i64::from(BACKFILL_BATCH),
                    ),
                )
                .await
                .unwrap();
            walked += rows.len();
            let Some(last) = rows.last() else { break };
            assert!(last.3 as u64 > cursor.seq, "the row-value cursor must move forward");
            cursor.seq = last.3 as u64;
        }
        let before = t.elapsed();
        let t = std::time::Instant::now();
        let mut after = Some(start);
        let mut walked_now = 0;
        while let Some(c) = after.take() {
            let (batch, next) = entry_bytes_page(&db, BACKFILL_BATCH, Some(&c)).await.unwrap();
            walked_now += batch.len();
            after = next;
        }
        let now = t.elapsed();
        assert_eq!(walked, walked_now, "sanity: both walks read the same rows");
        eprintln!(
            "walked {walked} entries in pages of {BACKFILL_BATCH}: row-value cursor {before:?} | continuations {now:?}"
        );
        drop(db);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Finding chains is a seek apiece, and a chain's ends are a seek from each end: none of the
    /// reads behind `sync::chain_ranges` and the missing-entries plan walks the log any more.
    #[tokio::test]
    async fn the_chain_reads_seek() {
        let db = test_db().await;
        let key: [turso::Value; 3] =
            [turso::Value::Text("a".into()), turso::Value::Integer(1), turso::Value::Blob(vec![])];
        let mut checks: Vec<(String, Vec<turso::Value>, &str)> =
            vec![(FIRST_CHAIN.into(), vec![], "")];
        for ((sql, n), bound) in NEXT_CHAIN.into_iter().zip([
            "author_pubkey=? AND service=? AND instance>?",
            "author_pubkey=? AND service>?",
            "author_pubkey>?",
        ]) {
            checks.push((sql.into(), key[..n].to_vec(), bound));
        }
        for sql in [CHAIN_FLOOR, CHAIN_HEAD] {
            checks.push((sql.into(), key.to_vec(), "author_pubkey=? AND service=? AND instance=?"));
        }
        for (sql, params, bound) in checks {
            let rows: Vec<(i64, i64, i64, String)> =
                db.fetch_all(&format!("EXPLAIN QUERY PLAN {sql}"), params).await.unwrap();
            let plan = rows.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
            assert!(plan.contains("sqlite_autoindex_entries_1"), "the primary key, got: {plan}");
            assert!(plan.contains(bound), "seeking from {bound}, got: {plan}");
            assert!(!plan.contains("SORTER"), "the key supplies the order, got: {plan}");
        }
    }

    /// `chain_keys` finds every chain once, in key order: authors, services, a per-instance
    /// service's rooms.
    #[tokio::test]
    async fn chain_keys_finds_every_chain() {
        let db = test_db().await;
        let mut n = 0u8;
        let mut want = Vec::new();
        for author in ["aa", "bb"] {
            for (svc, instance) in
                [(1i64, vec![]), (2, vec![]), (13, vec![1u8; 16]), (13, vec![2u8; 16])]
            {
                want.push((author.to_string(), svc, instance.clone()));
                for seq in 0..3i64 {
                    n += 1;
                    db.execute(
                        "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash,
                                              prev_hash, entry_type, timestamp_ms, received_at_ms, bytes)
                         VALUES (?1, ?2, ?3, ?4, ?5, X'', 0, 0, 0, X'00')",
                        (author, svc, instance.clone(), seq, vec![n]),
                    )
                    .await
                    .unwrap();
                }
            }
        }
        assert_eq!(chain_keys(&db).await.unwrap(), want);
        assert!(chain_keys(&test_db().await).await.unwrap().is_empty(), "an empty log, no chains");
    }

    /// Statements a future runs, by the tally the request log keeps.
    async fn statements<T>(f: impl std::future::Future<Output = T>) -> (T, u64) {
        let tally = std::sync::Arc::new(std::sync::Mutex::new(crate::db::DbTally::default()));
        let out = crate::db::DB_TALLY.scope(tally.clone(), f).await;
        let n = tally.lock().unwrap().statements;
        (out, n)
    }

    async fn rebroadcast(db: &Db, key: &SigningKey, n: u8) -> SignedEntry {
        append(db, key, service::REBROADCASTS, entry_type::REBROADCAST, Payload::Inline(vec![n]))
            .await
            .unwrap()
    }

    /// Back-to-back appends chain from the head the last one left, without asking the database
    /// for it (2026-10-13: the asking held a busy persona's connection 330-505 ms an append).
    #[tokio::test]
    async fn back_to_back_appends_chain_without_asking_for_the_head() {
        let db = test_db().await;
        let key = test_key();
        let (first, asked) = statements(rebroadcast(&db, &key, 0)).await;
        let (second, kept) = statements(rebroadcast(&db, &key, 1)).await;
        let third = rebroadcast(&db, &key, 2).await;
        assert_eq!((second.entry().seq, third.entry().seq), (1, 2));
        assert_eq!(second.entry().prev_hash, *first.hash());
        assert_eq!(third.entry().prev_hash, *second.hash());
        assert_eq!(asked, kept + 1, "the first append on a handle asks; the next doesn't");
    }

    /// Any other write to `entries` - here a row landing as sync would land it - and the next
    /// append asks again, and continues from what's there.
    #[tokio::test]
    async fn an_entries_write_from_elsewhere_makes_the_next_append_ask() {
        let db = test_db().await;
        let key = test_key();
        rebroadcast(&db, &key, 0).await;
        let second = rebroadcast(&db, &key, 1).await;
        // A seq-2 row the append didn't write, under the same author and chain.
        let foreign = [7u8; 32];
        db.execute(
            "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash, prev_hash,
               entry_type, timestamp_ms, received_at_ms, bytes)
             VALUES (?1, ?2, X'', 2, ?3, ?4, ?5, 0, 0, X'00')",
            (
                hex::encode(key.verifying_key().to_bytes()).as_str(),
                i64::from(service::REBROADCASTS),
                foreign.as_slice(),
                second.hash().as_slice(),
                i64::from(entry_type::REBROADCAST),
            ),
        )
        .await
        .unwrap();
        let next = rebroadcast(&db, &key, 2).await;
        assert_eq!(next.entry().seq, 3, "continues after the row it didn't write");
        assert_eq!(next.entry().prev_hash, foreign);
    }

    /// A service's entries mark moves for its own inserts and for any entries write it can't
    /// attribute, never for another service's inserts, and never steps back (plans/CACHE.md,
    /// Stage 2).
    #[tokio::test]
    async fn an_entries_mark_moves_for_its_own_service_and_for_anything_unattributed() {
        let db = crate::db::test_user_db().await;
        let key = db.writes_key().to_string();
        let insert = |service: u32, seq: i64| {
            let db = db.clone();
            async move {
                db.insert_entry(
                    service,
                    "INSERT INTO entries (author_pubkey, service, instance, seq, entry_hash,
                       prev_hash, entry_type, timestamp_ms, received_at_ms, bytes)
                     VALUES ('a', ?1, X'', ?2, randomblob(32), randomblob(32), 1, 0, 0, X'00')",
                    (i64::from(service), seq),
                )
                .await
                .unwrap()
            }
        };
        let (docs, meta) = (crate::db::entries_mark(&key, 6), crate::db::entries_mark(&key, 7));
        insert(6, 0).await;
        assert_eq!(crate::db::entries_mark(&key, 6), docs + 1, "its own insert");
        assert_eq!(
            crate::db::entries_mark(&key, 7),
            meta,
            "another service's insert leaves it standing"
        );
        db.execute("DELETE FROM entries WHERE seq = 0", ()).await.unwrap();
        assert_eq!(
            crate::db::entries_mark(&key, 6),
            docs + 2,
            "an unattributed write moves every mark"
        );
        assert_eq!(crate::db::entries_mark(&key, 7), meta + 1);
        db.execute_batch("UPDATE entries SET bytes = X'01';").await.unwrap();
        assert_eq!(crate::db::entries_mark(&key, 7), meta + 2, "and a script");
        insert(7, 1).await;
        assert_eq!(crate::db::entries_mark(&key, 7), meta + 3);
        assert_eq!(crate::db::entries_mark(&key, 6), docs + 3, "never back");
    }

    /// The key tree is kept while the identity chain stands: a second read asks nothing, another
    /// service's write leaves it, an identity entry makes the next read rebuild (plans/CACHE.md,
    /// Stage 4).
    #[tokio::test]
    async fn the_key_tree_is_kept_until_the_identity_chain_moves() {
        let db = test_db().await;
        let key = test_key();
        let root_hex = hex::encode(key.verifying_key().to_bytes());
        load_key_tree(&db, &root_hex).await.unwrap();
        let (_, asked) = statements(load_key_tree(&db, &root_hex)).await;
        assert_eq!(asked, 0, "kept");
        rebroadcast(&db, &key, 0).await;
        let (_, asked) = statements(load_key_tree(&db, &root_hex)).await;
        assert_eq!(asked, 0, "another service's entry leaves it standing");
        let child = SigningKey::from_bytes(&[9u8; 32]).verifying_key().to_bytes();
        let payload = ringtome_proto::Authorize {
            child,
            usurpers: vec![key.verifying_key().to_bytes()],
            enc_pubkey: None,
        }
        .encode()
        .unwrap();
        append(
            &db,
            &key,
            service::IDENTITY_PUBLIC,
            entry_type::AUTHORIZE,
            Payload::Inline(payload),
        )
        .await
        .unwrap();
        let (tree, asked) = statements(load_key_tree(&db, &root_hex)).await;
        assert!(asked > 0, "an identity entry: rebuilt");
        assert!(tree.unwrap().status(&child) == ringtome_proto::crown::KeyStatus::Active);
    }
}
