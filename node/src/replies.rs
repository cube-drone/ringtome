//! The replies memo: "replies known here", per post (PROJECT_PLAN's Replies slice 2).
//!
//! Nobody's chain holds "all replies to P" - assembly is honest-partial by ruling. This
//! node-level table folds the reply links it can VERIFY from things it already holds: the
//! signed headers on mirrored chains (a followed or visited replier), and the signed
//! headers on the fragment shelf (a reply met as a share). Each row is a claim this node
//! checked itself; the thread the permalink renders is exactly this set, cursor-paged,
//! and slice 6's author door serves from the same well.
//!
//! Two sources, two lifecycles:
//!   * **chain-held** rows ride the fold lane (`fold::run_chain` -> [`refresh_from`]) and
//!     are stamp-swept per reply author on every fold - a deleted reply's header leaves
//!     the shelf, and its row recedes on the same edge;
//!   * **fragment-held** rows are noted at intake ([`note_reply`], from `fragments::
//!     remember`) and forgotten when the fragment dies ([`forget_reply`], from the drop
//!     path) - the fragment lifecycle IS the row's.
//!
//! Owns the `post_replies` SQL (tests/conventions.rs).

use anyhow::{Context, Result};

use crate::clock::now_ms;
use crate::db::Db;
use crate::AppState;

/// One page of the thread read - keyset, oldest first (a conversation reads downward).
pub const REPLIES_PAGE: i64 = 20;

/// One known reply, as the memo serves it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KnownReply {
    pub author: String,
    pub doc_id: String,
    /// The reply's claimed stamp - ordering only, replay-stable, the author's own number.
    pub claimed_ms: i64,
}

/// Note one verified reply link. Idempotent; the stamp refreshes so the chain sweep's
/// rewrite keeps rows it still sees.
async fn note(
    node_db: &Db,
    parent: &(String, String),
    root: &(String, String),
    reply_author: &str,
    reply_doc: &str,
    claimed_ms: i64,
    learned_via: &str,
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO post_replies
               (parent_author, parent_doc, reply_author, reply_doc,
                root_author, root_doc, claimed_ms, noted_ms, learned_via)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (parent_author, parent_doc, reply_author, reply_doc) DO UPDATE SET
               root_author = excluded.root_author,
               root_doc = excluded.root_doc,
               claimed_ms = excluded.claimed_ms,
               noted_ms = excluded.noted_ms,
               learned_via = excluded.learned_via",
            (
                parent.0.as_str(),
                parent.1.as_str(),
                reply_author,
                reply_doc,
                root.0.as_str(),
                root.1.as_str(),
                claimed_ms,
                now_ms(),
                learned_via,
            ),
        )
        .await
        .context("noting a reply link")?;
    Ok(())
}

/// A reply arrived as a FRAGMENT: note its link from the verified header. The fragment
/// lifecycle owns the row from here ([`forget_reply`]).
pub async fn note_reply(
    node_db: &Db,
    reply_author: &str,
    verified: &ringtome_proto::fragment::VerifiedFragment,
) -> Result<()> {
    let Some((parent_root, parent_doc)) = verified.header.reply_to else {
        return Ok(());
    };
    let parent = (hex::encode(parent_root), hex::encode(parent_doc));
    let root = match verified.header.thread_root {
        Some((r, d)) => (hex::encode(r), hex::encode(d)),
        None => parent.clone(),
    };
    note(
        node_db,
        &parent,
        &root,
        reply_author,
        &hex::encode(verified.doc_id),
        verified.timestamp_ms,
        "fragment",
    )
    .await
}

/// A fragment died (takedown, withdrawal, eviction): its reply row goes with it - unless
/// the replier's CHAIN is also held here, in which case the fold lane's sweep owns the
/// row and will keep or recede it on its own evidence.
pub async fn forget_reply(node_db: &Db, reply_author: &str, reply_doc: &str) -> Result<()> {
    let chain_held = crate::net::frontier::has_service_chain(
        node_db,
        reply_author,
        ringtome_proto::registry::service::POSTS,
    )
    .await
    .unwrap_or(false);
    if chain_held {
        return Ok(());
    }
    node_db
        .execute(
            "DELETE FROM post_replies
             WHERE reply_author = ?1 AND reply_doc = ?2 AND group_id IS NULL",
            (reply_author, reply_doc),
        )
        .await
        .context("forgetting a dead fragment's reply link")?;
    Ok(())
}

/// The fold-lane hook: rewrite one REPLIER's slice of the memo from their public shelf as
/// held right now. Stamp-swept like every whole-slice memo rewrite (subscriptions, the
/// demand memo): a reply whose header left the shelf - deleted, repudiated - recedes on
/// the same fold that noticed.
pub async fn refresh_from(state: &AppState, author_root: &str, force: bool) {
    if let Err(e) = refresh_inner(state, author_root, force).await {
        tracing::debug!(author = %author_root, error = ?e, "replies memo refresh failed");
    }
}

