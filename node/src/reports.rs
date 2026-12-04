//! Reports (plans/MODERATION.md, _Reports_; Curtis, 2026-11-02): a person asks the moderators they
//! trust to consider an entry for their list, and a moderator who opted in works through them.
//!
//! **Both sides opt in, or the report bounces.** A persona takes reports only with _Accept
//! Reports_ on (`report_takers`), on a node whose operator turned on _Allow Users to Accept
//! Reports_ (`report_policy`); both default off - except that a development build's node allows
//! them until its operator says otherwise, so a local network can fill with reports to look at
//! (`just test-data`; Curtis, 2026-11-04). Anything else is refused aloud
//! ([`refusal::NOT_TAKING`]), and the bounce is the whole answer: nothing advertises who takes
//! reports.
//!
//! **Off the chains.** A report rides the delivery lane as an envelope ([`ringtome_proto::report`])
//! and lands in `reports`, on the node that took it - never transcribed, never synced (Curtis: "we
//! don't need that to sync across multiple devices").
//!
//! **Floods.** By default a moderator takes reports only from the people they trust, and
//! optionally the people those people trust (the trust lane of `implicit_edges`): a fresh persona
//! reaches nobody and bounces at the door, never stored. Taking strangers' reports is a second
//! switch, into a pool bounded per moderator (`stranger_pool`, oldest dropped first) that a flood
//! can fill but never push a trusted reporter's report out of. Every report remembers the node
//! that knocked, so a queue groups by it, and "block that node and drop these" is one action.
//!
//! **Evidence is signed, never made up.** A report about something published carries the
//! author's own signed header for that version, checked at the door
//! (`ringtome_proto::report::verify_report`). Its pictures - the body and thumbnail that header
//! names - come afterwards over HTTPS only, to an address the door hands back
//! ([`DeliverMessage::Taken`]): whatever upload scanning sits in front of this node
//! (plans/SCANNING.md) sees them before they reach the disk, and only bytes that hash to what the
//! author signed are kept. A sealed post's words never travel: reporting private things is left
//! for later.
//!
//! **A post's pictures are documents of their own**, which its signed header names, so a report
//! on a post has to reach them or it acts on the words and leaves the picture up. The envelope
//! carries their signed headers while it has room ([`ReportedPart`]), and the door reads the rest
//! from its own copy ([`files_named`]). A picture past the room that this node doesn't hold is
//! out of reach: it can't be shown to the moderator, or sealed before it arrives.
//!
//! **A chat line** (plans/MODERATION.md, _A chat line_; 2026-11-27) carries its room instead of a
//! post: the envelope names the line and the hash of a transcript - the line and the forty before
//! it and nine after, each its speaker's own signed entry - that follows over the upload address
//! as pictures do ([`take_transcript`]). A sealed room's key rides in the envelope, never over
//! HTTPS, which passes whatever sits in front of this node; it is held only until the transcript
//! arrives, at most the upload window ([`drop_stale_keys`]), and what stays is the opened words.
//!
//! **A child being abused** is a separate choice that carries the reference and nothing else: no
//! upload address is ever handed back for it. It is taken only from someone the moderator's trust
//! reaches, whose word they already count; when the moderator administers this node it seals the
//! item's files here at once (quarantine.rs). From a stranger it bounces, whatever the moderator
//! takes otherwise (Curtis, 2026-11-05): nobody here can look at what it names, so a stranger's
//! claim can't be checked, only obeyed or ignored, and a flood of them would be an attack on the
//! operator's attention. The hotlines can look, so the form sends the reporter there.
//!
//! **The queue, and an assistant.** The moderator lists or dismisses; an assistant behind their
//! API key (mcp/) reads the queue and can only *propose* an entry - the person approves. Report
//! text is written by whoever is attacking you.
//!
//! Owns the `report_policy`, `report_takers`, `reports` and `report_pictures` SQL
//! (tests/conventions.rs).

use std::collections::BTreeMap;

use anyhow::{anyhow, Context as _, Result};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ringtome_proto::deliver::{
    notice_kind, refusal, DeliverMessage, SignedEnvelope, MAX_ENVELOPE_BYTES,
};
use ringtome_proto::registry::DocHeaderPlain;
use ringtome_proto::report::{
    Report, ReportedItem, ReportedPart, ReportedRoom, Transcript, TranscriptLine, VerifiedReport,
};
use ringtome_proto::{ModerationLevel, ModerationTarget};
use serde::{Deserialize, Serialize};

use crate::auth::Session;
use crate::error::AppError;
use crate::identity::routes::hex_fixed;
use crate::record::store;
use crate::AppState;

/// How long a report's upload address takes its pictures, and a chat line's transcript - and so how
/// long a sealed room's key is held for it.
const UPLOAD_WINDOW_MS: i64 = 60 * 60 * 1000;
/// A chat line's transcript: lines before the reported one, and after it.
const LINES_BEFORE: i64 = 40;
const LINES_AFTER: i64 = 9;
/// The defaults an operator starts from when they first allow reports.
const DEFAULT_STRANGER_POOL: i64 = 500;
const DEFAULT_KEEP_DAYS: i64 = 90;
/// How much of a reported post's words the queue shows.
const WORDS_SHOWN: usize = 4000;
/// What a knock's proof of work may add to an envelope sized without one.
const STAMP_ROOM: usize = 64;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/admin/report-policy", get(policy_handler).put(set_policy_handler))
        .route("/api/identity/{root}/reports", get(queue_handler).post(send_handler))
        .route(
            "/api/identity/{root}/reports/settings",
            get(settings_handler).put(set_settings_handler),
        )
        .route("/api/identity/{root}/reports/{id}/dismiss", post(dismiss_handler))
        .route("/api/identity/{root}/reports/{id}/list", post(list_handler))
        .route("/api/identity/{root}/reports/{id}/propose", post(propose_handler))
        .route("/api/identity/{root}/reports/{id}/quarantine", post(quarantine_handler))
        .route("/api/identity/{root}/reports/{id}/picture/{hash}", get(picture_handler))
        .route("/api/identity/{root}/reports/from/{node}/drop", post(drop_node_handler))
        .route("/api/reports/upload/{token}", post(upload_handler))
}

// ---------------------------------------------------------------------------------------------
// The two switches

/// The operator's word on reports here.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Policy {
    pub users_may: bool,
    pub stranger_pool: i64,
    pub keep_days: i64,
}

pub async fn policy(state: &AppState) -> Policy {
    let row: Option<(i64, i64, i64)> = state
        .node_db
        .fetch_optional(
            "SELECT users_may, stranger_pool, keep_days FROM report_policy WHERE id = 1",
            (),
        )
        .await
        .ok()
        .flatten();
    match row {
        Some((on, pool, days)) => {
            Policy { users_may: on != 0, stranger_pool: pool, keep_days: days }
        }
        // Never set: off, but on a development build, on (the header says why).
        None => Policy {
            users_may: state.config.is_dev(),
            stranger_pool: DEFAULT_STRANGER_POOL,
            keep_days: DEFAULT_KEEP_DAYS,
        },
    }
}

