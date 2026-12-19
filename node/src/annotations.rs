//! The annotations memo (PROJECT_PLAN's Public annotations, slice 2): what every post is said to be, by whom,
//! as this node can verify it from the chains it holds.
//!
//! Source: each held persona's `ANNOTATIONS_PUBLIC` chain, folded on the fold lane per
//! annotator - only when that chain moved, and only the statements past the last mark
//! (the share fold's discipline; a boot-reset mark makes the first pass after a restart
//! the full one). A present statement upserts a row; a retraction deletes it. Slice 3
//! adds the fragment road: proofs that arrive with a post note the same rows.
//!
//! Reads are page-scoped by the posts on screen. The memo never decides whose labels a
//! reader sees - that is the display register's, applied at read - so it holds everything
//! it can verify, blocked annotators included (a block stays home).
//!
//! Sealed labels (PROJECT_PLAN's Replies under the author's seal, ruling 7, 2026-09-10): a
//! statement about a sealed post rides the lane as `sealed=<hex>` - the real `key=value`
//! encrypted under the post's key, so "divorce" never leaves the room. The fold notes it raw
//! until this node holds the key, then opens it in place (`open_sealed`, which the body door
//! calls with the key in hand); every reader filters opened rows by the viewer's standing
//! with the seal's holder, and a raw row is never served. One decrypt point, every consumer
//! unchanged.
//!
//! Owns the `doc_annotations` SQL (tests/conventions.rs).

use anyhow::{Context, Result};

use crate::clock::now_ms;
use crate::db::Db;
use crate::AppState;

/// One known label, as the surfaces serve it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KnownAnnotation {
    pub annotator: String,
    pub key: String,
    pub value: String,
}

/// The lane's key for a sealed statement: its value is the ciphertext, hex.
pub const SEALED_KEY: &str = "sealed";

/// Seal one statement under a post's key: `key=value` encrypted, as the lane carries it.
pub fn seal_statement(post_key: &[u8; 32], key: &str, value: &str) -> Result<String> {
    let plain = format!("{key}={value}");
    let sealed = crate::record::private::seal_post_body(post_key, plain.as_bytes())
        .map_err(|e| anyhow::anyhow!("sealing a label: {e}"))?;
    Ok(hex::encode(sealed))
}

/// Open one sealed statement with the post's key: the `(key, value)` it carries, or None
/// when the key is wrong or the bytes are not a statement.
pub fn open_statement(sealed_hex: &str, post_key: &[u8; 32]) -> Option<(String, String)> {
    let bytes = hex::decode(sealed_hex).ok()?;
    let plain = crate::record::private::open_post_body(&bytes, post_key)?;
    let text = String::from_utf8(plain).ok()?;
    let (k, v) = text.split_once('=')?;
    if k.is_empty() {
        return None;
    }
    Some((k.to_string(), v.to_string()))
}

/// How many tags one person may put on somebody else's post (Curtis, 2026-09-27): a word or
/// two of their own, never a wall of them. The author's own tags are not counted here - they
/// have publish's cap (`REPLICATED_TAGS_CAP`). The client says the same number
/// (js/pure/annotations.js `MAX_TAGS_PER_LABELLER`; tests/conventions.rs pins the pair).
pub const MAX_TAGS_PER_LABELLER: usize = 2;

/// Is this tag ONE emoji - a reaction? One pictographic cluster: a base emoji with optional
/// variation selector and skin tone, ZWJ-joined to more of the same. The client's rule
/// (js/pure/annotations.js `isEmojiTag`), restated.
pub fn is_emoji_tag(value: &str) -> bool {
    static ONE_EMOJI: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^\p{Extended_Pictographic}\x{FE0F}?\p{Emoji_Modifier}?(?:\x{200D}\p{Extended_Pictographic}\x{FE0F}?\p{Emoji_Modifier}?)*$",
        )
        .expect("the one-emoji pattern compiles")
    });
    ONE_EMOJI.is_match(value)
}

/// Which tags on a post stand, as every reader reads them (Curtis, 2026-09-27): an author
/// reacts to nobody's post by reacting to their own, so the author's emoji tags fall; and
/// anyone else's tags stand only [`MAX_TAGS_PER_LABELLER`] to a person - the first in
/// code-point order, which needs no clock, so every node keeps the same two whatever order
/// it learned them in. The client's door stops at two; this is for everyone else's door.
/// Everything that is not a tag passes untouched, in its order.
fn bounded(rows: Vec<MemoRow>) -> Vec<MemoRow> {
    let mut tags: std::collections::HashMap<(&str, &str, &str), Vec<&str>> = Default::default();
    for r in &rows {
        if r.key == TAG_KEY && r.annotator != r.target_author {
            tags.entry((&r.target_author, &r.target_doc, &r.annotator)).or_default().push(&r.value);
        }
    }
    let mut kept: std::collections::HashSet<(String, String, String, String)> = Default::default();
    for ((ta, td, annotator), mut values) in tags {
        values.sort_unstable();
        values.dedup();
        for v in values.into_iter().take(MAX_TAGS_PER_LABELLER) {
            kept.insert((ta.to_string(), td.to_string(), annotator.to_string(), v.to_string()));
        }
    }
    rows.into_iter()
        .filter(|r| {
            if r.key != TAG_KEY {
                return true;
            }
            if r.annotator == r.target_author {
                return !is_emoji_tag(&r.value);
            }
            kept.contains(&(
                r.target_author.clone(),
                r.target_doc.clone(),
                r.annotator.clone(),
                r.value.clone(),
            ))
        })
        .collect()
}

const TAG_KEY: &str = ringtome_proto::PublicAnnotation::TAG_KEY;

/// One plain statement about a post, for a reader whose labels aren't in the memo - a group's,
/// off its lanes (roster.rs).
pub struct Statement {
    pub annotator: String,
    pub target_author: String,
    pub target_doc: String,
    pub key: String,
    pub value: String,
}

/// Which of these statements stand, by the rules every reader reads public labels by
/// ([`bounded`]): an author's reaction to their own post falls, and anyone else's tags stand two
/// to a person.
pub fn labels_that_stand(statements: Vec<Statement>) -> Vec<Statement> {
    let rows = statements
        .into_iter()
        .map(|s| MemoRow {
            target_author: s.target_author,
            target_doc: s.target_doc,
            annotator: s.annotator,
            key: s.key,
            value: s.value,
            sealed: false,
            holder: None,
            holder_doc: None,
            group: None,
        })
        .collect();
    bounded(rows)
        .into_iter()
        .map(|r| Statement {
            annotator: r.annotator,
            target_author: r.target_author,
            target_doc: r.target_doc,
            key: r.key,
            value: r.value,
        })
        .collect()
}

/// The memo's `emoji` column for a label (node rung 0056): 1 for a tag that is one emoji - a
/// reaction - so SQL can drop an author's reaction to their own post without the regex.
fn reaction_flag(key: &str, value: &str) -> i64 {
    i64::from(key == TAG_KEY && is_emoji_tag(value))
}

/// Who may see an opened sealed row: the holder themself, or anyone the holder publishes
/// trust for (the body door's rule, PROJECT_PLAN's Replies under the author's seal).
async fn holder_admits(
    state: &AppState,
    holder: &str,
    holder_doc: &str,
    viewer: Option<&str>,
) -> bool {
    let Some(v) = viewer else { return false };
    crate::idface::seal_lists(state, holder, holder_doc, v, None).await
}

