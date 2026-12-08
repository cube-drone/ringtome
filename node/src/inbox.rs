//! The inbox: notices delivered by people the recipient does not sync.
//!
//! This is the **delivered** half of Arrival and Attention (PROJECT_PLAN). Its twin is
//! `notifications.rs`, the derived half, and the split is the whole design: where a follow-edge
//! exists, evidence travels by pull and the fold derives a row locally; where none exists,
//! evidence travels by envelope and is transcribed here, under quota.
//!
//! ## Strangers cannot write your chains - they can only induce your node to
//!
//! Single-writer is foundational, so the flow is: a stranger *delivers* to one of your nodes
//! (`net::deliver`); that node applies **The Inbound Gate** ([`accept`]); and if it passes,
//! **your node transcribes** - appending a notice to one of its inbox chains, encrypted under
//! your epoch key, signed by its own leaf. The gate therefore runs at **transcription, not
//! delivery**, and everything it does exists to bound the blast radius of a mistake to a few
//! kilobytes in a bounded pool.
//!
//! The envelope is stored **verbatim** inside the encryption, so your *other* nodes re-run
//! `deliver::verify_claim` themselves rather than trusting whichever node answered the door.
//!
//! ## Two chains, one list
//!
//! Notices land on [`service::INBOX_TRUSTED`] or [`service::INBOX_STRANGER`] - two chains so
//! that retention and sync depth are per-chain policy rather than per-row bookkeeping - and
//! fold into one view collapsed per (sender, kind), so the tier seam is invisible to a reader
//! and a promoted sender keeps their row.

use anyhow::{anyhow, Context, Result};
use ringtome_proto::deliver::{notice_kind, SignedEnvelope, VerifiedClaim};
use ringtome_proto::registry::{entry_type, service};
use ringtome_proto::{Payload, PrivateRecord, SignedEntry};

use crate::db::Db;
use crate::error::AppError;
use crate::record::private::{self, EpochKeys, Opened};
use crate::AppState;

/// How many entries each tier chain keeps - the ring buffer, realized as a chain floor
/// (PROJECT_PLAN, Tiered inbox chains: "retention is count-based... most eviction is aging off
/// the floor"). Clock-free on purpose: "last N entries" survives every skewed clock that
/// "last 7 days" does not.
///
/// The trusted tier keeps more because it holds people you asked to hear from; the stranger
/// tier IS the flood surface, so its depth is the pool a flood competes for - and the only
/// thing a flood can ever evict is other strangers, because the tiers are different chains.
pub const TRUSTED_KEEP: u64 = 2048;
pub const STRANGER_KEEP: u64 = 512;
/// The murmurs tier matches the stranger pool's depth: its kinds barely matter one at a
/// time, but per-(sender, kind) collapse means depth buys distinct murmurers, and a
/// popular post can murmur widely.
pub const MURMUR_KEEP: u64 = 512;

/// The keep depth for one tier, with a test override: real depths make eviction untestable
/// (nobody transcribes two thousand notices in a suite), so under RINGTOME_LOCAL_TEST the
/// integration harness may shrink both tiers with RINGTOME_TEST_INBOX_KEEP.
fn keep_depth(service_id: u32) -> u64 {
    if std::env::var("RINGTOME_LOCAL_TEST").is_ok() {
        if let Some(n) =
            std::env::var("RINGTOME_TEST_INBOX_KEEP").ok().and_then(|v| v.parse::<u64>().ok())
        {
            return n.max(1); // the head must survive; a zero-depth chain is a re-genesis bomb
        }
    }
    match service_id {
        service::INBOX_STRANGER => STRANGER_KEEP,
        service::INBOX_MURMURS => MURMUR_KEEP,
        _ => TRUSTED_KEEP,
    }
}

/// Which chain a notice lands on. The pre-Trust classifier (PROJECT_PLAN, the degenerate
/// classifier): a recorded relationship earns the trusted tier, everyone else waits in the
/// stranger pool. When the flow computation ships it replaces this function and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Trusted,
    Stranger,
    /// Low-stakes kinds, whoever sent them (2026-08-25, the third chain): share-noise must
    /// never spend the slots follow notices compete for.
    Murmur,
}

impl Tier {
    fn service(self) -> u32 {
        match self {
            Self::Trusted => service::INBOX_TRUSTED,
            Self::Stranger => service::INBOX_STRANGER,
            Self::Murmur => service::INBOX_MURMURS,
        }
    }
}