/// A persona's word on reports here.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Taking {
    pub takes: bool,
    /// 1: the people they trust; 2: and the people those people trust.
    pub reach: i64,
    pub strangers: bool,
}

async fn taking(state: &AppState, root: &str) -> Result<Taking> {
    let row: Option<(i64, i64, i64)> = state
        .node_db
        .fetch_optional(
            "SELECT takes, reach, strangers FROM report_takers WHERE root = ?1",
            (root,),
        )
        .await
        .context("reading who takes reports")?;
    Ok(match row {
        Some((takes, reach, strangers)) => {
            Taking { takes: takes != 0, reach: reach.clamp(1, 2), strangers: strangers != 0 }
        }
        None => Taking { takes: false, reach: 1, strangers: false },
    })
}

// ---------------------------------------------------------------------------------------------
// The door

/// Where a reporter stands with the moderator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    Trusted,
    Reach,
    Stranger,
}

impl Standing {
    fn word(self) -> &'static str {
        match self {
            Standing::Trusted => "trusted",
            Standing::Reach => "reach",
            Standing::Stranger => "stranger",
        }
    }
}

/// The delivery lane's answer to a report envelope (net/deliver.rs hands every one here, after
/// the stamp). `from` is the endpoint that knocked.
pub async fn judge(state: &AppState, signed: &SignedEnvelope, from: &str) -> DeliverMessage {
    let verified = match ringtome_proto::report::verify_report(signed) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(error = ?e, "a report did not verify");
            return DeliverMessage::Refused(refusal::MALFORMED);
        }
    };
    match take(state, &verified, from).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(error = ?e, "a report could not be judged");
            DeliverMessage::Busy
        }
    }
}

async fn take(state: &AppState, v: &VerifiedReport, from: &str) -> Result<DeliverMessage> {
    drop_stale_keys(state).await?;
    let moderator = hex::encode(v.moderator_root);
    let reporter = hex::encode(v.reporter_root);
    let policy = policy(state).await;
    let taking = taking(state, &moderator).await?;
    if !policy.users_may || !taking.takes {
        return Ok(DeliverMessage::Refused(refusal::NOT_TAKING));
    }
    let data = store::open_agented(state, &moderator).await.map_err(|e| anyhow!("{e}"))?;
    let facts: BTreeMap<String, String> = data
        .contacts()
        .await
        .map_err(|e| anyhow!("{e}"))?
        .into_iter()
        .find(|(root, _)| *root == reporter)
        .map(|(_, f)| f.into_iter().collect())
        .unwrap_or_default();
    // A blocked reporter is told "taken" and kept nowhere: the answer is never a block oracle
    // (net/deliver.rs, _Words beat resets_).
    if facts.get("blocked").map(String::as_str) == Some("yes") {
        return Ok(DeliverMessage::Taken(None));
    }
    let trusted = facts.get("trust").is_some_and(|t| !t.is_empty() && t != "none");
    let standing = if trusted {
        Standing::Trusted
    } else if taking.reach >= 2
        && crate::edgegraph::implicit_of(data.db())
            .await?
            .iter()
            .any(|r| r.lane == "trust" && r.target_root == reporter)
    {
        Standing::Reach
    } else if taking.strangers && !v.report.child_abuse {
        Standing::Stranger
    } else {
        return Ok(DeliverMessage::Refused(refusal::NOT_TAKING));
    };
    drop(data);

    let id = hex::encode(v.id);
    let held: Option<(Option<String>,)> = state
        .node_db
        .fetch_optional("SELECT upload_token FROM reports WHERE id = ?1", (id.as_str(),))
        .await
        .context("reading a report")?;
    if let Some((token,)) = held {
        // The same envelope again - a retry, or a sibling's - is the same report.
        return Ok(DeliverMessage::Taken(token.and_then(|t| upload_address(state, &t))));
    }

    let report = &v.report;
    let item = v.item.as_ref();
    let item_hashes = files_named(state, v).await?;
    // Pictures are asked for only over HTTPS, only for an open post, never for a child-abuse
    // report, and only where this node can be reached by address. A chat line's transcript the
    // same way - and with no address to take it, its room's key isn't kept either.
    let room = report.room.as_ref();
    let wants_upload = !report.child_abuse
        && ((item.is_some_and(|f| !f.header.trusted_only) && !item_hashes.is_empty())
            || room.is_some())
        && public_base(state).is_some();
    let token = wants_upload.then(new_token);
    let now = crate::clock::now_ms();
    let room_key = room.and_then(|r| r.key).filter(|_| token.is_some());
    let params: Vec<turso::Value> = vec![
        id.clone().into(),
        moderator.clone().into(),
        reporter.clone().into(),
        Option::<String>::None.into(),
        standing.word().into(),
        from_hex(from).into(),
        report.kind.word().into(),
        hex::encode(report.target).into(),
        report.reason.clone().into(),
        i64::from(report.child_abuse).into(),
        report.item.as_ref().map(|i| hex::encode(i.author)).into(),
        item.map(|f| hex::encode(f.doc_id)).into(),
        item.map(|f| hex::encode(f.version)).into(),
        item.map(|f| if f.header.trusted_only { String::new() } else { f.header.title.clone() })
            .into(),
        item.and_then(|f| f.header.format.map(|x| x as i64)).into(),
        item.map(|f| i64::from(f.header.trusted_only)).into(),
        item.map(|f| f.timestamp_ms).into(),
        serde_json::to_string(&item_hashes.iter().map(hex::encode).collect::<Vec<_>>())?.into(),
        token.clone().into(),
        token.as_ref().map(|_| now + UPLOAD_WINDOW_MS).into(),
        now.into(),
        room.map(|r| hex::encode(r.author)).into(),
        room.map(|r| hex::encode(r.doc)).into(),
        room.map(|r| hex::encode(r.line)).into(),
        i64::from(room.is_some_and(|r| r.key.is_some())).into(),
        room_key.map(|k| k.to_vec()).into(),
        room.map(|r| hex::encode(r.transcript)).into(),
    ];
    state
        .node_db
        .execute(
            "INSERT INTO reports (id, moderator, reporter, reporter_name, standing, from_node,
                 target_kind, target, reason, child_abuse, item_author, item_doc, item_version,
                 item_title, item_format, item_trusted_only, item_signed_ms, item_hashes,
                 upload_token, upload_until_ms, received_ms, room_author, room_doc, room_line,
                 room_sealed, room_key, transcript_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
            params,
        )
        .await
        .context("keeping a report")?;
    // The key goes when the window closes, whatever arrives: a node that stays up drops it on
    // time, and one that restarts drops it at its next report or look at the queue.
    if room_key.is_some() {
        let state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(UPLOAD_WINDOW_MS as u64 + 1000))
                .await;
            if let Err(e) = drop_stale_keys(&state).await {
                tracing::warn!(error = ?e, "a reported room's key wasn't dropped");
            }
        });
    }
    // The moderator hears of it (notifications.rs `KIND_REPORT`): a row in their bell, which
    // alerts like any other. What it is about, never what it says.
    let about = match (report.kind.word(), item.is_some()) {
        ("node", _) => "node",
        (_, true) => "post",
        _ => "user",
    };
    if let Err(e) =
        crate::notifications::note_report(state, &moderator, &reporter, &id, about).await
    {
        tracing::warn!(error = ?e, "a report's notification wasn't stored");
    }
    trim(state, &moderator, &policy).await?;

    // A child-abuse report to an administrator here - only ever from someone their trust reaches,
    // above - seals what it names at once: the operator's quarantine, started (plans/SCANNING.md).
    // The seal names its reporter, so the operator can see whose word it was, and undo all of it
    // at once (Curtis, 2026-11-03: auditable and reversible).
    if report.child_abuse && !item_hashes.is_empty() {
        let admins = crate::moderation::administrator_roots(state).await?;
        if admins.contains(&moderator) {
            let picture = report.item.as_ref().map(|i| (i.author, i.doc_id));
            let by = crate::quarantine::reported_by(&reporter);
            crate::quarantine::seal(state, &item_hashes, picture, "a child-abuse report", &by)
                .await?;
            // Every administrator hears of it (notifications.rs `KIND_QUARANTINE`), not only
            // the one the report was sent to: the quarantine is the whole server's.
            if let Err(e) = crate::notifications::note_quarantine(
                state,
                &admins,
                &reporter,
                &hex::encode(item_hashes[0]),
            )
            .await
            {
                tracing::warn!(error = ?e, "a quarantine's notification wasn't stored");
            }
        }
    }
    tracing::info!(moderator = %moderator, standing = standing.word(), "took a report");
    Ok(DeliverMessage::Taken(token.and_then(|t| upload_address(state, &t))))
}