async fn refresh_inner(state: &AppState, author_root: &str, force: bool) -> Result<()> {
    let Ok(Some(db)) = state.user_dbs.get(author_root).await else {
        return Ok(()); // nothing held of them: the fragment path owns any rows
    };
    // A PEEK's mirror (PROJECT_PLAN's Peeks, ruling 4) holds no posts lane: reading its empty shelf as
    // "no replies" and sweeping the door-learned rows would bury every thread of theirs -
    // the fragment path owns the rows for a peek exactly as for nothing held.
    if crate::idface::peek_held(state, author_root).await {
        return Ok(());
    }
    // The fingerprint gate (2026-08-28): a POSTS move that touched no reply - the common
    // one, a plain post - must not rewrite and re-stamp every reply row. (count, newest
    // head) changes on every reply add, edit, or deletion, and a boot-reset mark makes the
    // first fold after a restart rewrite once. `force` is the test beat's "unconditionally".
    if !replies_moved(state, &db, author_root, "replies-memo").await? && !force {
        return Ok(());
    }
    let replies =
        crate::record::documents::public_replies(&db).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(db);
    let now = now_ms();
    for (doc_id, parent, root, claimed_ms) in &replies {
        note(&state.node_db, parent, root, author_root, &hex::encode(doc_id), *claimed_ms, "chain")
            .await?;
    }
    // The stamp sweep: chain-sourced rows this rewrite did not touch lost the header that
    // justified them - a deleted reply recedes on the fold that noticed. Runs whenever the
    // CHAIN is genuinely held (we just read its shelf), fragment-sourced rows included:
    // if the chain is here, the shelf is the truth about this author's replies.
    state
        .node_db
        .execute(
            "DELETE FROM post_replies
             WHERE reply_author = ?1 AND noted_ms < ?2 AND group_id IS NULL",
            (author_root, now),
        )
        .await
        .context("sweeping receded reply links")?;
    Ok(())
}

/// Which of these posts are replies, and to what: the feed page's quote-card read
/// (PROJECT_PLAN's Replies slice 3). Page-scoped by construction - one IN query over the page's doc
/// ids (`post_replies_by_reply`), pairs re-checked in Rust like `fanout`'s share read, so
/// the query shape stays portable. A post with no row here is not a reply, honestly:
/// the memo holds every reply this node journals a feed row FROM (both arrive by the same
/// chain or fragment), so absence means absence.
pub async fn links_for(
    node_db: &Db,
    posts: &[(String, String)],
) -> Result<std::collections::HashMap<(String, String), ReplyLinks>> {
    // In chunks, and asked of a set (2026-09-28): the tag cloud asks this of a year of a feed,
    // and one IN list of every post was a statement megabytes long, filtered afterwards by a
    // linear search per row - quadratic, at 73,000 posts.
    let wanted: std::collections::HashSet<&(String, String)> = posts.iter().collect();
    let docs: Vec<String> = posts
        .iter()
        .map(|(_, d)| d)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|d| format!("'{d}'"))
        .collect();
    let mut out = std::collections::HashMap::new();
    for chunk in docs.chunks(500) {
        let rows: Vec<(String, String, String, String, String, String)> = node_db
            .fetch_all(
                &format!(
                    "SELECT reply_author, reply_doc, parent_author, parent_doc, root_author, root_doc
                     FROM post_replies WHERE reply_doc IN ({})",
                    chunk.join(",")
                ),
                (),
            )
            .await
            .context("reading which posts are replies")?;
        for (a, d, pa, pd, ra, rd) in rows {
            if wanted.contains(&(a.clone(), d.clone())) {
                out.insert((a, d), ReplyLinks { parent: (pa, pd), root: (ra, rd) });
            }
        }
    }
    Ok(out)
}

/// A reply's two links as the memo holds them: the parent it answers, and the thread's
/// root (equal to the parent at depth one). The feed dresses both (Curtis, 2026-08-28:
/// deeper in a chain, the root should be visible too).
#[derive(Debug, Clone)]
pub struct ReplyLinks {
    pub parent: (String, String),
    pub root: (String, String),
}

/// One post's two counts, each a seek on an index that LEADS with the post's own key: rows
/// whose thread root is the post (`post_replies_by_root`), rows whose parent is (the primary
/// key). Named so the plan test pins the statement that runs.
const KNOWN_COUNT: &str = "SELECT
       (SELECT COUNT(*) FROM post_replies WHERE root_author = ?1 AND root_doc = ?2),
       (SELECT COUNT(*) FROM post_replies WHERE parent_author = ?1 AND parent_doc = ?2)";

/// How many replies this node THINKS each of these posts has - the honest-partial count
/// for the foot line ("3 replies"), page-scoped like `links_for`. Two counts per post,
/// merged by max: rows whose thread ROOT is the post count its whole known tree (a
/// top-level post), rows whose PARENT is the post count direct children (all a mid-thread
/// reply can claim without walking, since its descendants' root is the thread's top, not
/// it - undercounting nested grandchildren is the honest cheap answer, and the thread page
/// shows the real shape). Max is exact for both cases: a root's direct children are a
/// subset of its tree, and nobody's root is a mid-thread reply.
///
/// One statement per post, by its full key. The two GROUP BYs this replaced asked by doc
/// alone (`root_doc IN (…)`), and both indexes lead with the author, so every feed page
/// scanned the node's whole `post_replies` twice (the 2026-10-07 plan audit).
pub async fn known_counts(
    node_db: &Db,
    posts: &[(String, String)],
) -> Result<std::collections::HashMap<(String, String), i64>> {
    let mut out: std::collections::HashMap<(String, String), i64> = Default::default();
    let unique: std::collections::BTreeSet<&(String, String)> =
        posts.iter().filter(|(_, d)| !d.is_empty()).collect();
    for (author, doc) in unique {
        let (tree, direct): (i64, i64) = node_db
            .fetch_one(KNOWN_COUNT, (author.as_str(), doc.as_str()))
            .await
            .context("counting known replies")?;
        let n = tree.max(direct);
        if n > 0 {
            out.insert((author.clone(), doc.clone()), n);
        }
    }
    Ok(out)
}