/// What the gate did with an envelope. **All three are answered "accepted" on the wire**, and
/// the two that are not transcriptions are answered that way for different reasons: a notice
/// from someone the recipient already syncs is redundant by the follow-edge rule, so the
/// sender's job really is done; a notice from someone they blocked is dropped, and saying so
/// would answer a question the sender is not entitled to ask.
///
/// There is no visible refusal left in the gate (2026-08-10). The coarse `refusal::GATE` code
/// exists so that below-floor, muted and over-quota are indistinguishable - but the ring buffer
/// retired the quota check, the pre-Trust classifier refuses nobody, and that left `blocked` as
/// the code's only producer. A one-member ambiguity set is an oracle: send one envelope, read
/// the answer, learn whether you are blocked. Below-floor refusal comes back when Trust ships,
/// and *that* one is spoken aloud - it reports the sender's own standing, not a fact about the
/// recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Written to an inbox chain (or already there - transcription is idempotent).
    Transcribed,
    /// Correctly dropped: the recipient already pulls this sender's chains.
    AlreadyPulled,
    /// Dropped because the recipient blocked this sender. The one place the gate lies, and the
    /// one place where doctrine's "words beat resets" costs more than it buys (PROJECT_PLAN,
    /// The Inbound Gate: Blocks).
    Blocked,
}

/// One notice, as a reader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub sender_root: String,
    pub kind: String,
    /// What the sender says they are called. A claim, never an identity - see
    /// `deliver::Envelope::display_name` for why no cheap mechanism makes it more than that.
    pub display_name: Option<String>,
    pub trust: Option<String>,
    pub interest: Option<String>,
    /// Which document of the reader's the evidence names, hex - `Some` for kinds that name
    /// one (rebroadcast). Off the sender's own signed claim, never the envelope's word.
    pub doc_id: Option<String>,
    /// The claim's own words, for kinds that carry some (tagged: the label), off the
    /// sender's signed evidence - never the envelope's bare word.
    pub detail: Option<String>,
    /// The transcribing node's claimed time - the recipient's own clock, not the sender's.
    pub timestamp_ms: i64,
    /// Which tier chain the winning notice sits on.
    pub service: u32,
}

/// The ledger keys the gate consults (mirroring `js/pure/contact.js`).
const BLOCKED: &str = "blocked";
const TRUST: &str = "trust";
const INTEREST: &str = "interest";