/// The files a report's item names, the post's own first: the signed headers it carries, then
/// whatever else the post embeds, from this node's copy.
async fn files_named(state: &AppState, v: &VerifiedReport) -> Result<Vec<[u8; 32]>> {
    let (Some(named), Some(item)) = (&v.report.item, &v.item) else {
        return Ok(Vec::new());
    };
    let mut files = own_files(&item.header);
    for part in &v.parts {
        files.extend(own_files(&part.header));
    }
    for embedded in &item.header.refs {
        if !v.parts.iter().any(|p| p.doc_id == *embedded) {
            files.extend(crate::quarantine::own_blobs(state, &named.author, embedded).await?);
        }
    }
    let mut seen = std::collections::HashSet::new();
    files.retain(|f| seen.insert(*f));
    Ok(files)
}

fn own_files(header: &DocHeaderPlain) -> Vec<[u8; 32]> {
    std::iter::once(header.file_hash).chain(header.thumb_hash).collect()
}

/// The knocking node, as a node entry names it: its endpoint id, hex.
fn from_hex(from: &str) -> String {
    from.parse::<iroh::EndpointId>()
        .map(|k| hex::encode(k.as_bytes()))
        .unwrap_or_else(|_| from.to_string())
}

/// Oldest strangers' reports past the pool, and every report past its keeping, go.
async fn trim(state: &AppState, moderator: &str, policy: &Policy) -> Result<()> {
    let cutoff = crate::clock::now_ms() - policy.keep_days.max(1) * 24 * 60 * 60 * 1000;
    let gone: Vec<(String,)> = state
        .node_db
        .fetch_all(
            "SELECT id FROM reports WHERE moderator = ?1 AND (received_ms < ?2 OR id IN (
                 SELECT id FROM reports WHERE moderator = ?1 AND standing = 'stranger'
                 ORDER BY received_ms DESC LIMIT -1 OFFSET ?3))",
            (moderator, cutoff, policy.stranger_pool.max(0)),
        )
        .await
        .context("finding reports past keeping")?;
    for (id,) in gone {
        forget(state, moderator, &id).await?;
    }
    Ok(())
}

/// A sealed room's key, held for a transcript that hasn't come and now can't: dropped.
async fn drop_stale_keys(state: &AppState) -> Result<()> {
    state
        .node_db
        .execute(
            "UPDATE reports SET room_key = NULL
             WHERE room_key IS NOT NULL AND (upload_until_ms IS NULL OR upload_until_ms < ?1)",
            (crate::clock::now_ms(),),
        )
        .await
        .context("dropping reported rooms' keys")?;
    Ok(())
}

async fn forget(state: &AppState, moderator: &str, id: &str) -> Result<()> {
    crate::notifications::forget_report(&state.node_db, moderator, id).await?;
    state
        .node_db
        .execute("DELETE FROM report_pictures WHERE report_id = ?1", (id,))
        .await
        .context("dropping a report's pictures")?;
    state
        .node_db
        .execute("DELETE FROM reports WHERE id = ?1", (id,))
        .await
        .context("dropping a report")?;
    Ok(())
}

fn new_token() -> String {
    use rand::Rng;
    let mut b = [0u8; 24];
    crate::random::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

/// Where strangers reach this node over HTTPS: its public address. A test rig or a development
/// network has none, so it answers on its own loopback port, which only reporters on such a node
/// may dial (`send`) - a development network's reports showed no pictures until it did (`just
/// test-data`; Curtis, 2026-11-05).
fn public_base(state: &AppState) -> Option<String> {
    if crate::webpath::has_public_url(state) {
        return Some(crate::webpath::public_url(state));
    }
    on_loopback(state).then(|| format!("http://127.0.0.1:{}", state.config.port))
}

/// A test rig's or a development build's nodes all live on this machine, and reach each other's
/// upload addresses there. Nowhere else does a report's picture go to a private address.
fn on_loopback(state: &AppState) -> bool {
    state.config.local_test || state.config.is_dev()
}

fn upload_address(state: &AppState, token: &str) -> Option<String> {
    public_base(state).map(|base| format!("{base}/api/reports/upload/{token}"))
}

/// The blobs the reports here hold: the reaper keeps them while their report is kept.
pub async fn blob_refs(node_db: &crate::db::Db) -> Result<Vec<[u8; 32]>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all("SELECT hash FROM report_pictures", ())
        .await
        .context("reading reports' pictures")?;
    Ok(rows.iter().filter_map(|(h,)| hex::decode(h).ok()?.try_into().ok()).collect())
}

// ---------------------------------------------------------------------------------------------
// The upload, over HTTPS