/// Did this author's reply set change since `consumer` last looked? Used by the memo
/// rewrite and the comment-notice fold - both derive from exactly that set - each under
/// its OWN mark (the first cut shared one, and whichever leg asked first consumed the
/// change for the other; five acceptance claims caught it). Records the new fingerprint
/// either way (a look is a look). The key is composed from the consumer, so the marks
/// table stays one map.
pub async fn replies_moved(
    state: &AppState,
    db: &Db,
    author_root: &str,
    consumer: &'static str,
) -> Result<bool> {
    let (n, ms) = crate::record::documents::public_replies_fingerprint(db)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let key = format!("{consumer}:{author_root}");
    let seen_n = state.sweep_marks.last("replies-n", &key);
    let seen_ms = state.sweep_marks.last("replies-ms", &key);
    state.sweep_marks.record("replies-n", &key, n);
    state.sweep_marks.record("replies-ms", &key, ms);
    Ok(seen_n != Some(n) || seen_ms != Some(ms))
}

/// How many direct replies one level of a thread shows at most (2026-09-28): the level is read
/// whole - an order other than oldest-first (hot, best) must see every sibling to place them -
/// and past this it says there is more.
pub const THREAD_LEVEL_CAP: i64 = 500;

/// One level of a thread whole: a post's direct replies, oldest first, at most `THREAD_LEVEL_CAP`,
/// and whether there were more. The thread used to read `REPLIES_PAGE` of them and never ask for
/// the next page, so a post's twenty-first reply was never shown (found 2026-09-28).
///
/// `group` names the group a group post's thread is in, `None` a public post's: a public read
/// never sees a group's rows.
pub async fn replies_level(
    node_db: &Db,
    parent_author: &str,
    parent_doc: &str,
    group: Option<&[u8; 16]>,
) -> Result<(Vec<KnownReply>, bool)> {
    let rows: Vec<(String, String, i64)> = node_db
        .fetch_all(
            "SELECT reply_author, reply_doc, claimed_ms FROM post_replies
             WHERE parent_author = ?1 AND parent_doc = ?2 AND group_id IS ?4
             ORDER BY claimed_ms, reply_doc LIMIT ?3",
            (parent_author, parent_doc, THREAD_LEVEL_CAP + 1, group.map(|g| g.to_vec())),
        )
        .await
        .context("reading a thread level")?;
    let more = rows.len() as i64 > THREAD_LEVEL_CAP;
    let mut out: Vec<KnownReply> = rows
        .into_iter()
        .map(|(author, doc_id, claimed_ms)| KnownReply { author, doc_id, claimed_ms })
        .collect();
    out.truncate(THREAD_LEVEL_CAP as usize);
    Ok((out, more))
}

/// The thread read: one page of a post's DIRECT replies, oldest first, keyset by
/// (claimed_ms, reply_doc). The UI recurses per level, depth-capped - a thousand-reply
/// tree is a read whose cost grows with history, so it pages or it does not ship.
pub async fn replies_of(
    node_db: &Db,
    parent_author: &str,
    parent_doc: &str,
    after: Option<(i64, String)>,
    group: Option<&[u8; 16]>,
) -> Result<(Vec<KnownReply>, bool)> {
    let group = group.map(|g| g.to_vec());
    let rows: Vec<(String, String, i64)> = match after {
        None => {
            node_db
                .fetch_all(
                    "SELECT reply_author, reply_doc, claimed_ms FROM post_replies
                     WHERE parent_author = ?1 AND parent_doc = ?2 AND group_id IS ?4
                     ORDER BY claimed_ms, reply_doc LIMIT ?3",
                    (parent_author, parent_doc, REPLIES_PAGE + 1, group),
                )
                .await
        }
        Some((ms, doc)) => {
            node_db
                .fetch_all(
                    "SELECT reply_author, reply_doc, claimed_ms FROM post_replies
                     WHERE parent_author = ?1 AND parent_doc = ?2 AND group_id IS ?6
                       AND (claimed_ms > ?3 OR (claimed_ms = ?3 AND reply_doc > ?4))
                     ORDER BY claimed_ms, reply_doc LIMIT ?5",
                    (parent_author, parent_doc, ms, doc.as_str(), REPLIES_PAGE + 1, group),
                )
                .await
        }
    }
    .context("reading the replies memo")?;
    let more = rows.len() as i64 > REPLIES_PAGE;
    let mut out: Vec<KnownReply> = rows
        .into_iter()
        .map(|(author, doc_id, claimed_ms)| KnownReply { author, doc_id, claimed_ms })
        .collect();
    out.truncate(REPLIES_PAGE as usize);
    Ok((out, more))
}

// ---------------------------------------------------------------------------------------------
// The author's thread door (PROJECT_PLAN's Replies slice 6). The author is structurally the
// best-informed node about their own post's thread - every reply anywhere announces itself
// to them, by sync or by envelope - so their node serves a reply INDEX to anyone who asks:
// the repliers' own signed evidence, claims never words, curated by the author's own bit.

/// Proofs per `Replies` page - the deaths page's size, for the deaths page's reason.
const DOOR_PAGE: i64 = 8;

/// How long a visit-driven ask stays answered before the next visit may dial again.
const ASK_COOLDOWN_MS: i64 = 30_000;

pub const MODE_TRUSTED: &str = "trusted";
pub const MODE_ALL: &str = "all";
pub const MODE_NONE: &str = "none";
pub const VERDICT_APPROVED: &str = "approved";
pub const VERDICT_SUPPRESSED: &str = "suppressed";