/// Run the gate over one delivered envelope and, if it passes, transcribe it.
///
/// ## Check order, and where it departs from the written one
///
/// Doctrine orders the gate cheapest-first with "floor and mute" leading, on the assumption
/// that a mute is a local lookup. In this codebase it is not: `blocked` is an LWW register on
/// the persona's epoch-encrypted ledger, deliberately never projected into node.db ("a block
/// stays home"), so reading it costs a keystore open and an epoch unseal. The order below
/// keeps the *principle* - never pay for a check until the cheaper ones have passed - while
/// putting the expensive one where it actually belongs:
///
/// 1. do we serve this persona at all (node.db);
/// 2. does the recipient already pull this sender (node.db) - the follow-edge rule;
/// 3. is the envelope well-formed, correctly signed, with evidence that names this recipient
///    (pure CPU, no IO, and the caller has already applied the size cap at decode);
/// 4. open the persona's credentials - which transcription needs anyway, so a passing notice
///    pays nothing extra and only a blocked sender wastes the open;
/// 5. blocked? drop it - and answer "accepted" anyway ([`Verdict::Blocked`]);
/// 6. classify the tier;
/// 7. transcribe.
///
/// `from` is the node that delivered it, when there was one.
pub async fn accept(
    state: &AppState,
    recipient_root: &str,
    signed: &SignedEnvelope,
    claim: &VerifiedClaim,
    from: Option<&str>,
) -> Result<Verdict> {
    let sender_hex = hex::encode(claim.sender_root);

    // (2) The follow-edge rule, enforced HERE because only the recipient can know it: an
    // envelope from someone whose chains we already sync would be a second surface for a fact
    // the pull path owns. The sender cannot check this and should not try. The one
    // exceptions are a room mention (CHAT.md, slice 6), a group invite (plans/GROUPS.md,
    // section 5) and an ask to be let into a group (section 13, item 3): no fold reads a room
    // chain or a group's lanes for someone not yet in it, so the envelope is the only road,
    // follow or no follow.
    if claim.kind != notice_kind::ROOM_MENTION
        && claim.kind != notice_kind::GROUP_INVITE
        && claim.kind != notice_kind::GROUP_ASK
        && crate::net::subscriptions::follows(&state.node_db, recipient_root, &sender_hex).await?
    {
        return Ok(Verdict::AlreadyPulled);
    }

    // (4) The persona's own write credentials, session-free (the `ingest.rs` pattern): a peer
    // handler has no logged-in account, and does not need one - a node writes for a persona it
    // agents.
    let leaf = crate::identity::load_node_leaf_key(&state.node_db, &state.keystore, recipient_root)
        .await
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| anyhow!("this node does not agent {recipient_root}"))?;
    let leaf_pub = leaf.verifying_key().to_bytes();
    let enc = private::load_enc_keypair(&state.keystore, &hex::encode(leaf_pub))
        .map_err(|e| anyhow!("{e}"))?;
    let db = state.user_dbs.held(recipient_root).await?;
    let keys =
        private::unseal_epoch_keys(&db, &leaf_pub, &enc).await.map_err(|e| anyhow!("{e}"))?;
    let (epoch, epoch_key) = keys
        .current()
        .ok_or_else(|| anyhow!("{recipient_root} has no epoch key to seal a notice under"))?;

    // (5) and (6): the recipient's own ledger decides both questions, and one collection read
    // answers them together.
    let facts = contact_facts(&db, &keys, &sender_hex).await?;
    if facts_say_blocked(&facts) {
        return Ok(Verdict::Blocked);
    }
    // An ask to be let into a group (plans/GROUPS.md, section 13, item 3) is answered, never
    // kept: when the recipient trusts the sender at any level above none, their node vouches for
    // them. No bell rings for it.
    if claim.kind == notice_kind::GROUP_ASK {
        let trusted = crate::selectivity::band_ordinal(facts.get("trust").map(String::as_str))
            .is_some_and(|o| o >= 1);
        if let (true, Some(group)) = (trusted, claim.doc_id) {
            if let Some(from) = from {
                crate::roster::remember_peer(state, &group, from, "").await;
            }
            crate::roster::answer_ask(state, recipient_root, &group, &claim.sender_root).await;
        }
        return Ok(Verdict::Transcribed);
    }
    let tier = classify(claim.kind, &facts);

    // Idempotence: the same envelope delivered twice - or to a sibling node, then synced here -
    // is already this notice. Transcribing again would be a second chain entry saying the same
    // thing.
    catch_up(&db, &keys).await?;
    // A left room rings no bell (Curtis, 2026-09-19): the recipient's own register says
    // which rooms they walked out of, and a mention there is accepted and kept nowhere.
    if claim.kind == notice_kind::ROOM_MENTION {
        if let (Some(doc), Some(author)) = (claim.doc_id, claim.detail.as_deref()) {
            if room_left(&db, &keys, author, &hex::encode(doc)).await? {
                return Ok(Verdict::Transcribed);
            }
        }
    }
    // Where the group is: the node that knocked holds it, since its persona wrote the invite
    // there. Unproven, so it opens no door here; it is only where to look, once the invitee
    // opens the invite (`roster::open`). A blocked sender's never gets this far.
    if claim.kind == notice_kind::GROUP_INVITE {
        if let (Some(group), Some(from)) = (claim.doc_id, from) {
            crate::roster::remember_peer(state, &group, from, "").await;
        }
    }
    // A member's vouch, for a group the recipient asked to be let into (section 13, item 3), is
    // taken up at once, in the background: asking was the recipient's own "join".
    if claim.kind == notice_kind::GROUP_INVITE && is_vouch(signed) {
        if let Some(group) = claim.doc_id {
            let (state, me, voucher) =
                (state.clone(), recipient_root.to_string(), sender_hex.clone());
            tokio::spawn(async move {
                crate::roster::take_vouch(&state, &me, &group, &voucher).await;
            });
        }
    }
    let kind = notice_kind::name(claim.kind).to_string();
    let held = held_envelope(&db, &sender_hex, &kind).await?;
    if held.as_deref() == Some(signed.bytes()) {
        return Ok(Verdict::Transcribed);
    }

    // The pool bounds how many DISTINCT strangers may be waiting, so a sender who already has
    // a row is updating it rather than taking a new slot, and a full pool must not freeze the
    // news they already sent.
    // No fullness check, deliberately (since retention shipped): the stranger tier is a RING.
    // A new notice always lands, and what pays for it is the oldest stranger aging off the
    // chain floor in the retention pass below - which is the doctrine's quota ("a flood can
    // only evict other strangers, never your friends") realized structurally, because the
    // tiers are separate chains and the flood's writes land on only one of them.

    // (7) Transcribe: the envelope verbatim, sealed under the persona's epoch key, signed by
    // this node's own leaf. The sender never writes the chain - nobody but the persona can.
    let record =
        private::encrypt_notice(epoch, &epoch_key, signed.bytes()).map_err(|e| anyhow!("{e}"))?;
    let payload = record.encode().map_err(|e| anyhow!("encoding a notice record: {e}"))?;
    crate::record::imaol::append(
        &db,
        &leaf,
        tier.service(),
        entry_type::INBOX_NOTICE,
        Payload::Inline(payload),
    )
    .await
    .map_err(|e| anyhow!("{e}"))?;

    // Fold our own write immediately, so the reader sees it without waiting for a read to
    // catch up (and so the quota count above is honest on the next delivery).
    catch_up(&db, &keys).await?;

    // A COMMENT's evidence is the reply's own signed header - keep it servable and note the
    // claim (PROJECT_PLAN's Replies slice 6): this is how a stranger's reply enters the author's
    // thread door and their own thread view, held for the nod. Best-effort beside the
    // transcription: the notice is on the chain either way.
    if claim.kind == ringtome_proto::deliver::notice_kind::COMMENT {
        let envelope = signed.envelope();
        if let Some(evidence) = &envelope.evidence {
            if let Err(e) = crate::replies::keep_claim(
                &state.node_db,
                &sender_hex,
                evidence,
                &envelope.auth_path,
            )
            .await
            {
                tracing::debug!(sender = %sender_hex, error = ?e,
                    "could not keep a comment's evidence for the door");
            }
        }
    }
    Ok(Verdict::Transcribed)
}