/// POST `/api/reports/upload/{token}` - one of the reported item's files, raw. Kept only if it
/// hashes to a file the author's signed header names, and only while the address is fresh.
async fn upload_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let not_here = || {
        AppError::NotFound(crate::msg!(
            "reports.no-such-upload",
            "this address takes no more pictures"
        ))
    };
    if token.len() != 48 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(not_here());
    }
    let row: Option<(String, String, i64, Option<String>)> = state
        .node_db
        .fetch_optional(
            "SELECT id, item_hashes, upload_until_ms, transcript_hash FROM reports
             WHERE upload_token = ?1",
            (token.as_str(),),
        )
        .await
        .context("reading an upload address")
        .map_err(AppError::Internal)?;
    let Some((id, hashes, until, transcript_hash)) = row else { return Err(not_here()) };
    if crate::clock::now_ms() > until {
        return Err(not_here());
    }
    let named: Vec<String> = serde_json::from_str(&hashes).unwrap_or_default();
    let hash = hex::encode(iroh_blobs::Hash::new(&body).as_bytes());
    if transcript_hash.as_deref() == Some(hash.as_str()) {
        take_transcript(&state, &id, &body).await?;
        return Ok(Json(serde_json::json!({ "ok": true })));
    }
    if !named.contains(&hash) {
        return Err(AppError::BadRequest(crate::msg!(
            "reports.not-what-was-signed",
            "that isn't a file the reported post names"
        )));
    }
    let put = state.files.put_public(&body).await.map_err(AppError::Internal)?;
    state
        .node_db
        .execute(
            "INSERT OR IGNORE INTO report_pictures (report_id, hash, arrived_ms) VALUES (?1, ?2, ?3)",
            (id.as_str(), hash.as_str(), crate::clock::now_ms()),
        )
        .await
        .context("noting a report's picture")
        .map_err(AppError::Internal)?;
    drop(put);
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// A chat line's transcript, arrived: checked against the report that named it (every line its
/// speaker's own, in that room, the reported line theirs - `verify_transcript`), its sealed lines
/// opened with the key the envelope carried, and kept as words. The key goes in the same write.
async fn take_transcript(state: &AppState, id: &str, body: &[u8]) -> Result<(), AppError> {
    type Row = (String, String, String, String, String, Option<Vec<u8>>, Option<String>);
    let row: Option<Row> = state
        .node_db
        .fetch_optional(
            "SELECT target, room_author, room_doc, room_line, transcript_hash, room_key, transcript
             FROM reports WHERE id = ?1 AND room_doc IS NOT NULL",
            (id,),
        )
        .await
        .context("reading a reported room")
        .map_err(AppError::Internal)?;
    let Some((target, author, doc, line, hash, key, held)) = row else {
        return Err(AppError::NotFound(crate::msg!(
            "reports.no-such-upload",
            "this address takes no more pictures"
        )));
    };
    if held.is_some() {
        return Ok(());
    }
    let key = key.and_then(|k| <[u8; 32]>::try_from(k.as_slice()).ok());
    let room = ReportedRoom {
        author: hex_fixed::<32>(&author, "author")?,
        doc: hex_fixed::<16>(&doc, "doc")?,
        line: hex_fixed::<32>(&line, "line")?,
        transcript: hex_fixed::<32>(&hash, "transcript")?,
        key,
    };
    let reported = hex_fixed::<32>(&target, "target")?;
    let mut lines =
        ringtome_proto::report::verify_transcript(&room, reported, body).map_err(|e| {
            tracing::debug!(error = ?e, "a report's transcript did not verify");
            AppError::BadRequest(crate::msg!(
                "reports.transcript-doesnt-check",
                "that transcript doesn't match what was reported"
            ))
        })?;
    lines.sort_by_key(|l| (l.timestamp_ms, l.seq));
    let opened: Vec<serde_json::Value> = lines
        .iter()
        .filter(|l| l.message.reacts_to.is_none() && l.message.retracts.is_none())
        .map(|l| {
            let words = if l.message.sealed {
                key.and_then(|k| crate::record::private::open_post_body(&l.message.body, &k))
            } else {
                Some(l.message.body.clone())
            };
            serde_json::json!({
                "speaker": hex::encode(l.speaker),
                "hash": hex::encode(l.hash),
                "said_ms": l.timestamp_ms,
                "words": words.map(|w| String::from_utf8_lossy(&w).into_owned()),
                "edits": l.message.edits.map(hex::encode),
                "reported": l.hash == room.line,
            })
        })
        .collect();
    let opened = serde_json::to_string(&opened)
        .context("writing a transcript")
        .map_err(AppError::Internal)?;
    state
        .node_db
        .execute(
            "UPDATE reports SET transcript = ?2, room_key = NULL WHERE id = ?1",
            (id, opened.as_str()),
        )
        .await
        .context("keeping a report's transcript")
        .map_err(AppError::Internal)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The reporter's side

#[derive(Deserialize)]
struct SendItem {
    author: String,
    doc_id: String,
}

/// A chat line, by its room and its entry hash.
#[derive(Deserialize)]
struct SendRoom {
    author: String,
    doc: String,
    line: String,
}

#[derive(Deserialize)]
struct SendRequest {
    /// `persona` or `node`.
    kind: String,
    target: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    child_abuse: bool,
    #[serde(default)]
    item: Option<SendItem>,
    #[serde(default)]
    room: Option<SendRoom>,
}

#[derive(Serialize)]
struct Sent {
    moderator: String,
    /// `sent`, `not-taking`, `unreachable` or `refused`.
    outcome: &'static str,
    pictures: usize,
    /// A chat line's transcript arrived there.
    transcript: bool,
}

/// POST `/api/identity/{root}/reports` - send a report to every moderator this persona trusts. The
/// app has already protected the reporter (hidden the post, blocked if asked) before this is
/// called: that part never waits on anyone.
async fn send_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<SendRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let kind = ModerationTarget::from_word(&req.kind).ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "moderation.unknown-kind",
            "a list names a persona or a node"
        ))
    })?;
    let target = hex_fixed::<32>(&req.target, "target")?;
    if kind == ModerationTarget::Persona && req.target == root {
        return Err(AppError::BadRequest(crate::msg!(
            "reports.not-yourself",
            "you can't report yourself"
        )));
    }
    let reason = req.reason.trim().to_string();
    if reason.len() > ringtome_proto::report::MAX_REPORT_REASON_BYTES {
        return Err(AppError::BadRequest(crate::msg!(
            "record.imaol.moderation-reason-too-long",
            "that reason is too long, because the limit is 512 bytes"
        )));
    }
    let mut embedded = Vec::new();
    let item = match &req.item {
        Some(i) => {
            let author = hex_fixed::<32>(&i.author, "author")?;
            let doc_id = hex_fixed::<16>(&i.doc_id, "doc_id")?;
            let (entry, auth_path) =
                crate::net::fragment::signed_header(&state, &i.author, &doc_id).await.ok_or_else(
                    || {
                        AppError::NotFound(crate::msg!(
                    "reports.cant-vouch-for-it",
                    "this computer can't vouch for that post, which may have been taken down"
                ))
                    },
                )?;
            let item = ReportedItem { author, doc_id, entry, auth_path };
            embedded = embedded_in(&state, &item).await;
            Some(item)
        }
        None => None,
    };
    let (room, transcript) = match &req.room {
        Some(line) => {
            let (room, bytes) = transcript_of(&state, &root, &req.target, line).await?;
            (Some(room), Some(bytes))
        }
        None => (None, None),
    };
    let mut report = Report {
        kind,
        target,
        reason,
        child_abuse: req.child_abuse,
        item,
        parts: Vec::new(),
        room,
    };
    let malformed = |e: ringtome_proto::ProtoError| {
        AppError::BadRequest(crate::msg!(
            "reports.malformed",
            "this report can't be sent: {why}",
            why = e.to_string()
        ))
    };
    let root_bytes = hex_fixed::<32>(&root, "root")?;
    // As many of its pictures as fit: an envelope's whole size is a door's to refuse, so measure
    // this one's own weight - the reporter's path and name - instead of guessing it.
    let empty = crate::outbox::seal_with(
        data.db(),
        data.signer(),
        &root_bytes,
        &root_bytes,
        Vec::new(),
        notice_kind::REPORT,
        0,
    )
    .await
    .map_err(AppError::Internal)?;
    let room = MAX_ENVELOPE_BYTES.saturating_sub(empty.bytes().len() + STAMP_ROOM);
    for (part, _) in &embedded {
        report.parts.push(part.clone());
        if report.encode().map_err(malformed)?.len() > room {
            report.parts.pop();
            break;
        }
    }
    let bytes = report.encode().map_err(malformed)?;
    // What the moderator is sent to look at: the post's files and its pictures, not its sounds or
    // films, however many fit in the envelope - their node may hold the rest, and so know them.
    let mut files = Vec::new();
    if let Some(item) = &report.item {
        if let Ok(signed) = ringtome_proto::fragment::verify_fragment(
            item.author,
            item.doc_id,
            &item.entry,
            &item.auth_path,
        ) {
            files = own_files(&signed.header);
        }
    }
    for (_, header) in embedded.iter().filter(|(_, h)| is_picture(h)) {
        files.extend(own_files(header));
    }
    let (_, moderators, _) = crate::moderation::view_of(&state, &data, &root).await?;
    // Every moderator hears, at once: a person waits on the form.
    let report = &report;
    let (state, data, root_bytes, bytes, files) = (&state, &data, &root_bytes, &bytes, &files);
    let transcript = &transcript;
    let sent: Vec<Sent> = n0_future::join_all(moderators.into_iter().map(|moderator| async move {
        let Ok(recipient) = hex_fixed::<32>(&moderator, "moderator") else {
            return Sent { moderator, outcome: "refused", pictures: 0, transcript: false };
        };
        let outcome = deliver_one(state, data, root_bytes, &recipient, bytes).await;
        let (word, pictures, said) = match outcome {
            Ok(Delivered::Taken(upload)) => {
                let pictures = match &upload {
                    Some(url) if !report.child_abuse => send_pictures(state, url, files).await,
                    _ => 0,
                };
                let said = match (&upload, transcript) {
                    (Some(url), Some(t)) => send_transcript(state, url, t).await,
                    _ => false,
                };
                ("sent", pictures, said)
            }
            Ok(Delivered::NotTaking) => ("not-taking", 0, false),
            Ok(Delivered::Refused) => ("refused", 0, false),
            Ok(Delivered::Unreachable) | Err(_) => ("unreachable", 0, false),
        };
        Sent { moderator, outcome: word, pictures, transcript: said }
    }))
    .await;
    Ok(Json(serde_json::json!({ "sent": sent })))
}