/// Which of these rows the viewer may see: every open row, a sealed row only when its holder
/// admits the viewer - judged once per holder - and a group post's label only when the viewer is
/// in that group (ONE_FEED.md, slice 4), judged once per group. Raw `sealed` rows never; with no
/// viewer, no group row.
async fn admitted(state: &AppState, rows: Vec<MemoRow>, viewer: Option<&str>) -> Vec<MemoRow> {
    let mut verdicts: std::collections::HashMap<String, bool> = Default::default();
    let mut groups: std::collections::HashMap<[u8; 16], bool> = Default::default();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        if r.key == SEALED_KEY {
            continue;
        }
        if let Some(group) = r.group {
            let Some(v) = viewer else { continue };
            let ok = match groups.get(&group) {
                Some(ok) => *ok,
                None => {
                    let ok = crate::roster::is_member(state, &group, v).await;
                    groups.insert(group, ok);
                    ok
                }
            };
            if !ok {
                continue;
            }
        }
        if r.sealed {
            let Some(holder) = r.holder.clone() else { continue };
            let holder_doc = r.holder_doc.clone().unwrap_or_else(|| r.target_doc.clone());
            let at = format!("{holder}/{holder_doc}");
            let ok = match verdicts.get(&at) {
                Some(v) => *v,
                None => {
                    let v = holder_admits(state, &holder, &holder_doc, viewer).await;
                    verdicts.insert(at, v);
                    v
                }
            };
            if !ok {
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// One post's memo rows, the author's own first: a seek on `doc_annotations_sealed_as`, whose
/// lead is the post's full key. Named so the plan test pins the statement that runs.
const POST_ROWS: &str =
    "SELECT target_author, target_doc, annotator, key, value, sealed, holder_root, holder_doc,
       group_id
     FROM doc_annotations WHERE target_author = ?1 AND target_doc = ?2
     ORDER BY (annotator = target_author) DESC, noted_ms";

/// The memo's rows for these posts, post by post, each post's author's own first. One
/// statement per post, by its full key: the single `target_doc IN (…)` read this replaced
/// asked an index that leads with the author, so every feed page scanned the node's whole
/// annotation memo and sorted it (the 2026-10-07 plan audit).
async fn fetch_rows(node_db: &Db, posts: &[(String, String)]) -> Result<Vec<MemoRow>> {
    let unique: std::collections::BTreeSet<&(String, String)> =
        posts.iter().filter(|(_, d)| !d.is_empty()).collect();
    let mut out = Vec::new();
    for (author, doc) in unique {
        let rows: Vec<MemoTuple> = node_db
            .fetch_all(POST_ROWS, (author.as_str(), doc.as_str()))
            .await
            .context("reading known annotations")?;
        out.extend(rows.into_iter().map(memo_row));
    }
    Ok(out)
}

/// A memo row as the readers fetch it.
struct MemoRow {
    target_author: String,
    target_doc: String,
    annotator: String,
    key: String,
    value: String,
    sealed: bool,
    holder: Option<String>,
    holder_doc: Option<String>,
    /// The group the post belongs to, for a group post's label (node rung 90).
    group: Option<[u8; 16]>,
}

type MemoTuple =
    (String, String, String, String, String, i64, Option<String>, Option<String>, Vec<u8>);

fn memo_row(
    (ta, td, annotator, key, value, sealed, holder, holder_doc, group): MemoTuple,
) -> MemoRow {
    MemoRow {
        target_author: ta,
        target_doc: td,
        annotator,
        key,
        value,
        sealed: sealed != 0,
        holder,
        holder_doc,
        group: <[u8; 16]>::try_from(group.as_slice()).ok(),
    }
}

/// Open every raw sealed statement about one post with its key, in place: the row becomes
/// the plain label, marked sealed, naming the holder whose trust admits readers. The body
/// door calls this with the key it just used - the moment a reader is proven entitled to
/// the words is the moment their node may hold the labels open.
pub async fn open_sealed(
    node_db: &Db,
    target_author: &str,
    target_doc: &str,
    holder: &str,
    holder_doc: &str,
    post_key: &[u8; 32],
) -> Result<Vec<String>> {
    let mut opened: Vec<String> = Vec::new();
    let raw: Vec<(String, String, i64, String)> = node_db
        .fetch_all(
            "SELECT annotator, value, noted_ms, learned_via FROM doc_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND key = ?3",
            (target_author, target_doc, SEALED_KEY),
        )
        .await
        .context("reading raw sealed labels")?;
    for (annotator, sealed_hex, noted_ms, learned_via) in raw {
        let Some((k, v)) = open_statement(&sealed_hex, post_key) else { continue };
        node_db
            .execute(
                "INSERT INTO doc_annotations
                   (target_author, target_doc, annotator, key, value, noted_ms, learned_via, sealed, holder_root, holder_doc, sealed_as, emoji)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11)
                 ON CONFLICT (target_author, target_doc, annotator, key, value) DO UPDATE SET
                   sealed = 1, holder_root = excluded.holder_root, holder_doc = excluded.holder_doc, sealed_as = excluded.sealed_as",
                (target_author, target_doc, annotator.as_str(), k.as_str(), v.as_str(), noted_ms, learned_via.as_str(), holder, holder_doc, sealed_hex.as_str(), reaction_flag(&k, &v)),
            )
            .await
            .context("opening a sealed label")?;
        crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
        node_db
            .execute(
                "DELETE FROM doc_annotations
                 WHERE target_author = ?1 AND target_doc = ?2 AND annotator = ?3 AND key = ?4 AND value = ?5",
                (target_author, target_doc, annotator.as_str(), SEALED_KEY, sealed_hex.as_str()),
            )
            .await
            .context("retiring a raw sealed label")?;
        crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
        if k == TAG_KEY && !opened.contains(&annotator) {
            opened.push(annotator);
        }
    }
    // Who said a tag in there: the scores that weigh them are the caller's to move (score.rs).
    Ok(opened)
}

/// Note a sealed statement as the fold meets it: opened when this node already holds the
/// post's own key (the author's node, or a reader who has read it), else raw, to be opened
/// by `open_sealed` when the key arrives.
async fn note_sealed(
    node_db: &Db,
    target_author: &str,
    target_doc: &str,
    annotator: &str,
    sealed_hex: &str,
    learned_via: &str,
) -> Result<()> {
    let opened = match crate::postkeys::lookup(node_db, target_author, target_doc).await? {
        Some(key) => open_statement(sealed_hex, &key),
        None => None,
    };
    match opened {
        Some((k, v)) => {
            node_db
                .execute(
                    "INSERT INTO doc_annotations
                       (target_author, target_doc, annotator, key, value, noted_ms, learned_via, sealed, holder_root, holder_doc, sealed_as, emoji)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?1, ?2, ?8, ?9)
                     ON CONFLICT (target_author, target_doc, annotator, key, value) DO UPDATE SET
                       noted_ms = excluded.noted_ms, learned_via = excluded.learned_via,
                       sealed = 1, holder_root = excluded.holder_root, holder_doc = excluded.holder_doc, sealed_as = excluded.sealed_as",
                    (target_author, target_doc, annotator, k.as_str(), v.as_str(), now_ms(), learned_via, sealed_hex, reaction_flag(&k, &v)),
                )
                .await
                .context("noting an opened sealed label")?;
            crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
        }
        None => {
            node_db
                .execute(
                    "INSERT INTO doc_annotations
                       (target_author, target_doc, annotator, key, value, noted_ms, learned_via, sealed, holder_root, sealed_as)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, NULL, ?5)
                     ON CONFLICT (target_author, target_doc, annotator, key, value) DO UPDATE SET
                       noted_ms = excluded.noted_ms, learned_via = excluded.learned_via",
                    (target_author, target_doc, annotator, SEALED_KEY, sealed_hex, now_ms(), learned_via),
                )
                .await
                .context("noting a raw sealed label")?;
            crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
        }
    }
    Ok(())
}

/// Every post one person has a tag on, or a sealed statement that may open to one - what a
/// reader's scores must look at again when their dial on that person moves (score.rs). A group
/// post's (any `group_id`) as well: a member's best and hot rank it like any post, and a reader
/// outside the group has no row of it to rank.
pub async fn targets_of(node_db: &Db, annotator: &str) -> Result<Vec<(String, String)>> {
    node_db
        .fetch_all(
            "SELECT DISTINCT target_author, target_doc FROM doc_annotations
             WHERE annotator = ?1 AND key IN ('tag', 'sealed')",
            (annotator,),
        )
        .await
        .context("reading a labeller's posts")
}

/// One label a group's fold counted, as the memo keeps it: `(post author, post doc, annotator,
/// key, value)`, all hex or text.
pub type GroupLabelRow = (String, String, String, String, String);