/// Whether a group invite notice carries a member's vouch (plans/GROUPS.md, section 13, item 3)
/// rather than an owner's invite. The claim was verified already, so this only reads it.
fn is_vouch(signed: &SignedEnvelope) -> bool {
    let Some(bytes) = &signed.envelope().evidence else { return false };
    let Ok(entry) = ringtome_proto::SignedEntry::decode(bytes) else { return false };
    let ringtome_proto::Payload::Inline(payload) = &entry.entry().payload else { return false };
    matches!(
        ringtome_proto::roster::GroupEntry::decode(payload),
        Ok(ringtome_proto::roster::GroupEntry::Vouch { .. })
    )
}

/// One contact's ledger facts, read straight from the encrypted registers. This is what
/// `Store::contacts` does for the whole roster; the gate wants exactly one collection, so it
/// seeks instead of scanning.
async fn contact_facts(
    db: &Db,
    keys: &EpochKeys,
    sender_hex: &str,
) -> Result<std::collections::BTreeMap<String, String>> {
    let collection = format!("contact:{sender_hex}");
    let (rows, _) = private::collection_registers(db, keys, service::GENERAL_PRIVATE, &collection)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    Ok(rows.into_iter().map(|r| (r.key, r.value)).collect())
}

/// The recipient's word on a room (the `rooms` register, CHAT.md): left, or not.
async fn room_left(db: &Db, keys: &EpochKeys, author_hex: &str, doc_hex: &str) -> Result<bool> {
    let (rows, _) = private::collection_registers(db, keys, service::GENERAL_PRIVATE, "rooms")
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let key = format!("{author_hex}:{doc_hex}");
    Ok(rows.iter().any(|r| {
        r.key == key
            && serde_json::from_str::<serde_json::Value>(&r.value)
                .ok()
                .is_some_and(|v| v.get("left_ms").is_some())
    }))
}

fn facts_say_blocked(facts: &std::collections::BTreeMap<String, String>) -> bool {
    facts.get(BLOCKED).map(String::as_str) == Some("yes")
}