/// Keep one envelope's evidence servable: the reply's signed header and the delegation path
/// that arrived with it. Written at the COMMENT gate (`inbox::accept`), read by the door.
pub async fn keep_evidence(
    node_db: &Db,
    reply_author: &str,
    reply_doc: &str,
    entry: &[u8],
    auth_path: &[Vec<u8>],
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO reply_evidence (reply_author, reply_doc, entry, auth_path)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (reply_author, reply_doc) DO UPDATE SET
                 entry = excluded.entry, auth_path = excluded.auth_path",
            (reply_author, reply_doc, entry.to_vec(), crate::fragments::pack_path(auth_path)),
        )
        .await
        .context("keeping a reply's evidence")?;
    Ok(())
}

/// One COMMENT envelope's evidence, kept and noted in a single act: decode the header for
/// the reply's identity and links, keep the exact bytes for the door, note the claim into
/// the memo so the author's own thread view shows the stranger's reply (pending the nod).
pub async fn keep_claim(
    node_db: &Db,
    reply_author: &str,
    evidence: &[u8],
    auth_path: &[Vec<u8>],
) -> Result<()> {
    let signed = ringtome_proto::SignedEntry::decode(evidence)
        .map_err(|e| anyhow::anyhow!("decoding kept evidence: {e}"))?;
    let ringtome_proto::Payload::Inline(payload) = &signed.entry().payload else {
        anyhow::bail!("evidence header not inline");
    };
    let header = ringtome_proto::registry::DocHeaderPlain::decode(payload)
        .map_err(|e| anyhow::anyhow!("decoding evidence header: {e}"))?;
    let Some((pa, pd)) = header.reply_to else {
        anyhow::bail!("evidence is not a reply"); // verify_claim already refused this
    };
    let parent = (hex::encode(pa), hex::encode(pd));
    let root = match header.thread_root {
        Some((ra, rd)) => (hex::encode(ra), hex::encode(rd)),
        None => parent.clone(),
    };
    let doc_hex = hex::encode(header.doc_id);
    keep_evidence(node_db, reply_author, &doc_hex, evidence, auth_path).await?;
    note(node_db, &parent, &root, reply_author, &doc_hex, signed.entry().timestamp_ms, "envelope")
        .await
}

async fn evidence_for(
    node_db: &Db,
    reply_author: &str,
    reply_doc: &str,
) -> Result<Option<(Vec<u8>, Vec<Vec<u8>>)>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = node_db
        .fetch_optional(
            "SELECT entry, auth_path FROM reply_evidence
             WHERE reply_author = ?1 AND reply_doc = ?2",
            (reply_author, reply_doc),
        )
        .await
        .context("reading kept reply evidence")?;
    Ok(row.map(|(entry, packed)| (entry, crate::fragments::unpack_path(&packed))))
}

/// Re-fold one hosted persona's curation registers into the node memo - the subscriptions
/// idiom: the truth lives on the persona's own encrypted ledger (collection `comments`:
/// key `default` for the mode, `{replier}:{reply_doc}` for a verdict) and syncs with them;
/// the memo exists because the door answers peers, and a peer has no session to unseal
/// with. Rides the fold lane's ledger leg.
pub async fn curation_refresh_root(state: &AppState, root_hex: &str) {
    if let Err(e) = curation_refresh_inner(state, root_hex).await {
        tracing::debug!(root = %root_hex, error = ?e, "curation memo refresh failed");
    }
}

async fn curation_refresh_inner(state: &AppState, root_hex: &str) -> Result<()> {
    use anyhow::anyhow;
    let Some(leaf) = crate::identity::load_node_leaf_key(&state.node_db, &state.keystore, root_hex)
        .await
        .map_err(|e| anyhow!("{e}"))?
    else {
        return Ok(()); // not agented here: nothing to unseal, nothing to serve
    };
    let leaf_pub = leaf.verifying_key().to_bytes();
    let enc = crate::record::private::load_enc_keypair(&state.keystore, &hex::encode(leaf_pub))
        .map_err(|e| anyhow!("{e}"))?;
    let db = state.user_dbs.held(root_hex).await?;
    let keys = crate::record::private::unseal_epoch_keys(&db, &leaf_pub, &enc)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let (rows, _) = crate::record::private::collection_registers(
        &db,
        &keys,
        ringtome_proto::registry::service::GENERAL_PRIVATE,
        "comments",
    )
    .await
    .map_err(|e| anyhow!("{e}"))?;
    drop(db);
    state
        .node_db
        .execute("DELETE FROM comment_curation WHERE root = ?1", (root_hex,))
        .await
        .context("clearing the curation memo")?;
    for row in rows {
        if row.value.is_empty() {
            continue; // a cleared register is the absence of an opinion
        }
        let (replier, doc) = if row.key == "default" {
            (String::new(), String::new())
        } else {
            match row.key.split_once(':') {
                Some((a, d)) => (a.to_string(), d.to_string()),
                None => continue,
            }
        };
        state
            .node_db
            .execute(
                "INSERT INTO comment_curation (root, reply_author, reply_doc, verdict)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (root, reply_author, reply_doc) DO UPDATE SET
                     verdict = excluded.verdict",
                (root_hex, replier.as_str(), doc.as_str(), row.value.as_str()),
            )
            .await
            .context("writing the curation memo")?;
    }
    Ok(())
}