/// Write a group's counted labels into the memo (ONE_FEED.md, slice 4): each upserted with the
/// group and this derivation's `mark`, then the group's rows without it swept - nothing cleared
/// first, so a reader never meets a group's labels missing. Scores and the tag cloud hear of it.
pub async fn keep_group_labels(
    state: &AppState,
    group: &[u8; 16],
    rows: &[GroupLabelRow],
    mark: i64,
) -> Result<()> {
    let db = &state.node_db;
    for (author, doc, annotator, key, value) in rows {
        db.execute(
            "INSERT INTO doc_annotations
               (target_author, target_doc, annotator, key, value, noted_ms, learned_via, emoji,
                group_id, group_mark)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'group', ?7, ?8, ?9)
             ON CONFLICT (target_author, target_doc, annotator, key, value) DO UPDATE SET
               group_id = excluded.group_id, group_mark = excluded.group_mark",
            (
                author.as_str(),
                doc.as_str(),
                annotator.as_str(),
                key.as_str(),
                value.as_str(),
                now_ms(),
                reaction_flag(key, value),
                group.to_vec(),
                mark,
            ),
        )
        .await
        .context("noting a group label")?;
    }
    db.execute(
        "DELETE FROM doc_annotations WHERE group_id = ?1 AND group_mark < ?2",
        (group.to_vec(), mark),
    )
    .await
    .context("sweeping a group's labels")?;
    crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
    let mut touched: Vec<(String, String, String)> = rows
        .iter()
        .filter(|(_, _, _, key, _)| key == TAG_KEY)
        .map(|(author, doc, annotator, _, _)| (author.clone(), doc.clone(), annotator.clone()))
        .collect();
    touched.sort();
    touched.dedup();
    crate::score::labels_moved(state, &touched).await;
    Ok(())
}

/// The fold-lane hook: fold one annotator's statements past the mark.
pub async fn refresh_from(state: &AppState, annotator: &str, force: bool) {
    if let Err(e) = refresh_inner(state, annotator, force).await {
        tracing::debug!(annotator = %annotator, error = ?e, "annotations memo refresh failed");
    }
}

async fn refresh_inner(state: &AppState, annotator: &str, force: bool) -> Result<()> {
    let Ok(Some(db)) = state.user_dbs.get(annotator).await else {
        return Ok(());
    };
    let rows =
        crate::record::imaol::public_annotations(&db).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(db);
    let mark = if force { None } else { state.sweep_marks.last("annotations", annotator) };
    if let Some(newest) = rows.iter().map(|r| r.received_at_ms).max() {
        state.sweep_marks.record("annotations", annotator, newest);
    }
    let mut touched: Vec<(String, String, String)> = Vec::new();
    for r in rows {
        if let Some(m) = mark {
            if r.received_at_ms < m {
                continue;
            }
        }
        let doc_hex = hex::encode(r.target_doc);
        if r.key == TAG_KEY || r.key == SEALED_KEY {
            touched.push((r.target_author.clone(), doc_hex.clone(), annotator.to_string()));
        }
        if r.present && r.key == SEALED_KEY {
            note_sealed(&state.node_db, &r.target_author, &doc_hex, annotator, &r.value, "chain")
                .await?;
        } else if r.present {
            note(&state.node_db, &r.target_author, &doc_hex, annotator, &r.key, &r.value, "chain")
                .await?;
        } else {
            forget(&state.node_db, &r.target_author, &doc_hex, annotator, &r.key, &r.value).await?;
        }
    }
    // The readers who weigh this person see it in their scores (score.rs).
    touched.sort();
    touched.dedup();
    crate::score::labels_moved(state, &touched).await;
    Ok(())
}

/// Note one verified statement. Idempotent.
pub async fn note(
    node_db: &Db,
    target_author: &str,
    target_doc: &str,
    annotator: &str,
    key: &str,
    value: &str,
    learned_via: &str,
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO doc_annotations
               (target_author, target_doc, annotator, key, value, noted_ms, learned_via, emoji)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (target_author, target_doc, annotator, key, value) DO UPDATE SET
               noted_ms = excluded.noted_ms,
               learned_via = excluded.learned_via",
            (
                target_author,
                target_doc,
                annotator,
                key,
                value,
                now_ms(),
                learned_via,
                reaction_flag(key, value),
            ),
        )
        .await
        .context("noting an annotation")?;
    crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
    Ok(())
}

/// A retraction: the row goes.
pub async fn forget(
    node_db: &Db,
    target_author: &str,
    target_doc: &str,
    annotator: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    node_db
        .execute(
            "DELETE FROM doc_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND annotator = ?3
               AND key = ?4 AND value = ?5",
            (target_author, target_doc, annotator, key, value),
        )
        .await
        .context("forgetting an annotation")?;
    crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
    if key == SEALED_KEY {
        // The lane retracts the ciphertext; the memo may hold it opened.
        node_db
            .execute(
                "DELETE FROM doc_annotations
                 WHERE target_author = ?1 AND target_doc = ?2 AND annotator = ?3 AND sealed_as = ?4",
                (target_author, target_doc, annotator, value),
            )
            .await
            .context("forgetting an opened sealed annotation")?;
        crate::search::journal_or_labels_moved(); // the tag cloud's cache (search.rs)
    }
    Ok(())
}

/// The facets (2026-09-07): how often each bucket and each tag appears across `posts` -
/// counted per POST, however many people said it. Buckets are the author's own (a bucket
/// is where they filed it), and the automatic "feed" bucket stays out (every composed post
/// is in it, so it says nothing - the card hides the same chip). Tags are anyone's, the
/// way the cards show them (Curtis, 2026-09-07: the list had counted only the author's).
/// Sorted by count, then by value, buckets and tags apart. One IN query, like `for_posts`.
pub async fn label_counts(
    state: &AppState,
    posts: &[(String, String)],
    viewer: Option<&str>,
) -> Result<(Vec<(String, i64)>, Vec<(String, i64)>)> {
    let docs: Vec<String> = posts
        .iter()
        .map(|(_, d)| d)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|d| format!("'{d}'"))
        .collect();
    if docs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let wanted: std::collections::HashSet<&(String, String)> = posts.iter().collect();
    let rows: Vec<MemoTuple> = state
        .node_db
        .fetch_all(
            &format!(
                "SELECT target_author, target_doc, annotator, key, value, sealed, holder_root, holder_doc,
                   group_id
                 FROM doc_annotations WHERE target_doc IN ({}) AND key IN ('bucket', 'tag')",
                docs.join(",")
            ),
            (),
        )
        .await
        .context("counting labels")?;
    let rows = bounded(admitted(state, rows.into_iter().map(memo_row).collect(), viewer).await);
    let mut seen: std::collections::HashSet<(String, String, String, String)> = Default::default();
    let mut buckets: std::collections::BTreeMap<String, i64> = Default::default();
    let mut tags: std::collections::BTreeMap<String, i64> = Default::default();
    for MemoRow { target_author: ta, target_doc: td, annotator, key, value, .. } in rows {
        if !wanted.contains(&(ta.clone(), td.clone())) {
            continue;
        }
        if key == "bucket" && (annotator != ta || value == "feed") {
            continue;
        }
        if !seen.insert((ta, td, key.clone(), value.clone())) {
            continue; // said by two people: one post, one count
        }
        let into = if key == "bucket" { &mut buckets } else { &mut tags };
        *into.entry(value).or_insert(0) += 1;
    }
    let sorted = |m: std::collections::BTreeMap<String, i64>| {
        let mut v: Vec<(String, i64)> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v
    };
    Ok((sorted(buckets), sorted(tags)))
}

/// Every known label on each of these posts - the page's dressing, one IN query. The
/// author's own first (they filed it), then others by arrival; the display register
/// decides at the client which of the others render.
pub async fn for_posts(
    state: &AppState,
    posts: &[(String, String)],
    viewer: Option<&str>,
) -> Result<std::collections::HashMap<(String, String), Vec<KnownAnnotation>>> {
    for_posts_inner(state, posts, Some(viewer)).await
}