/// The classifier. KIND outranks sender (2026-08-25, the murmurs tier): a low-stakes kind
/// rides the murmurs chain whoever sent it - "shared your post" from your closest friend
/// is still a murmur, and the relationship still shows on the row via the ledger join.
/// Then the pre-Trust sender rule: any recorded relationship - a trust band or an interest
/// band - earns the trusted tier; everyone else waits in the stranger pool. When the flow
/// computation arrives it replaces the SENDER half, and nothing around it changes.
fn classify(kind: u32, facts: &std::collections::BTreeMap<String, String>) -> Tier {
    if kind == ringtome_proto::deliver::notice_kind::REBROADCAST
        || kind == ringtome_proto::deliver::notice_kind::TAGGED
    {
        return Tier::Murmur;
    }
    let has = |k: &str| facts.get(k).is_some_and(|v| !v.is_empty() && v != "none");
    if has(TRUST) || has(INTEREST) {
        Tier::Trusted
    } else {
        Tier::Stranger
    }
}

async fn held_envelope(db: &Db, sender_hex: &str, kind: &str) -> Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT envelope FROM inbox_notices WHERE sender_root = ?1 AND kind = ?2",
            (sender_hex, kind),
        )
        .await
        .context("reading a held notice")?;
    Ok(row.map(|(bytes,)| bytes))
}

/// The ring's turn: trim every inbox chain to its tier's depth, and take the view rows whose
/// entries just aged off with it. Runs after every fold, so the bound is enforced at the same
/// cadence the data moves.
///
/// The chain_heads floor memo is deliberately NOT raised here - this function has only the
/// user db in hand, and the frontier sweep's `reconcile_from_entries` recomputes floors from
/// what is actually stored, so the memo heals on its own beat. What peers see meanwhile is
/// `local_frontiers`, which reads the entries table directly and is correct immediately.
async fn enforce_retention(db: &Db) -> Result<()> {
    for service_id in [service::INBOX_TRUSTED, service::INBOX_STRANGER, service::INBOX_MURMURS] {
        let keep = keep_depth(service_id);
        for (author_hex, instance, head_seq, len) in
            crate::record::imaol::chain_spans(db, service_id).await.map_err(|e| anyhow!("{e}"))?
        {
            if len <= keep {
                continue;
            }
            // Heads are dense from wherever the floor sits, so "keep the newest K" is a seq
            // arithmetic, not a scan. +1 because the floor is the oldest KEPT seq.
            let floor = head_seq.saturating_sub(keep) + 1;
            crate::record::imaol::prune_chain_below(db, &author_hex, service_id, instance, floor)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            // The view rows those entries produced go with them: a notice whose chain entry
            // is gone would otherwise be immortal, and eviction is the entire point.
            db.execute(
                "DELETE FROM inbox_notices
                 WHERE author_pubkey = ?1 AND service = ?2 AND seq < ?3",
                (author_hex.as_str(), i64::from(service_id), floor as i64),
            )
            .await
            .context("evicting notices below the floor")?;
        }
    }
    Ok(())
}

/// Fold both inbox chains into the view: decrypt each notice, **re-verify it from scratch**,
/// and upsert under the LWW stamp.
///
/// Re-verification is the point of storing the envelope verbatim. This node may not be the one
/// that judged the notice - a sibling transcribed it and it arrived by sync - and the doctrine
/// is that evidence crosses wires while opinions stay home. A notice whose claim no longer
/// checks out is skipped, not stored.
pub(crate) async fn catch_up(db: &Db, keys: &EpochKeys) -> Result<()> {
    for service_id in [service::INBOX_TRUSTED, service::INBOX_STRANGER, service::INBOX_MURMURS] {
        let entries =
            crate::record::imaol::entries_past_watermarks(db, service_id, entry_type::INBOX_NOTICE)
                .await
                .map_err(|e| anyhow!("{e}"))?;
        // Per author, stop advancing the watermark at the first entry we cannot open: an epoch
        // key may still arrive by adoption resealing (the stall rule, record::private).
        let mut stalled: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut advance: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        for signed in entries {
            let author = hex::encode(signed.entry().chain.author);
            if stalled.contains(&author) {
                continue;
            }
            match fold_notice(db, service_id, &signed, keys).await? {
                Folded::Done => {
                    advance.insert(author, signed.entry().seq);
                }
                Folded::Stall => {
                    stalled.insert(author);
                }
            }
        }
        for (author, seq) in advance {
            crate::record::imaol::advance_watermark(db, &author, service_id, seq)
                .await
                .map_err(|e| anyhow!("{e}"))?;
        }
    }
    // The fold grew the chains; the ring turns. Same pass so the bound is never more than one
    // fold stale, and so both doors (accept and page) pay it without knowing about it.
    enforce_retention(db).await?;
    Ok(())
}