async fn curation_row(node_db: &Db, root: &str, replier: &str, doc: &str) -> Option<String> {
    node_db
        .fetch_optional(
            "SELECT verdict FROM comment_curation
             WHERE root = ?1 AND reply_author = ?2 AND reply_doc = ?3",
            (root, replier, doc),
        )
        .await
        .ok()
        .flatten()
        .map(|(v,): (String,)| v)
}

/// One reply's explicit verdict, if the author has given one.
pub async fn curation_verdict(
    node_db: &Db,
    root: &str,
    replier: &str,
    reply_doc: &str,
) -> Option<String> {
    curation_row(node_db, root, replier, reply_doc).await
}

/// The author's curation mode: 'trusted' unless their ledger says otherwise.
pub async fn curation_mode(node_db: &Db, root: &str) -> String {
    curation_row(node_db, root, "", "").await.unwrap_or_else(|| MODE_TRUSTED.to_string())
}

/// The bit itself: does this author's node SPEAK about this reply - to the door, and on
/// every public read of their post's thread. An explicit verdict outranks the mode; the
/// trusted default serves repliers the author dials and holds strangers for the nod; 'all' flips
/// the choice into suppressing; 'none' is the "no comments" switch. Suppression mutes the
/// author's amplification, never the reply's existence on its own author's chain.
pub async fn servable(state: &AppState, root: &str, replier: &str, reply_doc: &str) -> bool {
    // The author's own reply is AUTHORING, not commenting (Curtis, 2026-08-28: a self-reply
    // was held for the nod because nobody follows themselves). It is never curated - not
    // held, not suppressible, and not silenced by the no-comments switch, which is about
    // other people's words on your post.
    if replier == root {
        return true;
    }
    let verdict = curation_row(&state.node_db, root, replier, reply_doc).await;
    if verdict.as_deref() == Some(VERDICT_SUPPRESSED) {
        return false;
    }
    // The switch is absolute (caught by its own acceptance, 2026-08-27): "no comments"
    // silences the whole thread, PAST approvals included - anything less and the switch
    // would be "no comments except the ones there already were", which nobody means by it.
    match curation_mode(&state.node_db, root).await.as_str() {
        MODE_NONE => false,
        MODE_ALL => true,
        _ => {
            // The trusted default admits everyone the author KNOWS - any dial: followed,
            // trusted, or read for rebroadcasts (Curtis, 2026-09-05: a trusted-but-unread
            // replier is no stranger) - and holds the rest for the nod.
            verdict.as_deref() == Some(VERDICT_APPROVED)
                || crate::net::subscriptions::dials(&state.node_db, root, replier)
                    .await
                    .unwrap_or(false)
        }
    }
}

/// The dossier's reply ledger (2026-08-31): every row the memo holds for one post - direct
/// children and the known tree - with the road each arrived by. `(author, doc, direct,
/// claimed_ms, noted_ms, learned_via)`, oldest-noted first.
pub async fn ledger_for(
    node_db: &Db,
    root: &str,
    doc: &str,
) -> Result<Vec<(String, String, bool, i64, i64, String)>> {
    type Row = (String, String, String, String, i64, i64, String);
    let rows: Vec<Row> = node_db
        .fetch_all(
            "SELECT reply_author, reply_doc, parent_author, parent_doc,
                    claimed_ms, noted_ms, learned_via
             FROM post_replies
             WHERE ((parent_author = ?1 AND parent_doc = ?2)
                OR (root_author = ?1 AND root_doc = ?2)) AND group_id IS NULL
             ORDER BY noted_ms",
            (root, doc),
        )
        .await
        .context("reading the reply ledger")?;
    Ok(rows
        .into_iter()
        .map(|(author, rdoc, pa, pd, claimed_ms, noted_ms, learned_via)| {
            let direct = pa == root && pd == doc;
            (author, rdoc, direct, claimed_ms, noted_ms, learned_via)
        })
        .collect())
}

/// One page of the door's index for one post: rowid-cursored over the replies memo (an
/// upsert keeps its rowid, so a re-noted reply is not re-served; a new one appears; a
/// receded one vanishes), each row resolved to the replier's own signed proof from
/// whichever shelf holds it - kept envelope evidence, the fragment shelf, or the replier's
/// mirrored chain. Rows the curation bit withholds still advance the cursor - the page
/// walks the index, the bit decides what speaks.
pub async fn door_page(
    state: &AppState,
    parent_author: &str,
    parent_doc: &str,
    since: u64,
) -> (Vec<ringtome_proto::fragment::ReplyProof>, u64) {
    let hosted = crate::identity::hosted_roots(&state.node_db).await.unwrap_or_default();
    if !hosted.iter().any(|r| r == parent_author) {
        return (Vec::new(), since); // not this node's author, not this node's door
    }
    // A settled post's door is shut (PROJECT_PLAN's Post visibility): the author's node hands out nothing.
    if let Ok(Some(db)) = state.user_dbs.get(parent_author).await {
        if let Ok(doc) = hex::decode(parent_doc) {
            if let Ok(doc) = <[u8; 16]>::try_from(doc.as_slice()) {
                if let Ok(Some(p)) = crate::record::documents::public_doc(&db, &doc).await {
                    if p.settled {
                        return (Vec::new(), since);
                    }
                }
            }
        }
    }
    let rows: Vec<(i64, String, String)> = match state
        .node_db
        .fetch_all(
            "SELECT rowid, reply_author, reply_doc FROM post_replies
             WHERE parent_author = ?1 AND parent_doc = ?2 AND rowid > ?3 AND group_id IS NULL
             ORDER BY rowid LIMIT ?4",
            (parent_author, parent_doc, since as i64, DOOR_PAGE),
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::debug!(error = ?e, "door index read failed");
            return (Vec::new(), since);
        }
    };
    let mut cursor = since;
    let mut proofs = Vec::new();
    for (rowid, replier_hex, doc_hex) in rows {
        cursor = rowid as u64;
        if !servable(state, parent_author, &replier_hex, &doc_hex).await {
            continue;
        }
        let Some(replier) = crate::pubkey::decode(&replier_hex) else {
            continue;
        };
        if let Some((entry, auth_path)) = resolve_proof(state, &replier_hex, &doc_hex).await {
            proofs.push(ringtome_proto::fragment::ReplyProof { replier, entry, auth_path });
        }
    }
    (proofs, cursor)
}