/// The posts carrying one label - a tag anyone said, or (key `bucket`) the bucket a post was
/// filed in - off the value index (node rung 0059), when there are at most `cap` of them; `None`
/// when there are more, and walking the feed newest first is the cheaper road. Node-wide, and a
/// superset: whose bucket, the two-tag rule and sealed admission are the caller's exact judgment
/// (search.rs `matching`) to apply to what this finds.
/// `with_groups`: group posts' labels too - for a caller that meets what this finds with one
/// reader's journal (the feed, which holds a group post's row only for its members); never for a
/// public surface.
pub async fn posts_labelled(
    node_db: &Db,
    key: &str,
    value: &str,
    cap: usize,
    with_groups: bool,
) -> Result<Option<Vec<(String, String)>>> {
    let posts: Vec<(String, String)> = node_db
        .fetch_all(
            "SELECT DISTINCT target_author, target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
             WHERE key = ?1 AND value = ?2 AND (group_id = x'' OR ?4) LIMIT ?3",
            (key, value, cap as i64 + 1, i64::from(with_groups)),
        )
        .await
        .context("reading a label's posts")?;
    Ok((posts.len() <= cap).then_some(posts))
}

/// The emoji reactions others put on a persona's posts, as this node holds them, for their
/// HorseBucks (bank.rs, 2026-09-29): `(annotator, post doc hex, emoji, noted_ms)`.
pub async fn emoji_received(
    node_db: &Db,
    author_hex: &str,
) -> Result<Vec<(String, String, String, i64)>> {
    node_db
        .fetch_all(
            "SELECT annotator, target_doc, value, noted_ms FROM doc_annotations
             WHERE target_author = ?1 AND key = 'tag' AND emoji = 1 AND annotator <> ?1
               AND group_id = x''",
            (author_hex,),
        )
        .await
        .context("listing emoji reactions received")
}

/// Emoji labels this node noted from `from_ms` up to `to_ms`, by anyone but the post's own author,
/// unsealed - `(target author, target doc, emoji, noted_ms)` - for hrseCommodities' carrots and
/// apples (commodities.rs, 2026-10-06), which keep the ones on the public feed's posts. Once a
/// day, over a month at most: a scan, and a small one.
pub async fn emoji_noted_between(
    node_db: &Db,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<(String, String, String, i64)>> {
    node_db
        .fetch_all(
            "SELECT target_author, target_doc, value, noted_ms FROM doc_annotations
             WHERE key = 'tag' AND emoji = 1 AND sealed = 0 AND annotator <> target_author
               AND noted_ms >= ?1 AND noted_ms < ?2 AND group_id = x''",
            (from_ms, to_ms),
        )
        .await
        .context("listing emoji labels noted in a window")
}

/// Every post on this node that carries sound, as its author said it: the implicit `audio` tag that
/// publishing restates in public (identity/routes.rs `replicate_annotations`) - what hrseAmp's
/// library narrows a reader's journal to (plans/AUDIO.md), without opening anyone's database.
pub async fn sound_posts(node_db: &Db) -> Result<std::collections::HashSet<(String, String)>> {
    let rows: Vec<(String, String)> = node_db
        .fetch_all(
            "SELECT DISTINCT target_author, target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
             WHERE key = 'tag' AND value = 'audio' AND annotator = target_author
               AND group_id = x''",
            (),
        )
        .await
        .context("reading the posts that carry sound")?;
    Ok(rows.into_iter().collect())
}

/// The documents an author has said an artist or album of, as this node's memo holds it: the
/// tagged songs of plans/AUDIO.md's ruling 15 (rights.rs). Only the author's own word, and only in
/// the open - a sealed post's twin isn't read here.
pub async fn tagged_docs(
    node_db: &Db,
    author_hex: &str,
) -> Result<std::collections::HashSet<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT DISTINCT target_doc FROM doc_annotations
             WHERE target_author = ?1 AND annotator = ?1 AND key IN ('artist', 'album')
               AND value <> '' AND sealed = 0 AND group_id = x''",
            (author_hex,),
        )
        .await
        .context("reading an author's tagged songs")?;
    Ok(rows.into_iter().map(|(d,)| d).collect())
}

/// Every author with a tagged song in the memo - the reaper's worklist when the fence is up.
pub async fn tagged_authors(node_db: &Db) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT DISTINCT target_author FROM doc_annotations
             WHERE annotator = target_author AND key IN ('artist', 'album')
               AND value <> '' AND sealed = 0 AND group_id = x''",
            (),
        )
        .await
        .context("reading who has tagged songs")?;
    Ok(rows.into_iter().map(|(a,)| a).collect())
}

/// The post an author's `path` names (webpath.rs, plans/WEB_ADDRESSES.md): their own `path =
/// <path>` label on one of their own posts, as this node holds it - for a peek too, which carries
/// the whole annotations chain. Only the author's word counts.
pub async fn post_at_path(node_db: &Db, author_hex: &str, path: &str) -> Result<Option<String>> {
    let row: Option<(String,)> = node_db
        .fetch_optional(
            "SELECT target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
             WHERE key = ?1 AND value = ?2 AND target_author = ?3 AND annotator = ?3 AND sealed = 0
               AND group_id = x''
             ORDER BY noted_ms LIMIT 1",
            (crate::webpath::PATH_KEY, path, author_hex),
        )
        .await
        .context("reading which post a path names")?;
    Ok(row.map(|(post,)| post))
}

/// The notebook a folder of an author's paths stands for (ruling 7): the one, among the notebooks
/// a post under `folder/` was filed from, whose folder `folder` is - or None when nothing of
/// theirs lives under it.
pub async fn folder_notebook(
    node_db: &Db,
    author_hex: &str,
    folder: &str,
) -> Result<Option<String>> {
    // Every path under `folder/`: from `folder/` up to, not including, `folder0` - `0` follows `/`.
    let row: Option<(String,)> = node_db
        .fetch_optional(
            "SELECT target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
             WHERE key = ?1 AND value >= ?2 AND value < ?3 AND target_author = ?4 AND annotator = ?4
               AND sealed = 0 AND group_id = x''
             LIMIT 1",
            (crate::webpath::PATH_KEY, format!("{folder}/"), format!("{folder}0"), author_hex),
        )
        .await
        .context("reading a folder's posts")?;
    let Some((doc,)) = row else { return Ok(None) };
    let notebooks: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT value FROM doc_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND annotator = ?1 AND key = 'bucket'
               AND sealed = 0 AND group_id = x''",
            (author_hex, doc.as_str()),
        )
        .await
        .context("reading a folder's notebook")?;
    Ok(notebooks
        .into_iter()
        .map(|(n,)| n)
        .find(|n| crate::webpath::folder(n).as_deref() == Some(folder)))
}

/// A post's path, as its author said it and this node holds it.
pub async fn path_of(node_db: &Db, author_hex: &str, doc_hex: &str) -> Result<Option<String>> {
    let row: Option<(String,)> = node_db
        .fetch_optional(
            "SELECT value FROM doc_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND annotator = ?1 AND key = ?3
               AND sealed = 0 AND group_id = x''
             ORDER BY noted_ms LIMIT 1",
            (author_hex, doc_hex, crate::webpath::PATH_KEY),
        )
        .await
        .context("reading a post's path")?;
    Ok(row.map(|(path,)| path))
}

/// The post an author published from a document of theirs, if any (2026-09-28): their own
/// `published_from = <doc>` label on one of their own posts (store.rs `PUBLISHED_FROM`). Only the
/// author's word counts - a label anyone else put on anything never names the author's post.
pub async fn published_from(
    node_db: &Db,
    author_hex: &str,
    doc_hex: &str,
) -> Result<Option<String>> {
    let row: Option<(String,)> = node_db
        .fetch_optional(
            "SELECT target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
             WHERE key = ?1 AND value = ?2 AND target_author = ?3 AND annotator = ?3
               AND group_id = x'' LIMIT 1",
            (crate::record::store::PUBLISHED_FROM, doc_hex, author_hex),
        )
        .await
        .context("reading which post a document became")?;
    Ok(row.map(|(post,)| post))
}