enum Delivered {
    Taken(Option<String>),
    NotTaking,
    Refused,
    Unreachable,
}

async fn deliver_one(
    state: &AppState,
    data: &store::Store,
    root: &[u8; 32],
    recipient: &[u8; 32],
    report: &[u8],
) -> Result<Delivered> {
    let signer = data.signer();
    let mut price = 0u32;
    // one at a time: the second knock pays the price the first was quoted, so it can't start
    // before the first answers.
    for _ in 0..2 {
        let envelope = crate::outbox::seal_with(
            data.db(),
            signer,
            root,
            recipient,
            report.to_vec(),
            notice_kind::REPORT,
            price,
        )
        .await?;
        match crate::net::deliver::deliver(state, &hex::encode(recipient), envelope.bytes()).await {
            crate::net::deliver::Outcome::Taken(upload) => return Ok(Delivered::Taken(upload)),
            crate::net::deliver::Outcome::Accepted => return Ok(Delivered::Taken(None)),
            crate::net::deliver::Outcome::Refused(r) if r == refusal::NOT_TAKING => {
                return Ok(Delivered::NotTaking)
            }
            crate::net::deliver::Outcome::Refused(_) => return Ok(Delivered::Refused),
            crate::net::deliver::Outcome::Unreachable => return Ok(Delivered::Unreachable),
            crate::net::deliver::Outcome::NeedsStamp(bits) => {
                if bits > state.config.pow_willing_bits {
                    return Ok(Delivered::Unreachable);
                }
                price = bits;
            }
        }
    }
    Ok(Delivered::Unreachable)
}

/// What the reported item embeds, by this node's copy, with the signed header that says so. Only
/// for something public: a sealed post's parts stay with it.
async fn embedded_in(state: &AppState, item: &ReportedItem) -> Vec<(ReportedPart, DocHeaderPlain)> {
    let Ok(signed) = ringtome_proto::fragment::verify_fragment(
        item.author,
        item.doc_id,
        &item.entry,
        &item.auth_path,
    ) else {
        return Vec::new();
    };
    if signed.header.trusted_only {
        return Vec::new();
    }
    let author = hex::encode(item.author);
    let mut out = Vec::new();
    for doc_id in signed.header.refs {
        let Some((entry, auth_path)) =
            crate::net::fragment::signed_header(state, &author, &doc_id).await
        else {
            continue;
        };
        let Ok(part) =
            ringtome_proto::fragment::verify_fragment(item.author, doc_id, &entry, &auth_path)
        else {
            continue;
        };
        let auth_path = if auth_path == item.auth_path { Vec::new() } else { auth_path };
        out.push((ReportedPart { doc_id, entry, auth_path }, part.header));
    }
    out
}

fn is_picture(header: &DocHeaderPlain) -> bool {
    crate::record::documents::Format::from_wire(header.format).mime().starts_with("image/")
}

/// These files, from this node's own copy, to the moderator's upload address - over HTTPS, so
/// whatever scans uploads in front of their node sees them first. Never through a private address:
/// the address came from someone else's node. One the moderator's node can't check against a
/// signed header is refused there, and uncounted here.
async fn send_pictures(state: &AppState, url: &str, files: &[[u8; 32]]) -> usize {
    let mut sent = 0;
    for hash in files {
        let Ok(Some(bytes)) = state.files.get_public(iroh_blobs::Hash::from_bytes(*hash)).await
        else {
            continue;
        };
        match crate::net::unfurl::guarded_post(
            url,
            bytes,
            std::time::Duration::from_secs(30),
            on_loopback(state),
        )
        .await
        {
            Ok(status) if status.is_success() => sent += 1,
            Ok(status) => tracing::debug!(%status, "a report's picture was refused"),
            // Anything that isn't this node's own JSON is "refused before it reached that server"
            // - a scanning layer's answer, whatever its status (plans/SCANNING.md, _Open_).
            Err(e) => tracing::debug!(error = %e, "a report's picture did not arrive"),
        }
    }
    sent
}

/// A chat line's transcript to the moderator's upload address, over HTTPS like a picture. Signed
/// lines only: a sealed room's key went in the envelope.
async fn send_transcript(state: &AppState, url: &str, transcript: &[u8]) -> bool {
    match crate::net::unfurl::guarded_post(
        url,
        transcript.to_vec(),
        std::time::Duration::from_secs(30),
        on_loopback(state),
    )
    .await
    {
        Ok(status) if status.is_success() => true,
        Ok(status) => {
            tracing::debug!(%status, "a report's transcript was refused");
            false
        }
        Err(e) => {
            tracing::debug!(error = %e, "a report's transcript did not arrive");
            false
        }
    }
}