enum Folded {
    Done,
    Stall,
}

async fn fold_notice(
    db: &Db,
    service_id: u32,
    signed: &SignedEntry,
    keys: &EpochKeys,
) -> Result<Folded> {
    let Payload::Inline(bytes) = &signed.entry().payload else {
        return Ok(Folded::Done); // structurally impossible from our own writer; skip and pass
    };
    let Ok(record) = PrivateRecord::decode(bytes) else {
        return Ok(Folded::Done);
    };
    let envelope_bytes = match private::open_notice(&record, keys) {
        Opened::Plain(bytes) => bytes,
        Opened::NoKey => return Ok(Folded::Stall),
        Opened::Garbage => return Ok(Folded::Done),
    };
    // Re-verify from the stored bytes: this node trusts the claim, never the transcriber.
    let Ok(envelope) = SignedEnvelope::decode(&envelope_bytes) else {
        return Ok(Folded::Done);
    };
    let Ok(claim) = ringtome_proto::deliver::verify_claim(&envelope) else {
        return Ok(Folded::Done);
    };

    db.execute(
        "INSERT INTO inbox_notices
           (sender_root, kind, service, author_pubkey, envelope, trust, interest,
            display_name, doc_id, timestamp_ms, seq, entry_hash, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?12, ?9, ?10, ?11, ?13)
         ON CONFLICT(sender_root, kind) DO UPDATE SET
           service = excluded.service,
           author_pubkey = excluded.author_pubkey,
           envelope = excluded.envelope,
           trust = excluded.trust,
           interest = excluded.interest,
           display_name = excluded.display_name,
           doc_id = excluded.doc_id,
           detail = excluded.detail,
           timestamp_ms = excluded.timestamp_ms,
           seq = excluded.seq,
           entry_hash = excluded.entry_hash
         WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
             > (inbox_notices.timestamp_ms, inbox_notices.seq, inbox_notices.entry_hash)",
        (
            hex::encode(claim.sender_root),
            notice_kind::name(claim.kind),
            i64::from(service_id),
            hex::encode(signed.entry().chain.author),
            envelope_bytes.as_slice(),
            claim.trust.as_deref(),
            claim.interest.as_deref(),
            // Straight off the envelope, not off the claim: it is not evidence of anything, so
            // `verify_claim` has no business carrying it.
            envelope.envelope().display_name.as_deref(),
            signed.entry().timestamp_ms,
            signed.entry().seq as i64,
            signed.hash().as_slice(),
            claim.doc_id.map(hex::encode),
            claim.detail.as_deref(),
        ),
    )
    .await
    .context("folding an inbox notice")?;
    Ok(Folded::Done)
}

/// Drop the notices view. Called by the view-rebuild paths (`imaol::drop_views_fed_by`), which
/// clear a view and let its watermark refold it - the notices come back from the chains that
/// survived. Added 2026-08-10: this table was missing from `rebuild_views` when it was born,
/// so a rebuild left notices whose entries had been evicted standing in the bell.
pub(crate) async fn clear_view(db: &Db) -> Result<(), AppError> {
    db.execute("DELETE FROM inbox_notices", ())
        .await
        .context("clearing the inbox view")
        .map_err(AppError::Internal)?;
    Ok(())
}