/// The journal window's labels: the window a range scan of the time index, each post's labels
/// probed by the memo's key - pinned, table and order both, since this engine's planner picks
/// neither on its own (the tests ask it).
const JOURNAL_LABELS: &str = "SELECT a.target_author, a.target_doc, a.annotator, a.key, a.value, a.sealed, a.holder_root, a.holder_doc, a.group_id
     FROM feed_journal j INDEXED BY feed_journal_by_time
     CROSS JOIN doc_annotations a INDEXED BY sqlite_autoindex_doc_annotations_1
       ON a.target_author = j.author_root AND a.target_doc = j.doc_id
     WHERE j.reader_root = ?1 AND j.published_ms >= ?2 AND a.key IN ('bucket', 'tag')";

/// Every bucket and tag on the posts of one reader's journal published since `since_ms`, as that
/// reader may see them (admitted, then bounded) - the tag cloud's one read (2026-09-28): the memo
/// joined to the journal's window, each post's labels probed by key, where the cloud used to ask
/// `for_posts` with an IN list of every post in the newest 5000.
pub async fn for_journal_since(
    state: &AppState,
    reader: &str,
    since_ms: i64,
) -> Result<std::collections::HashMap<(String, String), Vec<KnownAnnotation>>> {
    let rows: Vec<MemoTuple> = state
        .node_db
        .fetch_all(JOURNAL_LABELS, (reader, since_ms))
        .await
        .context("reading a journal window's labels")?;
    let rows =
        bounded(admitted(state, rows.into_iter().map(memo_row).collect(), Some(reader)).await);
    let mut out: std::collections::HashMap<(String, String), Vec<KnownAnnotation>> =
        Default::default();
    for MemoRow { target_author, target_doc, annotator, key, value, .. } in rows {
        out.entry((target_author, target_doc)).or_default().push(KnownAnnotation {
            annotator,
            key,
            value,
        });
    }
    // The window's feed items (feedreader.rs), whose labels the memo never holds.
    out.extend(crate::feedreader::labels_since(&state.node_db, reader, since_ms).await?);
    Ok(out)
}

/// `for_posts` for a caller the BODY DOOR has already admitted to one sealed post (the copy
/// door, which just read the words): every opened label, no viewer asked. Never for a
/// listing.
pub async fn for_post_admitted(
    state: &AppState,
    author: &str,
    doc: &str,
) -> Result<Vec<KnownAnnotation>> {
    let mut known = for_posts_inner(state, &[(author.to_string(), doc.to_string())], None).await?;
    Ok(known.remove(&(author.to_string(), doc.to_string())).unwrap_or_default())
}