/// The lines around a reported one, from this node's own copy of the room (plans/MODERATION.md,
/// _A chat line_; `chat::lines_around`), each its speaker's signed entry with the path from their
/// root to the key that signed it, and an edited line's newest edit beside it. Only for a persona
/// this room opens for: a sealed room's lines and key go only from someone holding its key, never
/// from a neighbour on the same node.
/// user-db open 1 of 1 (tests/conventions.rs): one per speaker in the transcript.
async fn transcript_of(
    state: &AppState,
    root: &str,
    target: &str,
    line: &SendRoom,
) -> Result<(ReportedRoom, Vec<u8>), AppError> {
    let author = hex_fixed::<32>(&line.author, "author")?;
    let doc = hex_fixed::<16>(&line.doc, "doc")?;
    let hash = hex_fixed::<32>(&line.line, "line")?;
    let (author_hex, doc_hex) = (hex::encode(author), hex::encode(doc));
    let not_held = || {
        AppError::NotFound(crate::msg!(
            "reports.no-such-line",
            "this computer doesn't hold that line"
        ))
    };
    let key = if crate::chat::head_sealed(state, &author_hex, &doc).await {
        Some(crate::chat::room_key(state, &author_hex, &doc, root).await.ok_or_else(not_held)?)
    } else {
        None
    };
    let (speaker, rows) =
        crate::chat::lines_around(state, &author_hex, &doc_hex, &hash, LINES_BEFORE, LINES_AFTER)
            .await
            .map_err(AppError::Internal)?
            .ok_or_else(not_held)?;
    if speaker != target {
        return Err(AppError::BadRequest(crate::msg!(
            "reports.not-their-line",
            "that line isn't theirs"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    let mut dbs: std::collections::HashMap<String, crate::db::Db> = Default::default();
    let mut transcript = Transcript::default();
    for (speaker, entry_hash, edit_hash) in rows {
        if !seen.insert(entry_hash.clone()) {
            continue;
        }
        let Some(speaker_root) = crate::pubkey::decode(&speaker) else { continue };
        if !dbs.contains_key(&speaker) {
            match state.user_dbs.get(&speaker).await {
                Ok(Some(db)) => {
                    dbs.insert(speaker.clone(), db);
                }
                _ => continue,
            }
        }
        let Some(db) = dbs.get(&speaker) else { continue };
        for wanted in std::iter::once(entry_hash).chain(edit_hash) {
            let Ok(wanted) = <[u8; 32]>::try_from(wanted.as_slice()) else { continue };
            let Some(entry) = crate::record::imaol::entry_by_hash(db, &wanted).await? else {
                continue;
            };
            let auth_path = crate::record::documents::auth_path_for(db, &speaker, &entry).await?;
            transcript.lines.push(TranscriptLine {
                root: speaker_root,
                entry: entry.bytes().to_vec(),
                auth_path,
            });
        }
    }
    let bytes = transcript
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding a report's transcript: {e}")))?;
    let room = ReportedRoom {
        author,
        doc,
        line: hash,
        transcript: *iroh_blobs::Hash::new(&bytes).as_bytes(),
        key,
    };
    Ok((room, bytes))
}

// ---------------------------------------------------------------------------------------------
// Settings

/// GET `/api/admin/report-policy`.
async fn policy_handler(
    State(state): State<AppState>,
    _admin: crate::auth::NodeAdminSession,
) -> Result<Json<serde_json::Value>, AppError> {
    let p = policy(&state).await;
    Ok(Json(serde_json::json!({
        "users_may": p.users_may,
        "stranger_pool": p.stranger_pool,
        "keep_days": p.keep_days,
        "public": crate::webpath::has_public_url(&state),
    })))
}

/// PUT `/api/admin/report-policy` - _Allow Users to Accept Reports_, and the bounds.
async fn set_policy_handler(
    State(state): State<AppState>,
    _admin: crate::auth::NodeAdminSession,
    Json(req): Json<Policy>,
) -> Result<Json<serde_json::Value>, AppError> {
    state
        .node_db
        .execute(
            "INSERT INTO report_policy (id, users_may, stranger_pool, keep_days, updated_ms)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET users_may = excluded.users_may,
                 stranger_pool = excluded.stranger_pool, keep_days = excluded.keep_days,
                 updated_ms = excluded.updated_ms",
            (
                i64::from(req.users_may),
                req.stranger_pool.clamp(0, 100_000),
                req.keep_days.clamp(1, 3650),
                crate::clock::now_ms(),
            ),
        )
        .await
        .context("writing the report policy")
        .map_err(AppError::Internal)?;
    policy_handler(State(state), _admin).await
}

/// GET `/api/identity/{root}/reports/settings` - this persona's Accept Reports here, and whether
/// the operator lets them.
async fn settings_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    let t = taking(&state, &root).await.map_err(AppError::Internal)?;
    let p = policy(&state).await;
    Ok(Json(serde_json::json!({
        "takes": t.takes,
        "reach": t.reach,
        "strangers": t.strangers,
        "allowed": p.users_may,
        "stranger_pool": p.stranger_pool,
        "public": public_base(&state).is_some(),
    })))
}

/// PUT `/api/identity/{root}/reports/settings`.
async fn set_settings_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<Taking>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    if req.takes && !policy(&state).await.users_may {
        return Err(AppError::Forbidden(crate::msg!(
            "reports.not-here",
            "this server's operator doesn't let people take reports here"
        )));
    }
    state
        .node_db
        .execute(
            "INSERT INTO report_takers (root, takes, reach, strangers, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (root) DO UPDATE SET takes = excluded.takes, reach = excluded.reach,
                 strangers = excluded.strangers, updated_ms = excluded.updated_ms",
            (
                root.as_str(),
                i64::from(req.takes),
                req.reach.clamp(1, 2),
                i64::from(req.strangers),
                crate::clock::now_ms(),
            ),
        )
        .await
        .context("writing who takes reports")
        .map_err(AppError::Internal)?;
    settings_handler(session, State(state), Path(root)).await
}

// ---------------------------------------------------------------------------------------------
// The queue

#[derive(Serialize, Clone)]
pub struct Queued {
    pub id: String,
    pub reporter: String,
    pub standing: String,
    pub from_node: String,
    pub target_kind: String,
    pub target: String,
    /// What the report is about, for its card's header: `node` (a whole server, with or without a
    /// post), `user` (a person, with no post), `image` (a picture, or a post with pictures in it)
    /// or `post` (Curtis, 2026-11-05); `chat`, a line in a room (2026-11-27).
    pub kind: &'static str,
    pub reason: String,
    pub child_abuse: bool,
    pub item_author: Option<String>,
    pub item_doc: Option<String>,
    pub item_title: Option<String>,
    pub item_format: Option<i64>,
    pub item_sealed: bool,
    pub item_signed_ms: Option<i64>,
    /// The reported post's words, as its author signed them, when they arrived and are words.
    pub words: Option<String>,
    /// The pictures that arrived, by hash: each at `.../picture/{hash}`.
    pub pictures: Vec<String>,
    /// A chat line's room (`kind` `chat`): the room's post, whether it was sealed, and the lines
    /// around the reported one once they've arrived, opened - each `{speaker, hash, said_ms, words,
    /// edits, reported}`.
    pub room_doc: Option<String>,
    pub room_sealed: bool,
    pub transcript: Option<serde_json::Value>,
    pub received_ms: i64,
    pub status: String,
    pub proposal: Option<serde_json::Value>,
}

#[derive(Deserialize, Default)]
pub struct QueueQuery {
    /// `open` (the default: open and proposed), or `all`.
    #[serde(default)]
    pub status: Option<String>,
}

type QueueRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    String,
    i64,
    String,
    Option<String>,
);

/// A moderator's queue, newest first. Shared with the assistant's tools (mcp/).
pub async fn queue_of(state: &AppState, moderator: &str, all: bool) -> Result<Vec<Queued>> {
    drop_stale_keys(state).await?;
    let rows: Vec<QueueRow> = state
        .node_db
        .fetch_all(
            &format!(
                "SELECT id, reporter, standing, from_node, target_kind, target, reason, child_abuse,
                     item_author, item_doc, item_title, item_format, item_trusted_only,
                     item_signed_ms, item_hashes, received_ms, status, proposal
                 FROM reports WHERE moderator = ?1 {}
                 ORDER BY received_ms DESC LIMIT 1000",
                if all { "" } else { "AND status IN ('open', 'proposed')" }
            ),
            (moderator,),
        )
        .await
        .context("reading the report queue")?;
    let mut out = Vec::with_capacity(rows.len());
    for (
        id,
        reporter,
        standing,
        from_node,
        target_kind,
        target,
        reason,
        child_abuse,
        item_author,
        item_doc,
        item_title,
        item_format,
        item_trusted_only,
        item_signed_ms,
        item_hashes,
        received_ms,
        status,
        proposal,
    ) in rows
    {
        let arrived: Vec<(String,)> = state
            .node_db
            .fetch_all("SELECT hash FROM report_pictures WHERE report_id = ?1", (id.as_str(),))
            .await
            .context("reading a report's pictures")?;
        let arrived: Vec<String> = arrived.into_iter().map(|(h,)| h).collect();
        let named: Vec<String> = serde_json::from_str(&item_hashes).unwrap_or_default();
        let is_words = matches!(
            crate::record::documents::Format::from_wire(item_format.map(|f| f as u64)).mime(),
            m if m.starts_with("text/")
        );
        let mut words = None;
        let mut pictures = Vec::new();
        for (i, hash) in named.iter().enumerate() {
            if !arrived.contains(hash) {
                continue;
            }
            // The body of a post of words is its words; everything else is a picture.
            if i == 0 && is_words {
                if let Some(b) = hex::decode(hash).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) {
                    if let Ok(Some(bytes)) =
                        state.files.get_public(iroh_blobs::Hash::from_bytes(b)).await
                    {
                        words = Some(
                            String::from_utf8_lossy(&bytes).chars().take(WORDS_SHOWN).collect(),
                        );
                    }
                }
            } else {
                pictures.push(hash.clone());
            }
        }
        let room: Option<(Option<String>, i64, Option<String>)> = state
            .node_db
            .fetch_optional(
                "SELECT room_doc, room_sealed, transcript FROM reports WHERE id = ?1",
                (id.as_str(),),
            )
            .await
            .context("reading a report's room")?;
        let (room_doc, room_sealed, transcript) = room.unwrap_or((None, 0, None));
        let kind = if room_doc.is_some() {
            "chat"
        } else {
            report_kind(&target_kind, item_doc.is_some(), is_words, named.len(), &item_format)
        };
        out.push(Queued {
            id,
            reporter,
            standing,
            from_node,
            kind,
            target_kind,
            target,
            reason,
            child_abuse: child_abuse != 0,
            item_author,
            item_doc,
            item_title,
            item_format,
            item_sealed: item_trusted_only.unwrap_or(0) != 0,
            item_signed_ms,
            words,
            pictures,
            room_doc,
            room_sealed: room_sealed != 0,
            transcript: transcript.and_then(|t| serde_json::from_str(&t).ok()),
            received_ms,
            status,
            proposal: proposal.and_then(|p| serde_json::from_str(&p).ok()),
        });
    }
    Ok(out)
}

