//! A notebook published as a book (PROJECT_PLAN's Books, slice 2): the rollout.
//!
//! The Publish column writes a PLAN into the persona's private kv (`book_rollout`, keyed by
//! the bucket's name) naming the minting device; this sweep, on the author's node, carries
//! it out: every page of the bucket that is not hidden publishes through the same door a
//! hand publish uses, carrying `part_of` (the book's id) and the book's wishes, and records
//! the private version it published (`published_version`) so the column's ledger can say
//! "changed" by comparison; then the book document itself mints (or re-mints, a new version
//! of the same id) with the published tree as its payload. The book is what reaches feeds;
//! the fold keeps pages off them. Resumable: a page whose `published_version` already
//! matches its head is skipped, so a pass interrupted by a still-baking picture picks up
//! where it left off on the next beat.

use crate::record::store;
use crate::AppState;
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, BTreeSet};

pub const ROLLOUT_KV: &str = "book_rollout";
pub const BOOKS_KV: &str = "books";
pub const HIDDEN_KV: &str = "book_hidden";
pub const PUBLISHED_VERSION: &str = "published_version";

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
struct Plan {
    #[serde(default)]
    by: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    trusted_only: bool,
    /// The asking device's zone, for the claimed dates (the rollout route's `tz_offset_min`).
    #[serde(default)]
    tz_offset_min: i32,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    done: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    book: Option<String>,
    /// The update post this rollout minted (PROJECT_PLAN's Books, ruling 5) - none on the first rollout,
    /// where the book itself is the announcement, and none when nothing changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update: Option<String>,
    #[serde(default)]
    changed: usize,
    #[serde(default)]
    removed: usize,
    /// The pages this rollout has re-said so far, `(post, title)`, kept on the plan across passes:
    /// a pass that stops to wait on a bake comes back on the next beat, which finds those pages
    /// already at their heads and skips them, and the update must still name them (the
    /// `combinations.cjs` flake, 2026-10-17, where a rollout came to rest with `changed: 0`).
    /// Empty on a fresh ask: the rollout route writes a new plan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changed_pages: Vec<(String, String)>,
    /// Where the book goes, at its first rollout (plans/GROUPS.md, books in groups): one of the
    /// author's groups, for its members alone, or - `as_group` - in public as a public group.
    /// Later rollouts follow the notebook's own word (`BookFacts::group`, `as_group`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    as_group: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
struct BookFacts {
    #[serde(default)]
    mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published_as_book: Option<String>,
    /// The sealing key of a trusted-only book, hex - minted at the first rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// True once the book document has actually been minted - the id is chosen before the
    /// pages roll out (they carry it), so "view the book" must wait for this, not the id
    /// (field-found 2026-09-04: a link to a book that did not exist yet).
    #[serde(default)]
    published: bool,
    /// What the book last said of its title page - which page, its tags, description and date
    /// ([`front_matter`]) - so the Publish column can tell an edit there from a book that is
    /// current: none of those is a page's words, and the ledger only sees words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    front: Option<serde_json::Value>,
    /// The group the book was rolled out into, for its members alone: its pages and the book are
    /// the group's documents, never public. Fixed at the first rollout, as the book's id is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// The public group the public book is the group's in (plans/PUBLIC_GROUPS.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    as_group: Option<String>,
}

/// The periodic pass: every agented persona, every plan that is pending or mid-flight.
pub async fn pass(state: AppState) -> Result<()> {
    let n = rollout_due(&state, None).await?;
    if n > 0 {
        tracing::info!(rollouts = n, "book rollouts advanced");
    }
    Ok(())
}

/// One rollout at a time, process-wide (2026-09-17): the periodic pass and a test beat
/// once advanced the same pending plan together - both read "pending", both walked the
/// pages, and the one that found every page already at its head wrote its plan last,
/// so the rollout that minted the changed page reported nothing changed. The lane is
/// short and the plans are few; serialising is cheaper than a per-plan claim.
static ROLLOUT_LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Advance every pending plan this device owns, for one persona or all. Returns how many
/// plans were touched.
pub async fn rollout_due(state: &AppState, only_root: Option<&str>) -> Result<usize> {
    let _lane = ROLLOUT_LANE.lock().await;
    let roots: Vec<String> = match only_root {
        Some(r) => vec![r.to_string()],
        None => crate::identity::hosted_roots(&state.node_db).await?,
    };
    let mut touched = 0usize;
    for root in roots {
        if !crate::identity::is_agented(&state.node_db, &root).await.unwrap_or(false) {
            continue;
        }
        let data = match store::open_agented(state, &root).await {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(root = %root, error = ?e, "rollout pass: could not open");
                continue;
            }
        };
        let (plans, _) = match data.private_registers(ROLLOUT_KV).all().await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(root = %root, error = ?e, "rollout pass: could not read plans");
                continue;
            }
        };
        let my_leaf = data.leaf_hex();
        for reg in plans {
            let Ok(mut plan) = serde_json::from_str::<Plan>(&reg.value) else { continue };
            if plan.by != my_leaf
                || !matches!(plan.status.as_str(), "pending" | "running" | "baking")
            {
                continue;
            }
            touched += 1;
            let bucket = reg.key.clone();
            match rollout(state, &data, &root, &bucket, &mut plan).await {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(root = %root, bucket = %bucket, error = ?e, "book rollout failed");
                    plan.status = "failed".into();
                    plan.error = Some(format!("{e:#}"));
                }
            }
            if let Err(e) = data
                .private_registers(ROLLOUT_KV)
                .set(&bucket, &serde_json::to_string(&plan).unwrap_or_default())
                .await
            {
                tracing::warn!(error = ?e, "rollout plan write failed");
            }
        }
    }
    Ok(touched)
}