/// The proof for one reply, from whichever shelf holds it. Cheapest first: the kept
/// envelope evidence and the fragment shelf are node.db reads; the mirror is a database
/// open and pays last.
async fn resolve_proof(
    state: &AppState,
    replier_hex: &str,
    doc_hex: &str,
) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    if let Ok(Some(found)) = evidence_for(&state.node_db, replier_hex, doc_hex).await {
        return Some(found);
    }
    if let Ok(Some(found)) =
        crate::fragments::held_proof(&state.node_db, replier_hex, doc_hex).await
    {
        return Some(found);
    }
    let doc_bytes = hex::decode(doc_hex).ok()?;
    let doc_id = <[u8; 16]>::try_from(doc_bytes.as_slice()).ok()?;
    let db = state.user_dbs.get(replier_hex).await.ok().flatten()?;
    let entry = crate::record::documents::public_header_entry(&db, &doc_id).await.ok().flatten()?;
    let path = crate::record::documents::auth_path_for(&db, replier_hex, &entry).await.ok()?;
    Some((entry.bytes().to_vec(), path))
}

/// The reading side's budget: whether a visit may dial the author's door now, and from
/// which cursor. `force` is the refresh affordance - a human asking again on purpose.
pub async fn should_ask(
    node_db: &Db,
    parent_author: &str,
    parent_doc: &str,
    force: bool,
) -> Option<u64> {
    let row: Option<(i64, i64)> = node_db
        .fetch_optional(
            "SELECT cursor, asked_ms FROM reply_cursors
             WHERE parent_author = ?1 AND parent_doc = ?2",
            (parent_author, parent_doc),
        )
        .await
        .ok()
        .flatten();
    let (cursor, asked_ms) = row.unwrap_or((0, 0));
    if force {
        // The deliberate re-ask starts over. The cursor idiom's one mismatch with a
        // MUTABLE bit (caught by the nod's own acceptance, 2026-08-27): a withheld row
        // advances the cursor, so a resume can never see it approved later - the human's
        // refresh re-reads the whole index, and the note() upsert makes the repeats free.
        return Some(0);
    }
    if now_ms() - asked_ms < ASK_COOLDOWN_MS {
        return None;
    }
    Some(cursor as u64)
}

/// Record an ask's outcome: the door's new cursor, and the stamp the cooldown reads.
pub async fn record_ask(
    node_db: &Db,
    parent_author: &str,
    parent_doc: &str,
    cursor: u64,
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO reply_cursors (parent_author, parent_doc, cursor, asked_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (parent_author, parent_doc) DO UPDATE SET
                 cursor = excluded.cursor, asked_ms = excluded.asked_ms",
            (parent_author, parent_doc, cursor as i64, now_ms()),
        )
        .await
        .context("recording a door ask")?;
    Ok(())
}

/// Learn one verified page: note each claim into the memo (the thread shows the reply, by
/// name at least, on the next read) and go fetch the words through the ordinary machinery -
/// the replier's own public post, wanted from the replier themself. Claims teach WHICH
/// documents exist; `Want` fetches them; intake notes the fragment like any other.
pub async fn learn(
    state: &AppState,
    parent_author: &str,
    parent_doc: &str,
    verified: Vec<(ringtome_proto::fragment::ReplyProof, [u8; 16], i64)>,
) {
    let parent = (parent_author.to_string(), parent_doc.to_string());
    for (proof, reply_doc, claimed_ms) in verified {
        let replier_hex = hex::encode(proof.replier);
        let doc_hex = hex::encode(reply_doc);
        // The root link is not in hand here (the proof pins the parent); parent-as-root is
        // the honest default and the fragment intake corrects it from the full header.
        if let Err(e) =
            note(&state.node_db, &parent, &parent, &replier_hex, &doc_hex, claimed_ms, "door").await
        {
            tracing::debug!(error = ?e, "could not note a door-learned reply");
            continue;
        }
        let state = state.clone();
        tokio::spawn(async move {
            crate::fragments::fetch_post(&state, &replier_hex, &proof.replier, &reply_doc).await;
        });
    }
}

/// One group reply's link, as the group's derivation finds it (roster.rs `rejournal`).
pub struct GroupReply {
    pub parent: (String, String),
    pub root: (String, String),
    pub reply: (String, String),
    pub claimed_ms: i64,
}