/// What a report is about (`Queued::kind`). A post of words names its own body and nothing else
/// (it has no thumbnail), so any more files are what it embeds: its pictures. Known from what the
/// report named, not from what arrived, so a child-abuse report, which brings nothing, still says.
fn report_kind(
    target_kind: &str,
    has_item: bool,
    is_words: bool,
    named: usize,
    format: &Option<i64>,
) -> &'static str {
    if target_kind == "node" {
        "node"
    } else if !has_item {
        "user"
    } else if (is_words && named > 1)
        || (!is_words
            && crate::record::documents::Format::from_wire(format.map(|f| f as u64))
                .mime()
                .starts_with("image/"))
    {
        "image"
    } else {
        "post"
    }
}

/// GET `/api/identity/{root}/reports` - the queue, and how it groups by the node that knocked.
async fn queue_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(q): Query<QueueQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    let reports = queue_of(&state, &root, q.status.as_deref() == Some("all"))
        .await
        .map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "reports": reports, "groups": groups(&reports) })))
}

/// "9,800 reports from 9,800 personas on node X": the queue counted by the node that knocked,
/// biggest first.
pub fn groups(reports: &[Queued]) -> Vec<serde_json::Value> {
    let mut by: BTreeMap<&str, (usize, std::collections::BTreeSet<&str>, i64)> = BTreeMap::new();
    for r in reports.iter().filter(|r| r.status == "open" || r.status == "proposed") {
        let e = by.entry(r.from_node.as_str()).or_insert((0, Default::default(), i64::MAX));
        e.0 += 1;
        e.1.insert(r.reporter.as_str());
        e.2 = e.2.min(r.received_ms);
    }
    let mut out: Vec<_> = by
        .into_iter()
        .map(|(node, (reports, reporters, since))| {
            serde_json::json!({
                "node": node,
                "reports": reports,
                "reporters": reporters.len(),
                "since_ms": since,
            })
        })
        .collect();
    out.sort_by_key(|g| std::cmp::Reverse(g["reports"].as_u64().unwrap_or(0)));
    out
}

async fn report_of(state: &AppState, moderator: &str, id: &str) -> Result<Queued, AppError> {
    queue_of(state, moderator, true)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| {
            AppError::NotFound(crate::msg!("reports.no-such-report", "no such report here"))
        })
}

/// A report decided. One an assistant only proposed on is still the moderator's to look at;
/// dismissed or listed, its row in the bell goes (notifications.rs `KIND_REPORT`).
async fn decide(
    state: &AppState,
    moderator: &str,
    id: &str,
    status: &str,
    proposal: Option<String>,
) -> Result<()> {
    if status != "proposed" {
        crate::notifications::forget_report(&state.node_db, moderator, id).await?;
    }
    state
        .node_db
        .execute(
            "UPDATE reports SET status = ?2, decided_ms = ?3, proposal = ?4 WHERE id = ?1",
            (id, status, crate::clock::now_ms(), proposal),
        )
        .await
        .context("deciding a report")?;
    Ok(())
}