/// One published page or section, as the book's payload names it.
#[derive(serde::Serialize)]
struct PagePayload {
    post: String,
    title: String,
    /// The page's tags (Curtis, 2026-09-05): the reader lists the book's tags under the
    /// table of contents and filters the table by them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// The page's web address (plans/WEB_ADDRESSES.md, ruling 6): the reader links it by its path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

#[derive(serde::Serialize)]
struct SectionPayload {
    title: String,
    pages: Vec<PagePayload>,
    sections: Vec<SectionPayload>,
}

#[derive(serde::Serialize)]
struct BookPayload {
    title: String,
    /// The title page (PROJECT_PLAN's Books, ruling 11): the first page in reading order, whose title
    /// the book borrows and whose words the book's post carries before the table.
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<PagePayload>,
    sections: Vec<SectionPayload>,
    pages: Vec<PagePayload>,
}

/// The first PUBLISHED page in reading order among the sections, depth-first. (The
/// top-level pages are the caller's to check first; a page hidden by its own mark can
/// stand at the top level of the tree and must not be taken for the cover - field-found
/// 2026-09-05, when the acceptance's hidden page named nothing and the book fell back to
/// its notebook's name.)
fn first_section_page(
    ordered: &Ordered,
    published: &BTreeMap<[u8; 16], String>,
) -> Option<[u8; 16]> {
    fn in_section(s: &Section, published: &BTreeMap<[u8; 16], String>) -> Option<[u8; 16]> {
        s.pages
            .iter()
            .copied()
            .find(|p| published.contains_key(p))
            .or_else(|| s.sections.iter().find_map(|x| in_section(x, published)))
    }
    ordered.sections.iter().find_map(|s| in_section(s, published))
}

async fn rollout(
    state: &AppState,
    data: &store::Store,
    root: &str,
    bucket: &str,
    plan: &mut Plan,
) -> Result<()> {
    // Every page, the book and its update land before anything folds: one run for the rollout,
    // not one per page (fold::hold). Dropped before the drain at the end.
    let held = crate::fold::hold(root);
    // The facts: which pages, which hidden, which book.
    let view = data.documents().all().await?;
    let buckets = data.buckets().all().await?;
    // Pages are the notebook's TEXT documents. An uploaded picture filed in the notebook is
    // not a page - it rides as a twin of whichever page embeds it (field-found 2026-09-04:
    // a picture in the bucket sent the rollout through the text door, which refused it as
    // "words haven't arrived", and the rollout stuck).
    let mut in_bucket: Vec<[u8; 16]> = buckets
        .into_iter()
        .filter(|(_, names)| names.iter().any(|n| n == bucket))
        .map(|(id, _)| id)
        .filter(|id| {
            view.docs.get(id).and_then(|d| d.display_head()).is_some_and(|h| {
                crate::record::documents::Format::from_wire(h.header.format).is_mergeable_text()
            })
        })
        .collect();
    in_bucket.sort();
    let (hidden_rows, _) = data.private_registers(HIDDEN_KV).all().await?;
    let hidden: BTreeSet<String> =
        hidden_rows.into_iter().filter(|r| r.value.trim() == "yes").map(|r| r.key).collect();
    // The tree, for the payload's shape and for hidden-by-section.
    let root_title = format!("wiki:{bucket}");
    let roster = data.taxonomies().all().await?;
    let root_tax = roster.iter().filter(|t| t.title == root_title).map(|t| t.taxonomy_id).min();
    let tree = match root_tax {
        Some(id) => Some(data.taxonomies().tree(&id).await?),
        None => None,
    };
    let titles: BTreeMap<[u8; 16], String> = view
        .docs
        .iter()
        .filter_map(|(id, d)| d.display_head().map(|h| (*id, h.header.title.clone())))
        .collect();
    let (ordered, hidden_docs) = walk_tree(tree.as_ref(), &hidden, &in_bucket);
    let pages: Vec<[u8; 16]> = in_bucket
        .iter()
        .copied()
        .filter(|id| {
            !hidden_docs.contains(id) && !hidden.contains(&format!("doc:{}", hex::encode(id)))
        })
        .collect();
    plan.total = pages.len();
    plan.status = "running".into();

    // The book's id: chosen before the pages, so each carries `part_of`.
    let (facts_json, _) = data.private_registers(BOOKS_KV).all().await?;
    let mut facts: BookFacts = facts_json
        .iter()
        .find(|r| r.key == bucket)
        .and_then(|r| serde_json::from_str(&r.value).ok())
        .unwrap_or_default();
    if facts.mode != "book" {
        return Err(anyhow!("this notebook is not switched to publish as a book"));
    }
    let book_id: [u8; 16] = match facts
        .published_as_book
        .as_deref()
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| b.try_into().ok())
    {
        Some(id) => id,
        None => {
            let id = crate::record::documents::new_doc_id();
            facts.published_as_book = Some(hex::encode(id));
            data.private_registers(BOOKS_KV)
                .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
                .await?;
            id
        }
    };
    plan.book = Some(hex::encode(book_id));
    // Where it goes: what the notebook said at its first rollout, or what this one asks for the
    // first time. A published book stays where it went - moving it is taking it down first.
    if !facts.published && (facts.group != plan.group || facts.as_group != plan.as_group) {
        facts.group = plan.group.clone();
        facts.as_group = plan.as_group.clone();
        data.private_registers(BOOKS_KV)
            .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
            .await?;
    }
    let group: Option<crate::roster::GroupIdOf> = match facts.group.as_deref() {
        Some(g) => Some(crate::roster::group_of(g).map_err(|e| anyhow!("{e:?}"))?),
        None => None,
    };
    if group.is_some() && plan.trusted_only {
        return Err(anyhow!("a book in a group is for its members: it isn't sealed too"));
    }
    let book_key: Option<[u8; 32]> = if plan.trusted_only {
        match facts
            .key
            .as_deref()
            .and_then(|h| hex::decode(h).ok())
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        {
            Some(k) => Some(k),
            None => {
                let mut k = [0u8; 32];
                {
                    use rand::Rng;
                    crate::random::OsRng.fill_bytes(&mut k);
                }
                facts.key = Some(hex::encode(k));
                data.private_registers(BOOKS_KV)
                    .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
                    .await?;
                Some(k)
            }
        }
    } else {
        None
    };