async fn for_posts_inner(
    state: &AppState,
    posts: &[(String, String)],
    viewer: Option<Option<&str>>,
) -> Result<std::collections::HashMap<(String, String), Vec<KnownAnnotation>>> {
    let rows = fetch_rows(&state.node_db, posts).await?;
    let rows = bounded(match viewer {
        Some(v) => admitted(state, rows, v).await,
        None => rows.into_iter().filter(|r| r.key != SEALED_KEY && r.group.is_none()).collect(),
    });
    let mut out: std::collections::HashMap<(String, String), Vec<KnownAnnotation>> =
        Default::default();
    for MemoRow { target_author: ta, target_doc: td, annotator, key, value, .. } in rows {
        out.entry((ta, td)).or_default().push(KnownAnnotation { annotator, key, value });
    }
    // A followed feed's items (feedreader.rs): their automatic tags, and the viewer's own private
    // ones - never in the memo, which holds what was said in public.
    out.extend(crate::feedreader::labels(&state.node_db, viewer.flatten(), posts).await?);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The viral road (PROJECT_PLAN's Public annotations, slice 3): labels ride the fragment as the annotator's own
// signed proofs, verified at the receiving edge, noted into the memo, and KEPT - so the
// next hop's fragment carries them onward. Virality is a relay of proofs, never hearsay.

/// Byte budget for the proofs attached to one fragment answer: comfortably under the 16KB
/// frame cap with the header and its path beside them. Author-first order means the labels
/// most worth carrying are the last to be dropped.
const PROOF_BYTES_BUDGET: usize = 6 * 1024;

/// The dossier's label ledger (2026-08-31): every label the memo holds for one post with
/// the road it arrived by - `(annotator, key, value, noted_ms, learned_via)`, oldest-noted
/// first - and the set of (annotator, key, value) whose proofs this node keeps for onward
/// relay. A kept proof means this node CARRIES the label - carriage, named.
pub async fn ledger_for(
    node_db: &Db,
    root: &str,
    doc: &str,
) -> Result<(
    Vec<(String, String, String, i64, String)>,
    std::collections::HashSet<(String, String, String)>,
)> {
    let labels: Vec<(String, String, String, i64, String)> = node_db
        .fetch_all(
            "SELECT annotator, key, value, noted_ms, learned_via FROM doc_annotations
             WHERE target_author = ?1 AND target_doc = ?2 AND group_id = x'' ORDER BY noted_ms",
            (root, doc),
        )
        .await
        .context("reading the label ledger")?;
    let kept: Vec<(String, String, String)> = node_db
        .fetch_all(
            "SELECT annotator, key, value FROM annotation_proofs
             WHERE target_author = ?1 AND target_doc = ?2",
            (root, doc),
        )
        .await
        .unwrap_or_default();
    Ok((labels, kept.into_iter().collect()))
}

/// Keep one verified proof servable.
#[allow(clippy::too_many_arguments)] // a proof IS eight facts; a params struct would name them worse
pub async fn keep_proof(
    node_db: &Db,
    annotator: &str,
    target_author: &str,
    target_doc: &str,
    key: &str,
    value: &str,
    entry: &[u8],
    auth_path: &[Vec<u8>],
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO annotation_proofs
               (annotator, target_author, target_doc, key, value, entry, auth_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (annotator, target_author, target_doc, key, value) DO UPDATE SET
               entry = excluded.entry, auth_path = excluded.auth_path",
            (
                annotator,
                target_author,
                target_doc,
                key,
                value,
                entry.to_vec(),
                crate::fragments::pack_path(auth_path),
            ),
        )
        .await
        .context("keeping an annotation proof")?;
    Ok(())
}

async fn drop_proof(
    node_db: &Db,
    annotator: &str,
    target_author: &str,
    target_doc: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    node_db
        .execute(
            "DELETE FROM annotation_proofs
             WHERE annotator = ?1 AND target_author = ?2 AND target_doc = ?3
               AND key = ?4 AND value = ?5",
            (annotator, target_author, target_doc, key, value),
        )
        .await
        .context("dropping an annotation proof")?;
    Ok(())
}

/// Every proof this node can attach to a fragment of (author, doc), author's labels first,
/// budget-capped by bytes. Sources, cheapest first: the kept-proofs table (labels that
/// arrived by fragment), then each annotator's held chain (the memo row's statement,
/// resolved through the entries log with its delegation path).
pub async fn proofs_for(
    state: &AppState,
    target_author: &str,
    target_doc: &str,
) -> Vec<ringtome_proto::fragment::AnnotationProof> {
    // A stranger's view: no sealed label rides a fragment (a raw ciphertext could, but the
    // memo's raw rows are retired as they open, so the lane is the sealed road for now).
    let rows = match for_posts(state, &[(target_author.to_string(), target_doc.to_string())], None)
        .await
    {
        Ok(mut known) => {
            known.remove(&(target_author.to_string(), target_doc.to_string())).unwrap_or_default()
        }
        Err(e) => {
            tracing::debug!(error = ?e, "annotation proofs read failed");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    let mut spent = 0usize;
    for row in rows {
        if out.len() >= ringtome_proto::fragment::MAX_ANNOTATIONS_PER_FRAGMENT {
            break;
        }
        let Some(annotator) = crate::pubkey::decode(&row.annotator) else {
            continue;
        };
        let resolved = resolve_proof(state, &row, target_author, target_doc).await;
        let Some((entry, auth_path)) = resolved else {
            continue;
        };
        let cost = entry.len() + auth_path.iter().map(Vec::len).sum::<usize>() + 64;
        if spent + cost > PROOF_BYTES_BUDGET {
            break;
        }
        spent += cost;
        out.push(ringtome_proto::fragment::AnnotationProof { annotator, entry, auth_path });
    }
    out
}

async fn resolve_proof(
    state: &AppState,
    row: &KnownAnnotation,
    target_author: &str,
    target_doc: &str,
) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let kept: Option<(Vec<u8>, Vec<u8>)> = state
        .node_db
        .fetch_optional(
            "SELECT entry, auth_path FROM annotation_proofs
             WHERE annotator = ?1 AND target_author = ?2 AND target_doc = ?3
               AND key = ?4 AND value = ?5",
            (
                row.annotator.as_str(),
                target_author,
                target_doc,
                row.key.as_str(),
                row.value.as_str(),
            ),
        )
        .await
        .ok()
        .flatten();
    if let Some((entry, packed)) = kept {
        return Some((entry, crate::fragments::unpack_path(&packed)));
    }
    let doc_bytes = hex::decode(target_doc).ok()?;
    let doc_id = <[u8; 16]>::try_from(doc_bytes.as_slice()).ok()?;
    let db = state.user_dbs.get(&row.annotator).await.ok().flatten()?;
    let entry =
        crate::record::imaol::annotation_entry(&db, target_author, &doc_id, &row.key, &row.value)
            .await
            .ok()
            .flatten()?;
    let path = crate::record::documents::auth_path_for(&db, &row.annotator, &entry).await.ok()?;
    Some((entry.bytes().to_vec(), path))
}

/// Learn the proofs that rode a fragment of (author, doc): verify each against ITS
/// annotator and exactly this target, then fold - a present statement notes and keeps,
/// a retraction forgets and drops. Best-effort per proof; a forged one moves nothing.
pub async fn learn_proofs(
    state: &AppState,
    target_author: &[u8; 32],
    target_doc: &[u8; 16],
    proofs: &[ringtome_proto::fragment::AnnotationProof],
    taught_by: &str,
) {
    // The dossier's key fact (Curtis, 2026-08-31): every statement here is signed, but
    // CARRIAGE was anonymous - a relay could launder a legion's labels into view with no
    // name on the act. The road now records who handed the proof over.
    let road = format!("relay:{taught_by}");
    let author_hex = hex::encode(target_author);
    let doc_hex = hex::encode(target_doc);
    let mut touched: Vec<(String, String, String)> = Vec::new();
    for p in proofs {
        let a = match ringtome_proto::fragment::verify_annotation(
            p.annotator,
            *target_author,
            *target_doc,
            &p.entry,
            &p.auth_path,
        ) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(annotator = %hex::encode(p.annotator), error = ?e,
                    "an annotation that rode a fragment failed its own proof - skipped");
                continue;
            }
        };
        let annotator_hex = hex::encode(p.annotator);
        if a.key == TAG_KEY || a.key == SEALED_KEY {
            touched.push((author_hex.clone(), doc_hex.clone(), annotator_hex.clone()));
        }
        let outcome = if a.present {
            let noted = note(
                &state.node_db,
                &author_hex,
                &doc_hex,
                &annotator_hex,
                &a.key,
                &a.value,
                &road,
            )
            .await;
            match noted {
                Ok(()) => {
                    keep_proof(
                        &state.node_db,
                        &annotator_hex,
                        &author_hex,
                        &doc_hex,
                        &a.key,
                        &a.value,
                        &p.entry,
                        &p.auth_path,
                    )
                    .await
                }
                e => e,
            }
        } else {
            let forgot =
                forget(&state.node_db, &author_hex, &doc_hex, &annotator_hex, &a.key, &a.value)
                    .await;
            match forgot {
                Ok(()) => {
                    drop_proof(
                        &state.node_db,
                        &annotator_hex,
                        &author_hex,
                        &doc_hex,
                        &a.key,
                        &a.value,
                    )
                    .await
                }
                e => e,
            }
        };
        if let Err(e) = outcome {
            tracing::debug!(error = ?e, "folding a ridden annotation failed");
        }
    }
    touched.sort();
    touched.dedup();
    crate::score::labels_moved(state, &touched).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(author: &str, annotator: &str, value: &str) -> MemoRow {
        MemoRow {
            target_author: author.into(),
            target_doc: "d".into(),
            annotator: annotator.into(),
            key: "tag".into(),
            value: value.into(),
            sealed: false,
            holder: None,
            holder_doc: None,
            group: None,
        }
    }

    /// A group post's labels sit in the one memo (ONE_FEED.md, slice 4) and no read that names no
    /// reader - every public page's - ever returns one. Each such read is asked about a public
    /// post and a group post that carry the same labels, and must find only the public one.
    #[tokio::test]
    async fn a_read_with_no_reader_never_meets_a_group_label() {
        let db = crate::db::test_node_db().await;
        for (doc, group) in [("pub", ""), ("grp", "0123456789abcdef0123456789abcdef")] {
            for (annotator, key, value, emoji) in [
                ("a", "tag", "audio", 0),
                ("a", "artist", "Buck", 0),
                ("a", "path", "notes/thing", 0),
                ("a", "bucket", "notes", 0),
                ("a", crate::record::store::PUBLISHED_FROM, "src", 0),
                ("b", "tag", "\u{1F434}", 1),
                ("b", "tag", "spuds", 0),
            ] {
                db.execute(
                    &format!(
                        "INSERT INTO doc_annotations
                           (target_author, target_doc, annotator, key, value, noted_ms, emoji,
                            group_id)
                         VALUES ('a', '{doc}', ?1, ?2, ?3, 5, ?4, x'{group}')"
                    ),
                    (annotator, key, value, emoji),
                )
                .await
                .unwrap();
            }
        }
        let only_public = |docs: Vec<String>| docs.iter().all(|d| d == "pub") && !docs.is_empty();
        let labelled = posts_labelled(&db, "tag", "spuds", 10, false).await.unwrap().unwrap();
        assert!(only_public(labelled.into_iter().map(|(_, d)| d).collect()), "posts_labelled");
        // The feed's road asks for group posts too: it meets them with one reader's journal.
        let both = posts_labelled(&db, "tag", "spuds", 10, true).await.unwrap().unwrap();
        assert_eq!(both.len(), 2, "with groups, the group post is found as well");
        let sounds = sound_posts(&db).await.unwrap();
        assert!(only_public(sounds.into_iter().map(|(_, d)| d).collect()), "sound_posts");
        assert!(
            only_public(tagged_docs(&db, "a").await.unwrap().into_iter().collect()),
            "tagged_docs"
        );
        let reacted = emoji_received(&db, "a").await.unwrap();
        assert!(only_public(reacted.into_iter().map(|(_, d, _, _)| d).collect()), "emoji_received");
        let noted = emoji_noted_between(&db, 0, 10).await.unwrap();
        assert!(
            only_public(noted.into_iter().map(|(_, d, _, _)| d).collect()),
            "emoji_noted_between"
        );
        assert_eq!(post_at_path(&db, "a", "notes/thing").await.unwrap().as_deref(), Some("pub"));
        assert_eq!(path_of(&db, "a", "grp").await.unwrap(), None, "path_of");
        assert_eq!(published_from(&db, "a", "src").await.unwrap().as_deref(), Some("pub"));
        let (ledger, _) = ledger_for(&db, "a", "grp").await.unwrap();
        assert!(ledger.is_empty(), "ledger_for a group post");
        // Only the group's labels left: the public reads find nothing at all.
        db.execute("DELETE FROM doc_annotations WHERE target_doc = 'pub'", ()).await.unwrap();
        assert_eq!(folder_notebook(&db, "a", "notes").await.unwrap(), None, "folder_notebook");
        assert!(tagged_authors(&db).await.unwrap().is_empty(), "tagged_authors");
        assert!(posts_labelled(&db, "tag", "spuds", 10, false).await.unwrap().unwrap().is_empty());
    }

    /// The tag rules every reader keeps (2026-09-27): two to a person on somebody else's
    /// post, the first in code-point order whatever order they arrived in; none of the
    /// author's own reactions; the author's words, and every other label, untouched.
    #[test]
    fn two_tags_to_a_person_and_no_reaction_to_your_own() {
        let rows = vec![
            tag("a", "a", "\u{1F4AF}"),
            tag("a", "a", "mighty"),
            tag("a", "a", "saucy"),
            tag("a", "a", "third"),
            tag("a", "b", "\u{1F434}"),
            tag("a", "b", "zebra"),
            tag("a", "b", "alpha"),
            tag("a", "b", "alpha"),
            tag("a", "c", "only"),
            MemoRow { key: "description".into(), ..tag("a", "b", "words") },
        ];
        let kept: Vec<(String, String)> =
            bounded(rows).into_iter().map(|r| (r.annotator, r.value)).collect();
        let by = |who: &str| {
            kept.iter().filter(|(a, _)| a == who).map(|(_, v)| v.as_str()).collect::<Vec<_>>()
        };
        assert_eq!(
            by("a"),
            ["mighty", "saucy", "third"],
            "the author's words all stand, their reaction falls"
        );
        assert_eq!(
            by("b"),
            ["zebra", "alpha", "alpha", "words"],
            "an emoji sorts after every letter; the description is no tag"
        );
        assert_eq!(by("c"), ["only"]);
    }

    /// The client's vectors (integration/test/pure/annotations.cjs), so the two rules agree.
    #[test]
    fn one_emoji_is_the_clients_rule() {
        for v in [
            "\u{2764}\u{FE0F}",
            "\u{1F44D}",
            "\u{1F44D}\u{1F3FD}",
            "\u{1FAC2}",
            "\u{1F469}\u{200D}\u{1F469}\u{200D}\u{1F466}",
            "\u{1F4A9}",
        ] {
            assert!(is_emoji_tag(v), "one emoji: {v}");
        }
        for v in ["beef", "beef \u{1F914}", "asshole 100", "100", "\u{1F525}\u{1F525}", ""] {
            assert!(!is_emoji_tag(v), "not one emoji: {v}");
        }
    }

    /// Noted, re-noted (idempotent), read page-scoped with the author's own first, and
    /// forgotten on retraction.
    async fn rows_of(db: &Db, a: &str, d: &str) -> Vec<MemoRow> {
        fetch_rows(db, &[(a.to_string(), d.to_string())]).await.unwrap()
    }

    /// Node rung 56 on a node with labels in it (2026-09-27): the rows keep, flagged 0.
    #[tokio::test]
    async fn node_rung_56_climbs_onto_a_labelled_memo() {
        let db = crate::db::test_memory_db().await;
        let at = crate::migrations::NODE
            .iter()
            .position(|r| r.version == 56)
            .expect("rung 56 is on the ladder");
        crate::migrations::climb(&db, &crate::migrations::NODE[..at], "node").await.unwrap();
        db.execute(
            "INSERT INTO doc_annotations (target_author, target_doc, annotator, key, value, noted_ms)
             VALUES ('a', 'd', 'b', 'tag', 'bread', 1)",
            (),
        )
        .await
        .unwrap();
        crate::migrations::climb(&db, crate::migrations::NODE, "node").await.unwrap();
        let (value, emoji): (String, i64) =
            db.fetch_one("SELECT value, emoji FROM doc_annotations", ()).await.unwrap();
        assert_eq!((value.as_str(), emoji), ("bread", 0));
    }

    /// The tag cloud's label read walks the journal's window and probes the memo by key - never
    /// the whole journal, never every label (2026-09-28).
    #[tokio::test]
    async fn the_journal_window_labels_read_walks_its_indexes() {
        let db = crate::db::test_node_db().await;
        let plan: Vec<(i64, i64, i64, String)> =
            db.fetch_all(&format!("EXPLAIN QUERY PLAN {JOURNAL_LABELS}"), ()).await.unwrap();
        let p = plan.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
        assert!(
            p.contains("feed_journal_by_time (reader_root=? AND published_ms>=?)"),
            "the window alone: {p}"
        );
        assert!(
            p.contains("doc_annotations_1 (target_author=? AND target_doc=?"),
            "labels probed by key: {p}"
        );
        assert!(!p.contains("SORTER"), "no sort: {p}");
    }

    /// The tag cloud's two reads timed at scale (2026-09-28): 131,072 posts over two years, two
    /// tags each, and a year of them read - the journal window and its labels. Ignored in the
    /// suite: it measures, it does not judge.
    #[tokio::test]
    #[ignore = "a timing, not a judgment: run it by name"]
    async fn the_clouds_reads_at_scale() {
        let db = crate::db::test_node_db().await;
        let reader = "ee".repeat(32);
        let now = crate::clock::now_ms();
        let span = 2 * 365 * 24 * 3600 * 1000_i64;
        let n: i64 = 1 << 17;
        let step = span / n;
        db.execute(
            "INSERT INTO feed_journal (reader_root, author_root, doc_id, title, format, published_ms, updated_ms, arrived_ms)
             VALUES (?1, ?1, 'd', 't', 'marquee', ?2, ?2, ?2)",
            (reader.as_str(), now),
        )
        .await
        .unwrap();
        for k in 0..17 {
            db.execute(
                &format!(
                    "INSERT INTO feed_journal (reader_root, author_root, doc_id, title, format, published_ms, updated_ms, arrived_ms)
                     SELECT reader_root, author_root, doc_id || '-{k}', title, format, published_ms - {}, updated_ms, arrived_ms
                     FROM feed_journal WHERE reader_root = ?1",
                    (1_i64 << k) * step
                ),
                (reader.as_str(),),
            )
            .await
            .unwrap();
        }
        for (i, tag) in ["bread", "bikes"].iter().enumerate() {
            db.execute(
                &format!(
                    "INSERT INTO doc_annotations (target_author, target_doc, annotator, key, value, noted_ms)
                     SELECT author_root, doc_id, author_root, 'tag', '{tag}', 1 FROM feed_journal
                     WHERE reader_root = ?1 AND ((?2 - published_ms) / {step}) % 3 <> {i}"
                ),
                (reader.as_str(), now),
            )
            .await
            .unwrap();
        }
        let since = now - 365 * 24 * 3600 * 1000;
        let t = std::time::Instant::now();
        let filter = crate::fanout::JournalFilter {
            since_ms: Some(since),
            ..crate::fanout::JournalFilter::feed(&reader)
        };
        let rows = crate::fanout::journal_all(&db, &filter).await.unwrap();
        eprintln!("a year of the journal: {} rows in {:?}", rows.len(), t.elapsed());
        let t = std::time::Instant::now();
        let labels: Vec<MemoTuple> =
            db.fetch_all(JOURNAL_LABELS, (reader.as_str(), since)).await.unwrap();
        eprintln!("its labels: {} rows in {:?}", labels.len(), t.elapsed());
        let t = std::time::Instant::now();
        let kept = bounded(labels.into_iter().map(memo_row).collect());
        eprintln!("bounded: {} rows in {:?}", kept.len(), t.elapsed());
    }

    /// A pick's posts come off the value index (node rung 0059), and past the cap it says so.
    #[tokio::test]
    async fn a_labels_posts_come_off_the_value_index() {
        let db = crate::db::test_node_db().await;
        let plan: Vec<(i64, i64, i64, String)> = db
            .fetch_all(
                "EXPLAIN QUERY PLAN SELECT DISTINCT target_author, target_doc FROM doc_annotations INDEXED BY doc_annotations_by_value
                 WHERE key = ?1 AND value = ?2 AND (group_id = x'' OR ?4) LIMIT ?3",
                (),
            )
            .await
            .unwrap();
        let p = plan.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
        assert!(p.contains("doc_annotations_by_value (key=? AND value=?)"), "{p}");
        for d in ["11", "22", "33"] {
            note(&db, "a", &d.repeat(16), "b", "tag", "bread", "chain").await.unwrap();
        }
        assert_eq!(
            posts_labelled(&db, "tag", "bread", 5, false).await.unwrap().map(|v| v.len()),
            Some(3)
        );
        assert_eq!(
            posts_labelled(&db, "tag", "bread", 2, false).await.unwrap(),
            None,
            "three past a cap of two"
        );
        assert_eq!(posts_labelled(&db, "tag", "rye", 2, false).await.unwrap(), Some(Vec::new()));
    }

    /// A reaction is flagged as it is noted (node rung 0056), so SQL can tell one without the
    /// regex; a word, and any other key, is not.
    #[tokio::test]
    async fn a_reaction_is_flagged_as_it_is_noted() {
        let db = crate::db::test_node_db().await;
        note(&db, "a", "d", "b", "tag", "\u{1F44D}", "chain").await.unwrap();
        note(&db, "a", "d", "b", "tag", "bread", "chain").await.unwrap();
        note(&db, "a", "d", "b", "description", "\u{1F44D}", "chain").await.unwrap();
        let rows: Vec<(String, String, i64)> = db
            .fetch_all("SELECT key, value, emoji FROM doc_annotations ORDER BY key, value", ())
            .await
            .unwrap();
        assert_eq!(
            rows,
            [
                ("description".into(), "\u{1F44D}".into(), 0),
                ("tag".into(), "bread".into(), 0),
                ("tag".into(), "\u{1F44D}".into(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn noted_read_and_forgotten() {
        let db = crate::db::test_node_db().await;
        let (a, d) = ("aa".repeat(32), "11".repeat(16));
        note(&db, &a, &d, &"bb".repeat(32), "tag", "goopy", "chain").await.unwrap();
        note(&db, &a, &d, &a, "tag", "saucy", "chain").await.unwrap();
        note(&db, &a, &d, &a, "tag", "saucy", "chain").await.unwrap();
        let labels = rows_of(&db, &a, &d).await;
        assert_eq!(labels.len(), 2, "idempotent: one row per statement");
        assert_eq!(labels[0].annotator, a, "the author's own label comes first");
        forget(&db, &a, &d, &"bb".repeat(32), "tag", "goopy").await.unwrap();
        assert_eq!(rows_of(&db, &a, &d).await.len(), 1, "a retraction takes its row");
    }

    /// The sealed road (ruling 7): a statement rides as ciphertext, folds raw where the key
    /// is not held, opens in place once it is, and a retraction of the ciphertext takes the
    /// opened row with it.
    #[tokio::test]
    async fn a_sealed_label_folds_raw_opens_with_the_key_and_retracts_by_its_ciphertext() {
        let db = crate::db::test_node_db().await;
        let (a, d) = ("aa".repeat(32), "11".repeat(16));
        let key = [7u8; 32];
        let sealed = seal_statement(&key, "tag", "divorce").unwrap();
        assert_eq!(open_statement(&sealed, &key), Some(("tag".into(), "divorce".into())));
        assert_eq!(open_statement(&sealed, &[8u8; 32]), None, "the wrong key opens nothing");
        note_sealed(&db, &a, &d, &a, &sealed, "chain").await.unwrap();
        let raw = rows_of(&db, &a, &d).await;
        assert_eq!(
            (raw[0].key.as_str(), raw[0].sealed, raw[0].holder.is_none()),
            (SEALED_KEY, true, true),
            "folded raw"
        );
        open_sealed(&db, &a, &d, &a, &d, &key).await.unwrap();
        let opened = rows_of(&db, &a, &d).await;
        assert_eq!(opened.len(), 1, "the raw row retired as it opened");
        assert_eq!(
            (
                opened[0].key.as_str(),
                opened[0].value.as_str(),
                opened[0].sealed,
                opened[0].holder.as_deref()
            ),
            ("tag", "divorce", true, Some(a.as_str()))
        );
        forget(&db, &a, &d, &a, SEALED_KEY, &sealed).await.unwrap();
        assert!(
            rows_of(&db, &a, &d).await.is_empty(),
            "retracting the ciphertext takes the opened row"
        );
        // Held key at fold time: opened on the spot.
        crate::postkeys::remember(&db, &a, &d, &key).await.unwrap();
        note_sealed(&db, &a, &d, &"bb".repeat(32), &sealed, "chain").await.unwrap();
        let now = rows_of(&db, &a, &d).await;
        assert_eq!(
            (now[0].key.as_str(), now[0].value.as_str()),
            ("tag", "divorce"),
            "opened as it folded"
        );
    }

    /// A post's memo rows SEEK by its full key. Asked by doc alone they scanned the node's
    /// whole memo and sorted it, on every feed page - and a scan over test-sized data is
    /// fast, so the shape is asserted, not the time (`post_rows_at_scale` is the timing).
    #[tokio::test]
    async fn post_rows_seek_by_the_full_key() {
        let db = crate::db::test_node_db().await;
        let rows: Vec<(i64, i64, i64, String)> =
            db.fetch_all(&format!("EXPLAIN QUERY PLAN {POST_ROWS}"), ("a", "d")).await.unwrap();
        let plan: String =
            rows.iter().map(|(_, _, _, d)| d.as_str()).collect::<Vec<_>>().join(" | ");
        assert!(!plan.contains("SCAN doc_annotations"), "must not scan, got: {plan}");
        assert!(
            plan.contains("(target_author=? AND target_doc=?)"),
            "must seek by the post's full key, got: {plan}"
        );
    }

    /// The timing behind the fix (2026-10-07): a memo of 2^17 labels over 4,096 posts and a
    /// 20-post feed page read - the replaced doc-only `IN` read beside `fetch_rows` as it is
    /// now. Encrypted on disk, like production. Ignored in the suite - it measures, it does not
    /// judge; run it by name.
    #[tokio::test]
    #[ignore = "a timing, not a judgment: run it by name"]
    async fn post_rows_at_scale() {
        let dir = std::env::temp_dir().join(format!("ringtome-labelrows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let keystore = crate::keystore::Keystore::load(&dir).unwrap();
        let db = crate::db::open_database(&dir.join("node.db"), &keystore).await.unwrap();
        crate::migrations::climb(&db, crate::migrations::NODE, "node").await.unwrap();
        note(
            &db,
            &format!("{:064x}", 0),
            &format!("{:032x}", 0),
            &format!("{:064x}", 1),
            "tag",
            "t",
            "chain",
        )
        .await
        .unwrap();
        // Doubled: each copy a new labeller, posts cycling over 4,096.
        for k in 0..17 {
            db.execute(
                &format!(
                    "INSERT INTO doc_annotations (target_author, target_doc, annotator, key, value,
                                                  noted_ms, learned_via, sealed, emoji)
                     SELECT printf('%064x', (rowid + {n}) % 4096), printf('%032x', (rowid + {n}) % 4096),
                            printf('%064x', rowid + {n}), key, value, noted_ms + {n}, learned_via,
                            sealed, emoji
                     FROM doc_annotations",
                    n = 1_i64 << k
                ),
                (),
            )
            .await
            .unwrap();
        }
        db.checkpoint().await.unwrap();
        let (held,): (i64,) =
            db.fetch_one("SELECT COUNT(*) FROM doc_annotations", ()).await.unwrap();
        let posts: Vec<(String, String)> =
            (0..20).map(|i| (format!("{:064x}", i * 7), format!("{:032x}", i * 7))).collect();
        let quoted: Vec<String> = posts.iter().map(|(_, d)| format!("'{d}'")).collect();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for _ in 0..7 {
            let t = std::time::Instant::now();
            let old: Vec<MemoTuple> = db
                .fetch_all(
                    &format!(
                        "SELECT target_author, target_doc, annotator, key, value, sealed, holder_root, holder_doc
                         FROM doc_annotations WHERE target_doc IN ({})
                         ORDER BY (annotator = target_author) DESC, noted_ms",
                        quoted.join(",")
                    ),
                    (),
                )
                .await
                .unwrap();
            before.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = std::time::Instant::now();
            let rows = fetch_rows(&db, &posts).await.unwrap();
            after.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(rows.len() >= 20 * 31, "sanity: about 32 labels on each post of the page");
            assert_eq!(rows.len(), old.len(), "the same rows the replaced read found");
        }
        before.sort_by(f64::total_cmp);
        after.sort_by(f64::total_cmp);
        eprintln!(
            "held {held}: replaced IN read {:.2}ms | fetch_rows {:.2}ms (20 posts)",
            before[3], after[3]
        );
        drop(db);
        std::fs::remove_dir_all(&dir).ok();
    }
}