/// Dismiss one report. Shared with the assistant's tools: dismissing harms nobody.
pub async fn dismiss(state: &AppState, moderator: &str, id: &str) -> Result<(), AppError> {
    report_of(state, moderator, id).await?;
    decide(state, moderator, id, "dismissed", None).await.map_err(AppError::Internal)
}

async fn dismiss_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    dismiss(&state, &root, &id).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct EntryReq {
    pub level: String,
    #[serde(default)]
    pub reason: String,
}

/// List the report's target on the moderator's own public list - a person's tap, never an
/// assistant's.
async fn list_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, id)): Path<(String, String)>,
    Json(req): Json<EntryReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let report = report_of(&state, &root, &id).await?;
    let kind = ModerationTarget::from_word(&report.target_kind)
        .ok_or_else(|| AppError::Internal(anyhow!("a report kept an unknown kind")))?;
    let level = ModerationLevel::from_word(&req.level).ok_or_else(|| {
        AppError::BadRequest(crate::msg!("moderation.unknown-level", "block or warn"))
    })?;
    let target = hex_fixed::<32>(&report.target, "target")?;
    if kind == ModerationTarget::Persona && report.target == root {
        return Err(AppError::BadRequest(crate::msg!(
            "moderation.not-yourself",
            "you can't put yourself on your own list"
        )));
    }
    data.moderation().say(kind, &target, level, req.reason.trim(), true, None).await?;
    crate::fold::fold_now(&state, &root).await;
    decide(&state, &root, &id, "listed", None).await.map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Propose an entry for the report - what an assistant may do. It waits in the queue for the
/// moderator's own tap.
pub async fn propose(
    state: &AppState,
    moderator: &str,
    id: &str,
    level: &str,
    reason: &str,
) -> Result<(), AppError> {
    report_of(state, moderator, id).await?;
    if ModerationLevel::from_word(level).is_none() {
        return Err(AppError::BadRequest(crate::msg!("moderation.unknown-level", "block or warn")));
    }
    let reason: String = reason.trim().to_string();
    if reason.len() > ringtome_proto::report::MAX_REPORT_REASON_BYTES {
        return Err(AppError::BadRequest(crate::msg!(
            "record.imaol.moderation-reason-too-long",
            "that reason is too long, because the limit is 512 bytes"
        )));
    }
    let proposal = serde_json::json!({ "level": level, "reason": reason }).to_string();
    decide(state, moderator, id, "proposed", Some(proposal)).await.map_err(AppError::Internal)
}

async fn propose_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, id)): Path<(String, String)>,
    Json(req): Json<EntryReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    propose(&state, &root, &id, &req.level, &req.reason).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// An administrator quarantines what a report names (quarantine.rs) - for a child-abuse report
/// that didn't seal it at the door, or anything else they judge belongs there.
async fn quarantine_handler(
    session: Session,
    admin: crate::auth::NodeAdminSession,
    State(state): State<AppState>,
    Path((root, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    let report = report_of(&state, &root, &id).await?;
    let (Some(author), Some(doc)) = (&report.item_author, &report.item_doc) else {
        return Err(AppError::BadRequest(crate::msg!(
            "reports.names-no-files",
            "this report names no files"
        )));
    };
    let author = hex_fixed::<32>(author, "author")?;
    let doc = hex_fixed::<16>(doc, "doc")?;
    let row: Option<(String,)> = state
        .node_db
        .fetch_optional("SELECT item_hashes FROM reports WHERE id = ?1", (id.as_str(),))
        .await
        .map_err(AppError::Internal)?;
    let named: Vec<String> = row.and_then(|(h,)| serde_json::from_str(&h).ok()).unwrap_or_default();
    let hashes: Vec<[u8; 32]> =
        named.iter().filter_map(|h| hex::decode(h).ok()?.try_into().ok()).collect();
    crate::quarantine::seal(
        &state,
        &hashes,
        Some((author, doc)),
        &format!("from a report: {}", report.reason),
        &admin.account.id.to_string(),
    )
    .await
    .map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "ok": true, "sealed": hashes.len() })))
}

/// GET a picture that arrived for a report - the moderator's own, and nobody else's.
async fn picture_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, id, hash)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    let _ = store::open(&state, &session.account.id, &root).await?;
    let report = report_of(&state, &root, &id).await?;
    if !report.pictures.contains(&hash) {
        return Err(AppError::NotFound(crate::msg!("reports.no-such-picture", "no such picture")));
    }
    let bytes = hex_fixed::<32>(&hash, "hash")?;
    let Some(body) = state
        .files
        .get_public(iroh_blobs::Hash::from_bytes(bytes))
        .await
        .map_err(AppError::Internal)?
    else {
        return Err(AppError::NotFound(crate::msg!(
            "quarantine.removed-here",
            "removed by this server's operator"
        )));
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/avif"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        body,
    )
        .into_response())
}

#[derive(Deserialize)]
struct DropReq {
    /// Also put the node on the moderator's list, at block.
    #[serde(default)]
    block: bool,
    #[serde(default)]
    reason: String,
}

/// "Block node X and drop these": every open report from one knocking node, dismissed at once.
async fn drop_node_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, node)): Path<(String, String)>,
    Json(req): Json<DropReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let going: Vec<(String,)> = state
        .node_db
        .fetch_all(
            "SELECT id FROM reports
             WHERE moderator = ?1 AND from_node = ?2 AND status IN ('open', 'proposed')",
            (root.as_str(), node.as_str()),
        )
        .await
        .context("finding a node's reports")
        .map_err(AppError::Internal)?;
    for (id,) in &going {
        crate::notifications::forget_report(&state.node_db, &root, id)
            .await
            .map_err(AppError::Internal)?;
    }
    let dropped = state
        .node_db
        .execute(
            "UPDATE reports SET status = 'dismissed', decided_ms = ?3
             WHERE moderator = ?1 AND from_node = ?2 AND status IN ('open', 'proposed')",
            (root.as_str(), node.as_str(), crate::clock::now_ms()),
        )
        .await
        .context("dropping a node's reports")
        .map_err(AppError::Internal)?;
    if req.block {
        let endpoint = hex_fixed::<32>(&node, "node")?;
        data.moderation()
            .say(
                ModerationTarget::Node,
                &endpoint,
                ModerationLevel::Block,
                req.reason.trim(),
                true,
                None,
            )
            .await?;
        crate::fold::fold_now(&state, &root).await;
    }
    Ok(Json(serde_json::json!({ "ok": true, "dropped": dropped })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_says_what_it_is_about() {
        let avif = Some(ringtome_proto::registry::doc_format::AVIF as i64);
        assert_eq!(report_kind("node", true, true, 1, &None), "node", "a server, post or not");
        assert_eq!(report_kind("persona", false, false, 0, &None), "user");
        assert_eq!(report_kind("persona", true, true, 1, &None), "post", "words alone");
        assert_eq!(report_kind("persona", true, true, 3, &None), "image", "words with a picture");
        assert_eq!(report_kind("persona", true, false, 2, &avif), "image", "a picture itself");
    }
}