/// The reader's notices, newest first. Catches up first: like every private view in this
/// codebase, the fold happens on read, because sync ingest deliberately holds no epoch keys.
pub async fn page(db: &Db, keys: &EpochKeys, limit: u32) -> Result<Vec<Notice>, AppError> {
    catch_up(db, keys).await.map_err(AppError::Internal)?;
    /// `(sender_root, kind, trust, interest, doc_id, timestamp_ms, service, display_name,
    /// detail)`.
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT sender_root, kind, trust, interest, doc_id, timestamp_ms, service, display_name,
                    detail
             FROM inbox_notices
             ORDER BY timestamp_ms DESC LIMIT ?1",
            (i64::from(limit),),
        )
        .await
        .context("reading the inbox")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .map(
            |(
                sender_root,
                kind,
                trust,
                interest,
                doc_id,
                timestamp_ms,
                service,
                display_name,
                detail,
            )| {
                Notice {
                    sender_root,
                    kind,
                    display_name,
                    trust,
                    interest,
                    doc_id,
                    detail,
                    timestamp_ms,
                    service: service as u32,
                }
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    use ringtome_proto::deliver::notice_kind;

    #[test]
    fn a_recorded_relationship_earns_the_trusted_tier() {
        assert_eq!(
            classify(notice_kind::PUBLIC_EDGE, &facts(&[("interest", "low")])),
            Tier::Trusted
        );
        assert_eq!(
            classify(notice_kind::PUBLIC_EDGE, &facts(&[("trust", "medium")])),
            Tier::Trusted
        );
    }

    /// Kind outranks sender (2026-08-25, the third chain): a share notice is a murmur from
    /// your closest friend and from a stranger alike - the point is which ring's slots it
    /// spends, and share-noise must only ever spend the murmur ring's.
    #[test]
    fn a_share_notice_is_a_murmur_whoever_sent_it() {
        assert_eq!(
            classify(notice_kind::REBROADCAST, &facts(&[("trust", "max")])),
            Tier::Murmur,
            "a trusted friend's share is still a murmur"
        );
        assert_eq!(
            classify(notice_kind::REBROADCAST, &facts(&[])),
            Tier::Murmur,
            "a stranger's share never touches the stranger pool"
        );
    }

    /// A label on your post is news, not conversation (PROJECT_PLAN's Public annotations, ruling 7): the
    /// murmur ring, whoever sent it - the lowest priority there is.
    #[test]
    fn a_tagged_notice_is_a_murmur_whoever_sent_it() {
        assert_eq!(classify(notice_kind::TAGGED, &facts(&[("trust", "max")])), Tier::Murmur);
        assert_eq!(classify(notice_kind::TAGGED, &facts(&[])), Tier::Murmur);
    }

    /// A comment is conversation, never a murmur (PROJECT_PLAN's Replies ruling 5): it tiers by
    /// sender exactly as a public edge does - trusted when any relationship is recorded,
    /// the stranger pool otherwise.
    #[test]
    fn a_comment_notice_is_first_class_and_tiers_by_sender() {
        assert_eq!(classify(notice_kind::COMMENT, &facts(&[("interest", "high")])), Tier::Trusted);
        assert_eq!(classify(notice_kind::COMMENT, &facts(&[])), Tier::Stranger);
        assert_eq!(
            classify(notice_kind::MENTIONED, &facts(&[])),
            Tier::Stranger,
            "a mention tiers by sender"
        );
        assert_eq!(classify(notice_kind::MENTIONED, &facts(&[("trust", "high")])), Tier::Trusted);
    }

    #[test]
    fn an_unknown_sender_waits_in_the_stranger_pool() {
        let kind = notice_kind::PUBLIC_EDGE;
        assert_eq!(classify(kind, &facts(&[])), Tier::Stranger);
        assert_eq!(
            classify(kind, &facts(&[("nickname", "Bee")])),
            Tier::Stranger,
            "a name is not a relationship"
        );
        assert_eq!(
            classify(kind, &facts(&[("interest", "none"), ("trust", "none")])),
            Tier::Stranger,
            "dials turned to their bottom stop are an opinion, but not a welcome"
        );
        assert_eq!(classify(kind, &facts(&[("interest", "")])), Tier::Stranger);
    }

    #[test]
    fn a_block_is_the_word_yes() {
        assert!(facts_say_blocked(&facts(&[("blocked", "yes")])));
        assert!(!facts_say_blocked(&facts(&[("blocked", "no")])));
        assert!(!facts_say_blocked(&facts(&[])));
    }

    #[test]
    fn the_tiers_are_three_distinct_chains() {
        assert_ne!(Tier::Trusted.service(), Tier::Stranger.service());
        assert_ne!(Tier::Trusted.service(), Tier::Murmur.service());
        assert_ne!(Tier::Stranger.service(), Tier::Murmur.service());
        // All must be gated as private, or an inbox syncs to strangers.
        assert!(crate::net::sync::is_private_service(Tier::Trusted.service()));
        assert!(crate::net::sync::is_private_service(Tier::Stranger.service()));
        assert!(crate::net::sync::is_private_service(Tier::Murmur.service()));
    }
}