    // What the book said last time (slice 3): the pages it named, so removed and newly hidden
    // ones can be retracted and the update can name them; none before the first rollout.
    let previous = match &group {
        Some(g) => crate::roster::group_doc_body(state, g, &book_id)
            .await
            .and_then(|words| serde_json::from_str::<serde_json::Value>(&words).ok()),
        None => previous_payload(state, data, &book_id, book_key).await?,
    };
    let previous_pages: BTreeMap<String, String> = previous
        .as_ref()
        .map(|p| {
            let mut out = BTreeMap::new();
            collect_pages(p, &mut out);
            out
        })
        .unwrap_or_default();

    // The pages, through the door - skipping any whose published version is already the head.
    let mut done = 0usize;
    let mut baking = false;
    // (post hex, title) re-said by this rollout: the earlier passes' too, when a bake paused it.
    let mut changed: Vec<(String, String)> = std::mem::take(&mut plan.changed_pages);
    let mut published: BTreeMap<[u8; 16], String> = BTreeMap::new();
    for doc_id in &pages {
        let head_hex = view
            .docs
            .get(doc_id)
            .and_then(|d| d.display_head())
            .map(|h| hex::encode(h.hash))
            .unwrap_or_default();
        let already =
            data.annotations().field(doc_id, PUBLISHED_VERSION).await?.unwrap_or_default();
        // Into the group (books in groups): each page the group's document, part of the book,
        // through the group's own door - its pictures the group's media - and skipped as the
        // public road skips it, when what it published is still the head.
        if let Some(g) = &group {
            if let Some(post) = crate::roster::group_post_of(state, root, doc_id, g).await {
                if already == head_hex {
                    done += 1;
                    published.insert(*doc_id, hex::encode(post));
                    continue;
                }
            }
            let wishes = crate::roster::Wishes {
                dated_ms: claimed_date(data, doc_id, plan.tz_offset_min).await?,
                settled: plan.settled,
                room: false,
                reply_to: None,
                part_of: Some(book_id),
            };
            let post = match crate::roster::publish(state, data, root, g, doc_id, wishes)
                .await
                .map_err(|e| anyhow!("a page couldn't go into the group: {e:?}"))?
            {
                crate::record::bake::Outcome::Posted(post) => post,
                // A picture from the web still being saved as the author's own (roster.rs), as
                // the public road's bake pauses it below.
                crate::record::bake::Outcome::Baking(items) => {
                    if let Some(failed) = items.iter().find(|i| i.status == "failed") {
                        return Err(anyhow!(
                            "a page's media could not be prepared: {}",
                            failed.error.clone().unwrap_or_else(|| failed.source.clone())
                        ));
                    }
                    baking = true;
                    break;
                }
            };
            data.annotations().set_field(doc_id, PUBLISHED_VERSION, &head_hex).await?;
            let post_hex = hex::encode(post);
            published.insert(*doc_id, post_hex.clone());
            if !changed.iter().any(|(p, _)| *p == post_hex) {
                changed.push((post_hex, titles.get(doc_id).cloned().unwrap_or_default()));
            }
            done += 1;
            plan.done = done;
            continue;
        }
        let post_hex =
            data.annotations().field(doc_id, store::PUBLISHED_AS).await?.unwrap_or_default();
        // Unchanged words skip - unless a picture the page names has been retracted since, which
        // left the published page embedding an address that 404s (2026-09-29).
        let stands =
            match hex::decode(&post_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
            {
                Some(post) => crate::record::documents::refs_stand(data.db(), &post).await?,
                None => true,
            };
        if already == head_hex && !post_hex.is_empty() && stands {
            done += 1;
            published.insert(*doc_id, post_hex);
            continue;
        }
        let flags = crate::record::documents::PublishFlags {
            im: false,
            settled: plan.settled,
            trusted_only: plan.trusted_only,
            seal_of: None, // a book and its pages wear their own author's seal
            onward: false,
            dated_ms: claimed_date(data, doc_id, plan.tz_offset_min).await?,
            part_of: Some(book_id),
            room: false,
            mixtape: false,
        };
        // Built off this frame (`stack::boxed`), which a debug build had at 429 KB under a rollout.
        match crate::stack::boxed(|| {
            crate::record::bake::publish(state, data, root, doc_id, None, flags)
        })
        .await?
        {
            crate::record::bake::Outcome::Posted(post_id) => {
                if let Err(e) =
                    crate::identity::after_posted(state, data, root, doc_id, post_id, None, flags)
                        .await
                {
                    tracing::warn!(root = %root, error = ?e, "a page's after-mint duties failed; the page stands");
                }
                data.annotations().set_field(doc_id, PUBLISHED_VERSION, &head_hex).await?;
                published.insert(*doc_id, hex::encode(post_id));
                let post_hex = hex::encode(post_id);
                if !changed.iter().any(|(p, _)| *p == post_hex) {
                    changed.push((post_hex, titles.get(doc_id).cloned().unwrap_or_default()));
                }
                done += 1;
                plan.done = done;
            }
            crate::record::bake::Outcome::Baking(items) => {
                if let Some(failed) = items.iter().find(|i| i.status == "failed") {
                    return Err(anyhow!(
                        "a page's media could not be prepared: {}",
                        failed.error.clone().unwrap_or_else(|| failed.source.clone())
                    ));
                }
                baking = true;
                break; // come back on the next beat; nothing half-lands, the book mints last
            }
        }
    }
    plan.done = done;
    if baking {
        plan.status = "baking".into();
        plan.changed_pages = changed;
        return Ok(());
    }

    // Pages the book named before and does not now - removed from the notebook, or hidden
    // since (ruling 3) - are retracted: the permalink goes, the note is a draft again, every
    // reader's journal reconciles on the fold.
    let now_published: BTreeSet<&String> = published.values().collect();
    let mut removed: Vec<String> = Vec::new();
    for (post_hex, title) in &previous_pages {
        if now_published.contains(post_hex) {
            continue;
        }
        let Some(post_id) =
            hex::decode(post_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
        else {
            continue;
        };
        if let Some(g) = &group {
            crate::roster::retract_doc(state, data, root, g, &post_id)
                .await
                .map_err(|e| anyhow!("a page couldn't leave the group: {e:?}"))?;
            removed.push(title.clone());
            continue;
        }
        if crate::record::documents::public_head(data.db(), &post_id).await?.is_none() {
            continue; // already gone
        }
        data.documents().retract_post(&post_id).await?;
        if let Some(note) = data.annotations().note_claiming(&post_id).await? {
            data.annotations().clear_field(&note, store::PUBLISHED_AS).await?;
            data.annotations().clear_field(&note, PUBLISHED_VERSION).await?;
        }
        removed.push(title.clone());
    }

    // The book: the tree with its pages' public ids, minted onto the book's id. Its title
    // page is the first page in reading order (ruling 11): the book borrows that title.
    let top: Vec<[u8; 16]> = ordered
        .pages
        .iter()
        .chain(pages.iter().filter(|p| !ordered.filed.contains(*p)))
        .copied()
        .collect();
    let cover_doc = top
        .iter()
        .copied()
        .find(|p| published.contains_key(p))
        .or_else(|| first_section_page(&ordered, &published));
    // Every page's tags, once, for the payload (the reader's filter) and the labels below.
    let mut page_tags: BTreeMap<[u8; 16], Vec<String>> = BTreeMap::new();
    for doc_id in &pages {
        let mut tags: Vec<String> = data
            .annotations()
            .tags(doc_id)
            .await?
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        tags.sort();
        tags.dedup();
        page_tags.insert(*doc_id, tags);
    }
    // Every page's web address, as its publish said it (`identity::post_path`).
    let mut page_paths: BTreeMap<[u8; 16], String> = BTreeMap::new();
    for (doc_id, post_hex) in &published {
        let Some(post_id) =
            hex::decode(post_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
        else {
            continue;
        };
        if let Some(label) = data
            .public_annotations()
            .of(root, &post_id)
            .await?
            .into_iter()
            .find(|r| r.key == crate::webpath::PATH_KEY)
        {
            page_paths.insert(*doc_id, label.value);
        }
    }
    let page_payload = |d: &[u8; 16]| -> Option<PagePayload> {
        published.get(d).map(|post| PagePayload {
            post: post.clone(),
            title: titles.get(d).cloned().unwrap_or_default(),
            tags: page_tags.get(d).cloned().unwrap_or_default(),
            path: page_paths.get(d).cloned(),
        })
    };
    let cover = cover_doc.and_then(|d| page_payload(&d));
    let book_title = cover
        .as_ref()
        .map(|c| c.title.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| bucket.to_string());
    let payload = BookPayload {
        title: book_title.clone(),
        cover,
        sections: ordered.sections.iter().map(|s| section_payload(s, &page_payload)).collect(),
        pages: top.iter().filter_map(&page_payload).collect(),
    };
    let body = serde_json::to_string(&payload)?;
    // The book's date is its title page's claimed date (Curtis, 2026-10-02: a book could not be
    // backdated): re-read at every rollout, as a republish re-reads a post's.
    let book_date = match cover_doc {
        Some(page) => claimed_date(data, &page, plan.tz_offset_min).await?,
        None => None,
    };
    // Into the group: the book the group's document too, its payload naming the group's pages.
    if let Some(g) = &group {
        let wishes = crate::roster::Wishes {
            dated_ms: book_date,
            settled: plan.settled,
            room: false,
            reply_to: None,
            part_of: None,
        };
        crate::roster::publish_book_doc(state, data, root, g, book_id, &book_title, &body, wishes)
            .await
            .map_err(|e| anyhow!("the book couldn't go into the group: {e:?}"))?;
        if !facts.published {
            facts.published = true;
            data.private_registers(BOOKS_KV)
                .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
                .await?;
        }
        plan.changed = changed.len();
        plan.removed = removed.len();
        drop(held);
        let generation = crate::fold::nudge(state, root);
        crate::fold::drain(root, generation).await;
        plan.status = "done".into();
        tracing::info!(root = %root, bucket = %bucket, pages = done, "book rolled out into a group");
        return Ok(());
    }
    let parents = crate::record::documents::public_head(data.db(), &book_id)
        .await?
        .map(|h| vec![h.head])
        .unwrap_or_default();
    let minted = crate::record::documents::save_public_text(
        data.db(),
        data.signer(),
        data.files(),
        crate::record::documents::PublicText {
            im: false,
            onto: Some((book_id, parents)),
            title: &book_title,
            body: &body,
            format: crate::record::documents::Format::Book,
            refs: Vec::new(),
            reply: None,
            settled: plan.settled,
            trusted_only: plan.trusted_only,
            seal_of: None, // a book and its pages wear their own author's seal
            onward: false,
            post_key: book_key,
            dated_ms: book_date,
            part_of: None,
        },
    )
    .await?;
    if let Some(key) = book_key {
        if let Err(e) =
            crate::postkeys::remember_own(&state.node_db, root, &hex::encode(minted), &key).await
        {
            tracing::warn!(error = ?e, "book key memo write failed");
        }
    }
    // The book's labels (ruling 11): its title page's tags and description, plus the notebook
    // as its bucket - restated the way a post's own draft labels are.
    if let Err(e) = restate_book_labels(data, root, &minted, bucket, cover_doc, book_key).await {
        tracing::warn!(error = ?e, "the book's labels could not be restated; the book stands");
    }
    // In public as a public group (plans/PUBLIC_GROUPS.md): the book post is the group's, and its
    // pages with it.
    let to = crate::publication::To::of(None, facts.as_group.as_deref())
        .map_err(|e| anyhow!("{e:?}"))?;
    crate::publication::claim(state, data, root, &to, minted)
        .await
        .map_err(|e| anyhow!("the book couldn't be the group's: {e:?}"))?;
    let front = match cover_doc {
        Some(page) => Some(front_matter(data, &page).await?),
        None => None,
    };
    if !facts.published || facts.front != front {
        facts.published = true;
        facts.front = front;
        data.private_registers(BOOKS_KV)
            .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
            .await?;
    }

    // The update (ruling 5): one post per rollout after the first, threaded under the book
    // like a reply, naming the pages that changed and the ones that went. The first rollout
    // needs none - the book itself is the announcement - and a rollout that changed nothing
    // but the tree's order re-mints the book quietly.
    plan.changed = changed.len();
    plan.removed = removed.len();
    if previous.is_some() && (!changed.is_empty() || !removed.is_empty()) {
        let mut body = String::new();
        if !changed.is_empty() {
            body.push_str(&format!("{bucket} updated:\n\n"));
            for (post, title) in &changed {
                let shown =
                    if title.is_empty() { "untitled page".to_string() } else { title.clone() };
                body.push_str(&format!("- [{shown}](/id/{root}/post/{post})\n"));
            }
        }
        if !removed.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str("removed:\n\n");
            for title in &removed {
                let shown =
                    if title.is_empty() { "untitled page".to_string() } else { title.clone() };
                body.push_str(&format!("- {shown}\n"));
            }
        }
        let root_key = crate::pubkey::decode(root).ok_or_else(|| anyhow!("bad root"))?;
        let target: crate::record::documents::ThreadTarget = (root_key, book_id);
        let update = crate::record::documents::save_public_text(
            data.db(),
            data.signer(),
            data.files(),
            crate::record::documents::PublicText {
                im: false,
                onto: None,
                title: &format!("{bucket} updated"),
                body: &body,
                format: crate::record::documents::Format::Marquee,
                refs: Vec::new(),
                reply: Some((target, target)),
                settled: plan.settled,
                trusted_only: plan.trusted_only,
                seal_of: None, // a book and its pages wear their own author's seal
                onward: false,
                post_key: book_key,
                dated_ms: None,
                part_of: None,
            },
        )
        .await?;
        if let Some(key) = book_key {
            if let Err(e) =
                crate::postkeys::remember_own(&state.node_db, root, &hex::encode(update), &key)
                    .await
            {
                tracing::warn!(error = ?e, "update key memo write failed");
            }
        }
        plan.update = Some(hex::encode(update));
    }
    // The public lane moved: reconcile every reader's journal against the shelf now, so the
    // author's own feed read after the 200 already shows the truth (the takedown's idiom).
    drop(held);
    let generation = crate::fold::nudge(state, root);
    crate::fold::drain(root, generation).await;
    plan.status = "done".into();
    tracing::info!(root = %root, bucket = %bucket, book = %hex::encode(minted), pages = done, "book rolled out");
    Ok(())
}

/// The tree walked for the payload: sections in order with their pages, top-level pages,
/// the set of every filed page, and the pages hidden by a hidden ancestor section.
struct Ordered {
    sections: Vec<Section>,
    pages: Vec<[u8; 16]>,
    filed: BTreeSet<[u8; 16]>,
}
struct Section {
    title: String,
    pages: Vec<[u8; 16]>,
    sections: Vec<Section>,
}

fn walk_tree(
    tree: Option<&store::TaxonomyNode>,
    hidden: &BTreeSet<String>,
    in_bucket: &[[u8; 16]],
) -> (Ordered, BTreeSet<[u8; 16]>) {
    let mut hidden_docs = BTreeSet::new();
    let mut filed = BTreeSet::new();
    let members: BTreeSet<[u8; 16]> = in_bucket.iter().copied().collect();
    fn walk(
        node: &store::TaxonomyNode,
        under_hidden: bool,
        hidden: &BTreeSet<String>,
        members: &BTreeSet<[u8; 16]>,
        hidden_docs: &mut BTreeSet<[u8; 16]>,
        filed: &mut BTreeSet<[u8; 16]>,
        seen: &mut BTreeSet<[u8; 16]>,
    ) -> (Vec<Section>, Vec<[u8; 16]>) {
        let mut sections = Vec::new();
        let mut pages = Vec::new();
        if !seen.insert(node.taxonomy_id) {
            return (sections, pages);
        }
        let here =
            under_hidden || hidden.contains(&format!("sec:{}", hex::encode(node.taxonomy_id)));
        for m in node.members.as_deref().unwrap_or(&[]) {
            if let Some(sub) = &m.taxonomy {
                if sub.members.is_none() {
                    continue; // a stub: expanded elsewhere
                }
                // The CHILD's own mark decides whether it is listed (field-found 2026-09-04:
                // a hidden section stayed in the table of contents, emptied); and a section
                // with nothing to read beneath it - pictures only, or nothing - is left out.
                let child_hidden =
                    here || hidden.contains(&format!("sec:{}", hex::encode(sub.taxonomy_id)));
                let (ss, ps) = walk(sub, child_hidden, hidden, members, hidden_docs, filed, seen);
                if !child_hidden && (!ps.is_empty() || !ss.is_empty()) {
                    sections.push(Section { title: sub.title.clone(), pages: ps, sections: ss });
                }
            } else if members.contains(&m.doc_id) {
                filed.insert(m.doc_id);
                if here {
                    hidden_docs.insert(m.doc_id);
                } else {
                    pages.push(m.doc_id);
                }
            }
        }
        (sections, pages)
    }
    let (sections, pages) = match tree {
        Some(t) => {
            walk(t, false, hidden, &members, &mut hidden_docs, &mut filed, &mut BTreeSet::new())
        }
        None => (Vec::new(), Vec::new()),
    };
    (Ordered { sections, pages, filed }, hidden_docs)
}

fn section_payload(s: &Section, page: &dyn Fn(&[u8; 16]) -> Option<PagePayload>) -> SectionPayload {
    SectionPayload {
        title: s.title.clone(),
        pages: s.pages.iter().filter_map(page).collect(),
        sections: s.sections.iter().map(|x| section_payload(x, page)).collect(),
    }
}

/// The union of every page's tags, said in public about the book (capped like a post's
/// own), plus the notebook as the book's bucket; whatever was said before and is not wanted
/// now is unsaid.
/// A page's claimed date (PUBLISH.md's `display_date`), resolved in the asking device's zone, as
/// every road reads it (crate::publication).
async fn claimed_date(
    data: &store::Store,
    page: &[u8; 16],
    tz_offset_min: i32,
) -> Result<Option<i64>> {
    crate::publication::claimed(data, page, tz_offset_min).await.map_err(|e| anyhow!("{e:?}"))
}

/// What the book takes from its title page, as the Publish column compares it (pure/books.js
/// `frontChanged`): the page, its tags (sorted, the implicit names left out - the column's rows
/// carry those for what a page holds, so neither side may count them), its description and its
/// claimed date, as stored.
async fn front_matter(data: &store::Store, page: &[u8; 16]) -> Result<serde_json::Value> {
    let mut tags: Vec<String> = data
        .annotations()
        .tags(page)
        .await?
        .into_iter()
        .filter(|t| !crate::record::documents::IMPLICIT_TAGS.contains(&t.as_str()))
        .collect();
    tags.sort();
    let field = |v: Option<String>| v.unwrap_or_default();
    Ok(serde_json::json!({
        "page": hex::encode(page),
        "tags": tags,
        "description": field(data.annotations().field(page, "description").await?),
        "date": field(data.annotations().field(page, store::DISPLAY_DATE).await?),
    }))
}

/// The book's labels (ruling 11, as of 2026-10-02): the title page's tags and description - the
/// Publish column edits them there - and the notebook as its bucket. Never an implicit tag: a
/// book is no length and no medium.
async fn restate_book_labels(
    data: &store::Store,
    root: &str,
    book: &[u8; 16],
    bucket: &str,
    title_page: Option<[u8; 16]>,
    // A sealed book's labels seal under its key (ruling 7).
    book_key: Option<[u8; 32]>,
) -> Result<()> {
    const CAP: usize = 32;
    let root_key = crate::pubkey::decode(root).ok_or_else(|| anyhow!("bad root"))?;
    let mut desired: BTreeSet<(String, String)> = BTreeSet::new();
    if let Some(page) = title_page {
        let mut tags: BTreeSet<String> = BTreeSet::new();
        for tag in data.annotations().tags(&page).await? {
            let tag = tag.trim().to_string();
            if !tag.is_empty()
                && !crate::annotations::is_emoji_tag(&tag)
                && tag.chars().count() <= ringtome_proto::PublicAnnotation::MAX_TAG_CHARS
            {
                tags.insert(tag);
            }
        }
        for tag in tags.into_iter().take(CAP) {
            desired.insert(("tag".into(), tag));
        }
        if let Some(description) = data.annotations().field(&page, "description").await? {
            let description = description.trim();
            if !description.is_empty()
                && description.len() <= ringtome_proto::PublicAnnotation::MAX_VALUE_LEN
            {
                desired.insert(("description".into(), description.to_string()));
            }
        }
    }
    if bucket.len() <= ringtome_proto::PublicAnnotation::MAX_VALUE_LEN {
        desired.insert(("bucket".into(), bucket.to_string()));
    }
    // Its web address (plans/WEB_ADDRESSES.md, ruling 6): the notebook's folder, since the
    // notebook is the book and its pages live under it - kept once given, and never for a sealed
    // book, whose title is for trusted readers.
    if book_key.is_none() {
        let had = data
            .public_annotations()
            .of(root, book)
            .await?
            .into_iter()
            .find(|r| r.key == crate::webpath::PATH_KEY)
            .map(|r| r.value);
        let path = match had {
            Some(path) => Some(path),
            None => match crate::webpath::folder(bucket) {
                Some(folder) => {
                    let db = data.db();
                    Some(
                        crate::webpath::unique(&[], &folder, book, |path| async move {
                            let holders = crate::record::imaol::path_holders(db, &path)
                                .await
                                .map_err(|e| anyhow!("{e}"))?;
                            Ok(holders.iter().any(|d| d != book))
                        })
                        .await?,
                    )
                }
                None => None,
            },
        };
        if let Some(path) = path {
            desired.insert((crate::webpath::PATH_KEY.into(), path));
        }
    }
    crate::identity::restate_labels(data, &root_key, book, &desired, book_key)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

/// The book's last published payload, if the book exists: read back through the file layer
/// (opened with the book's key when sealed) and parsed loosely - a payload this node cannot
/// read is treated as none, which only costs the removal pass its memory.
async fn previous_payload(
    state: &AppState,
    data: &store::Store,
    book_id: &[u8; 16],
    book_key: Option<[u8; 32]>,
) -> Result<Option<serde_json::Value>> {
    let Some(head) = crate::record::documents::public_head(data.db(), book_id).await? else {
        return Ok(None);
    };
    let Some(bytes) = state.files.get_public(iroh_blobs::Hash::from_bytes(head.file_hash)).await?
    else {
        return Ok(None);
    };
    let plain = match book_key {
        Some(key) => match crate::record::private::open_post_body(&bytes, &key) {
            Some(p) => p,
            None => return Ok(None),
        },
        None => bytes,
    };
    Ok(serde_json::from_slice::<serde_json::Value>(&plain).ok())
}

/// Every page a payload names, post hex -> title, sections walked.
pub(crate) fn collect_pages(node: &serde_json::Value, out: &mut BTreeMap<String, String>) {
    if let Some(pages) = node.get("pages").and_then(|p| p.as_array()) {
        for p in pages {
            if let Some(post) = p.get("post").and_then(|x| x.as_str()) {
                out.insert(
                    post.to_string(),
                    p.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string(),
                );
            }
        }
    }
    if let Some(sections) = node.get("sections").and_then(|s| s.as_array()) {
        for s in sections {
            collect_pages(s, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: u8) -> store::TreeMember {
        store::TreeMember { root: [0u8; 32], doc_id: [id; 16], taxonomy: None }
    }
    fn section(id: u8, title: &str, members: Vec<store::TreeMember>) -> store::TreeMember {
        store::TreeMember {
            root: [0u8; 32],
            doc_id: [id; 16],
            taxonomy: Some(store::TaxonomyNode {
                taxonomy_id: [id; 16],
                title: title.into(),
                members: Some(members),
            }),
        }
    }

    #[test]
    fn a_hidden_section_is_left_out_whole_and_an_empty_one_is_not_listed() {
        let tree = store::TaxonomyNode {
            taxonomy_id: [1u8; 16],
            title: "wiki:g".into(),
            members: Some(vec![
                leaf(10),
                section(2, "chapter one", vec![leaf(11)]),
                section(3, "hidden section", vec![leaf(12), section(4, "deeper", vec![leaf(13)])]),
                section(5, "images", vec![leaf(99)]), // 99 is not a page (a picture)
                section(6, "empty", vec![]),
            ]),
        };
        let hidden: BTreeSet<String> =
            [format!("sec:{}", hex::encode([3u8; 16]))].into_iter().collect();
        let members: Vec<[u8; 16]> = [10u8, 11, 12, 13].iter().map(|b| [*b; 16]).collect();
        let (ordered, hidden_docs) = walk_tree(Some(&tree), &hidden, &members);
        assert_eq!(
            ordered.sections.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(),
            vec!["chapter one"]
        );
        assert_eq!(ordered.pages, vec![[10u8; 16]]);
        assert_eq!(hidden_docs, [[12u8; 16], [13u8; 16]].into_iter().collect::<BTreeSet<_>>());
        assert!(ordered.filed.contains(&[11u8; 16]) && ordered.filed.contains(&[12u8; 16]));
    }
}

/// What a takedown took (PROJECT_PLAN's Books, slice 5).
#[derive(serde::Serialize, Default)]
pub struct Takedown {
    pub pages: usize,
    pub updates: usize,
    pub book: bool,
}

/// Whether `bucket`'s book is rolling out right now - a renamed notebook would pull its pages
/// out from under the sweep, so a rename waits for it.
pub async fn rolling_out(
    data: &store::Store,
    bucket: &str,
) -> Result<bool, crate::error::AppError> {
    let (plans, _) = data.private_registers(ROLLOUT_KV).all().await?;
    Ok(plans
        .iter()
        .filter(|r| r.key == bucket)
        .filter_map(|r| serde_json::from_str::<Plan>(&r.value).ok())
        .any(|p| matches!(p.status.as_str(), "pending" | "running" | "baking")))
}

/// A renamed notebook keeps its book (store `Buckets::rename`): its facts - the book's id, its
/// key, where it went - and its last rollout's plan move to the new name. The published book
/// stays the same book; its next rollout goes out from here.
pub async fn follow_rename(
    data: &store::Store,
    from: &str,
    to: &str,
) -> Result<(), crate::error::AppError> {
    for kv in [BOOKS_KV, ROLLOUT_KV] {
        let (rows, _) = data.private_registers(kv).all().await?;
        if let Some(row) = rows.into_iter().find(|r| r.key == from && !r.value.is_empty()) {
            data.private_registers(kv).set(to, &row.value).await?;
            data.private_registers(kv).set(from, "").await?;
        }
    }
    Ok(())
}

/// Take a book down whole (ruling 10): every page the book names, every update threaded
/// under it, and the book itself are retracted; each page's note becomes a draft again;
/// the bucket's book facts forget the id (a tombstone is final for it - the next rollout
/// mints a fresh book) and the pending plan, if any, is dropped. The fold is drained so the
/// author's next read is already true - the takedown's own idiom.
/// What [`take_down`] answers for a notebook with no book out: its own type, so the door can say
/// so as a 400 without reading the words (STYLE: never sniff error strings; POLISH_AUDIT,
/// 2026-12-19).
#[derive(Debug)]
pub struct NoPublishedBook;

impl std::fmt::Display for NoPublishedBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this notebook has no published book")
    }
}

impl std::error::Error for NoPublishedBook {}

pub async fn take_down(
    state: &AppState,
    data: &store::Store,
    root: &str,
    bucket: &str,
) -> Result<Takedown> {
    let held = crate::fold::hold(root); // every retraction lands, then one fold (fold::hold)
    let (facts_json, _) = data.private_registers(BOOKS_KV).all().await?;
    let mut facts: BookFacts = facts_json
        .iter()
        .find(|r| r.key == bucket)
        .and_then(|r| serde_json::from_str(&r.value).ok())
        .unwrap_or_default();
    let Some(book_id) = facts
        .published_as_book
        .as_deref()
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
    else {
        return Err(NoPublishedBook.into());
    };
    let book_key = facts
        .key
        .as_deref()
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok());
    let mut took = Takedown::default();
    // A book in a group goes as any of its documents does, its pages with it.
    if let Some(g) = facts.group.as_deref() {
        let g = crate::roster::group_of(g).map_err(|e| anyhow!("{e:?}"))?;
        if let Some(previous) = crate::roster::group_doc_body(state, &g, &book_id)
            .await
            .and_then(|w| serde_json::from_str::<serde_json::Value>(&w).ok())
        {
            let mut named = BTreeMap::new();
            collect_pages(&previous, &mut named);
            took.pages = named.len();
        }
        crate::roster::retract_doc(state, data, root, &g, &book_id)
            .await
            .map_err(|e| anyhow!("the book couldn't leave the group: {e:?}"))?;
        took.book = true;
        facts.published_as_book = None;
        facts.published = false;
        facts.group = None;
        data.private_registers(BOOKS_KV)
            .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
            .await?;
        data.private_registers(ROLLOUT_KV).set(bucket, "").await?;
        drop(held);
        let generation = crate::fold::nudge(state, root);
        crate::fold::drain(root, generation).await;
        return Ok(took);
    }
    // In public as a group: the group counts it no longer.
    if facts.as_group.is_some() {
        crate::roster::unclaim_public(state, data, root, &book_id)
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
    }
    // The pages, off the book's last payload.
    if let Some(previous) = previous_payload(state, data, &book_id, book_key).await? {
        let mut named = BTreeMap::new();
        collect_pages(&previous, &mut named);
        for post_hex in named.keys() {
            let Some(post_id) =
                hex::decode(post_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
            else {
                continue;
            };
            if crate::record::documents::public_head(data.db(), &post_id).await?.is_none() {
                continue;
            }
            data.documents().retract_post(&post_id).await?;
            if let Some(note) = data.annotations().note_claiming(&post_id).await? {
                data.annotations().clear_field(&note, store::PUBLISHED_AS).await?;
                data.annotations().clear_field(&note, PUBLISHED_VERSION).await?;
            }
            took.pages += 1;
        }
    }
    // The updates threaded under the book.
    let book_hex = hex::encode(book_id);
    let shelf = crate::record::documents::public_docs(data.db(), None, 10_000).await?;
    for p in shelf {
        let under = p.reply_to.as_ref().is_some_and(|(a, d)| a == root && *d == book_hex);
        if under {
            data.documents().retract_post(&p.doc_id).await?;
            took.updates += 1;
        }
    }
    // The book itself.
    if crate::record::documents::public_head(data.db(), &book_id).await?.is_some() {
        data.documents().retract_post(&book_id).await?;
        took.book = true;
    }
    facts.published_as_book = None;
    facts.published = false;
    facts.key = None;
    facts.as_group = None;
    data.private_registers(BOOKS_KV)
        .set(bucket, &serde_json::to_string(&facts).unwrap_or_default())
        .await?;
    data.private_registers(ROLLOUT_KV).set(bucket, "").await?;
    drop(held);
    let generation = crate::fold::nudge(state, root);
    crate::fold::drain(root, generation).await;
    tracing::info!(root = %root, bucket = %bucket, pages = took.pages, updates = took.updates, "book taken down");
    Ok(took)
}