/// A group's reply links, as the group now stands: `replies` noted with the group, then the
/// group's rows not noted swept - a reply taken down or hidden, or its group's whole thread gone.
pub async fn keep_group(node_db: &Db, group: &[u8; 16], replies: &[GroupReply]) -> Result<()> {
    let cutoff = now_ms();
    for r in replies {
        node_db
            .execute(
                "INSERT INTO post_replies
                   (parent_author, parent_doc, reply_author, reply_doc,
                    root_author, root_doc, claimed_ms, noted_ms, learned_via, group_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'group', ?9)
                 ON CONFLICT (parent_author, parent_doc, reply_author, reply_doc) DO UPDATE SET
                   root_author = excluded.root_author,
                   root_doc = excluded.root_doc,
                   claimed_ms = excluded.claimed_ms,
                   noted_ms = excluded.noted_ms,
                   learned_via = excluded.learned_via,
                   group_id = excluded.group_id",
                (
                    r.parent.0.as_str(),
                    r.parent.1.as_str(),
                    r.reply.0.as_str(),
                    r.reply.1.as_str(),
                    r.root.0.as_str(),
                    r.root.1.as_str(),
                    r.claimed_ms,
                    now_ms(),
                    group.to_vec(),
                ),
            )
            .await
            .context("noting a group reply link")?;
    }
    node_db
        .execute(
            "DELETE FROM post_replies WHERE group_id = ?1 AND noted_ms < ?2",
            (group.to_vec(), cutoff),
        )
        .await
        .context("sweeping a group's reply links")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group's reply links share the memo but never its public reads (plans/GROUPS.md,
    /// section 7): the public level and the door's index see none of them, the group's level
    /// sees them, the replier's public sweep leaves them be, and the group's own sweep takes them.
    #[tokio::test]
    async fn a_groups_replies_stay_the_groups() {
        let db = crate::db::test_node_db().await;
        let (parent, group) = (("aa".repeat(32), "11".repeat(16)), [7u8; 16]);
        let reply = ("bb".repeat(32), "22".repeat(16));
        let link = GroupReply {
            parent: parent.clone(),
            root: parent.clone(),
            reply: reply.clone(),
            claimed_ms: 5,
        };
        keep_group(&db, &group, &[link]).await.unwrap();
        let (public, _) = replies_level(&db, &parent.0, &parent.1, None).await.unwrap();
        assert!(public.is_empty(), "a public read sees no group's reply");
        let (paged, _) = replies_of(&db, &parent.0, &parent.1, None, None).await.unwrap();
        assert!(paged.is_empty());
        assert!(ledger_for(&db, &parent.0, &parent.1).await.unwrap().is_empty());
        let (theirs, _) = replies_level(&db, &parent.0, &parent.1, Some(&group)).await.unwrap();
        assert_eq!(theirs.len(), 1, "the group's level does");
        assert_eq!(theirs[0].doc_id, reply.1);

        // The replier's public fold sweeps their public rows only.
        db.execute(
            "DELETE FROM post_replies
             WHERE reply_author = ?1 AND noted_ms < ?2 AND group_id IS NULL",
            (reply.0.as_str(), now_ms() + 1),
        )
        .await
        .unwrap();
        let (theirs, _) = replies_level(&db, &parent.0, &parent.1, Some(&group)).await.unwrap();
        assert_eq!(theirs.len(), 1, "the public sweep leaves the group's row");

        // The group's derivation, seeing no reply now, takes it.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        keep_group(&db, &group, &[]).await.unwrap();
        let (theirs, _) = replies_level(&db, &parent.0, &parent.1, Some(&group)).await.unwrap();
        assert!(theirs.is_empty(), "the group's sweep does");
    }

    /// The memo's lifecycle in miniature: noted, re-noted (idempotent), paged in claimed
    /// order, and receded by the stamp sweep when a rewrite no longer sees it.
    #[tokio::test]
    async fn noted_paged_and_receded() {
        let db = crate::db::test_node_db().await;
        let parent = ("aa".repeat(32), "11".repeat(16));
        let root = parent.clone();
        note(&db, &parent, &root, &"bb".repeat(32), &"22".repeat(16), 5, "chain").await.unwrap();
        note(&db, &parent, &root, &"cc".repeat(32), &"33".repeat(16), 3, "chain").await.unwrap();
        note(&db, &parent, &root, &"bb".repeat(32), &"22".repeat(16), 5, "chain").await.unwrap();

        let (page, more) = replies_of(&db, &parent.0, &parent.1, None, None).await.unwrap();
        assert!(!more);
        assert_eq!(page.len(), 2, "idempotent noting: one row per reply");
        assert_eq!(page[0].claimed_ms, 3, "oldest first - a conversation reads downward");

        // The sweep, in production's exact order: cutoff FIRST, then the rewrite's notes
        // (stamped at-or-after it), then the delete of what the rewrite did not touch.
        // The tick of separation kills the same-millisecond hazard the first version of
        // this test had and the serialized fold lane never does.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let cutoff = now_ms();
        note(&db, &parent, &root, &"cc".repeat(32), &"33".repeat(16), 3, "chain").await.unwrap();
        db.execute(
            "DELETE FROM post_replies WHERE reply_author = ?1 AND noted_ms < ?2",
            ("bb".repeat(32), cutoff),
        )
        .await
        .unwrap();
        let (page, _) = replies_of(&db, &parent.0, &parent.1, None, None).await.unwrap();
        assert_eq!(page.len(), 1, "the header left the shelf; the row went with it");
        assert_eq!(page[0].author, "cc".repeat(32));
    }

    /// The foot-line count: a root sees its whole known tree, a mid-thread reply its
    /// direct children, and the max-merge never double-counts.
    #[tokio::test]
    async fn known_counts_root_tree_and_direct_children() {
        let db = crate::db::test_node_db().await;
        let root = ("aa".repeat(32), "11".repeat(16));
        let mid = ("bb".repeat(32), "22".repeat(16));
        // bb answers aa's post; cc answers bb's reply (root copied from the thread top).
        note(&db, &root, &root, &"bb".repeat(32), &"22".repeat(16), 1, "chain").await.unwrap();
        note(&db, &mid, &root, &"cc".repeat(32), &"33".repeat(16), 2, "chain").await.unwrap();
        let posts = vec![root.clone(), mid.clone(), ("dd".repeat(32), "44".repeat(16))];
        let counts = known_counts(&db, &posts).await.unwrap();
        assert_eq!(counts.get(&root), Some(&2), "the root counts its whole known tree");
        assert_eq!(counts.get(&mid), Some(&1), "a mid-thread reply counts its direct children");
        assert_eq!(counts.get(&posts[2]), None, "no replies, no entry - the foot stays quiet");
    }

    /// The foot-line count SEEKS, by the post's full key, on both sides. Asked by doc alone it
    /// scanned the node's whole reply memo, twice per feed page, and a scan over test-sized
    /// data is fast - so the shape is asserted, not the time (`known_counts_at_scale` is the
    /// timing, by name).
    #[tokio::test]
    async fn known_counts_seeks_both_indexes() {
        let db = crate::db::test_node_db().await;
        let rows: Vec<(i64, i64, i64, String)> =
            db.fetch_all(&format!("EXPLAIN QUERY PLAN {KNOWN_COUNT}"), ("a", "d")).await.unwrap();
        let plan: String =
            rows.iter().map(|(_, _, _, d)| d.as_str()).collect::<Vec<_>>().join(" | ");
        assert!(!plan.contains("SCAN post_replies"), "the counts must not scan, got: {plan}");
        assert!(
            plan.contains("post_replies_by_root (root_author=? AND root_doc=?)"),
            "the tree count seeks the root index by the full key, got: {plan}"
        );
        assert!(
            plan.contains("(parent_author=? AND parent_doc=?)"),
            "the direct count seeks the primary key by the full key, got: {plan}"
        );
    }

    /// The timing behind the fix (2026-10-07): a node memo of 2^17 replies spread over 4,096
    /// threads, and a 20-post feed page counted - the replaced doc-only GROUP BYs beside
    /// `known_counts` as it is now. Encrypted on disk, like production. Ignored in the suite -
    /// it measures, it does not judge; run it by name.
    #[tokio::test]
    #[ignore = "a timing, not a judgment: run it by name"]
    async fn known_counts_at_scale() {
        let dir = std::env::temp_dir().join(format!("ringtome-replycount-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let keystore = crate::keystore::Keystore::load(&dir).unwrap();
        let db = crate::db::open_database(&dir.join("node.db"), &keystore).await.unwrap();
        crate::migrations::climb(&db, crate::migrations::NODE, "node").await.unwrap();
        // One reply, then doubled: each copy a new replier, threads cycling over 4,096 roots.
        db.execute(
            "INSERT INTO post_replies (parent_author, parent_doc, reply_author, reply_doc,
                                       root_author, root_doc, claimed_ms, noted_ms)
             VALUES (printf('%064x', 0), printf('%032x', 0), printf('%064x', 1),
                     printf('%032x', 1), printf('%064x', 0), printf('%032x', 0), 0, 0)",
            (),
        )
        .await
        .unwrap();
        for k in 0..17 {
            db.execute(
                &format!(
                    "INSERT INTO post_replies (parent_author, parent_doc, reply_author, reply_doc,
                                               root_author, root_doc, claimed_ms, noted_ms)
                     SELECT printf('%064x', (rowid + {n}) % 4096), printf('%032x', (rowid + {n}) % 4096),
                            printf('%064x', rowid + {n}), printf('%032x', rowid + {n}),
                            printf('%064x', (rowid + {n}) % 4096), printf('%032x', (rowid + {n}) % 4096),
                            0, 0
                     FROM post_replies",
                    n = 1_i64 << k
                ),
                (),
            )
            .await
            .unwrap();
        }
        db.checkpoint().await.unwrap();
        let (held,): (i64,) = db.fetch_one("SELECT COUNT(*) FROM post_replies", ()).await.unwrap();
        let posts: Vec<(String, String)> =
            (0..20).map(|i| (format!("{:064x}", i * 7), format!("{:032x}", i * 7))).collect();
        let quoted: Vec<String> = posts.iter().map(|(_, d)| format!("'{d}'")).collect();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for _ in 0..7 {
            let t = std::time::Instant::now();
            for (a, d) in [("root_author", "root_doc"), ("parent_author", "parent_doc")] {
                let _: Vec<(String, String, i64)> = db
                    .fetch_all(
                        &format!(
                            "SELECT {a}, {d}, COUNT(*) FROM post_replies
                             WHERE {d} IN ({}) GROUP BY {a}, {d}",
                            quoted.join(",")
                        ),
                        (),
                    )
                    .await
                    .unwrap();
            }
            before.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = std::time::Instant::now();
            let counts = known_counts(&db, &posts).await.unwrap();
            after.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(counts.len(), 20, "sanity: every post on the page has replies");
        }
        before.sort_by(f64::total_cmp);
        after.sort_by(f64::total_cmp);
        eprintln!(
            "held {held}: replaced GROUP BYs {:.2}ms | known_counts {:.2}ms (20 posts)",
            before[3], after[3]
        );
        drop(db);
        std::fs::remove_dir_all(&dir).ok();
    }
}
